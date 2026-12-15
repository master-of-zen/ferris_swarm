//! Typed encoder specification, allowlist validation, canonical hashing, and resume diffing.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::DomainError;

/// Supported v1 CPU software video encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Codec {
    /// SVT-AV1 (`libsvtav1`).
    SvtAv1,
    /// libaom AV1 (`libaom-av1`).
    AomAv1,
    /// x265 HEVC (`libx265`).
    X265,
    /// x264 AVC (`libx264`).
    X264,
}

impl Codec {
    /// Returns all supported v1 codecs.
    pub const ALL: [Self; 4] = [Self::SvtAv1, Self::AomAv1, Self::X265, Self::X264];

    /// Returns the FFmpeg `-c:v` encoder library name.
    pub const fn ffmpeg_encoder_name(self) -> &'static str {
        match self {
            Self::SvtAv1 => "libsvtav1",
            Self::AomAv1 => "libaom-av1",
            Self::X265 => "libx265",
            Self::X264 => "libx264",
        }
    }

    /// Returns the expected FFprobe codec name for output verification.
    pub const fn ffprobe_codec_name(self) -> &'static str {
        match self {
            Self::SvtAv1 | Self::AomAv1 => "av1",
            Self::X265 => "hevc",
            Self::X264 => "h264",
        }
    }

    /// Returns the valid inclusive preset range `(min, max)`.
    pub const fn preset_range(self) -> (u8, u8) {
        match self {
            Self::SvtAv1 => (0, 13),
            Self::AomAv1 => (0, 8),
            Self::X265 | Self::X264 => (0, 9),
        }
    }

    /// Returns the default preset for this codec.
    pub const fn default_preset(self) -> u8 {
        match self {
            Self::SvtAv1 => 6,
            Self::AomAv1 => 4,
            Self::X265 | Self::X264 => 5,
        }
    }

    /// Maps numeric preset `0..=9` to x264/x265 named preset string.
    pub const fn x26x_preset_name(preset: u8) -> Option<&'static str> {
        match preset {
            0 => Some("ultrafast"),
            1 => Some("superfast"),
            2 => Some("veryfast"),
            3 => Some("faster"),
            4 => Some("fast"),
            5 => Some("medium"),
            6 => Some("slow"),
            7 => Some("slower"),
            8 => Some("veryslow"),
            9 => Some("placebo"),
            _ => None,
        }
    }

    /// Returns the valid inclusive CRF range in tenths (e.g., `280` = CRF `28.0`).
    pub const fn crf_tenths_range(self) -> (u16, u16) {
        match self {
            Self::SvtAv1 | Self::AomAv1 => (0, 630),
            Self::X265 | Self::X264 => (0, 510),
        }
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::SvtAv1 => "svt-av1",
            Self::AomAv1 => "aom-av1",
            Self::X265 => "x265",
            Self::X264 => "x264",
        };
        f.write_str(s)
    }
}

impl FromStr for Codec {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "svt-av1" | "svtav1" | "libsvtav1" => Ok(Self::SvtAv1),
            "aom-av1" | "aomav1" | "libaom-av1" => Ok(Self::AomAv1),
            "x265" | "libx265" | "hevc" => Ok(Self::X265),
            "x264" | "libx264" | "avc" | "h264" => Ok(Self::X264),
            other => Err(DomainError::InvalidEncodeSpec(format!(
                "unsupported codec '{other}'; expected one of: svt-av1, aom-av1, x265, x264"
            ))),
        }
    }
}

/// Rate control configuration using integer fixed-point tenths to keep hashing deterministic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
pub enum RateControl {
    /// Constant Rate Factor in tenths (e.g., `280` represents `28.0`).
    CrfTenths(u16),
}

impl RateControl {
    /// Converts a floating-point CRF value into deterministic fixed-point tenths.
    pub fn from_crf_f32(crf: f32) -> Result<Self, DomainError> {
        if !crf.is_finite() || crf < 0.0 || crf > 63.0 {
            return Err(DomainError::InvalidEncodeSpec(format!(
                "crf must be finite and within 0.0..=63.0, got {crf}"
            )));
        }
        let tenths = (crf * 10.0).round() as u16;
        if (f32::from(tenths) / 10.0 - crf).abs() > f32::EPSILON {
            return Err(DomainError::InvalidEncodeSpec(
                "Use at most one decimal place for --crf.".into(),
            ));
        }
        Ok(Self::CrfTenths(tenths))
    }

