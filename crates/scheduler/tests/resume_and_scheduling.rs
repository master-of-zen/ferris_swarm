//! Exercise the runner through the domain traits, using real files for persistence and integrity.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferris_swarm_domain::traits::{ChunkPlanCallback, SplitOptions};
use ferris_swarm_domain::{
    BoxFuture, CapabilitiesResponse, CapacityHint, ChunkExecutor, ChunkPayload, ChunkPlan,
    ChunkReceipt, Codec, ColorMetadata, DomainError, EncodeChunkRequest, EncodeSpec, FpsMode,
    JobConfig, JobEvent, LocalMode, MediaPipeline, PROTOCOL_VERSION, PixelFormat, PoolCapacity,
    ProgressCallback, RateControl, SourceMetadata, VerifiedChunkInfo, WorkerCapabilities,
};
use ferris_swarm_scheduler::{JobRunner, ManifestStore, ResumePolicy, compute_job_key};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

fn config(tmp: &Path) -> JobConfig {
    let source_path = tmp.join("source.mkv");
    fs::write(&source_path, b"input").unwrap();
    JobConfig {
        source_path,
        output_path: tmp.join("out.mkv"),
        work_dir: tmp.join("work"),
        spec: EncodeSpec {
            codec: Codec::X264,
            rate_control: RateControl::CrfTenths(280),
            preset: Some(0),
            pixel_format: PixelFormat::Yuv420p,
            color: ColorMetadata::default(),
            fps_mode: FpsMode::Cfr { num: 24, den: 1 },
            codec_options: BTreeMap::new(),
        },
        local_mode: LocalMode::Auto,
        resume_policy: ResumePolicy::Safe,
        max_chunk_retries: 3,
        sub_gop_max_byte_ratio: 1.5,
        sub_gop_max_frame_ratio: 2.0,
        max_merged_frames: 600,
        max_merged_bytes: 64 * 1024 * 1024,
    }
}

