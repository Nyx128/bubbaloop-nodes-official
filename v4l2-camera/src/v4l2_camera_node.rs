//! V4L2 camera node — captures frames, encodes, publishes over Zenoh.
//!
//! Implements the full bubbaloop node contract:
//!   • `bubbaloop/{scope}/{machine}/{publish_topic}` — compressed frame stream
//!   • `bubbaloop/{scope}/{machine}/health/v4l2-camera-{name}` — heartbeat
//!   • `bubbaloop/{scope}/{machine}/v4l2-camera/schema` — proto descriptor
//!   • `bubbaloop/{scope}/{machine}/v4l2-camera/manifest` — JSON capabilities

use crate::config::{Config, EncoderBackend};
use crate::proto::CompressedImage;
use crate::v4l2_capture::{EncodedFrame, V4l2CaptureNode};
use bubbaloop_schemas::Header;
use prost::Message;
use std::sync::Arc;

fn pub_time_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn frame_to_compressed(
    frame: &EncodedFrame,
    format: &str,
    camera_name: &str,
    machine_id: &str,
    scope: &str,
) -> CompressedImage {
    CompressedImage {
        header: Some(Header {
            acq_time: frame.pts,
            pub_time: pub_time_ns(),
            sequence: frame.sequence,
            frame_id: camera_name.to_string(),
            machine_id: machine_id.to_string(),
            scope: scope.to_string(),
        }),
        format: format.to_string(),
        data: frame.data.clone(),
    }
}

/// Build the JSON manifest for dashboard/agent discovery.
fn build_manifest(
    config: &Config,
    backend: EncoderBackend,
    scope: &str,
    machine_id: &str,
) -> String {
    let publish_topic = format!("bubbaloop/{scope}/{machine_id}/{}", config.publish_topic);
    serde_json::json!({
        "name": "v4l2-camera",
        "version": "0.1.0",
        "description": "V4L2 camera capture with H265/H264 hardware encoder auto-detection",
        "capabilities": ["sensor"],
        "encoder": {
            "element":  backend.gst_element(),
            "codec":    backend.codec_name(),
            "hardware": backend.is_hardware(),
        },
        "config": {
            "device":       config.device,
            "width":        config.width,
            "height":       config.height,
            "framerate":    config.framerate,
            "bitrate_kbps": config.bitrate_kbps,
        },
        "topics": {
            "data":   publish_topic,
            "health": format!("bubbaloop/{scope}/{machine_id}/health/v4l2-camera-{}", config.name),
        },
        "commands": [
            {
                "name": "set_resolution",
                "description": "Change capture resolution (requires restart)",
                "params": [
                    {"name": "width",  "type": "uint32"},
                    {"name": "height", "type": "uint32"},
                ]
            }
        ]
    })
    .to_string()
}

pub struct V4l2CameraNode {
    session: Arc<zenoh::Session>,
    config: Config,
    machine_id: String,
    scope: String,
    backend: EncoderBackend,
}

impl V4l2CameraNode {
    pub fn new(
        session: Arc<zenoh::Session>,
        config: Config,
        machine_id: String,
        scope: String,
        backend: EncoderBackend,
    ) -> Self {
        Self {
            session,
            config,
            machine_id,
            scope,
            backend,
        }
    }