    /// Formats the CRF value for FFmpeg (e.g., `"28"` or `"28.5"`).
    pub fn format_crf(self) -> String {
        match self {
            Self::CrfTenths(tenths) => {
                if tenths % 10 == 0 {
                    format!("{}", tenths / 10)
                } else {
                    format!("{}.{}", tenths / 10, tenths % 10)
                }
            },
        }
    }
}

impl fmt::Display for RateControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CrfTenths(_) => write!(f, "crf={}", self.format_crf()),
        }
    }
}

/// Supported pixel formats for encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PixelFormat {
    Yuv420p,
    Yuv420p10le,
    Yuv422p10le,
    Yuv444p10le,
}

impl PixelFormat {
    /// Returns the FFmpeg `-pix_fmt` identifier.
    pub const fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Yuv420p => "yuv420p",
            Self::Yuv420p10le => "yuv420p10le",
            Self::Yuv422p10le => "yuv422p10le",
            Self::Yuv444p10le => "yuv444p10le",
        }
    }
}

impl fmt::Display for PixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.ffmpeg_name())
    }
}

impl FromStr for PixelFormat {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "yuv420p" => Ok(Self::Yuv420p),
            "yuv420p10le" => Ok(Self::Yuv420p10le),
            "yuv422p10le" => Ok(Self::Yuv422p10le),
            "yuv444p10le" => Ok(Self::Yuv444p10le),
            other => Err(DomainError::InvalidEncodeSpec(format!(
                "unsupported pixel format '{other}'; expected yuv420p, yuv420p10le, yuv422p10le, or yuv444p10le"
            ))),
        }
    }
}

/// Optional static HDR10 mastering display and content light level metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StaticHdr10 {
    /// Mastering display primaries/luminance string (e.g., `G(13250,34500)...`).
    pub mastering_display: Option<String>,
    /// Maximum Content Light Level (`MaxCLL`) in nits.
    pub max_cll: Option<u32>,
    /// Maximum Frame-Average Light Level (`MaxFALL`) in nits.
    pub max_fall: Option<u32>,
}

/// Colorimetry and optional HDR10 metadata preserved across chunks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ColorMetadata {
    pub primaries: Option<String>,
    pub transfer: Option<String>,
    pub matrix: Option<String>,
    pub range: Option<String>,
    pub hdr10: Option<StaticHdr10>,
}

/// Frame rate preservation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FpsMode {
    /// Constant frame rate represented as rational `num / den`.
    Cfr { num: u32, den: u32 },
    /// Variable frame rate passthrough preserving source presentation timestamps.
    VfrPassthrough,
}

impl fmt::Display for FpsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cfr { num, den } => write!(f, "cfr({num}/{den})"),
            Self::VfrPassthrough => f.write_str("vfr_passthrough"),
        }
    }
}

/// Typed, schema-validated encoding specification replacing raw FFmpeg flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodeSpec {
    pub codec: Codec,
    pub rate_control: RateControl,
    pub preset: Option<u8>,
    pub pixel_format: PixelFormat,
    #[serde(default)]
    pub color: ColorMetadata,
    pub fps_mode: FpsMode,
    #[serde(default)]
    pub codec_options: BTreeMap<String, String>,
}

/// Single field difference between an existing resume manifest spec and a new invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecDiff {
    pub field: String,
    pub manifest_value: String,
    pub requested_value: String,
}

impl fmt::Display for SpecDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} -> {}",
            self.field, self.manifest_value, self.requested_value
        )
    }
}

impl EncodeSpec {
    /// Validates codec bounds, pixel format compatibility, color metadata tokens, and allowlisted
    /// per-codec options.
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.codec == Codec::SvtAv1
            && !matches!(
                self.pixel_format,
                PixelFormat::Yuv420p | PixelFormat::Yuv420p10le
            )
        {
            return Err(DomainError::InvalidEncodeSpec(format!(
                "svt-av1 cannot encode {}. Use --pixel-format yuv420p10le or yuv420p, or choose another codec.",
                self.pixel_format
            )));
        }
        let (crf_min, crf_max) = self.codec.crf_tenths_range();
        match self.rate_control {
            RateControl::CrfTenths(v) if v < crf_min || v > crf_max => {
                return Err(DomainError::InvalidEncodeSpec(format!(
                    "crf {} out of range for {} ({}..={})",
                    self.rate_control.format_crf(),
                    self.codec,
                    f64::from(crf_min) / 10.0,
                    f64::from(crf_max) / 10.0,
                )));
            },
            RateControl::CrfTenths(v)
                if matches!(self.codec, Codec::SvtAv1 | Codec::AomAv1) && v % 10 != 0 =>
            {
                return Err(DomainError::InvalidEncodeSpec(format!(
                    "--crf for {} requires a whole number from 0 to 63",
                    self.codec,
                )));
            },
            RateControl::CrfTenths(_) => {},
        }

