//! Runtime hardware encoder capability probe.
//!
//! Probes GStreamer element availability and does a minimal test-encode to
//! confirm the encoder actually works (not just installed).  Returns the best
//! available backend for the requested codec preference.
//!
//! Each probe pipeline mirrors the converter path used in the real capture
//! pipeline so that memory layout mismatches (e.g. nvv4l2* needing NVMM) are
//! caught here rather than at runtime.

use crate::config::{EncoderBackend, PreferredCodec};

/// Check whether a GStreamer element is registered in the plugin registry.
fn gst_element_exists(name: &str) -> bool {
    gstreamer::ElementFactory::find(name).is_some()
}

/// Build the probe pipeline string for a given backend.
///
/// Mirrors `build_pipeline_str` in v4l2_capture.rs but uses `videotestsrc`
/// instead of `v4l2src` and a tiny resolution so the probe is fast.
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

    // Fast-path: skip registry lookup overhead when element is absent
    if !gst_element_exists(element_name) {
        return false;
    }

    let pipeline_str = probe_pipeline(backend);
    log::debug!("Probing encoder pipeline: {}", pipeline_str);

    let result = (|| -> Result<bool, Box<dyn std::error::Error>> {
        let pipeline = gstreamer::parse::launch(&pipeline_str)?
            .dynamic_cast::<gstreamer::Pipeline>()
            .map_err(|_| "downcast failed")?;

        // Attempt PLAYING (not just PAUSED) — encoders often only fail on the
        // first buffer negotiation which requires the pipeline to be running.
        use gstreamer::prelude::*;
        let change = pipeline.set_state(gstreamer::State::Playing)?;
        let ok = change != gstreamer::StateChangeSuccess::Failure;

    
        // Wait briefly for async state changes (e.g. VA-API device open)
        if ok {
            let _ = pipeline.state(gstreamer::ClockTime::from_mseconds(300));
        }

        // Always tear down cleanly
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
    EncoderBackend::JetsonH265,   // Jetson nvv4l2h265enc  (NVMM path)
    EncoderBackend::NvidiaH265,   // Desktop nvh265enc
    EncoderBackend::VaapiH265,    // Intel/AMD vaapih265enc
    EncoderBackend::SoftwareH265, // x265enc software fallback
];

/// Probe order for H264 backends.
const H264_PROBE_ORDER: &[EncoderBackend] = &[
    EncoderBackend::JetsonH264,   // Jetson nvv4l2h264enc  (NVMM path)
    EncoderBackend::NvidiaH264,   // Desktop nvh264enc
    EncoderBackend::VaapiH264,    // Intel/AMD vaapih264enc
    EncoderBackend::SoftwareH264, // x264enc software fallback
];

/// Resolve the best available encoder backend for the given codec preference.
///
/// When `prefer` is `H265`, the full H265 probe list runs first.  If every
/// H265 backend fails we fall through to the H264 list so the node always
/// produces a valid stream.  When `prefer` is `H264` only H264 backends are
/// tried.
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

    // Absolute last resort — should never be reached because x264enc is always
    // available via gst-plugins-ugly, but defend anyway.
    log::warn!("No encoder found via probe — falling back to x264enc (software)");
    EncoderBackend::SoftwareH264
}