fn job_dir(cfg: &JobConfig) -> PathBuf {
    cfg.work_dir
        .join(compute_job_key(&cfg.source_path, &cfg.output_path).unwrap())
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

struct Media {
    count: u32,
    pause_after: AtomicU32,
    scans: Mutex<Vec<Option<u64>>>,
    stages: AtomicU32,
    reject: AtomicBool,
}

impl Media {
    fn new(count: u32) -> Arc<Self> {
        Arc::new(Self {
            count,
            pause_after: AtomicU32::new(0),
            scans: Mutex::default(),
            stages: AtomicU32::new(0),
            reject: AtomicBool::new(false),
        })
    }
}

impl MediaPipeline for Media {
    fn probe_source<'a>(
        &'a self,
        _: &'a Path,
    ) -> BoxFuture<'a, Result<SourceMetadata, DomainError>> {
        Box::pin(async move {
            Ok(SourceMetadata {
                width: 160,
                height: 120,
                sar: "1:1".into(),
                pixel_format: "yuv420p".into(),
                fps_mode: FpsMode::Cfr { num: 24, den: 1 },
                total_frames: u64::from(self.count) * 24,
                duration_us: u64::from(self.count) * 1_000_000,
                color: ColorMetadata::default(),
                has_audio: false,
                has_subtitles: false,
                has_attachments: false,
                remux: ferris_swarm_domain::chunk::RemuxMetadata::default(),
            })
        })
    }

    fn run_incremental_split<'a>(
        &'a self,
        _: &'a Path,
        options: SplitOptions,
        emit: ChunkPlanCallback,
        _: CancellationToken,
    ) -> BoxFuture<'a, Result<u32, DomainError>> {
        Box::pin(async move {
            self.scans.lock().unwrap().push(options.resume_after_frame);
            for id in 0..self.count {
                let start = u64::from(id) * 24;
                if start < options.resume_after_frame.unwrap_or(0) {
                    continue;
                }
                let pts = i64::from(id) * 1_000_000;
                emit(ChunkPlan {
                    chunk_id: id,
                    start_frame: start,
                    end_frame: start + 24,
                    source_idr_pts_us: pts,
                    trim_start_pts_us: pts,
                    trim_end_pts_us: pts + 1_000_000,
                    duration_us: 1_000_000,
                    expected_frames: 24,
                    estimated_bytes: 5,
                    is_merged_sub_gop: false,
                    merge_count: 1,
                })
                .await?;
                if id + 1 == self.pause_after.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
            }
            Ok(self.count)
        })
    }

    fn stage_chunk_slice<'a>(
        &'a self,
        _: &'a Path,
        _: &'a ChunkPlan,
        dest: &'a Path,
        _: CancellationToken,
    ) -> BoxFuture<'a, Result<(u64, String), DomainError>> {
        Box::pin(async move {
            self.stages.fetch_add(1, Ordering::SeqCst);
            fs::write(dest, b"slice")?;
            Ok((5, digest(b"slice")))
        })
    }

    fn verify_encoded_chunk<'a>(
        &'a self,
        path: &'a Path,
        plan: &'a ChunkPlan,
        _: &'a EncodeSpec,
        _: &'a SourceMetadata,
    ) -> BoxFuture<'a, Result<VerifiedChunkInfo, DomainError>> {
        Box::pin(async move {
            assert_eq!(path.extension().unwrap(), "part");
            if self.reject.load(Ordering::SeqCst) {
                return Err(DomainError::ChunkVerificationFailed {
                    chunk_id: plan.chunk_id,
                    reason: "invalid video".into(),
                });
            }
            Ok(VerifiedChunkInfo {
                codec_name: "h264".into(),
                pixel_format: "yuv420p".into(),
                width: 160,
                height: 120,
                frame_count: 24,
                sar: "1:1".into(),
                duration_us: 1_000_000,
                color_primaries: None,
                color_transfer: None,
                color_matrix: None,
            })
        })
    }

    fn remux_chunks<'a>(
        &'a self,
        _: &'a Path,
        chunks: &'a [(ChunkPlan, PathBuf)],
        _: &'a SourceMetadata,
        out: &'a Path,
        _: CancellationToken,
    ) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(async move {
            assert_eq!(chunks.len(), self.count as usize);
            let mut bytes = Vec::new();
            for (id, (plan, path)) in chunks.iter().enumerate() {
                assert_eq!(plan.chunk_id as usize, id);
                bytes.extend(fs::read(path)?);
            }
            fs::write(out, bytes)?;
            Ok(())
        })
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Success,
    Slow,
    Busy,
    Transient,
    Deterministic,
    BadHash,
    Hang,
}

struct Worker {
    id: &'static str,
    version: &'static str,
    slots: u32,
    probes: AtomicU32,
    failed_reprobes: AtomicU32,
    changed_encoder: AtomicBool,
    busy_on_second_probe: AtomicBool,
    attempts: Mutex<Vec<(u32, RateControl)>>,
    outcomes: Mutex<VecDeque<Outcome>>,
}

impl Worker {
    fn new(id: &'static str, outcomes: &[Outcome]) -> Arc<Self> {
        Self::with_version(id, "1", 1, outcomes)
    }

    fn with_version(
        id: &'static str,
        version: &'static str,
        slots: u32,
        outcomes: &[Outcome],
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            version,
            slots,
            probes: AtomicU32::new(0),
            failed_reprobes: AtomicU32::new(0),
            changed_encoder: AtomicBool::new(false),
            busy_on_second_probe: AtomicBool::new(false),
            attempts: Mutex::default(),
            outcomes: Mutex::new(outcomes.iter().copied().collect()),
        })
    }

    fn ids(&self) -> Vec<u32> {
        self.attempts
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| *id)
            .collect()
    }

    fn capacity(&self, free_slots: u32) -> CapacityHint {
        CapacityHint {
            free_slots,
            total_slots: self.slots,
            estimated_wait_ms: 1,
            ewma_fps: 0.0,
        }
    }
}