        if let Some(preset) = self.preset {
            let (pmin, pmax) = self.codec.preset_range();
            if preset < pmin || preset > pmax {
                return Err(DomainError::InvalidEncodeSpec(format!(
                    "preset {preset} out of range for {} ({pmin}..={pmax})",
                    self.codec
                )));
            }
        }

        if let FpsMode::Cfr { num, den } = self.fps_mode
            && (num == 0 || den == 0)
        {
            return Err(DomainError::InvalidEncodeSpec(
                "CFR frame rate numerator and denominator must be non-zero".to_string(),
            ));
        }

        validate_color_token("primaries", self.color.primaries.as_deref())?;
        validate_color_token("transfer", self.color.transfer.as_deref())?;
        validate_color_token("matrix", self.color.matrix.as_deref())?;
        validate_color_token("range", self.color.range.as_deref())?;

        if let Some(hdr10) = &self.color.hdr10
            && let Some(md) = &hdr10.mastering_display
            && !is_safe_hdr_string(md)
        {
            return Err(DomainError::InvalidEncodeSpec(format!(
                "invalid mastering_display string '{md}'"
            )));
        }

        for (key, value) in &self.codec_options {
            validate_codec_option(self.codec, key, value)?;
        }

        Ok(())
    }

    /// Check source-dependent encoder limits after applying display rotation.
    pub fn validate_dimensions(&self, width: u32, height: u32) -> Result<(), DomainError> {
        if self.codec == Codec::X265 && (width < 16 || height < 16) {
            return Err(DomainError::InvalidEncodeSpec(format!(
                "x265 needs at least 16×16 pixels. For {width}×{height} try --codec x264."
            )));
        }
        if matches!(self.codec, Codec::X264 | Codec::X265) {
            let constraint = match self.pixel_format {
                PixelFormat::Yuv420p | PixelFormat::Yuv420p10le
                    if !width.is_multiple_of(2) || !height.is_multiple_of(2) =>
                {
                    "even width and height"
                },
                PixelFormat::Yuv422p10le if !width.is_multiple_of(2) => "even width",
                _ => return Ok(()),
            };
            return Err(DomainError::InvalidEncodeSpec(format!(
                "{} with {} requires {constraint}. For {width}×{height} try --pixel-format yuv444p10le.",
                self.codec, self.pixel_format,
            )));
        }
        Ok(())
    }

    /// Computes a deterministic SHA-256 hex digest over normalized JSON of this spec.
    pub fn canonical_hash(&self) -> String {
        let json = serde_json::to_vec(self).expect("EncodeSpec serialization is infallible");
        let digest = Sha256::digest(json);
        hex::encode(digest)
    }

    /// Computes field-by-field differences between `self` (manifest) and `other` (requested).
    pub fn diff(&self, other: &Self) -> Vec<SpecDiff> {
        let mut diffs = Vec::new();
        if self.codec != other.codec {
            diffs.push(SpecDiff {
                field: "codec".to_string(),
                manifest_value: self.codec.to_string(),
                requested_value: other.codec.to_string(),
            });
        }
        if self.rate_control != other.rate_control {
            diffs.push(SpecDiff {
                field: "crf".to_string(),
                manifest_value: self.rate_control.format_crf(),
                requested_value: other.rate_control.format_crf(),
            });
        }
        if self.preset != other.preset
            && self.preset.unwrap_or_else(|| self.codec.default_preset())
                != other.preset.unwrap_or_else(|| other.codec.default_preset())
        {
            diffs.push(SpecDiff {
                field: "preset".to_string(),
                manifest_value: self
                    .preset
                    .map_or_else(|| "default".to_string(), |v| v.to_string()),
                requested_value: other
                    .preset
                    .map_or_else(|| "default".to_string(), |v| v.to_string()),
            });
        }
        if self.pixel_format != other.pixel_format {
            diffs.push(SpecDiff {
                field: "pixel_format".to_string(),
                manifest_value: self.pixel_format.to_string(),
                requested_value: other.pixel_format.to_string(),
            });
        }
        if self.fps_mode != other.fps_mode {
            diffs.push(SpecDiff {
                field: "fps_mode".to_string(),
                manifest_value: self.fps_mode.to_string(),
                requested_value: other.fps_mode.to_string(),
            });
        }
        if self.color != other.color {
            diffs.push(SpecDiff {
                field: "color".to_string(),
                manifest_value: format!("{:?}", self.color),
                requested_value: format!("{:?}", other.color),
            });
        }
        if self.codec_options != other.codec_options {
            diffs.push(SpecDiff {
                field: "codec_options".to_string(),
                manifest_value: format!("{:?}", self.codec_options),
                requested_value: format!("{:?}", other.codec_options),
            });
        }
        diffs
    }
}

