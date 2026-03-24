//! V4L2 capture pipeline with hardware-aware H265/H264 encoding.
//!
//! Builds a GStreamer pipeline of the form:
//!
//!   v4l2src → videoconvert → videoscale → caps → encoder → parse → appsink
//!
//! For Jetson HW encoders the path is slightly different because nvv4l2* needs
//! NVMM memory; nvvidconv is inserted automatically.

use gstreamer::prelude::*;
use thiserror::Error;

use crate::config::{Config, EncoderBackend};

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("GStreamer error: {0}")]
    GStreamer(#[from] gstreamer::glib::Error),
    #[error("GStreamer state change error: {0}")]
    StateChange(#[from] gstreamer::StateChangeError),
    #[error("Element not found: {0}")]
    ElementNotFound(&'static str),
    #[error("Failed to downcast element")]
    DowncastError,
    #[error("Buffer error")]
    BufferError,
    #[error("Pipeline build error: {0}")]
    PipelineBuild(String),
}

/// A single encoded frame off the pipeline.
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub pts: u64,
    pub keyframe: bool,
    pub sequence: u32,
}

/// Encapsulates the GStreamer capture + encode pipeline.
pub struct V4l2CaptureNode {
    pipeline: gstreamer::Pipeline,
    pub rx: flume::Receiver<EncodedFrame>,
    pub backend: EncoderBackend,
}

impl V4l2CaptureNode {
    /// Build the pipeline.  `backend` has already been resolved by
    /// `encoder_probe::resolve_encoder`.
    pub fn new(config: &Config, backend: EncoderBackend) -> Result<Self, CaptureError> {
        if !gstreamer::INITIALIZED.load(std::sync::atomic::Ordering::Relaxed) {
            gstreamer::init()?;
        }

        let pipeline_str = build_pipeline_str(config, backend);
        log::info!("V4L2 pipeline: {}", pipeline_str);

        let pipeline = gstreamer::parse::launch(&pipeline_str)
            .map_err(|e| CaptureError::PipelineBuild(e.to_string()))?
            .dynamic_cast::<gstreamer::Pipeline>()
            .map_err(|_| CaptureError::DowncastError)?;

        let (tx, rx) = flume::unbounded::<EncodedFrame>();

        let appsink = pipeline
            .by_name("sink")
            .ok_or(CaptureError::ElementNotFound("sink"))?
            .dynamic_cast::<gstreamer_app::AppSink>()
            .map_err(|_| CaptureError::DowncastError)?;

        appsink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample({
                    let mut sequence: u32 = 0;
                    move |sink| {
                        if let Ok(frame) = pull_frame(sink, sequence) {
                            sequence = sequence.wrapping_add(1);
                            let _ = tx.try_send(frame);
                        }
                        Ok(gstreamer::FlowSuccess::Ok)
                    }
                })
                .build(),
        );

        Ok(Self {
            pipeline,
            rx,
            backend,
        })
    }

    pub fn start(&self) -> Result<(), CaptureError> {
        self.pipeline.set_state(gstreamer::State::Playing)?;
        Ok(())
    }

    pub fn stop(&self) -> Result<(), CaptureError> {
        let _ = self.pipeline.send_event(gstreamer::event::Eos::new());
        self.pipeline.set_state(gstreamer::State::Null)?;
        Ok(())
    }
}

impl Drop for V4l2CaptureNode {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// ── pipeline construction ──────────────────────────────────────────────────

fn build_pipeline_str(config: &Config, backend: EncoderBackend) -> String {
    let device = &config.device;
    let width = config.width;
    let height = config.height;
    let fps = config.framerate;
    let encoder_elem = backend.gst_element();
    let parse_elem = backend.gst_parse_element();

    // Optional bitrate property injection
    let bitrate_prop = if config.bitrate_kbps > 0 {
        match backend {
            // nvv4l2* use bitrate in bits/s
            EncoderBackend::JetsonH265 | EncoderBackend::JetsonH264 => {
                format!("bitrate={}", config.bitrate_kbps * 1000)
            }
            // nvh26xenc / vaapi use kbit/s
            EncoderBackend::NvidiaH265
            | EncoderBackend::NvidiaH264
            | EncoderBackend::VaapiH265
            | EncoderBackend::VaapiH264 => {
                format!("bitrate={}", config.bitrate_kbps)
            }
            // x265enc / x264enc use kbit/s
            EncoderBackend::SoftwareH265 | EncoderBackend::SoftwareH264 => {
                format!("bitrate={}", config.bitrate_kbps)
            }
        }
    } else {
        String::new()
    };

    // Jetson encoders operate on NVMM memory — inject nvvidconv before encoder
    let converter = match backend {
        EncoderBackend::JetsonH265 | EncoderBackend::JetsonH264 => {
            format!(
                "nvvidconv ! video/x-raw(memory:NVMM),width={width},height={height},framerate={fps}/1,format=NV12"
            )
        }
        _ => {
            format!(
                "videoconvert ! videoscale ! video/x-raw,width={width},height={height},framerate={fps}/1"
            )
        }
    };

    format!(
        "v4l2src device={device} ! \
         {converter} ! \
         {encoder_elem} {bitrate_prop} ! \
         {parse_elem} config-interval=-1 ! \
         appsink name=sink emit-signals=true sync=false max-buffers=4 drop=true"
    )
}

fn pull_frame(
    sink: &gstreamer_app::AppSink,
    sequence: u32,
) -> Result<EncodedFrame, CaptureError> {
    let sample = sink.pull_sample().map_err(|_| CaptureError::BufferError)?;
    let buffer = sample.buffer_owned().ok_or(CaptureError::BufferError)?;

    let pts = buffer
        .pts()
        .or_else(|| buffer.dts())
        .map(|t| t.nseconds())
        .unwrap_or(0);
    let keyframe = !buffer.flags().contains(gstreamer::BufferFlags::DELTA_UNIT);

    let mapped = buffer
        .into_mapped_buffer_readable()
        .map_err(|_| CaptureError::BufferError)?;

    Ok(EncodedFrame {
        data: mapped.as_slice().to_vec(),
        pts,
        keyframe,
        sequence,
    })
}