impl ChunkExecutor for Worker {
    fn worker_id(&self) -> &'static str {
        self.id
    }
    fn is_local(&self) -> bool {
        self.id == "local"
    }
    fn capabilities(&self) -> BoxFuture<'_, Result<CapabilitiesResponse, DomainError>> {
        Box::pin(async move {
            let call = self.probes.fetch_add(1, Ordering::SeqCst);
            if call > 0 && call <= self.failed_reprobes.load(Ordering::SeqCst) {
                return Err(DomainError::Transport("offline".into()));
            }
            let version = if call > 0 && self.changed_encoder.load(Ordering::SeqCst) {
                "different"
            } else {
                self.version
            };
            let free = if call == 1 && self.busy_on_second_probe.load(Ordering::SeqCst) {
                0
            } else {
                self.slots
            };
            Ok(CapabilitiesResponse {
                capabilities: WorkerCapabilities {
                    worker_id: self.id.into(),
                    proto_version: PROTOCOL_VERSION.into(),
                    ffmpeg_version: "7.1".into(),
                    encoder_versions: BTreeMap::from([(Codec::X264, version.into())]),
                    pixel_formats: vec![PixelFormat::Yuv420p],
                    cpu_pool: PoolCapacity {
                        total_slots: self.slots,
                        free_slots: free,
                        threads_per_slot: 2,
                    },
                },
                capacity: self.capacity(free),
            })
        })
    }

    fn encode_chunk(
        &self,
        req: EncodeChunkRequest,
        payload: ChunkPayload,
        part: PathBuf,
        progress: ProgressCallback,
        _: CancellationToken,
    ) -> BoxFuture<'_, Result<ChunkReceipt, DomainError>> {
        Box::pin(async move {
            match payload {
                ChunkPayload::LocalSlice(slice) => {
                    assert!(self.is_local());
                    assert!(slice.source_path.is_file());
                },
                ChunkPayload::StagedFile {
                    path,
                    size_bytes,
                    sha256,
                } => {
                    assert!(!self.is_local());
                    assert_eq!(size_bytes, req.input_bytes);
                    assert_eq!(sha256, req.input_sha256);
                    assert_eq!(sha256, digest(&fs::read(path)?));
                },
            }
            let chunk_id = req.plan.chunk_id;
            self.attempts
                .lock()
                .unwrap()
                .push((chunk_id, req.spec.rate_control));
            let outcome = self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Outcome::Success);
            match outcome {
                Outcome::Slow => tokio::time::sleep(Duration::from_secs(1)).await,
                Outcome::Busy => return Err(DomainError::WorkerSaturated(self.capacity(0))),
                Outcome::Transient => {
                    tokio::task::yield_now().await;
                    return Err(DomainError::Transport("lost connection".into()));
                },
                Outcome::Deterministic => {
                    return Err(DomainError::EncodeFailed {
                        exit_code: Some(1),
                        stderr_tail: "encoder diagnostic".into(),
                        deterministic: true,
                    });
                },
                Outcome::Hang => {
                    fs::write(part, "partial")?;
                    progress(ferris_swarm_domain::ChunkProgress {
                        frame: 1,
                        out_time_us: 1,
                        fps: 1.0,
                        speed: 1.0,
                    });
                    return std::future::pending().await;
                },
                _ => (),
            }
            let data = chunk_id.to_string();
            fs::write(part, &data)?;
            Ok(ChunkReceipt {
                job_id: req.correlation.job_id,
                chunk_id,
                attempt_id: req.correlation.attempt_id,
                worker_id: self.id.into(),
                encoded_bytes: data.len() as u64,
                encoded_frames: 24,
                output_sha256: if matches!(outcome, Outcome::BadHash) {
                    String::new()
                } else {
                    digest(data.as_bytes())
                },
                upload_ms: 0,
                encode_ms: 1,
                download_ms: 0,
                avg_fps: 24.0,
                worker_ffmpeg_version: "7.1".into(),
                sanitized_argv: Vec::new(),
                stderr_tail: "success diagnostics".into(),
            })
        })
    }
}

async fn run(runner: &JobRunner, cfg: &JobConfig) -> Result<(), DomainError> {
    fn assert_send(_: &impl Send) {}
    let job = runner.run(cfg.clone(), Arc::new(|_| {}), CancellationToken::new());
    assert_send(&job);
    tokio::time::timeout(Duration::from_secs(60), job)
        .await
        .expect("scheduler stuck")
}

