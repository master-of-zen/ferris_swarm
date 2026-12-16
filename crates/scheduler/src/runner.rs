//! A single dispatcher owns the FIFO, retries and manifest. Each eligible worker slot pulls
//! the next plan as soon as it is free, including work requeued after the scan finishes.

use std::collections::VecDeque;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ferris_swarm_domain::traits::ChunkPlanCallback;
use ferris_swarm_domain::{
    CapabilitiesResponse, CapacityHint, ChunkPayload, ChunkPlan, ChunkReceipt, ChunkSliceRef,
    CorrelationIds, DomainError, EncodeChunkRequest, EncodeSpec, JobConfig, JobEvent,
    MediaPipeline, ScanState, SourceMetadata,
};
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use uuid::Uuid;

use crate::ResumePolicy;
use crate::cohort::{self, Executor, Worker, WorkerState};
use crate::manifest::{ManifestStore, chunk_path, commit_chunk_part};

/// Receives pool diagnostics, live scan and encode progress, and completion events.
pub type JobEventCallback = Arc<dyn Fn(JobEvent) + Send + Sync>;

/// Runs jobs on a reusable set of local or authenticated remote executors.
pub struct JobRunner {
    media: Arc<dyn MediaPipeline>,
    executors: Vec<Executor>,
}

impl fmt::Debug for JobRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobRunner")
            .field("workers", &self.executors.len())
            .finish_non_exhaustive()
    }
}

impl JobRunner {
    pub fn new(media: Arc<dyn MediaPipeline>, executors: Vec<Executor>) -> Self {
        Self { media, executors }
    }

    /// Apply the same compatibility rules as a new encode, without opening a job.
    pub async fn inspect_pool(
        &self,
        spec: &EncodeSpec,
        mode: ferris_swarm_domain::LocalMode,
        emit: JobEventCallback,
    ) -> Result<Vec<CapabilitiesResponse>, DomainError> {
        self.inspect_pool_for_spec(spec, mode, None, emit).await
    }

    /// Preview the same encoder fingerprint constraint used by a saved job.
    pub async fn inspect_pool_for_spec(
        &self,
        spec: &EncodeSpec,
        mode: ferris_swarm_domain::LocalMode,
        locked: Option<&str>,
        emit: JobEventCallback,
    ) -> Result<Vec<CapabilitiesResponse>, DomainError> {
        spec.validate()?;
        let (_, workers) = cohort::select(&self.executors, spec, mode, locked, &emit).await?;
        Ok(workers.into_iter().map(|w| w.caps).collect())
    }

    /// Resumes or starts one job, retaining verified chunks even after cancellation or failure.
    pub async fn run(
        &self,
        config: JobConfig,
        emit: JobEventCallback,
        cancel: CancellationToken,
    ) -> Result<(), DomainError> {
        self.run_with_metadata(config, emit, cancel, None).await
    }

