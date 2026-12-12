//! Core object-safe async seams decoupling `media`, `worker`, `transport`, and `scheduler`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::capability::CapabilitiesResponse;
use crate::chunk::{
    ChunkPayload, ChunkPlan, ChunkProgress, ChunkReceipt, EncodeChunkRequest, SourceMetadata,
    VerifiedChunkInfo,
};
use crate::error::DomainError;
use crate::pairing::DiscoveredPeer;
use crate::spec::EncodeSpec;

/// Boxed `Send` future alias used in object-safe async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Thread-safe callback invoked when live FFmpeg chunk progress arrives.
pub type ProgressCallback = Arc<dyn Fn(ChunkProgress) + Send + Sync>;

/// Callback invoked whenever the incremental splitter emits a finalized [`ChunkPlan`].
pub type ChunkPlanCallback =
    Arc<dyn Fn(ChunkPlan) -> BoxFuture<'static, Result<(), DomainError>> + Send + Sync>;

/// Executes chunk encodes either locally in-process or remotely over HTTP/2.
pub trait ChunkExecutor: Send + Sync {
    /// Returns the stable identifier of the backing worker (`"local"` or remote `worker_id`).
    fn worker_id(&self) -> &str;

    /// Returns `true` if this executor runs in-process on the local machine.
    fn is_local(&self) -> bool;

    /// Reserves local CPU capacity until the returned guard is dropped at scan completion.
    /// Remote and single-slot executors have no separate scanning reservation.
    fn try_acquire_scan_permit(&self) -> Option<Box<dyn Send>> {
        None
    }

    /// Queries static capabilities and live capacity telemetry.
    fn capabilities(&self) -> BoxFuture<'_, Result<CapabilitiesResponse, DomainError>>;

    /// Encodes one chunk, writing verified output bytes to `output_part_path`.
    fn encode_chunk(
        &self,
        request: EncodeChunkRequest,
        payload: ChunkPayload,
        output_part_path: PathBuf,
        on_progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ChunkReceipt, DomainError>>;
}

/// Parameters controlling incremental scene splitting and GOP-window merging.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SplitOptions {
    pub resume_after_frame: Option<u64>,
    pub sub_gop_max_byte_ratio: f64,
    pub sub_gop_max_frame_ratio: f64,
    pub max_merged_frames: u64,
    pub max_merged_bytes: u64,
}

impl Default for SplitOptions {
    fn default() -> Self {
        Self {
            resume_after_frame: None,
            sub_gop_max_byte_ratio: 1.5,
            sub_gop_max_frame_ratio: 2.0,
            max_merged_frames: 600,
            max_merged_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Abstraction over source probing, incremental splitting, slicing, verification, and remuxing.
pub trait MediaPipeline: Send + Sync {
    /// Probes source stream metadata, VFR cadence, HDR10 colorimetry, and non-video inventory.
    fn probe_source<'a>(
        &'a self,
        source: &'a Path,
    ) -> BoxFuture<'a, Result<SourceMetadata, DomainError>>;

    /// Runs incremental scene detection and invokes `on_chunk` for every finalized [`ChunkPlan`],
    /// returning the total chunk count upon EOF.
    fn run_incremental_split<'a>(
        &'a self,
        source: &'a Path,
        options: SplitOptions,
        on_chunk: ChunkPlanCallback,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<u32, DomainError>>;

    /// Stages a compressed `.mkv` slice for remote upload and returns `(size_bytes, sha256_hex)`.
    fn stage_chunk_slice<'a>(
        &'a self,
        source: &'a Path,
        plan: &'a ChunkPlan,
        dest_path: &'a Path,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(u64, String), DomainError>>;

    /// Runs the client pre-concatenation `ffprobe` check on a downloaded/encoded `.part` file.
    fn verify_encoded_chunk<'a>(
        &'a self,
        chunk_path: &'a Path,
        plan: &'a ChunkPlan,
        spec: &'a EncodeSpec,
        source_meta: &'a SourceMetadata,
    ) -> BoxFuture<'a, Result<VerifiedChunkInfo, DomainError>>;

    /// Concatenates verified chunk `.mkv` files with original non-video streams into `output_path`.
    fn remux_chunks<'a>(
        &'a self,
        source: &'a Path,
        chunks: &'a [(ChunkPlan, PathBuf)],
        source_meta: &'a SourceMetadata,
        output_path: &'a Path,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), DomainError>>;
}

/// Discovers candidate remote peers across `peers.toml`, CLI flags, and LAN mDNS.
pub trait PeerDiscovery: Send + Sync {
    /// Returns all discovered candidate peers (paired, static, and unpaired LAN announcements).
    fn discover_peers(&self) -> BoxFuture<'_, Result<Vec<DiscoveredPeer>, DomainError>>;
}
