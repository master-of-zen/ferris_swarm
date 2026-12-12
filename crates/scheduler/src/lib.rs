//! Incremental, resumable distributed video encoding over the domain executor interfaces.
//!
//! Construct a [`JobRunner`] with a media pipeline and candidate executors. Each call to
//! [`JobRunner::run`] selects one compatible pool and takes an exclusive lock under
//! `work_dir/<job_key>`. Pass a cancellation token and await the result after cancelling
//! so the latest scan boundary and verified chunks are saved before the lock is released.
//!
//! [`ResumePolicy::Safe`] reports changed settings as a typed diff. To continue an existing
//! job with its saved settings use [`ResumePolicy::UseManifestSpec`]. [`ResumePolicy::Fresh`]
//! replaces the previous job state after worker selection and source probing succeed.

mod cohort;
pub mod manifest;
mod runner;

pub use ferris_swarm_domain::chunk::ResumePolicy;
pub use manifest::{ManifestStore, compute_job_key};
pub use runner::{JobEventCallback, JobRunner};