#[tokio::test]
async fn equal_capacity_prefers_newer_version_regardless_of_discovery_order() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.resume_policy = ResumePolicy::Fresh;
    let older = Worker::with_version("a", "v2.9.0", 1, &[]);
    let newer = Worker::with_version("b", "v2.10.0", 1, &[]);
    let mut candidates: Vec<Arc<dyn ChunkExecutor>> = vec![older.clone(), newer.clone()];
    for _ in 0..2 {
        candidates.reverse();
        let runner = JobRunner::new(Media::new(1), candidates.clone());
        run(&runner, &cfg).await.unwrap();
    }
    assert_eq!(older.ids(), [] as [u32; 0]);
    assert_eq!(newer.ids(), [0, 0]);
}

async fn interrupt(runner: &JobRunner, cfg: &JobConfig, when: fn(&JobEvent) -> bool) {
    let token = CancellationToken::new();
    let stop = token.clone();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        runner.run(
            cfg.clone(),
            Arc::new(move |e| {
                if when(&e) {
                    stop.cancel();
                }
            }),
            token,
        ),
    )
    .await
    .expect("scheduler stuck");
    assert!(matches!(result, Err(DomainError::Cancelled)));
    assert_eq!(
        fs::read_dir(job_dir(cfg).join("attempts")).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn dispatches_during_scan_and_resumes_from_exclusive_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let media = Media::new(3);
    media.pause_after.store(1, Ordering::SeqCst);
    let local = Worker::new("local", &[]);
    let runner = JobRunner::new(media.clone(), vec![local.clone()]);
    interrupt(&runner, &cfg, |e| {
        matches!(e, JobEvent::ChunkCompleted { .. })
    })
    .await;
    assert_eq!(local.ids(), [0]);
    run(&runner, &cfg).await.unwrap();
    assert_eq!(*media.scans.lock().unwrap(), [None, Some(24)]);
    assert_eq!(local.ids(), [0, 1, 2]);
    assert_eq!(media.stages.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read(&cfg.output_path).unwrap(), b"012");
}

#[tokio::test]
async fn abrupt_client_loss_after_completion_reuses_chunks_between_manifest_flushes() {
    use std::io::Write;

    for scanning in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let media = Media::new(3);
        if scanning {
            media.pause_after.store(2, Ordering::SeqCst);
        }
        // Chunk 1 finishes before chunk 0. Replay must recover both plans, but
        // credit only the verified file for chunk 1.
        let worker = Worker::with_version(
            "remote",
            "1",
            2,
            &[Outcome::Hang, Outcome::Success, Outcome::Hang],
        );
        let runner = JobRunner::new(media.clone(), vec![worker.clone()]);
        let completed = Arc::new(tokio::sync::Notify::new());
        let wake = completed.clone();
        let emit = Arc::new(move |event| {
            if matches!(event, JobEvent::ChunkCompleted { .. }) {
                wake.notify_one();
            }
        });
        // Drop the future without cancellation or the dispatcher's shutdown flush.
        tokio::select! {
            () = completed.notified() => {}
            result = runner.run(cfg.clone(), emit, CancellationToken::new()) => panic!("{result:?}"),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("no completion"),
        }
        let dir = job_dir(&cfg);
        let journal = dir.join("chunks/commits.jsonl");
        // A torn next entry must leave the preceding commit intact.
        fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap()
            .write_all(b"{\"chunk_id\":1")
            .unwrap();
        worker.outcomes.lock().unwrap().clear();
        let already_issued = worker.ids().len();
        run(&runner, &cfg).await.unwrap();
        let mut resumed = worker.ids()[already_issued..].to_vec();
        resumed.sort_unstable();
        assert_eq!(resumed, [0, 2]);
        if scanning {
            assert_eq!(*media.scans.lock().unwrap(), [None, Some(48)]);
        }
        assert!(!journal.exists());
        assert_eq!(fs::read(&cfg.output_path).unwrap(), b"012");
    }
}

