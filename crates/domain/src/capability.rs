//! Worker capabilities, live capacity telemetry, and bitstream compatibility fingerprinting.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::spec::{Codec, PixelFormat};

/// Static and live capacity metrics for a worker's CPU execution pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolCapacity {
    pub total_slots: u32,
    pub free_slots: u32,
    pub threads_per_slot: u32,
}

/// Live backpressure and throughput hint returned on `429 Too Many Requests` and `/v1/capabilities`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapacityHint {
    pub free_slots: u32,
    pub total_slots: u32,
    pub estimated_wait_ms: u64,
    pub ewma_fps: f64,
}

/// Static worker capability profile probed at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCapabilities {
    pub worker_id: String,
    pub proto_version: String,
    pub ffmpeg_version: String,
    pub encoder_versions: BTreeMap<Codec, String>,
    pub pixel_formats: Vec<PixelFormat>,
    pub cpu_pool: PoolCapacity,
}

/// Combined payload returned by `GET /v1/capabilities`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilitiesResponse {
    pub capabilities: WorkerCapabilities,
    pub capacity: CapacityHint,
}

impl WorkerCapabilities {
    /// Extracts the `major.minor` prefix of `ffmpeg_version` (or falls back to the trimmed raw
    /// string for snapshot builds such as `N-117420-g...`).
    pub fn ffmpeg_major_minor(&self) -> String {
        let trimmed = self.ffmpeg_version.trim();
        let mut parts = trimmed.split('.');
        if let (Some(maj), Some(min)) = (parts.next(), parts.next())
            && maj.chars().all(|c| c.is_ascii_digit())
            && !maj.is_empty()
        {
            let min_digits: String = min.chars().take_while(char::is_ascii_digit).collect();
            if !min_digits.is_empty() {
                return format!("{maj}.{min_digits}");
            }
        }
        trimmed.to_string()
    }

    /// Computes a deterministic SHA-256 compatibility fingerprint for `codec`.
    ///
    /// Returns `None` if this worker does not advertise `codec` in `encoder_versions`.
    pub fn compatibility_hash(&self, codec: Codec) -> Option<String> {
        let enc_ver = self.encoder_versions.get(&codec)?;
        let mut hasher = Sha256::new();
        hasher.update(codec.ffmpeg_encoder_name().as_bytes());
        hasher.update(b"\0");
        hasher.update(enc_ver.trim().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.ffmpeg_major_minor().as_bytes());
        Some(hex::encode(hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(ffmpeg: &str, svt: &str) -> WorkerCapabilities {
        WorkerCapabilities {
            worker_id: "w1".to_string(),
            proto_version: "v1".to_string(),
            ffmpeg_version: ffmpeg.to_string(),
            encoder_versions: BTreeMap::from([(Codec::SvtAv1, svt.to_string())]),
            pixel_formats: vec![PixelFormat::Yuv420p, PixelFormat::Yuv420p10le],
            cpu_pool: PoolCapacity {
                total_slots: 2,
                free_slots: 2,
                threads_per_slot: 4,
            },
        }
    }

    #[test]
    fn compatibility_hash_matches_same_minor_ffmpeg_and_encoder() {
        let a = caps("7.1.1", "2.3.0");
        let b = caps("7.1.2-ubuntu1", "2.3.0");
        let c = caps("7.1.1", "2.1.0");
        assert_eq!(
            a.compatibility_hash(Codec::SvtAv1),
            b.compatibility_hash(Codec::SvtAv1)
        );
        assert_ne!(
            a.compatibility_hash(Codec::SvtAv1),
            c.compatibility_hash(Codec::SvtAv1)
        );
        assert!(a.compatibility_hash(Codec::X265).is_none());
    }
}
