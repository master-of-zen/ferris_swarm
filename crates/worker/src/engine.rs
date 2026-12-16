//! Core `WorkerEngine` (admission control, lease isolation, startup orphan sweep) and in-process
//! `LocalChunkExecutor`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferris_swarm_domain::{
    BoxFuture, CapabilitiesResponse, CapacityHint, ChunkExecutor, ChunkPayload, ChunkReceipt,
    Codec, DomainError, EncodeChunkRequest, PROTOCOL_VERSION, PixelFormat, ProgressCallback,
    WorkerCapabilities,
};
use ferris_swarm_media::ffmpeg_cmd::{build_encode_argv, sanitize_argv};
use ferris_swarm_media::probe::{
    probe_encoder_versions_for, probe_ffmpeg_version, probe_input_bounds,
};
use ferris_swarm_media::splitter::hash_file_sha256;
use ferris_swarm_media::{InputBoundsConfig, MediaTools};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use crate::pools::{DiskReservationGuard, ResourcePools};
use crate::process::run_ffmpeg_with_progress;

const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DEFAULT_MAX_INPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Configuration for initializing a [`WorkerEngine`].
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub worker_id: String,
    pub temp_dir: PathBuf,
    pub cpu_slots: Option<u32>,
    pub min_free_disk_bytes: u64,
    pub max_input_bytes: u64,
    pub stall_timeout_secs: u64,
    pub max_attempt_secs: u64,
    pub tools: MediaTools,
    pub input_bounds: InputBoundsConfig,
}

impl WorkerConfig {
    /// Creates a sensible default worker configuration rooted at `temp_dir`.
    pub fn default_for_temp(worker_id: String, temp_dir: PathBuf) -> Self {
        Self {
            worker_id,
            temp_dir,
            cpu_slots: None,
            min_free_disk_bytes: DEFAULT_MIN_FREE_DISK_BYTES,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            stall_timeout_secs: 60,
            max_attempt_secs: 3600,
            tools: MediaTools::default(),
            input_bounds: InputBoundsConfig::default(),
        }
    }
}

/// RAII guard owning `<temp_dir>/leases/<worker_id>/<attempt_id>/` and its disk reservation.
///
/// Dropping spawns an asynchronous removal task so Tokio worker threads are never blocked in
/// `Drop`. Call [`AttemptGuard::cleanup_now`] on normal completion for immediate deletion.
#[derive(Debug)]
pub struct AttemptGuard {
    dir: PathBuf,
    _disk_guard: Option<DiskReservationGuard>,
    cleaned: bool,
}

impl AttemptGuard {
    fn new(dir: PathBuf, disk_guard: Option<DiskReservationGuard>) -> Self {
        Self {
            dir,
            _disk_guard: disk_guard,
            cleaned: false,
        }
    }