    /// Reuse the source probe when the caller already needed it to derive the encode spec.
    pub async fn run_with_metadata(
        &self,
        config: JobConfig,
        emit: JobEventCallback,
        cancel: CancellationToken,
        metadata: Option<SourceMetadata>,
    ) -> Result<(), DomainError> {
        if cancel.is_cancelled() {
            return Err(DomainError::Cancelled);
        }
        let cancel = cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        let cfg = config.clone();
        let mut store = tokio::task::spawn_blocking(move || ManifestStore::open(&cfg))
            .await
            .map_err(|e| DomainError::Io(e.to_string()))??;

        let (hash, workers) = tokio::select! {
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
            pool = cohort::select(&self.executors, &store.data.encode_spec, config.local_mode,
                store.data.locked_compatibility_hash.as_deref(), &emit) => pool?,
        };
        let meta = if let Some(meta) = metadata {
            meta
        } else {
            tokio::select! {
                () = cancel.cancelled() => return Err(DomainError::Cancelled),
                result = self.media.probe_source(&store.data.source_path) => result?,
            }
        };
        meta.check_source(&store.data.source_path)?;
        if let ScanState::Complete { total_chunks } = store.data.scan_state {
            store.data.check_end(total_chunks, meta.total_frames)?;
        }
        store.data.locked_compatibility_hash = Some(hash.clone());
        let saved_count = |store: &ManifestStore| {
            store
                .data
                .chunks
                .iter()
                .filter(|record| record.output_sha256.is_some())
                .count() as u32
        };
        let before = saved_count(&store);
        tokio::select! {
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
            result = store.prepare(config.resume_policy == ResumePolicy::Fresh) => result?,
        }
        if !store.data.chunks.is_empty() {
            let reused_chunks = saved_count(&store);
            emit(JobEvent::SavedChunksChecked {
                reused_chunks,
                reused_frames: store
                    .data
                    .chunks
                    .iter()
                    .filter(|record| record.output_sha256.is_some())
                    .map(|record| record.plan.expected_frames)
                    .sum(),
                invalid_chunks: before - reused_chunks,
                known_chunks: store.data.chunks.len() as u32,
            });
        }
        store.flush().await?;

        let source = store.data.source_path.clone();
        let spec = store.data.encode_spec.clone();
        let dir = store.dir.clone();
        let job_id = store.data.job_id.clone();
        let job = Job {
            media: self.media.as_ref(),
            source: &source,
            spec: &spec,
            meta: &meta,
            dir: &dir,
            id: &job_id,
            hash: &hash,
            emit: &emit,
            cancel: &cancel,
            max_attempts: config.max_chunk_retries.clamp(1, 3),
        };
        let result = job.dispatch(&mut store, workers).await;
        if result.is_err() {
            cancel.cancel();
        }
        store.flush().await?;
        result?;

        let chunks: Vec<_> = store
            .data
            .chunks
            .iter()
            .map(|r| (r.plan.clone(), chunk_path(&dir, r.plan.chunk_id)))
            .collect();
        let total_chunks = chunks.len() as u32;
        emit(JobEvent::RemuxStarted { total_chunks });
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
            result = self.media.remux_chunks(&source, &chunks, &meta, &store.data.output_path, cancel.clone()) => result?,
        }
        // Publishing has already succeeded. A failed status update must not
        // report the finished video as a failed encode.
        store.data.published_output =
            ferris_swarm_domain::chunk::FileStamp::read(&store.data.output_path).ok();
        if let Err(error) = store.flush().await {
            tracing::warn!(%error, "could not save output status");
        }
        emit(JobEvent::JobCompleted {
            output_path: config.output_path,
            total_chunks,
            total_frames: meta.total_frames,
        });
        Ok(())
    }
}

struct Job<'a> {
    media: &'a dyn MediaPipeline,
    source: &'a Path,
    spec: &'a EncodeSpec,
    meta: &'a SourceMetadata,
    dir: &'a Path,
    id: &'a str,
    hash: &'a str,
    emit: &'a JobEventCallback,
    cancel: &'a CancellationToken,
    max_attempts: u32,
}

#[derive(Default)]
struct Pending {
    id: u32,
    failures: u32,
    last_worker: Option<usize>,
    deterministic_worker: Option<usize>,
}

impl Pending {
    fn new(id: u32) -> Self {
        Self {
            id,
            ..Self::default()
        }
    }

    fn allows(&self, index: usize, workers: &[Worker], active: usize) -> bool {
        if active == 1 {
            return true;
        }
        if self.deterministic_worker == Some(index) {
            return false;
        }
        // A capability probe can succeed even when uploads keep failing. Wait for
        // a different peer already processing work, but never wait on a failed
        // connection or an externally saturated peer if we have a usable slot.
        self.last_worker != Some(index)
            || !workers.iter().enumerate().any(|(other, w)| {
                other != index
                    && self.deterministic_worker != Some(other)
                    && w.state == WorkerState::Ready
            })
    }

    fn retry(&mut self, index: usize, count: usize, error: &DomainError, limit: u32) -> bool {
        self.failures += 1;
        self.last_worker = Some(index);
        if self.failures >= limit {
            return false;
        }
        if error.is_deterministic() {
            if self
                .deterministic_worker
                .is_some_and(|i| count == 1 || i != index)
            {
                return false;
            }
            self.deterministic_worker = Some(index);
            true
        } else {
            if count == 1 {
                self.deterministic_worker = None;
            }
            error.is_retryable()
        }
    }
}

