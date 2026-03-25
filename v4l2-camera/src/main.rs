//! v4l2-camera node — V4L2 capture with H265/H264 hardware encoder auto-detection.
//!
//! On startup the node probes GStreamer for available hardware encoders in
//! priority order (Jetson → NVIDIA desktop → VA-API → software) and picks the
//! best one.  H265 is preferred; if no H265 encoder is found it falls through
//! to H264.  The resolved codec name is included in every published
//! `CompressedImage` message so subscribers know what they are receiving.

use std::path::PathBuf;
use std::sync::Arc;

// Re-exported via lib.rs
use v4l2_camera::{
    config::Config, encoder_probe::resolve_encoder, v4l2_camera_node::V4l2CameraNode,
};

/// Embedded protobuf FileDescriptorSet for schema queries.
const DESCRIPTOR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/descriptor.bin"));

/// V4L2 camera capture with H265/H264 hardware encoder auto-detection
#[derive(argh::FromArgs)]
struct Args {
    /// path to configuration file (default: config.yaml)
    #[argh(option, short = 'c', default = "PathBuf::from(\"config.yaml\")")]
    config: PathBuf,

    /// zenoh endpoint (default: tcp/127.0.0.1:7447)
    #[argh(option, short = 'e', default = "String::from(\"tcp/127.0.0.1:7447\")")]
    endpoint: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args: Args = argh::from_env();

    // Load + validate config
    let config = Config::from_file(&args.config).map_err(|e| {
        anyhow::anyhow!(
            "Failed to load config from '{}': {}",
            args.config.display(),
            e
        )
    })?;

    log::info!(
        "Config: device={} {}x{}@{}fps codec_pref={:?}",
        config.device,
        config.width,
        config.height,
        config.framerate,
        config.codec
    );

    // Initialise GStreamer early so the probe has a registry to query
    gstreamer::init()?;

    // Probe for best available encoder
    let backend = resolve_encoder(config.codec);
    log::info!(
        "Encoder resolved: {} ({})",
        backend.gst_element(),
        backend.codec_name()
    );

    // Shutdown channel
    let shutdown_tx = tokio::sync::watch::Sender::new(());
    {
        let tx = shutdown_tx.clone();
        ctrlc::set_handler(move || {
            log::info!("SIGINT/SIGTERM — shutting down");
            let _ = tx.send(());
        })?;
    }

    // Zenoh session
    let endpoint = std::env::var("ZENOH_ENDPOINT").unwrap_or(args.endpoint);
    log::info!("Connecting to Zenoh: {}", endpoint);
    let mut zcfg = zenoh::Config::default();
    zcfg.insert_json5("mode", r#""client""#).unwrap();
    zcfg.insert_json5("connect/endpoints", &format!(r#"["{}"]"#, endpoint))
        .unwrap();
    let session = Arc::new(
        zenoh::open(zcfg)
            .await
            .map_err(|e| anyhow::anyhow!("Zenoh open failed: {e}"))?,
    );

    // Scope / machine identity
    let scope = std::env::var("BUBBALOOP_SCOPE").unwrap_or_else(|_| "local".to_string());
    let machine_id = std::env::var("BUBBALOOP_MACHINE_ID")
        .unwrap_or_else(|_| {
            hostname::get()
                .map(|h| h.to_string_lossy().to_string())
                .unwrap_or_else(|_| "unknown".to_string())
        })
        .replace('-', "_");
    log::info!("scope={} machine_id={}", scope, machine_id);

    // Build and run the node
    let node = V4l2CameraNode::new(session, config, machine_id, scope, backend);
    node.run(shutdown_tx, DESCRIPTOR)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    Ok(())
}