    /// Returns the isolated per-attempt directory path.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Deterministically deletes the attempt directory asynchronously.
    pub async fn cleanup_now(mut self) {
        self.cleaned = true;
        let _ = tokio::fs::remove_dir_all(&self.dir).await;
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        let dir = self.dir.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::fs::remove_dir_all(&dir).await;
            });
        } else {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Admitted remote encoding lease acquired before draining upload bytes.
#[derive(Debug)]
pub struct AdmittedRemoteLease {
    permit: Option<(OwnedSemaphorePermit, Option<OwnedSemaphorePermit>)>,
    pub guard: AttemptGuard,
    pub input_path: PathBuf,
    pub output_path: PathBuf,
}

impl AdmittedRemoteLease {
    /// Drops the CPU compute permit immediately after `ffmpeg` finishes so the next queued encode
    /// can start while `out.mkv` streams back over the network.
    pub fn release_compute_slot(&mut self) {
        drop(self.permit.take());
    }
}

/// Shared worker execution engine driving both HTTP/2 remote requests and local in-process chunks.
#[derive(Debug)]
pub struct WorkerEngine {
    config: WorkerConfig,
    leases_root: PathBuf,
    _worker_lock: File,
    local_scratch: Option<tempfile::TempDir>,
    pools: Arc<ResourcePools>,
    remote_limit: Option<(u32, Arc<Semaphore>)>,
    static_caps: WorkerCapabilities,
}

impl WorkerEngine {
    /// Keep local job locks independent across concurrent CLI processes.
    pub async fn initialize_local(config: WorkerConfig) -> Result<Self, DomainError> {
        Self::initialize_local_for(config, &Codec::ALL).await
    }

    /// A one-shot CLI job can skip the other encoders' startup tests.
    pub async fn initialize_local_for(
        mut config: WorkerConfig,
        codecs: &[Codec],
    ) -> Result<Self, DomainError> {
        std::fs::create_dir_all(&config.temp_dir)?;
        let scratch = tempfile::tempdir_in(&config.temp_dir)?;
        config.temp_dir = scratch.path().to_owned();
        let mut engine = Self::initialize_for(config, codecs).await?;
        engine.local_scratch = Some(scratch);
        Ok(engine)
    }

    /// Probes local `ffmpeg` and encoder versions, acquires an exclusive worker lease-directory
    /// lock, and sweeps orphaned subdirectories left by prior crashes.
    pub async fn initialize(config: WorkerConfig) -> Result<Self, DomainError> {
        Self::initialize_for(config, &Codec::ALL).await
    }

    async fn initialize_for(config: WorkerConfig, codecs: &[Codec]) -> Result<Self, DomainError> {
        config.tools.ensure_available()?;

        let ffmpeg_version = probe_ffmpeg_version(&config.tools).await?;
        let encoder_versions =
            probe_encoder_versions_for(&config.tools, &ffmpeg_version, codecs).await;

        let leases_root = config.temp_dir.join("leases").join(&config.worker_id);
        std::fs::create_dir_all(&leases_root).map_err(|err| {
            DomainError::Io(format!(
                "failed creating worker leases directory {}: {err}",
                leases_root.display()
            ))
        })?;

        let lock_path = leases_root.join(".lock");
        let lock_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| {
                DomainError::Io(format!(
                    "failed opening worker lock {}: {err}",
                    lock_path.display()
                ))
            })?;
        lock_file.try_lock().map_err(|err| {
            DomainError::Io(format!(
                "another worker instance already owns {}: {err}",
                leases_root.display()
            ))
        })?;

        // Startup orphan sweep: safe because this worker holds the exclusive lock on `leases_root`.
        let mut swept = 0_usize;
        if let Ok(entries) = std::fs::read_dir(&leases_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && std::fs::remove_dir_all(&path).is_ok() {
                    swept += 1;
                }
            }
        }
        if swept > 0 {
            info!(
                worker_id = %config.worker_id,
                swept,
                "swept orphaned attempt lease directories on startup"
            );
        }

        let pools = ResourcePools::new(config.cpu_slots);
        let static_caps = WorkerCapabilities {
            worker_id: config.worker_id.clone(),
            proto_version: PROTOCOL_VERSION.to_string(),
            ffmpeg_version,
            encoder_versions,
            pixel_formats: vec![
                PixelFormat::Yuv420p,
                PixelFormat::Yuv420p10le,
                PixelFormat::Yuv422p10le,
                PixelFormat::Yuv444p10le,
            ],
            cpu_pool: pools.pool_capacity(),
        };

        Ok(Self {
            config,
            leases_root,
            _worker_lock: lock_file,
            local_scratch: None,
            pools: Arc::new(pools),
            remote_limit: None,
            static_caps,
        })
    }

    /// Returns a reference to the worker configuration.
    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    /// Returns the root directory storing this worker's active attempt leases.
    pub fn leases_root(&self) -> &Path {
        &self.leases_root
    }

    /// Share this host's CPU and disk budget while limiting incoming client work
    /// to the requested number of slots. Configure before serving requests.
    pub fn share_host_capacity(&mut self, host: &Self) -> Result<(), DomainError> {
        let total = host.pools.pool_capacity().total_slots;
        let slots = self.config.cpu_slots.unwrap_or(total);
        if !(1..=total).contains(&slots) {
            return Err(DomainError::InvalidInput(format!(
                "Choose between 1 and {total} shared CPU slots, or change this computer's CPU limit first."
            )));
        }
        self.pools = host.pools.clone();
        self.remote_limit = Some((slots, Arc::new(Semaphore::new(slots as usize))));
        Ok(())
    }

    fn capacity(&self) -> CapacityHint {
        let mut capacity = self.pools.capacity_hint();
        if let Some((limit, slots)) = &self.remote_limit {
            capacity.total_slots = *limit;
            capacity.free_slots = capacity.free_slots.min(slots.available_permits() as u32);
            if capacity.free_slots == 0 {
                capacity.estimated_wait_ms = capacity.estimated_wait_ms.max(250);
            }
        }
        capacity
    }

    /// Returns static capabilities paired with live [`ferris_swarm_domain::CapacityHint`].
    pub fn capabilities(&self) -> CapabilitiesResponse {
        let mut caps = self.static_caps.clone();
        let capacity = self.capacity();
        caps.cpu_pool.total_slots = capacity.total_slots;
        caps.cpu_pool.free_slots = capacity.free_slots;
        caps.cpu_pool.threads_per_slot = self.pools.threads_per_slot();
        CapabilitiesResponse {
            capabilities: caps,
            capacity,
        }
    }

    /// Returns `true` if external FFmpeg binaries exist and minimum free disk headroom is met.
    pub fn is_healthy(&self) -> bool {
        self.config.tools.ensure_available().is_ok()
            && self
                .pools
                .has_disk_headroom(&self.leases_root, self.config.min_free_disk_bytes)
    }

    /// Acquires one CPU permit for the local splitter while `scan_state == Scanning` (when more
    /// than 1 CPU slot is available so local encoding can still proceed concurrently).
    pub fn try_acquire_scan_permit(&self) -> Option<OwnedSemaphorePermit> {
        if self.pools.pool_capacity().total_slots > 1 {
            self.pools.try_acquire_cpu_slot().ok()
        } else {
            None
        }
    }

    /// Non-blocking remote admission: checks atomic disk ledger, acquires a CPU slot permit, and
    /// prepares an isolated attempt directory before the server drains the upload body.
    pub fn try_admit_remote(&self, attempt_id: Uuid) -> Result<AdmittedRemoteLease, DomainError> {
        let reserve_bytes = self.config.max_input_bytes.saturating_mul(2);
        let disk_guard = self.pools.reserve_disk(
            &self.leases_root,
            reserve_bytes,
            self.config.min_free_disk_bytes,
        )?;
        let shared = self
            .remote_limit
            .as_ref()
            .map(|(_, slots)| slots.clone().try_acquire_owned())
            .transpose()
            .map_err(|_| DomainError::WorkerSaturated(self.capacity()))?;
        let permit = self
            .pools
            .try_acquire_cpu_slot()
            .map_err(|_| DomainError::WorkerSaturated(self.capacity()))?;

        let dir = self.leases_root.join(attempt_id.to_string());
        std::fs::create_dir_all(&dir).map_err(|err| {
            DomainError::Io(format!(
                "failed creating attempt dir {}: {err}",
                dir.display()
            ))
        })?;
        let input_path = dir.join("in.mkv");
        let output_path = dir.join("out.mkv");

        Ok(AdmittedRemoteLease {
            permit: Some((permit, shared)),
            guard: AttemptGuard::new(dir, Some(disk_guard)),
            input_path,
            output_path,
        })
    }

    /// Runs hardened `ffprobe` bounds validation and executes FFmpeg for a staged remote upload.
    ///
    /// Releases the CPU compute permit immediately after `ffmpeg` exits `0` and output hashing
    /// succeeds, before the caller streams `out.mkv` back over HTTP/2.
    pub async fn execute_admitted_remote(
        &self,
        lease: &mut AdmittedRemoteLease,
        request: &EncodeChunkRequest,
        upload_ms: u64,
        on_progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> Result<ChunkReceipt, DomainError> {
        request.spec.validate()?;

        // Hardened `-f matroska -protocol_whitelist file,pipe` worker input bounds check.
        probe_input_bounds(
            &self.config.tools,
            &lease.input_path,
            self.config.input_bounds,
        )
        .await?;

        let argv = build_encode_argv(
            &lease.input_path,
            false,
            &request.plan,
            &request.spec,
            &request.source_sar,
            self.pools.threads_per_slot(),
            request.input_bytes.max(request.plan.estimated_bytes),
            &lease.output_path,
        )?;

        let sanitized_argv = sanitize_argv(&argv, &lease.input_path, &lease.output_path);
        let sensitive = [lease.guard.dir(), self.leases_root.as_path()];

        let run = run_ffmpeg_with_progress(
            &self.config.tools.ffmpeg_bin,
            &argv,
            request.correlation.attempt_id,
            Duration::from_secs(self.config.stall_timeout_secs),
            Duration::from_secs(self.config.max_attempt_secs),
            &sensitive,
            on_progress,
            cancel,
        )
        .await?;

        let out_path = lease.output_path.clone();
        let (encoded_bytes, output_sha256) =
            tokio::task::spawn_blocking(move || hash_file_sha256(&out_path))
                .await
                .map_err(|err| DomainError::Io(format!("hash task panicked: {err}")))??;

        // Release CPU compute slot immediately before HTTP egress begins.
        lease.release_compute_slot();

        let secs = (run.encode_ms as f64 / 1000.0).max(0.001);
        let avg_fps = request.plan.expected_frames as f64 / secs;
        self.pools.record_completion(avg_fps, run.encode_ms);

        Ok(ChunkReceipt {
            job_id: request.correlation.job_id.clone(),
            chunk_id: request.correlation.chunk_id,
            attempt_id: request.correlation.attempt_id,
            worker_id: self.config.worker_id.clone(),
            encoded_bytes,
            encoded_frames: request.plan.expected_frames,
            output_sha256,
            upload_ms,
            encode_ms: run.encode_ms,
            download_ms: 0,
            avg_fps,
            worker_ffmpeg_version: self.static_caps.ffmpeg_version.clone(),
            sanitized_argv,
            stderr_tail: run.stderr_tail,
        })
    }

    /// Executes an in-process local slice directly from `source_path` into `output_part_path`
    /// without loopback serialization or duplicating source slices on disk.
    pub async fn execute_local_slice(
        &self,
        request: &EncodeChunkRequest,
        source_path: &Path,
        output_part_path: &Path,
        on_progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> Result<ChunkReceipt, DomainError> {
        request.spec.validate()?;

        let _permit = tokio::select! {
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
            res = self.pools.acquire_cpu_slot() => res?,
        };

        if let Some(parent) = output_part_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| DomainError::Io(format!("failed creating chunk dir: {err}")))?;
        }

        let argv = build_encode_argv(
            source_path,
            true,
            &request.plan,
            &request.spec,
            &request.source_sar,
            self.pools.threads_per_slot(),
            request.plan.estimated_bytes,
            output_part_path,
        )?;

        let sanitized_argv = sanitize_argv(&argv, source_path, output_part_path);
        let sensitive = [self.leases_root.as_path()];

        let run = run_ffmpeg_with_progress(
            &self.config.tools.ffmpeg_bin,
            &argv,
            request.correlation.attempt_id,
            Duration::from_secs(self.config.stall_timeout_secs),
            Duration::from_secs(self.config.max_attempt_secs),
            &sensitive,
            on_progress,
            cancel,
        )
        .await?;

        let out_path = output_part_path.to_path_buf();
        let (encoded_bytes, output_sha256) =
            tokio::task::spawn_blocking(move || hash_file_sha256(&out_path))
                .await
                .map_err(|err| DomainError::Io(format!("hash task panicked: {err}")))??;

        let secs = (run.encode_ms as f64 / 1000.0).max(0.001);
        let avg_fps = request.plan.expected_frames as f64 / secs;
        self.pools.record_completion(avg_fps, run.encode_ms);

        if run.last_frame > 0 && run.last_frame != request.plan.expected_frames {
            warn!(
                chunk_id = request.correlation.chunk_id,
                expected = request.plan.expected_frames,
                reported = run.last_frame,
                "ffmpeg progress frame count differed from expected; pre-concat probe will verify"
            );
        }

        Ok(ChunkReceipt {
            job_id: request.correlation.job_id.clone(),
            chunk_id: request.correlation.chunk_id,
            attempt_id: request.correlation.attempt_id,
            worker_id: self.config.worker_id.clone(),
            encoded_bytes,
            encoded_frames: request.plan.expected_frames,
            output_sha256,
            upload_ms: 0,
            encode_ms: run.encode_ms,
            download_ms: 0,
            avg_fps,
            worker_ffmpeg_version: self.static_caps.ffmpeg_version.clone(),
            sanitized_argv,
            stderr_tail: run.stderr_tail,
        })
    }
}

