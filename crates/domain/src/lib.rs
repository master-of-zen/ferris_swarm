//! Pure domain contracts, validation rules, error taxonomy, and core seams for `ferris-swarm`.

pub mod capability;
pub mod chunk;
pub mod error;
pub mod pairing;
pub mod spec;
pub mod traits;

/// Wire protocol version string advertised by workers and checked by clients.
pub const PROTOCOL_VERSION: &str = "v1";

/// Deterministic scene-splitter version hashed into resume manifests.
pub const SPLITTER_VERSION: u32 = 1;

/// Maximum retained bytes of FFmpeg `stderr` attached to chunk receipts.
pub const MAX_STDERR_TAIL_BYTES: usize = 64 * 1024;

pub use capability::{CapabilitiesResponse, CapacityHint, PoolCapacity, WorkerCapabilities};
pub use chunk::{
    ChunkFailureReceipt, ChunkPayload, ChunkPlan, ChunkProgress, ChunkReceipt, ChunkSliceRef,
    CorrelationIds, EncodeChunkRequest, JobConfig, JobEvent, LocalMode, ScanState, SourceMetadata,
    VerifiedChunkInfo,
};
pub use error::DomainError;
pub use pairing::{DiscoveredPeer, PairingTokenV1, PeerRecord, PeerSource, PeerStatus};
pub use spec::{
    Codec, ColorMetadata, EncodeSpec, FpsMode, PixelFormat, RateControl, SpecDiff, StaticHdr10,
};
pub use traits::{BoxFuture, ChunkExecutor, MediaPipeline, PeerDiscovery, ProgressCallback};
