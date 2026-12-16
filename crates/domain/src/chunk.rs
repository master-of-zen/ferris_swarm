//! Chunk plans, execution requests, receipts, job config, and progress events.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::DomainError;
use crate::spec::{Codec, ColorMetadata, EncodeSpec, FpsMode};

/// End-to-end correlation identifiers propagated across spans, HTTP headers, leases, and receipts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrelationIds {
    pub job_id: String,
    pub chunk_id: u32,
    pub attempt_id: Uuid,
}

/// Deterministic scene-bounded chunk descriptor produced by the media splitter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkPlan {
    /// Zero-based sequential chunk index.
    pub chunk_id: u32,
    /// First source display frame index (inclusive) belonging to this chunk.
    pub start_frame: u64,
    /// End source display frame index (exclusive) belonging to this chunk.
    pub end_frame: u64,
    /// PTS in microseconds of the preceding closed-IDR keyframe where slicing/seeking begins.
    pub source_idr_pts_us: i64,
    /// First frame PTS in microseconds to keep after worker decoding.
    pub trim_start_pts_us: i64,
    /// Exclusive upper-bound PTS in microseconds (end of the last frame in this chunk).
    pub trim_end_pts_us: i64,
    /// Total duration of the chunk in microseconds (used for VFR concat duration directives).
    pub duration_us: u64,
    /// Exact frame count expected in the encoded output.
    pub expected_frames: u64,
    /// Estimated compressed input bytes of `[source_idr_pts_us .. trim_end_pts_us]`.
    pub estimated_bytes: u64,
    /// True if multiple sub-GOP scenes were merged to reduce keyframe prefix overhead.
    pub is_merged_sub_gop: bool,
    /// Number of original scenes combined into this chunk (`>= 1`).
    pub merge_count: u32,
}

/// Reference to a slice inside a local source file consumed directly by `LocalChunkExecutor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkSliceRef {
    pub source_path: PathBuf,
    pub source_idr_pts_us: i64,
    pub trim_start_pts_us: i64,
    pub trim_end_pts_us: i64,
}

/// Chunk input payload passed to a [`crate::traits::ChunkExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkPayload {
    /// Zero-copy local execution reading directly from `source_path` via `-ss` + `-copyts`.
    LocalSlice(ChunkSliceRef),
    /// Staged compressed `.mkv` slice ready for remote `multipart/form-data` upload.
    StagedFile {
        path: PathBuf,
        size_bytes: u64,
        sha256: String,
    },
}

/// Metadata sent in the `"request"` multipart part of `POST /v1/chunks/encode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodeChunkRequest {
    pub correlation: CorrelationIds,
    pub plan: ChunkPlan,
    pub spec: EncodeSpec,
    /// Hex SHA-256 of the staged `.mkv` upload body (empty string for local in-process slices).
    pub input_sha256: String,
    /// Byte length of the staged `.mkv` upload body (`0` for local in-process slices).
    pub input_bytes: u64,
    /// Expected source display width in pixels.
    pub source_width: u32,
    /// Expected source display height in pixels.
    pub source_height: u32,
    /// Source Sample Aspect Ratio (e.g., `"1:1"`).
    pub source_sar: String,
}

/// Live progress update parsed from `ffmpeg -progress pipe:1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkProgress {
    pub frame: u64,
    pub out_time_us: i64,
    pub fps: f64,
    pub speed: f64,
}

/// Structured execution receipt returned by a worker upon successful chunk encode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkReceipt {
    pub job_id: String,
    pub chunk_id: u32,
    pub attempt_id: Uuid,
    pub worker_id: String,
    pub encoded_bytes: u64,
    pub encoded_frames: u64,
    pub output_sha256: String,
    pub upload_ms: u64,
    pub encode_ms: u64,
    /// Populated client-side after payload streaming finishes (`0` on local execution).
    #[serde(default)]
    pub download_ms: u64,
    pub avg_fps: f64,
    pub worker_ffmpeg_version: String,
    pub sanitized_argv: Vec<String>,
    pub stderr_tail: String,
}

/// Failure receipt transmitted in frame `0x04 Error` when encoding fails after `200 OK`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkFailureReceipt {
    pub job_id: String,
    pub chunk_id: u32,
    pub attempt_id: Uuid,
    pub worker_id: String,
    pub deterministic: bool,
    pub message: String,
    pub exit_code: Option<i32>,
    pub stderr_tail: String,
}

/// Persistent scene-scan state stored inside `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ScanState {
    Scanning {
        last_emitted_chunk_id: Option<u32>,
        last_emitted_end_frame: u64,
        last_emitted_end_pts_us: i64,
    },
    Complete {
        total_chunks: u32,
    },
}