/// In-process [`ChunkExecutor`] wrapping `Arc<WorkerEngine>` for zero-copy local execution.
#[derive(Debug, Clone)]
pub struct LocalChunkExecutor {
    engine: Arc<WorkerEngine>,
}

impl LocalChunkExecutor {
    /// Wraps an initialized [`WorkerEngine`] as a local [`ChunkExecutor`].
    pub fn new(engine: Arc<WorkerEngine>) -> Self {
        Self { engine }
    }

    /// Returns the underlying [`WorkerEngine`].
    pub fn engine(&self) -> &Arc<WorkerEngine> {
        &self.engine
    }
}

impl ChunkExecutor for LocalChunkExecutor {
    fn worker_id(&self) -> &str {
        &self.engine.config.worker_id
    }

    fn is_local(&self) -> bool {
        true
    }

    fn try_acquire_scan_permit(&self) -> Option<Box<dyn Send>> {
        self.engine
            .try_acquire_scan_permit()
            .map(|permit| Box::new(permit) as Box<dyn Send>)
    }

    fn capabilities(&self) -> BoxFuture<'_, Result<CapabilitiesResponse, DomainError>> {
        Box::pin(async move { Ok(self.engine.capabilities()) })
    }

    fn encode_chunk(
        &self,
        request: EncodeChunkRequest,
        payload: ChunkPayload,
        output_part_path: PathBuf,
        on_progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ChunkReceipt, DomainError>> {
        Box::pin(async move {
            let source_path = match payload {
                ChunkPayload::LocalSlice(slice) => slice.source_path,
                ChunkPayload::StagedFile { path, .. } => path,
            };
            self.engine
                .execute_local_slice(
                    &request,
                    &source_path,
                    &output_part_path,
                    on_progress,
                    cancel,
                )
                .await
        })
    }
}
