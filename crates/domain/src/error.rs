//! Domain error taxonomy distinguishing retryable faults from deterministic failures.

use thiserror::Error;
use uuid::Uuid;

use crate::capability::CapacityHint;
use crate::spec::{Codec, SpecDiff};

/// Structured domain error shared across `media`, `worker`, `transport`, `scheduler`, and `cli`.
#[derive(Debug, Error)]
pub enum DomainError {
    /// Invalid encoder configuration or flag value.
    #[error("invalid encode spec: {0}")]
    InvalidEncodeSpec(String),

    /// Rejected codec-specific option key or out-of-range value.
    #[error("unsupported codec option for {codec}: {key} ({reason})")]
    UnsupportedCodecOption {
        codec: Codec,
        key: String,
        reason: String,
    },

    /// Zero workers matched a compatible encoder cohort.
    #[error("no compatible worker cohort available: {0}")]
    IncompatibleCohort(String),

    /// Worker has no free compute slots; caller should back off and poll capabilities.
    #[error("worker saturated ({}/{} slots free, wait ~{}ms)", .0.free_slots, .0.total_slots, .0.estimated_wait_ms)]
    WorkerSaturated(CapacityHint),

    /// Bearer token authentication failed (`401`/`403`).
    #[error("authentication failed")]
    AuthenticationFailed,

    /// Presented TLS leaf certificate did not match the pinned SHA-256 fingerprint.
    #[error("certificate pin mismatch for worker {worker_id}: expected {expected}, got {actual}")]
    CertificatePinMismatch {
        worker_id: String,
        expected: String,
        actual: String,
    },

    /// Encoded chunk failed hash or pre-concatenation `ffprobe` verification.
    #[error("chunk {chunk_id} verification failed: {reason}")]
    ChunkVerificationFailed { chunk_id: u32, reason: String },

    /// Existing resume manifest for this source/output pair uses different encode settings.
    #[error("resume settings mismatch ({} field(s) differ)", .diffs.len())]
    ResumeSpecMismatch { diffs: Vec<SpecDiff> },

    /// Source or chunk media probing failed.
    #[error("media probe failed: {0}")]
    MediaProbeFailed(String),

    /// Uploaded chunk or request payload failed validation or input bounds checks.
    #[error("invalid chunk input: {0}")]
    InvalidInput(String),

    /// FFmpeg process stalled without monotonic progress beyond the configured timeout.
    #[error("encode stalled on attempt {attempt_id} for {stalled_secs}s")]
    StalledEncode { attempt_id: Uuid, stalled_secs: u64 },

    /// FFmpeg exited with a non-zero status code.
    #[error("encoder failed (exit code {exit_code:?})")]
    EncodeFailed {
        exit_code: Option<i32>,
        stderr_tail: String,
        deterministic: bool,
    },

    /// Worker lacks required free disk headroom to admit the chunk.
    #[error("insufficient disk headroom: {available_bytes} bytes free, {required_bytes} required")]
    DiskHeadroomLow {
        available_bytes: u64,
        required_bytes: u64,
    },

    /// Input chunk exceeded the worker's configured byte limit (`413`).
    #[error("payload too large (limit: {limit_bytes} bytes)")]
    PayloadTooLarge { limit_bytes: u64 },

    /// Network transport or framing error.
    #[error("transport error: {0}")]
    Transport(String),

    /// Filesystem or local I/O error.
    #[error("io error: {0}")]
    Io(String),

    /// Job or chunk attempt was cancelled (e.g., via `Ctrl+C` or disconnect).
    #[error("operation cancelled")]
    Cancelled,
}

impl From<std::io::Error> for DomainError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl DomainError {
    /// Returns `true` when retrying the same chunk on another identical worker is expected to fail
    /// deterministically rather than succeed after transient recovery.
    pub fn is_deterministic(&self) -> bool {
        matches!(
            self,
            Self::InvalidEncodeSpec(_)
                | Self::UnsupportedCodecOption { .. }
                | Self::InvalidInput(_)
                | Self::PayloadTooLarge { .. }
                | Self::EncodeFailed {
                    deterministic: true,
                    ..
                }
        )
    }

    /// Returns `true` when the failure is a transient infrastructure fault eligible for retry.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::WorkerSaturated(_)
                | Self::StalledEncode { .. }
                | Self::DiskHeadroomLow { .. }
                | Self::Transport(_)
                | Self::ChunkVerificationFailed { .. }
                | Self::EncodeFailed {
                    deterministic: false,
                    ..
                }
        )
    }

    /// Maps a domain error to the structured CLI process exit code.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::InvalidEncodeSpec(_) | Self::UnsupportedCodecOption { .. } => 2,
            Self::IncompatibleCohort(_) => 3,
            Self::MediaProbeFailed(_)
            | Self::ChunkVerificationFailed { .. }
            | Self::InvalidInput(_)
            | Self::PayloadTooLarge { .. }
            | Self::EncodeFailed { .. } => 4,
            Self::ResumeSpecMismatch { .. } => 5,
            Self::Cancelled => 130,
            Self::WorkerSaturated(_)
            | Self::AuthenticationFailed
            | Self::CertificatePinMismatch { .. }
            | Self::StalledEncode { .. }
            | Self::DiskHeadroomLow { .. }
            | Self::Transport(_)
            | Self::Io(_) => 1,
        }
    }
}