/// Source video metadata returned by streaming `ffprobe` analysis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMetadata {
    pub width: u32,
    pub height: u32,
    pub sar: String,
    pub pixel_format: String,
    pub fps_mode: FpsMode,
    pub total_frames: u64,
    pub duration_us: u64,
    pub color: ColorMetadata,
    pub has_audio: bool,
    pub has_subtitles: bool,
    pub has_attachments: bool,
    /// Client-side information for preserving and checking the original streams.
    #[serde(default)]
    pub remux: RemuxMetadata,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemuxMetadata {
    /// A live check within a single run, never sent to workers or used as a job ID.
    #[serde(skip)]
    pub source_stamp: Option<FileStamp>,
    /// Non-cover video streams. Only the first is encoded.
    #[serde(default)]
    pub video_tracks: usize,
    /// Original video start relative to the container timeline.
    pub video_offset_us: i64,
    pub video_title: Option<String>,
    pub video_language: Option<String>,
    /// Subtitle ordinals that need conversion from MP4 timed text to Matroska text.
    pub mov_text_subtitles: Vec<usize>,
    pub attachment_count: usize,
    pub covers: Vec<CoverArt>,
}

impl SourceMetadata {
    /// A recording that is still being written can invalidate the packet index.
    pub fn check_source(&self, source: &Path) -> Result<(), DomainError> {
        if let Some(stamp) = self.remux.source_stamp
            && FileStamp::read(source).ok() != Some(stamp)
        {
            return Err(DomainError::InvalidInput(format!(
                "{} changed or became unavailable during this job. Wait for the source to finish writing and rerun with --fresh.",
                source.display()
            )));
        }
        Ok(())
    }
}

/// FFmpeg exposes embedded images as attached pictures, separate from ordinary attachments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverArt {
    pub stream_index: usize,
    pub filename: String,
    pub mime_type: String,
}

/// Verified metadata extracted from an encoded chunk during the client pre-concat probe gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedChunkInfo {
    pub codec_name: String,
    pub pixel_format: String,
    pub width: u32,
    pub height: u32,
    pub sar: String,
    pub frame_count: u64,
    pub duration_us: u64,
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_matrix: Option<String>,
}

/// Local worker participation policy (`--local auto|on|only|off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalMode {
    /// Engage local worker only when zero compatible remote peers are ready.
    #[default]
    Auto,
    /// Always include local worker alongside compatible remote peers.
    On,
    /// Use this machine exclusively, without probing remote peers.
    Only,
    /// Never run local encoding; require at least one compatible remote peer.
    Off,
}

impl FromStr for LocalMode {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "on" => Ok(Self::On),
            "only" => Ok(Self::Only),
            "off" => Ok(Self::Off),
            other => Err(DomainError::InvalidEncodeSpec(format!(
                "invalid local mode '{other}'. Choose auto, on, only or off."
            ))),
        }
    }
}

/// Resume behavior when an existing job directory is found for the same source/output pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResumePolicy {
    /// Resume automatically if specs match; exit with `ResumeSpecMismatch` if specs differ.
    #[default]
    Safe,
    /// Resume using the existing manifest's `EncodeSpec` even if CLI flags differ.
    UseManifestSpec,
    /// Discard any prior job directory and start a fresh encode.
    Fresh,
}

/// Detect changes to the input under a running job and to its published output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub bytes: u64,
    pub modified: SystemTime,
}