#[tokio::test]
async fn replay_is_idempotent_checks_files_and_rejects_conflicting_plans() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    let worker = Worker::new("remote", &[]);
    let runner = JobRunner::new(Media::new(2), vec![worker.clone()]);
    run(&runner, &cfg).await.unwrap();
    let dir = job_dir(&cfg);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let mut record = saved["chunks"][0].clone();
    let journal = dir.join("chunks/commits.jsonl");
    // Simulate a crash between publishing the snapshot and removing the old log.
    fs::write(&journal, format!("{record}\n")).unwrap();
    run(&runner, &cfg).await.unwrap();
    assert_eq!(worker.ids(), [0, 1]);
    assert!(!journal.exists());
    fs::write(&journal, format!("{record}\n")).unwrap();
    fs::write(dir.join("chunks/0.mkv"), b"bad").unwrap();
    run(&runner, &cfg).await.unwrap();
    assert_eq!(worker.ids(), [0, 1, 0]);
    record["plan"]["start_frame"] = 1.into();
    fs::write(&journal, format!("{record}\n")).unwrap();
    assert!(matches!(
        run(&runner, &cfg).await,
        Err(DomainError::InvalidInput(_))
    ));
    cfg.resume_policy = ResumePolicy::Fresh;
    run(&runner, &cfg).await.unwrap();
    assert_eq!(worker.ids(), [0, 1, 0, 0, 1]);
}

#[tokio::test]
async fn complete_scan_skips_commits_cleans_cancelled_upload_and_repairs_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let media = Media::new(3);
    let worker = Worker::new("remote", &[Outcome::Success, Outcome::Hang]);
    let runner = JobRunner::new(media.clone(), vec![worker.clone()]);
    interrupt(&runner, &cfg, |e| {
        matches!(e, JobEvent::ChunkProgress { .. })
    })
    .await;
    run(&runner, &cfg).await.unwrap();
    assert_eq!(worker.ids(), [0, 1, 1, 2]);
    fs::write(job_dir(&cfg).join("chunks/1.mkv"), b"x").unwrap();
    run(&runner, &cfg).await.unwrap();
    assert_eq!(worker.ids(), [0, 1, 1, 2, 1]);
    assert_eq!(*media.scans.lock().unwrap(), [None]);
    assert_eq!(fs::read(&cfg.output_path).unwrap(), b"012");
}

#[tokio::test]
async fn resume_settings_diff_override_fresh_and_cohort_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    let media = Media::new(1);
    let old = Worker::new("old", &[]);
    let runner = JobRunner::new(media.clone(), vec![old.clone()]);
    run(&runner, &cfg).await.unwrap();
    cfg.spec.rate_control = RateControl::CrfTenths(240);
    let mismatch = run(&runner, &cfg).await.unwrap_err();
    assert_eq!(mismatch.exit_code(), 5);
    let DomainError::ResumeSpecMismatch { diffs } = mismatch else {
        panic!()
    };
    assert_eq!(diffs[0].to_string(), "crf: 28 -> 24");
    cfg.resume_policy = ResumePolicy::UseManifestSpec;
    fs::remove_file(job_dir(&cfg).join("chunks/0.mkv")).unwrap();
    run(&runner, &cfg).await.unwrap();
    assert_eq!(
        old.attempts.lock().unwrap()[1].1,
        RateControl::CrfTenths(280)
    );
    let new = Worker::with_version("new", "2", 1, &[]);
    let changed = JobRunner::new(media, vec![new.clone()]);
    assert_eq!(run(&changed, &cfg).await.unwrap_err().exit_code(), 3);
    cfg.resume_policy = ResumePolicy::Fresh;
    let guard = ManifestStore::try_lock(&job_dir(&cfg)).unwrap();
    assert!(matches!(run(&changed, &cfg).await, Err(DomainError::Io(_))));
    drop(guard);
    run(&changed, &cfg).await.unwrap();
    assert_eq!(
        new.attempts.lock().unwrap()[0].1,
        RateControl::CrfTenths(240)
    );
}