fn validate_color_token(field: &str, value: Option<&str>) -> Result<(), DomainError> {
    let Some(v) = value else {
        return Ok(());
    };
    if v.is_empty()
        || v.len() > 32
        || !v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(DomainError::InvalidEncodeSpec(format!(
            "invalid color {field} value '{v}'"
        )));
    }
    Ok(())
}

fn is_safe_hdr_string(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'(' | b')' | b',' | b'.' | b'-' | b'_')
        })
}

fn has_forbidden_chars(s: &str) -> bool {
    s.is_empty()
        || s.starts_with('-')
        || s.bytes().any(|b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(
                    b,
                    b':' | b'=' | b';' | b'|' | b'/' | b'\\' | b'$' | b'`' | b'"' | b'\''
                )
        })
}

fn parse_i32_range(
    codec: Codec,
    key: &str,
    value: &str,
    min: i32,
    max: i32,
) -> Result<(), DomainError> {
    let parsed: i32 = value
        .parse()
        .map_err(|_| DomainError::UnsupportedCodecOption {
            codec,
            key: key.to_string(),
            reason: format!("expected integer in {min}..={max}, got '{value}'"),
        })?;
    if parsed < min || parsed > max {
        return Err(DomainError::UnsupportedCodecOption {
            codec,
            key: key.to_string(),
            reason: format!("value {parsed} outside allowed range {min}..={max}"),
        });
    }
    Ok(())
}

fn parse_f32_range(
    codec: Codec,
    key: &str,
    value: &str,
    min: f32,
    max: f32,
) -> Result<(), DomainError> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| DomainError::UnsupportedCodecOption {
            codec,
            key: key.to_string(),
            reason: format!("expected number in {min}..={max}, got '{value}'"),
        })?;
    if !parsed.is_finite() || parsed < min || parsed > max {
        return Err(DomainError::UnsupportedCodecOption {
            codec,
            key: key.to_string(),
            reason: format!("value {parsed} outside allowed range {min}..={max}"),
        });
    }
    Ok(())
}

fn parse_pair_i32(
    codec: Codec,
    key: &str,
    value: &str,
    min: i32,
    max: i32,
) -> Result<(), DomainError> {
    let parts: Vec<&str> = value.split(',').collect();
    if parts.len() != 2 {
        return Err(DomainError::UnsupportedCodecOption {
            codec,
            key: key.to_string(),
            reason: format!("expected '<a,b>' integer pair in {min}..={max}, got '{value}'"),
        });
    }
    parse_i32_range(codec, key, parts[0], min, max)?;
    parse_i32_range(codec, key, parts[1], min, max)?;
    Ok(())
}