impl FileStamp {
    pub fn read(path: &Path) -> std::io::Result<Self> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("expected a regular file"));
        }
        Ok(Self {
            bytes: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

/// Configuration for a single `JobRunner` encode execution.
#[derive(Debug, Clone)]
pub struct JobConfig {
    pub source_path: PathBuf,
    pub output_path: PathBuf,
    pub work_dir: PathBuf,
    pub spec: EncodeSpec,
    pub local_mode: LocalMode,
    pub resume_policy: ResumePolicy,
    /// Total attempts per chunk, clamped to 1 through 3. Busy responses do not count.
    pub max_chunk_retries: u32,
    pub sub_gop_max_byte_ratio: f64,
    pub sub_gop_max_frame_ratio: f64,
    pub max_merged_frames: u64,
    pub max_merged_bytes: u64,
}

/// Typed progress event emitted by `JobRunner` for TTY, plain, and JSON renderers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum JobEvent {
    Preparing {
        input_path: PathBuf,
        output_path: PathBuf,
    },
    EncodePlan {
        width: u32,
        height: u32,
        total_frames: u64,
        source_format: String,
        spec: Box<EncodeSpec>,
        timed_text_tracks: usize,
        video_tracks: usize,
    },
    DryRunComplete {
        saved_chunks: usize,
    },
    PoolResolved {
        codec: Codec,
        active_workers: Vec<String>,
        excluded_workers: Vec<(String, String)>,
    },
    SavedChunksChecked {
        reused_chunks: u32,
        #[serde(default)]
        reused_frames: u64,
        invalid_chunks: u32,
        known_chunks: u32,
    },
    ScanProgress {
        emitted_chunks: u32,
        scanned_frames: u64,
    },
    ScanComplete {
        total_chunks: u32,
    },
    ChunkDispatched {
        chunk_id: u32,
        worker_id: String,
        attempt: u32,
        #[serde(default)]
        expected_frames: u64,
    },
    /// The remote slot was claimed before admission. The chunk returns to the queue.
    ChunkDeferred {
        chunk_id: u32,
        worker_id: String,
    },
    ChunkProgress {
        chunk_id: u32,
        worker_id: String,
        frame: u64,
        expected_frames: u64,
        fps: f64,
    },
    WorkerBusy {
        worker_id: String,
        free_slots: u32,
        total_slots: u32,
        wait_ms: u64,
    },
    /// A lost connection is being checked, or the peer was retired for this run.
    WorkerUnavailable {
        worker_id: String,
        retry_in_ms: Option<u64>,
    },
    ChunkCompleted {
        chunk_id: u32,
        worker_id: String,
        encoded_bytes: u64,
        encoded_frames: u64,
        avg_fps: f64,
        #[serde(default)]
        upload_ms: u64,
        #[serde(default)]
        encode_ms: u64,
        #[serde(default)]
        download_ms: u64,
        completed_chunks: u32,
        known_total_chunks: u32,
    },
    ChunkFailed {
        chunk_id: u32,
        worker_id: String,
        attempt: u32,
        reason: String,
        will_retry: bool,
    },
    RemuxStarted {
        total_chunks: u32,
    },
    JobCompleted {
        output_path: PathBuf,
        total_chunks: u32,
        total_frames: u64,
    },
}

/// Validates a verified chunk's probed properties against expected source & spec attributes.
pub fn validate_verified_chunk(
    chunk_id: u32,
    plan: &ChunkPlan,
    spec: &EncodeSpec,
    expected_width: u32,
    expected_height: u32,
    verified: &VerifiedChunkInfo,
) -> Result<(), DomainError> {
    if verified.frame_count != plan.expected_frames {
        return Err(DomainError::ChunkVerificationFailed {
            chunk_id,
            reason: format!(
                "frame count mismatch: expected {}, got {}",
                plan.expected_frames, verified.frame_count
            ),
        });
    }
    if verified.codec_name != spec.codec.ffprobe_codec_name() {
        return Err(DomainError::ChunkVerificationFailed {
            chunk_id,
            reason: format!(
                "codec mismatch: expected {}, got {}",
                spec.codec.ffprobe_codec_name(),
                verified.codec_name
            ),
        });
    }
    if verified.pixel_format != spec.pixel_format.ffmpeg_name() {
        return Err(DomainError::ChunkVerificationFailed {
            chunk_id,
            reason: format!(
                "pixel format mismatch: expected {}, got {}",
                spec.pixel_format.ffmpeg_name(),
                verified.pixel_format
            ),
        });
    }
    if verified.width != expected_width || verified.height != expected_height {
        return Err(DomainError::ChunkVerificationFailed {
            chunk_id,
            reason: format!(
                "dimensions mismatch: expected {expected_width}x{expected_height}, got {}x{}",
                verified.width, verified.height
            ),
        });
    }
    Ok(())
}

/// Truncates a string to at most `max_bytes` from the tail while preserving UTF-8 boundaries.
pub fn truncate_tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    input[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{PixelFormat, RateControl};
    use std::collections::BTreeMap;

    #[test]
    fn truncate_tail_preserves_utf8_boundaries() {
        let s = "héllo world 🚀";
        let tail = truncate_tail_utf8(s, 5);
        assert!(tail.len() <= 5);
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());
    }

    #[test]
    fn validate_verified_chunk_catches_frame_count_mismatch() {
        let plan = ChunkPlan {
            chunk_id: 2,
            start_frame: 0,
            end_frame: 48,
            source_idr_pts_us: 0,
            trim_start_pts_us: 0,
            trim_end_pts_us: 2_000_000,
            duration_us: 2_000_000,
            expected_frames: 48,
            estimated_bytes: 1024,
            is_merged_sub_gop: false,
            merge_count: 1,
        };
        let spec = EncodeSpec {
            codec: Codec::X264,
            rate_control: RateControl::CrfTenths(230),
            preset: Some(5),
            pixel_format: PixelFormat::Yuv420p,
            color: ColorMetadata::default(),
            fps_mode: FpsMode::Cfr { num: 24, den: 1 },
            codec_options: BTreeMap::default(),
        };
        let verified = VerifiedChunkInfo {
            codec_name: "h264".to_string(),
            pixel_format: "yuv420p".to_string(),
            width: 320,
            height: 240,
            sar: "1:1".to_string(),
            frame_count: 47,
            duration_us: 1_958_333,
            color_primaries: None,
            color_transfer: None,
            color_matrix: None,
        };
        let err = validate_verified_chunk(2, &plan, &spec, 320, 240, &verified)
            .expect_err("truncated chunk must fail verification");
        assert!(matches!(
            err,
            DomainError::ChunkVerificationFailed { chunk_id: 2, .. }
        ));
    }
}