impl Job<'_> {
    fn enqueue(
        &self,
        store: &mut ManifestStore,
        ready: &mut VecDeque<Pending>,
        plan: ChunkPlan,
    ) -> Result<(), DomainError> {
        let id = plan.chunk_id;
        let scanned_frames = plan.end_frame;
        if scanned_frames > self.meta.total_frames {
            return Err(DomainError::InvalidInput(
                "chunk extends past source".into(),
            ));
        }
        store.data.append(plan)?;
        ready.push_back(Pending::new(id));
        (self.emit)(JobEvent::ScanProgress {
            emitted_chunks: id + 1,
            scanned_frames,
        });
        Ok(())
    }

    async fn dispatch(
        &self,
        store: &mut ManifestStore,
        mut workers: Vec<Worker>,
    ) -> Result<(), DomainError> {
        let mut ready: VecDeque<_> = store
            .data
            .chunks
            .iter()
            .filter(|r| r.output_sha256.is_none())
            .map(|r| Pending::new(r.plan.chunk_id))
            .collect();
        let mut completed = (store.data.chunks.len() - ready.len()) as u32;
        let mut options = store.data.split_options.clone();
        options.resume_after_frame = store.data.chunks.last().map(|r| r.plan.end_frame);
        let (tx, mut rx) = mpsc::channel(32);
        let on_chunk: ChunkPlanCallback = Arc::new(move |plan| {
            let tx = tx.clone();
            Box::pin(async move { tx.send(plan).await.map_err(|_| DomainError::Cancelled) })
        });
        let local = workers
            .iter()
            .find(|w| w.executor.is_local())
            .map(|w| w.executor.clone());
        // Defer invoking the splitter itself so a complete manifest skips all scan work.
        let scan = async move {
            let _permit = local.and_then(|worker| worker.try_acquire_scan_permit());
            self.media
                .run_incremental_split(self.source, options, on_chunk, self.cancel.clone())
                .await
        };
        tokio::pin!(scan);
        let mut scanning = matches!(store.data.scan_state, ScanState::Scanning { .. });
        if !scanning {
            (self.emit)(JobEvent::ScanComplete {
                total_chunks: store.data.chunks.len() as u32,
            });
        }

        let mut running = FuturesUnordered::new();
        let mut polls = FuturesUnordered::new();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        let mut dirty = false;
        let mut cursor = 0;
        let mut active = workers.len();
        while scanning || !ready.is_empty() || !running.is_empty() {
            if self.cancel.is_cancelled() {
                return Err(DomainError::Cancelled);
            }
            for (index, w) in workers.iter_mut().enumerate() {
                if !ready.is_empty()
                    && w.state == WorkerState::Ready
                    && w.caps.capacity.free_slots == 0
                {
                    w.state = WorkerState::Polling;
                    polls.push(self.wait_for_slot(
                        index,
                        w.executor.clone(),
                        Some(w.caps.capacity.clone()),
                    ));
                }
            }
            while let Some((position, index)) =
                next_assignment(&workers, active, cursor, &ready, scanning)
            {
                cursor = (index + 1) % workers.len();
                let worker = &mut workers[index];
                worker.in_flight += 1;
                let task = ready.remove(position).expect("selected queued task");
                let plan = store.data.chunks[task.id as usize].plan.clone();
                let attempt_id = Uuid::new_v4();
                let executor = worker.executor.clone();
                let attempt_span = tracing::info_span!("chunk", job_id = self.id, chunk_id = plan.chunk_id, %attempt_id, worker_id = executor.worker_id());
                (self.emit)(JobEvent::ChunkDispatched {
                    chunk_id: task.id,
                    worker_id: executor.worker_id().into(),
                    attempt: task.failures + 1,
                    expected_frames: plan.expected_frames,
                });
                running.push(
                    async move {
                        if task.last_worker == Some(index) {
                            tokio::time::sleep(Duration::from_millis(
                                250 * u64::from(task.failures),
                            ))
                            .await;
                        }
                        let result = self.attempt(&executor, plan, attempt_id).await;
                        (task, index, attempt_id, result)
                    }
                    .instrument(attempt_span),
                );
            }
            tokio::select! {
                () = self.cancel.cancelled() => return Err(DomainError::Cancelled),
                Some(plan) = rx.recv(), if scanning => {
                    self.enqueue(store, &mut ready, plan)?;
                    dirty = true;
                }
                result = &mut scan, if scanning => {
                    let total_chunks = result?;
                    while let Ok(plan) = rx.try_recv() {
                        self.enqueue(store, &mut ready, plan)?;
                    }
                    store.data.check_end(total_chunks, self.meta.total_frames)?;
                    store.data.scan_state = ScanState::Complete { total_chunks };
                    scanning = false;
                    store.flush().await?;
                    dirty = false;
                    (self.emit)(JobEvent::ScanComplete { total_chunks });
                }
                Some((index, caps)) = polls.next(), if !polls.is_empty() => {
                    let worker = &mut workers[index];
                    match caps {
                        Ok(caps) => {
                            worker.caps = caps;
                            worker.state = WorkerState::Ready;
                        }
                        Err(error @ DomainError::Transport(_)) => {
                            worker.state = WorkerState::Offline;
                            active -= 1;
                            (self.emit)(JobEvent::WorkerUnavailable {
                                worker_id: worker.executor.worker_id().into(),
                                retry_in_ms: None,
                            });
                            if active == 0 { return Err(error); }
                        }
                        Err(error) => return Err(error),
                    }
                }
                Some((mut task, index, attempt_id, result)) = running.next(), if !running.is_empty() => {
                    // Never journal a chunk read from a replacement or growing file.
                    self.meta.check_source(self.source)?;
                    let worker = &mut workers[index];
                    worker.in_flight -= 1;
                    let worker_id = worker.executor.worker_id().to_owned();
                    let chunk_id = task.id;
                    match result {
                        Ok(receipt) => {
                            store.complete(chunk_id, receipt.output_sha256).await?;
                            dirty = true;
                            completed += 1;
                            (self.emit)(JobEvent::ChunkCompleted {
                                chunk_id, worker_id, encoded_bytes: receipt.encoded_bytes, encoded_frames: receipt.encoded_frames,
                                avg_fps: receipt.avg_fps, completed_chunks: completed, known_total_chunks: store.data.chunks.len() as u32,
                                upload_ms: receipt.upload_ms, encode_ms: receipt.encode_ms, download_ms: receipt.download_ms,
                            });
                        }
                        Err(DomainError::WorkerSaturated(hint)) => {
                            (self.emit)(JobEvent::ChunkDeferred { chunk_id, worker_id });
                            worker.caps.capacity = hint;
                            worker.caps.capacity.free_slots = 0;
                            ready.push_back(task);
                        }
                        Err(error) => {
                            if self.cancel.is_cancelled() { return Err(DomainError::Cancelled); }
                            store.log_failure(chunk_id, attempt_id, &error).await?;
                            let will_retry = task.retry(index, active, &error, self.max_attempts);
                            (self.emit)(JobEvent::ChunkFailed { chunk_id, worker_id, attempt: task.failures, reason: error.to_string(), will_retry });
                            if !will_retry { return Err(error); }
                            // A broken HTTP/2 connection can fail every slot at once. Probe once
                            // per worker before staging more video, leaving healthy slots free.
                            if matches!(error, DomainError::Transport(_)) && worker.state == WorkerState::Ready {
                                worker.state = WorkerState::Polling;
                                polls.push(self.wait_for_slot(index, worker.executor.clone(), None));
                            }
                            ready.push_back(task);
                        }
                    }
                }
                _ = tick.tick() => {
                    if dirty { store.flush().await?; dirty = false; }
                }
            }
        }
        Ok(())
    }

    async fn wait_for_slot(
        &self,
        index: usize,
        executor: Executor,
        mut busy: Option<CapacityHint>,
    ) -> (usize, Result<CapabilitiesResponse, DomainError>) {
        let result = async {
            let mut failures = 0;
            loop {
                let delay = busy.as_ref().map_or(250_u64 << failures, |hint| {
                    hint.estimated_wait_ms.clamp(250, 10_000)
                });
                let wait_ms = delay * rand::random_range(75..=125) / 100;
                let worker_id = executor.worker_id().into();
                (self.emit)(match busy {
                    Some(hint) => JobEvent::WorkerBusy {
                        worker_id,
                        free_slots: hint.free_slots,
                        total_slots: hint.total_slots,
                        wait_ms,
                    },
                    None => JobEvent::WorkerUnavailable {
                        worker_id,
                        retry_in_ms: Some(wait_ms),
                    },
                });
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                let caps = match cohort::probe(executor.as_ref()).await {
                    Err(DomainError::Transport(_)) if failures + 1 < self.max_attempts => {
                        failures += 1;
                        busy = None;
                        continue;
                    },
                    result => result?,
                };
                if cohort::fingerprint(executor.as_ref(), &caps, self.spec)? != self.hash {
                    return Err(DomainError::IncompatibleCohort(
                        "worker fingerprint changed".into(),
                    ));
                }
                if caps.capacity.free_slots > 0 {
                    return Ok(caps);
                }
                failures = 0;
                busy = Some(caps.capacity);
            }
        }
        .await;
        (index, result)
    }

    async fn attempt(
        &self,
        executor: &Executor,
        plan: ChunkPlan,
        attempt_id: Uuid,
    ) -> Result<ChunkReceipt, DomainError> {
        let tmp = tempfile::tempdir_in(self.dir.join("attempts"))?;
        let part = tmp.path().join("out.part");
        let chunk_id = plan.chunk_id;
        let mut request = EncodeChunkRequest {
            correlation: CorrelationIds {
                job_id: self.id.into(),
                chunk_id,
                attempt_id,
            },
            plan: plan.clone(),
            spec: self.spec.clone(),
            input_sha256: String::new(),
            input_bytes: 0,
            source_width: self.meta.width,
            source_height: self.meta.height,
            source_sar: self.meta.sar.clone(),
        };
        let payload = if executor.is_local() {
            ChunkPayload::LocalSlice(ChunkSliceRef {
                source_path: self.source.into(),
                source_idr_pts_us: plan.source_idr_pts_us,
                trim_start_pts_us: plan.trim_start_pts_us,
                trim_end_pts_us: plan.trim_end_pts_us,
            })
        } else {
            let path = tmp.path().join("slice.mkv");
            let (size_bytes, sha256) = self
                .media
                .stage_chunk_slice(self.source, &plan, &path, self.cancel.child_token())
                .await?;
            request.input_bytes = size_bytes;
            request.input_sha256.clone_from(&sha256);
            ChunkPayload::StagedFile {
                path,
                size_bytes,
                sha256,
            }
        };
        let emit = self.emit.clone();
        let worker_id = executor.worker_id().to_owned();
        let expected_frames = plan.expected_frames;
        let receipt = executor
            .encode_chunk(
                request,
                payload,
                part.clone(),
                Arc::new(move |p| {
                    emit(JobEvent::ChunkProgress {
                        chunk_id,
                        worker_id: worker_id.clone(),
                        frame: p.frame,
                        expected_frames,
                        fps: p.fps,
                    });
                }),
                self.cancel.child_token(),
            )
            .await?;
        if receipt.job_id != self.id
            || receipt.worker_id != executor.worker_id()
            || receipt.chunk_id != chunk_id
            || receipt.attempt_id != attempt_id
        {
            return Err(DomainError::ChunkVerificationFailed {
                chunk_id,
                reason: "receipt identifiers differ from the dispatched attempt".into(),
            });
        }
        commit_chunk_part(
            self.media,
            &part,
            &chunk_path(self.dir, chunk_id),
            &plan,
            self.spec,
            self.meta,
            &receipt,
        )
        .await?;
        Ok(receipt)
    }
}

/// Pick the earliest dispatchable chunk, breaking ties in round-robin order.
/// A retry waiting for a specific peer must not block unrelated work.
fn next_assignment(
    workers: &[Worker],
    active: usize,
    cursor: usize,
    ready: &VecDeque<Pending>,
    scanning: bool,
) -> Option<(usize, usize)> {
    if ready.is_empty() {
        return None;
    }
    (0..workers.len())
        .map(|offset| (cursor + offset) % workers.len())
        .filter_map(|index| {
            let w = &workers[index];
            let reserved =
                u32::from(scanning && w.executor.is_local() && w.caps.capacity.total_slots > 1);
            let limit = w
                .caps
                .capacity
                .free_slots
                .min(w.caps.capacity.total_slots.saturating_sub(reserved));
            if w.state != WorkerState::Ready || w.in_flight >= limit {
                return None;
            }
            ready
                .iter()
                .position(|task| task.allows(index, workers, active))
                .map(|position| (position, index))
        })
        .min_by_key(|&(position, _)| position)
}
