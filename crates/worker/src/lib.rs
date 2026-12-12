//! Worker execution engine, CPU resource pools, disk-headroom accounting, progress stall watchdog,
//! and in-process local chunk executor.

pub mod engine;
pub mod pools;
pub mod process;

pub use engine::{
    AdmittedRemoteLease, AttemptGuard, LocalChunkExecutor, WorkerConfig, WorkerEngine,
};
pub use pools::{DiskReservationGuard, ResourcePools};