#[tokio::test]
async fn idle_peer_receives_retry_after_scan_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let a = Worker::new("a", &[Outcome::Transient]);
    let b = Worker::new("b", &[]);
    let runner = JobRunner::new(Media::new(1), vec![b.clone(), a.clone()]);
    run(&runner, &cfg).await.unwrap();
    assert_eq!(a.ids(), [0]);
    assert_eq!(b.ids(), [0]);
}

#[tokio::test]
async fn lost_peer_while_other_slot_is_occupied_does_not_consume_chunk_retries() {
    for fault in [Outcome::Transient, Outcome::Busy] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = config(tmp.path());
        cfg.max_chunk_retries = 2;
        let lost = Worker::new("a", &[fault, Outcome::Transient]);
        lost.failed_reprobes.store(u32::MAX, Ordering::SeqCst);
        let survivor = Worker::new("b", &[Outcome::Slow]);
        let media = Media::new(2);
        let runner = JobRunner::new(media.clone(), vec![lost.clone(), survivor.clone()]);
        run(&runner, &cfg).await.unwrap();
        assert_eq!(lost.ids(), [0]);
        assert!(lost.probes.load(Ordering::SeqCst) > 1);
        assert_eq!(survivor.ids(), [1, 0]);
        assert_eq!(media.stages.load(Ordering::SeqCst), 3);
        assert_eq!(fs::read(&cfg.output_path).unwrap(), b"01");
    }
}

#[tokio::test]
async fn transient_probe_failure_recovers_without_an_extra_upload() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let worker = Worker::new("remote", &[Outcome::Transient]);
    worker.failed_reprobes.store(1, Ordering::SeqCst);
    let runner = JobRunner::new(Media::new(1), vec![worker.clone()]);
    run(&runner, &cfg).await.unwrap();
    assert_eq!(worker.ids(), [0, 0]);
    assert_eq!(worker.probes.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn simultaneous_stream_failures_share_a_single_reprobe() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let worker = Worker::with_version("remote", "1", 3, &[Outcome::Transient; 3]);
    let runner = JobRunner::new(Media::new(3), vec![worker.clone()]);
    run(&runner, &cfg).await.unwrap();
    let mut ids = worker.ids();
    ids.sort_unstable();
    assert_eq!(ids, [0, 0, 1, 1, 2, 2]);
    assert_eq!(worker.probes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cancellation_during_backoff_and_changed_encoder_never_trigger_reuploads() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let worker = Worker::new("remote", &[Outcome::Transient; 2]);
    let runner = JobRunner::new(Media::new(1), vec![worker.clone()]);
    interrupt(&runner, &cfg, |event| {
        matches!(
            event,
            JobEvent::WorkerUnavailable {
                retry_in_ms: Some(_),
                ..
            }
        )
    })
    .await;
    assert_eq!(worker.probes.load(Ordering::SeqCst), 1);
    assert_eq!(worker.ids(), [0]);
    worker.probes.store(0, Ordering::SeqCst);
    worker.changed_encoder.store(true, Ordering::SeqCst);
    assert!(matches!(
        run(&runner, &cfg).await,
        Err(DomainError::IncompatibleCohort(_))
    ));
    assert_eq!(worker.probes.load(Ordering::SeqCst), 2);
    assert_eq!(worker.ids(), [0, 0]);
    assert!(!cfg.output_path.exists());
}

#[tokio::test]
async fn healthy_probe_alone_does_not_send_a_failed_upload_back_to_the_same_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.max_chunk_retries = 2;
    let broken = Worker::new("a", &[Outcome::Transient; 2]);
    let healthy = Worker::new("b", &[Outcome::Slow]);
    let runner = JobRunner::new(Media::new(2), vec![broken.clone(), healthy.clone()]);
    run(&runner, &cfg).await.unwrap();
    assert_eq!(broken.ids(), [0]);
    assert_eq!(healthy.ids(), [1, 0]);
}