fn validate_codec_option(codec: Codec, key: &str, value: &str) -> Result<(), DomainError> {
    if has_forbidden_chars(key) {
        return Err(DomainError::UnsupportedCodecOption {
            codec,
            key: key.to_string(),
            reason: "option key contains forbidden characters".to_string(),
        });
    }
    // Allow negative numbers for `deblock` values (e.g. "-1,-1"), but forbid path/shell chars.
    if value.is_empty()
        || value.bytes().any(|b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(
                    b,
                    b':' | b'=' | b';' | b'|' | b'/' | b'\\' | b'$' | b'`' | b'"' | b'\''
                )
        })
    {
        return Err(DomainError::UnsupportedCodecOption {
            codec,
            key: key.to_string(),
            reason: "option value contains forbidden characters".to_string(),
        });
    }

    match codec {
        Codec::SvtAv1 => match key {
            "tune" => parse_i32_range(codec, key, value, 0, 3),
            "film-grain" => parse_i32_range(codec, key, value, 0, 50),
            "film-grain-denoise" | "enable-overlays" | "scd" | "enable-qm" => {
                parse_i32_range(codec, key, value, 0, 1)
            },
            "lookahead" => parse_i32_range(codec, key, value, 0, 120),
            "keyint" => parse_i32_range(codec, key, value, 1, 600),
            "aq-mode" => parse_i32_range(codec, key, value, 0, 2),
            "qm-min" | "qm-max" => parse_i32_range(codec, key, value, 0, 15),
            "variance-boost-strength" => parse_i32_range(codec, key, value, 1, 4),
            _ => Err(DomainError::UnsupportedCodecOption {
                codec,
                key: key.to_string(),
                reason: "option not in libsvtav1 allowlist".to_string(),
            }),
        },
        Codec::AomAv1 => match key {
            "cpu-used" => parse_i32_range(codec, key, value, 0, 8),
            "aq-mode" => parse_i32_range(codec, key, value, 0, 3),
            "denoise-noise-level" => parse_i32_range(codec, key, value, 0, 50),
            "enable-qm" => parse_i32_range(codec, key, value, 0, 1),
            "lag-in-frames" => parse_i32_range(codec, key, value, 0, 48),
            "arnr-maxframes" => parse_i32_range(codec, key, value, 0, 15),
            "arnr-strength" => parse_i32_range(codec, key, value, 0, 6),
            "tune" if matches!(value, "psnr" | "ssim") => Ok(()),
            "tune" => Err(DomainError::UnsupportedCodecOption {
                codec,
                key: key.to_string(),
                reason: "expected 'psnr' or 'ssim'".to_string(),
            }),
            _ => Err(DomainError::UnsupportedCodecOption {
                codec,
                key: key.to_string(),
                reason: "option not in libaom-av1 allowlist".to_string(),
            }),
        },
        Codec::X265 => match key {
            "aq-mode" => parse_i32_range(codec, key, value, 0, 4),
            "aq-strength" => parse_f32_range(codec, key, value, 0.0, 3.0),
            "psy-rd" => parse_f32_range(codec, key, value, 0.0, 5.0),
            "psy-rdoq" => parse_f32_range(codec, key, value, 0.0, 50.0),
            "deblock" => parse_pair_i32(codec, key, value, -6, 6),
            "sao" | "no-sao" => parse_i32_range(codec, key, value, 0, 1),
            "bframes" => parse_i32_range(codec, key, value, 0, 16),
            "ref" => parse_i32_range(codec, key, value, 1, 16),
            "rc-lookahead" => parse_i32_range(codec, key, value, 0, 250),
            "keyint" => parse_i32_range(codec, key, value, 1, 600),
            _ => Err(DomainError::UnsupportedCodecOption {
                codec,
                key: key.to_string(),
                reason: "option not in libx265 allowlist".to_string(),
            }),
        },
        Codec::X264 => match key {
            "aq-mode" => parse_i32_range(codec, key, value, 0, 3),
            "aq-strength" => parse_f32_range(codec, key, value, 0.0, 3.0),
            "deblock" => parse_pair_i32(codec, key, value, -6, 6),
            "bframes" => parse_i32_range(codec, key, value, 0, 16),
            "ref" => parse_i32_range(codec, key, value, 1, 16),
            "rc-lookahead" => parse_i32_range(codec, key, value, 0, 250),
            "keyint" => parse_i32_range(codec, key, value, 1, 600),
            "subme" => parse_i32_range(codec, key, value, 0, 11),
            "me" if matches!(value, "dia" | "hex" | "umh" | "esa" | "tesa") => Ok(()),
            "me" => Err(DomainError::UnsupportedCodecOption {
                codec,
                key: key.to_string(),
                reason: "expected dia, hex, umh, esa, or tesa".to_string(),
            }),
            _ => Err(DomainError::UnsupportedCodecOption {
                codec,
                key: key.to_string(),
                reason: "option not in libx264 allowlist".to_string(),
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> EncodeSpec {
        EncodeSpec {
            codec: Codec::SvtAv1,
            rate_control: RateControl::CrfTenths(280),
            preset: Some(6),
            pixel_format: PixelFormat::Yuv420p10le,
            color: ColorMetadata::default(),
            fps_mode: FpsMode::Cfr {
                num: 24000,
                den: 1001,
            },
            codec_options: BTreeMap::from([("film-grain".to_string(), "8".to_string())]),
        }
    }

    #[test]
    fn valid_spec_passes_and_hashes_deterministically() {
        let spec = sample_spec();
        assert!(spec.validate().is_ok());
        assert_eq!(spec.canonical_hash(), sample_spec().canonical_hash());
    }

    #[test]
    fn source_dimensions_respect_encoder_and_chroma_constraints() {
        let mut spec = sample_spec();
        for codec in Codec::ALL {
            spec.codec = codec;
            spec.pixel_format = PixelFormat::Yuv420p;
            let av1 = matches!(codec, Codec::SvtAv1 | Codec::AomAv1);
            assert_eq!(spec.validate_dimensions(321, 180).is_ok(), av1);
            assert_eq!(spec.validate_dimensions(320, 181).is_ok(), av1);
            assert!(spec.validate_dimensions(320, 180).is_ok());
            if !av1 {
                spec.pixel_format = PixelFormat::Yuv422p10le;
                assert!(spec.validate_dimensions(320, 181).is_ok());
                assert!(spec.validate_dimensions(321, 180).is_err());
                spec.pixel_format = PixelFormat::Yuv444p10le;
                assert!(spec.validate_dimensions(321, 181).is_ok());
                assert_eq!(
                    spec.validate_dimensions(12, 8).is_ok(),
                    codec == Codec::X264
                );
            }
        }
    }

    #[test]
    fn svt_requires_420_but_other_encoders_can_keep_422_and_444() {
        let mut spec = sample_spec();
        spec.codec_options.clear();
        for fmt in [PixelFormat::Yuv422p10le, PixelFormat::Yuv444p10le] {
            spec.pixel_format = fmt;
            for codec in Codec::ALL {
                spec.codec = codec;
                assert_eq!(spec.validate().is_err(), codec == Codec::SvtAv1);
            }
        }
    }

    #[test]
    fn rejects_unknown_or_injected_codec_options() {
        let mut spec = sample_spec();
        spec.codec_options
            .insert("input".to_string(), "/etc/passwd".to_string());
        assert!(matches!(
            spec.validate(),
            Err(DomainError::UnsupportedCodecOption { .. })
        ));

        let mut spec2 = sample_spec();
        spec2
            .codec_options
            .insert("film-grain".to_string(), "8:open-gop=1".to_string());
        assert!(matches!(
            spec2.validate(),
            Err(DomainError::UnsupportedCodecOption { .. })
        ));
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_crf() {
        assert!(RateControl::from_crf_f32(28.01).is_err());
        assert!(RateControl::from_crf_f32(28.1).is_ok());
        assert!(RateControl::from_crf_f32(f32::NAN).is_err());
        assert!(RateControl::from_crf_f32(f32::INFINITY).is_err());
        assert!(RateControl::from_crf_f32(-1.0).is_err());

        let mut spec = sample_spec();
        spec.codec = Codec::X264;
        spec.rate_control = RateControl::CrfTenths(550);
        assert!(matches!(
            spec.validate(),
            Err(DomainError::InvalidEncodeSpec(_))
        ));
    }

    #[test]
    fn diff_reports_changed_fields() {
        let a = sample_spec();
        let mut b = a.clone();
        b.rate_control = RateControl::CrfTenths(240);
        let diffs = a.diff(&b);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].to_string(), "crf: 28 -> 24");
    }

    #[test]
    fn explicit_default_preset_and_implicit_default_can_resume_each_other() {
        let a = sample_spec();
        let mut b = a.clone();
        b.preset = None;
        assert_eq!(a.diff(&b), Vec::new());
    }

    #[test]
    fn av1_crf_is_integral_in_the_ffmpeg_interface() {
        let mut spec = sample_spec();
        spec.codec_options.clear();
        spec.rate_control = RateControl::CrfTenths(285);
        for codec in Codec::ALL {
            spec.codec = codec;
            assert_eq!(
                spec.validate().is_err(),
                matches!(codec, Codec::SvtAv1 | Codec::AomAv1)
            );
        }
    }
}
