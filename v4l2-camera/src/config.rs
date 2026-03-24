use serde::{Deserialize, Serialize};
use std::path::Path;

/// Preferred codec for encoding
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreferredCodec {
    /// Try H265 first, fall back to H264 (default)
    #[default]
    H265,
    /// Force H264 only
    H264,
}

/// Encoder backend selection (resolved at runtime via capability probe)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderBackend {
    /// NVIDIA Jetson hardware H265 (nvv4l2h265enc)
    JetsonH265,
    /// NVIDIA Jetson hardware H264 (nvv4l2h264enc)
    JetsonH264,
    /// NVIDIA desktop hardware H265 (nvh265enc)
    NvidiaH265,
    /// NVIDIA desktop hardware H264 (nvh264enc)
    NvidiaH264,
    /// VA-API hardware H265 (vaapih265enc) - Intel/AMD
    VaapiH265,
    /// VA-API hardware H264 (vaapih264enc)
    VaapiH264,
    /// Software H265 (x265enc)
    SoftwareH265,
    /// Software H264 (x264enc)
    SoftwareH264,
}

impl EncoderBackend {
    pub fn codec_name(&self) -> &'static str {
        match self {
            Self::JetsonH265 | Self::NvidiaH265 | Self::VaapiH265 | Self::SoftwareH265 => "h265",
            Self::JetsonH264 | Self::NvidiaH264 | Self::VaapiH264 | Self::SoftwareH264 => "h264",
        }
    }

    pub fn is_hardware(&self) -> bool {
        !matches!(self, Self::SoftwareH265 | Self::SoftwareH264)
    }

    /// GStreamer encoder element name
    pub fn gst_element(&self) -> &'static str {
        match self {
            Self::JetsonH265 => "nvv4l2h265enc",
            Self::JetsonH264 => "nvv4l2h264enc",
            Self::NvidiaH265 => "nvh265enc",
            Self::NvidiaH264 => "nvh264enc",
            Self::VaapiH265 => "vaapih265enc",
            Self::VaapiH264 => "vaapih264enc",
            Self::SoftwareH265 => "x265enc",
            Self::SoftwareH264 => "x264enc",
        }
    }

    /// GStreamer parse/depay element name (for building mux/rtp pipeline)
    pub fn gst_parse_element(&self) -> &'static str {
        match self {
            Self::JetsonH265 | Self::NvidiaH265 | Self::VaapiH265 | Self::SoftwareH265 => {
                "h265parse"
            }
            Self::JetsonH264 | Self::NvidiaH264 | Self::VaapiH264 | Self::SoftwareH264 => {
                "h264parse"
            }
        }
    }
}

/// Configuration for a single V4L2 camera instance
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Unique name for this camera instance
    pub name: String,

    /// Zenoh topic suffix for publishing compressed frames
    /// Full topic: bubbaloop/{scope}/{machine}/{publish_topic}
    pub publish_topic: String,

    /// V4L2 device path (e.g. /dev/video0)
    #[serde(default = "default_device")]
    pub device: String,

    /// Capture width
    #[serde(default = "default_width")]
    pub width: u32,

    /// Capture height
    #[serde(default = "default_height")]
    pub height: u32,

    /// Capture framerate (fps)
    #[serde(default = "default_framerate")]
    pub framerate: u32,

    /// Preferred codec - H265 or H264.  The node probes for hardware encoders
    /// in priority order and falls back to software automatically.
    #[serde(default)]
    pub codec: PreferredCodec,

    /// Encoder bitrate in kbit/s (0 = encoder default)
    #[serde(default)]
    pub bitrate_kbps: u32,
}

fn default_device() -> String {
    "/dev/video0".to_string()
}
fn default_width() -> u32 {
    640
}
fn default_height() -> u32 {
    480
}
fn default_framerate() -> u32 {
    30
}

impl Config {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path.as_ref())
            .map_err(|e| ConfigError::IoError(e.to_string()))?;
        Self::parse(&contents)
    }

    pub fn parse(yaml: &str) -> Result<Self, ConfigError> {
        let config: Config =
            serde_yaml::from_str(yaml).map_err(|e| ConfigError::ParseError(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let name_re = regex_lite::Regex::new(r"^[a-zA-Z0-9_\-\.]+$").unwrap();
        if !name_re.is_match(&self.name) {
            return Err(ConfigError::ValidationError(format!(
                "name '{}' contains invalid characters (must match [a-zA-Z0-9_\\-\\.]+)",
                self.name
            )));
        }

        let topic_re = regex_lite::Regex::new(r"^[a-zA-Z0-9/_\-\.]+$").unwrap();
        if !topic_re.is_match(&self.publish_topic) {
            return Err(ConfigError::ValidationError(format!(
                "publish_topic '{}' contains invalid characters",
                self.publish_topic
            )));
        }

        if self.device.is_empty() {
            return Err(ConfigError::ValidationError(
                "device must not be empty".to_string(),
            ));
        }

        if self.width == 0 || self.width > 7680 {
            return Err(ConfigError::ValidationError(format!(
                "width {} out of range (1-7680)",
                self.width
            )));
        }

        if self.height == 0 || self.height > 4320 {
            return Err(ConfigError::ValidationError(format!(
                "height {} out of range (1-4320)",
                self.height
            )));
        }

        if self.framerate == 0 || self.framerate > 240 {
            return Err(ConfigError::ValidationError(format!(
                "framerate {} out of range (1-240)",
                self.framerate
            )));
        }

        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("IO error: {0}")]
    IoError(String),
    #[error("Parse error: {0}")]
    ParseError(String),
    #[error("Validation error: {0}")]
    ValidationError(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_minimal() {
        let yaml = r#"
name: webcam
publish_topic: camera/webcam/compressed
"#;
        let c = Config::parse(yaml).unwrap();
        assert_eq!(c.name, "webcam");
        assert_eq!(c.device, "/dev/video0");
        assert_eq!(c.width, 640);
        assert_eq!(c.height, 480);
        assert_eq!(c.framerate, 30);
        assert_eq!(c.codec, PreferredCodec::H265);
    }

    #[test]
    fn test_parse_full() {
        let yaml = r#"
name: front
publish_topic: camera/front/compressed
device: /dev/video2
width: 1920
height: 1080
framerate: 30
codec: h264
bitrate_kbps: 4000
"#;
        let c = Config::parse(yaml).unwrap();
        assert_eq!(c.codec, PreferredCodec::H264);
        assert_eq!(c.bitrate_kbps, 4000);
    }

    #[test]
    fn test_invalid_name() {
        let yaml = "name: \"bad name\"\npublish_topic: camera/test/compressed\n";
        assert!(Config::parse(yaml).is_err());
    }
}