#[tokio::test]
async fn full_outage_stops_after_bounded_probes_and_preserves_completed_work() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let worker = Worker::new("remote", &[Outcome::Success, Outcome::Transient]);
    worker.failed_reprobes.store(u32::MAX, Ordering::SeqCst);
    let runner = JobRunner::new(Media::new(4), vec![worker.clone()]);
    assert!(matches!(
        run(&runner, &cfg).await,
        Err(DomainError::Transport(_))
    ));
    assert_eq!(worker.ids(), [0, 1]);
    assert_eq!(
        worker.probes.load(Ordering::SeqCst),
        1 + cfg.max_chunk_retries
    );
    assert!(!cfg.output_path.exists());
    worker.failed_reprobes.store(0, Ordering::SeqCst);
    run(&runner, &cfg).await.unwrap();
    assert_eq!(worker.ids(), [0, 1, 1, 2, 3]);
    assert_eq!(fs::read(&cfg.output_path).unwrap(), b"0123");
}

#[tokio::test]
async fn saturation_polls_before_restaging_without_consuming_an_attempt() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.max_chunk_retries = 1;
    let remote = Worker::new("remote", &[Outcome::Busy]);
    remote.busy_on_second_probe.store(true, Ordering::SeqCst);
    let media = Media::new(1);
    let runner = JobRunner::new(media.clone(), vec![remote.clone()]);
    let before = std::time::Instant::now();
    run(&runner, &cfg).await.unwrap();
    assert!(before.elapsed() >= Duration::from_millis(374));
    assert_eq!(remote.ids(), [0, 0]);
    assert_eq!(remote.probes.load(Ordering::SeqCst), 3);
    assert_eq!(media.stages.load(Ordering::SeqCst), 2);
    assert_eq!(fs::read_dir(job_dir(&cfg).join("logs")).unwrap().count(), 0);
}

#[tokio::test]
async fn deterministic_failure_aborts_after_two_and_logs_outside_manifest() {
    for count in [1, 2] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let a = Worker::new("a", &[Outcome::Deterministic; 3]);
        let b = Worker::new("b", &[Outcome::Deterministic; 3]);
        let mut pool: Vec<Arc<dyn ChunkExecutor>> = vec![a.clone()];
        if count == 2 {
            pool.push(b.clone());
        }
        let runner = JobRunner::new(Media::new(1), pool);
        assert!(run(&runner, &cfg).await.unwrap_err().is_deterministic());
        assert_eq!(a.ids().len(), 3 - count);
        assert_eq!(b.ids().len(), count - 1);
        let dir = job_dir(&cfg);
        assert!(
            !fs::read_to_string(dir.join("manifest.json"))
                .unwrap()
                .contains("diagnostic")
        );
        let logs: Vec<_> = fs::read_dir(dir.join("logs")).unwrap().collect();
        assert_eq!(logs.len(), 2);
        for entry in logs {
            assert!(
                fs::read_to_string(entry.unwrap().path())
                    .unwrap()
                    .contains("encoder diagnostic")
            );
        }
    }
}

#[tokio::test]
async fn transient_errors_are_bounded_and_unverified_parts_never_commit() {
    for outcome in [Outcome::Transient, Outcome::BadHash, Outcome::Success] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let media = Media::new(1);
        media
            .reject
            .store(matches!(outcome, Outcome::Success), Ordering::SeqCst);
        let remote = Worker::new("remote", &[outcome; 4]);
        let runner = JobRunner::new(media, vec![remote.clone()]);
        assert!(run(&runner, &cfg).await.unwrap_err().is_retryable());
        assert_eq!(remote.ids().len(), 3);
        assert!(!job_dir(&cfg).join("chunks/0.mkv").exists());
        assert!(!cfg.output_path.exists());
    }
}

#[tokio::test]
async fn local_policy_anchors_or_excludes_and_auto_prefers_remote_capacity() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    let local = Worker::new("local", &[]);
    let small = Worker::with_version("small", "3", 1, &[]);
    let large = Worker::with_version("large", "2", 2, &[]);
    let runner = JobRunner::new(
        Media::new(2),
        vec![local.clone(), small.clone(), large.clone()],
    );
    run(&runner, &cfg).await.unwrap();
    assert_eq!(large.ids().len(), 2);
    assert!(local.ids().is_empty() && small.ids().is_empty());
    cfg.resume_policy = ResumePolicy::Fresh;
    cfg.local_mode = LocalMode::On;
    run(&runner, &cfg).await.unwrap();
    assert_eq!(local.ids(), [0, 1]);
    cfg.local_mode = LocalMode::Off;
    let local_only = JobRunner::new(Media::new(1), vec![local]);
    assert_eq!(run(&local_only, &cfg).await.unwrap_err().exit_code(), 3);
}

