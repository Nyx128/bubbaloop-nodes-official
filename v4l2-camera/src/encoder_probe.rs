//! Runtime hardware encoder capability probe.
//!
//! Probes GStreamer element availability and does a minimal test-encode to
//! confirm the encoder actually works (not just installed).  Returns the best
//! available backend for the requested codec preference.

use crate::config::{EncoderBackend, PreferredCodec};

/// Check whether a GStreamer element is registered in the plugin registry.
fn gst_element_exists(name: &str) -> bool {
    gstreamer::ElementFactory::find(name).is_some()
}

/// Build the probe pipeline string for a given backend.
fn probe_pipeline(backend: EncoderBackend) -> String {
    let enc = backend.gst_element();
    let parse = backend.gst_parse_element();

    match backend {
        // Jetson path: needs nvvidconv to produce NVMM memory for nvv4l2*
        EncoderBackend::JetsonH265 | EncoderBackend::JetsonH264 => {
            format!(
                "videotestsrc num-buffers=2 ! \
                 video/x-raw,width=64,height=64,framerate=1/1 ! \
                 nvvidconv ! \
                 video/x-raw(memory:NVMM),format=NV12,width=64,height=64 ! \
                 {enc} ! {parse} ! fakesink"
            )
        }
        // All other backends: standard CPU path
        _ => {
            format!(
                "videotestsrc num-buffers=2 ! \
                 video/x-raw,width=64,height=64,framerate=1/1 ! \
                 videoconvert ! \
                 {enc} ! {parse} ! fakesink"
            )
        }
    }
}

/// Try to build and briefly run a minimal test pipeline with the encoder.
/// Returns true if the pipeline reaches PLAYING state without error.
fn probe_encoder(backend: EncoderBackend) -> bool {
    let element_name = backend.gst_element();

    if !gst_element_exists(element_name) {
        return false;
    }

    let pipeline_str = probe_pipeline(backend);
    log::debug!("Probing encoder pipeline: {}", pipeline_str);

    let result = (|| -> Result<bool, Box<dyn std::error::Error>> {
        use gstreamer::prelude::*;

        let pipeline = gstreamer::parse::launch(&pipeline_str)?
            .dynamic_cast::<gstreamer::Pipeline>()
            .map_err(|_| "downcast failed")?;

        // set_state returns Ok(StateChangeSuccess) or Err(StateChangeError).
        // The ? propagates hard failures; any Ok variant means pipeline started.
        pipeline.set_state(gstreamer::State::Playing)?;

        // Wait briefly for async state changes (e.g. VA-API device open).
        // pipeline.state() returns (Result, current_state, pending_state).
        let (state_result, _, _) = pipeline.state(gstreamer::ClockTime::from_mseconds(300));
        let ok = state_result.is_ok();

        let _ = pipeline.set_state(gstreamer::State::Null);
        Ok(ok)
    })();

    match result {
        Ok(v) => v,
        Err(e) => {
            log::debug!("Encoder probe for '{}' failed: {}", element_name, e);
            false
        }
    }
}

/// Probe order for H265 backends (highest priority first).
const H265_PROBE_ORDER: &[EncoderBackend] = &[
    EncoderBackend::JetsonH265,
    EncoderBackend::NvidiaH265,
    EncoderBackend::VaapiH265,
    EncoderBackend::SoftwareH265,
];

/// Probe order for H264 backends.
const H264_PROBE_ORDER: &[EncoderBackend] = &[
    EncoderBackend::JetsonH264,
    EncoderBackend::NvidiaH264,
    EncoderBackend::VaapiH264,
    EncoderBackend::SoftwareH264,
];

/// Resolve the best available encoder backend for the given codec preference.
pub fn resolve_encoder(prefer: PreferredCodec) -> EncoderBackend {
    let probe_lists: &[&[EncoderBackend]] = match prefer {
        PreferredCodec::H265 => &[H265_PROBE_ORDER, H264_PROBE_ORDER],
        PreferredCodec::H264 => &[H264_PROBE_ORDER],
    };

    for list in probe_lists {
        for &backend in *list {
            log::info!(
                "Probing encoder '{}' ({})...",
                backend.gst_element(),
                if backend.is_hardware() { "HW" } else { "SW" }
            );
            if probe_encoder(backend) {
                log::info!(
                    "✓ Selected encoder: {} ({})",
                    backend.gst_element(),
                    backend.codec_name()
                );
                return backend;
            } else {
                log::debug!("✗ Encoder '{}' not available", backend.gst_element());
            }
        }
    }

    log::warn!("No encoder found via probe — falling back to x264enc (software)");
    EncoderBackend::SoftwareH264
}