    pub async fn run(
        self,
        shutdown_tx: tokio::sync::watch::Sender<()>,
        descriptor: &'static [u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let camera_name = self.config.name.clone();
        let codec = self.backend.codec_name().to_string();

        let full_topic = format!(
            "bubbaloop/{}/{}/{}",
            self.scope, self.machine_id, self.config.publish_topic
        );
        let health_topic = format!(
            "bubbaloop/{}/{}/health/v4l2-camera-{}",
            self.scope, self.machine_id, camera_name
        );
        let schema_key = format!(
            "bubbaloop/{}/{}/v4l2-camera/schema",
            self.scope, self.machine_id
        );
        let manifest_key = format!(
            "bubbaloop/{}/{}/v4l2-camera/manifest",
            self.scope, self.machine_id
        );

        log::info!("[{}] data    → {}", camera_name, full_topic);
        log::info!("[{}] health  → {}", camera_name, health_topic);
        log::info!(
            "[{}] encoder → {} ({})",
            camera_name,
            self.backend.gst_element(),
            codec
        );

        // ── Build capture pipeline ────────────────────────────────────────────
        let capture = V4l2CaptureNode::new(&self.config, self.backend)?;
        capture.start()?;

        // ── Zenoh resources ───────────────────────────────────────────────────
        let data_pub = self
            .session
            .declare_publisher(&full_topic)
            .await
            .map_err(|e| format!("Publisher error: {e}"))?;

        let health_pub = self
            .session
            .declare_publisher(&health_topic)
            .await
            .map_err(|e| format!("Health publisher error: {e}"))?;

        // Schema queryable — returns raw protobuf FileDescriptorSet bytes
        let _schema_qbl = self
            .session
            .declare_queryable(&schema_key)
            .callback(move |query| {
                let _ = query.reply(&query.key_expr().clone(), descriptor);
            })
            .await
            .map_err(|e| format!("Schema queryable error: {e}"))?;
        log::info!("[{}] schema  → {}", camera_name, schema_key);

        // Manifest queryable — returns JSON capabilities
        let manifest_json =
            build_manifest(&self.config, self.backend, &self.scope, &self.machine_id);
        let _manifest_qbl = self
            .session
            .declare_queryable(&manifest_key)
            .callback(move |query| {
                let _ = query.reply(&query.key_expr().clone(), manifest_json.as_bytes());
            })
            .await
            .map_err(|e| format!("Manifest queryable error: {e}"))?;
        log::info!("[{}] manifest → {}", camera_name, manifest_key);

        // ── Main loop ─────────────────────────────────────────────────────────
        let mut shutdown_rx = shutdown_tx.subscribe();
        let mut health_tick = tokio::time::interval(std::time::Duration::from_secs(5));
        let mut published: u64 = 0;
        let mut last_log = std::time::Instant::now();
        let mut last_count: u64 = 0;

        let machine_id = self.machine_id.clone();
        let scope = self.scope.clone();
        let cam = camera_name.clone();

        loop {
            tokio::select! {
                biased;

                _ = shutdown_rx.changed() => {
                    log::info!("[{}] Shutdown signal received", cam);
                    break;
                }

                _ = health_tick.tick() => {
                    if let Err(e) = health_pub.put("ok").await {
                        log::warn!("[{}] Health heartbeat failed: {}", cam, e);
                    }
                }

                result = capture.rx.recv_async() => {
                    match result {
                        Ok(frame) => {
                            let seq = frame.sequence;
                            let msg = frame_to_compressed(&frame, &codec, &cam, &machine_id, &scope);
                            if data_pub.put(msg.encode_to_vec()).await.is_ok() {
                                published += 1;
                            }

                            if frame.keyframe {
                                log::info!("KEYFRAME seq={}", frame.sequence);
                            }

                            let elapsed = last_log.elapsed();
                            if elapsed.as_secs() >= 1 {
                                let fps = (published - last_count) as f64 / elapsed.as_secs_f64();
                                log::info!(
                                    "[{}] seq={} published={} fps={:.1} codec={}",
                                    cam, seq, published, fps, codec
                                );
                                last_count = published;
                                last_log = std::time::Instant::now();
                            }
                        }
                        Err(_) => {
                            log::error!("[{}] Capture channel closed unexpectedly", cam);
                            break;
                        }
                    }
                }
            }
        }

        log::info!(
            "[{}] Stopping capture pipeline (published: {})",
            camera_name,
            published
        );
        capture.stop()?;
        log::info!("[{}] Shutdown complete", camera_name);
        Ok(())
    }
}