#[tokio::test]
async fn only_never_probes_peers_and_auto_skips_fully_busy_encoder_groups() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let local = Worker::new("local", &[]);
    let ready = Worker::new("ready", &[]);
    let busy = Worker::with_version("busy", "2", 8, &[]);
    let runner = JobRunner::new(Media::new(1), vec![local, busy.clone(), ready.clone()]);
    let selected = runner
        .inspect_pool(&cfg.spec, LocalMode::Only, Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].capabilities.worker_id, "local");
    assert_eq!(busy.probes.load(Ordering::SeqCst), 0);
    assert_eq!(ready.probes.load(Ordering::SeqCst), 0);
    busy.probes.store(1, Ordering::SeqCst);
    busy.busy_on_second_probe.store(true, Ordering::SeqCst);
    let selected = runner
        .inspect_pool(&cfg.spec, LocalMode::Auto, Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].capabilities.worker_id, "ready");
}

#[tokio::test]
async fn real_local_ffmpeg_pipeline_remuxes_and_reuses_committed_video() {
    use ferris_swarm_media::FfmpegMediaPipeline;
    use ferris_swarm_worker::{LocalChunkExecutor, WorkerConfig, WorkerEngine};
    if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    assert!(
        std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=24:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "24",
                "-c:a",
                "aac",
            ])
            .arg(&cfg.source_path)
            .status()
            .unwrap()
            .success()
    );
    let engine = WorkerEngine::initialize(WorkerConfig::default_for_temp(
        "local".into(),
        tmp.path().join("worker"),
    ))
    .await
    .unwrap();
    let media = Arc::new(FfmpegMediaPipeline::default());
    let runner = JobRunner::new(
        media.clone(),
        vec![Arc::new(LocalChunkExecutor::new(Arc::new(engine)))],
    );
    run(&runner, &cfg).await.unwrap();
    fs::remove_file(&cfg.output_path).unwrap();
    runner
        .run(
            cfg.clone(),
            Arc::new(|e| {
                assert!(!matches!(
                    e,
                    JobEvent::ChunkDispatched { .. } | JobEvent::ScanProgress { .. }
                ));
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let output = media.probe_source(&cfg.output_path).await.unwrap();
    assert_eq!(output.total_frames, 48);
    assert!(output.has_audio);
}

#[test]
fn job_key_tracks_the_output_and_all_three_source_samples() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let mut data = vec![0; 512 * 1024];
    fs::write(&cfg.source_path, &data).unwrap();
    let original = job_dir(&cfg);
    let mut alias = cfg.clone();
    alias.output_path = tmp.path().join("./out.mkv");
    assert_eq!(job_dir(&alias), original);
    alias.output_path = tmp.path().join("other.mkv");
    assert_ne!(job_dir(&alias), original);
    for i in [0, data.len() / 2, data.len() - 1] {
        data[i] = 1;
        fs::write(&cfg.source_path, &data).unwrap();
        assert_ne!(job_dir(&cfg), original);
        data[i] = 0;
    }
    assert!(compute_job_key(&cfg.source_path, &cfg.source_path).is_err());
}

#[tokio::test]
async fn inconsistent_resume_boundaries_are_rejected_before_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let worker = Worker::new("local", &[]);
    let runner = JobRunner::new(Media::new(2), vec![worker.clone()]);
    run(&runner, &cfg).await.unwrap();
    let path = job_dir(&cfg).join("manifest.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["chunks"][1]["plan"]["trim_start_pts_us"] = 999_999.into();
    fs::write(path, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert!(matches!(
        run(&runner, &cfg).await,
        Err(DomainError::InvalidInput(_))
    ));
    assert_eq!(worker.probes.load(Ordering::SeqCst), 1);
}
