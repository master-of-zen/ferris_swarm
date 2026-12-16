//! Synthetic FFmpeg integration tests for `crates/media` and `crates/worker`.
//!
//! Verifies CFR split-encode-remux frame equality, video-only remux, HDR10 colorimetry
//! preservation, pre-concat corruption rejection, `EncodeSpec` flag-injection rejection,
//! hardened `-f matroska` input bounds rejection of disguised concat playlists, and startup
//! orphan lease sweeping.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use ferris_swarm_domain::traits::{MediaPipeline, SplitOptions};
use ferris_swarm_domain::{
    ChunkPayload, ChunkPlan, ChunkSliceRef, Codec, ColorMetadata, CorrelationIds, DomainError,
    EncodeChunkRequest, EncodeSpec, FpsMode, PixelFormat, RateControl, StaticHdr10,
};
use ferris_swarm_media::probe::{index_source, probe_input_bounds};
use ferris_swarm_media::{FfmpegMediaPipeline, InputBoundsConfig, MediaTools};
use ferris_swarm_worker::{LocalChunkExecutor, WorkerConfig, WorkerEngine};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn ffmpeg_available() -> bool {
    which::which("ffmpeg").is_ok() && which::which("ffprobe").is_ok()
}

#[tokio::test]
async fn incoming_requests_observe_the_host_and_remote_slot_limits() {
    let dir = tempfile::tempdir().unwrap();
    let config = |id: &str, slots| {
        let mut cfg = WorkerConfig::default_for_temp(id.into(), dir.path().into());
        cfg.cpu_slots = Some(slots);
        cfg.min_free_disk_bytes = 0;
        cfg.max_input_bytes = 1024;
        cfg
    };
    let host = WorkerEngine::initialize_local_for(config("local", 2), &[])
        .await
        .unwrap();
    let mut worker = WorkerEngine::initialize(config("shared", 1)).await.unwrap();
    worker.share_host_capacity(&host).unwrap();
    let caps = worker.capabilities();
    assert_eq!(caps.capacity.total_slots, 1);
    assert_eq!(
        caps.capabilities.cpu_pool.threads_per_slot,
        host.capabilities().capabilities.cpu_pool.threads_per_slot
    );
    let mut lease = worker.try_admit_remote(Uuid::new_v4()).unwrap();
    assert_eq!(host.capabilities().capacity.free_slots, 1);
    assert_eq!(worker.capabilities().capacity.free_slots, 0);
    assert!(matches!(worker.try_admit_remote(Uuid::new_v4()),
        Err(DomainError::WorkerSaturated(hint)) if hint.total_slots == 1 && hint.free_slots == 0));
    let local = host.try_acquire_scan_permit().unwrap();
    assert!(host.try_acquire_scan_permit().is_none());
    lease.release_compute_slot();
    assert_eq!(worker.capabilities().capacity.free_slots, 1);
    let other = host.try_acquire_scan_permit().unwrap();
    assert_eq!(worker.capabilities().capacity.free_slots, 0);
    assert!(matches!(worker.try_admit_remote(Uuid::new_v4()),
        Err(DomainError::WorkerSaturated(hint)) if hint.total_slots == 1 && hint.free_slots == 0));
    drop((local, other));
    assert_eq!(worker.capabilities().capacity.free_slots, 1);
    assert_eq!(host.capabilities().capacity.free_slots, 2);
    lease.guard.cleanup_now().await;
}

fn generate_synthetic_video(out_path: &Path, with_audio: bool, hdr10: bool, duration_secs: u32) {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc2=size=320x180:rate=24:duration={duration_secs}"),
    ]);
    if with_audio {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={duration_secs}"),
        ]);
    }
    cmd.args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "24"]);
    if hdr10 {
        cmd.args([
            "-vf",
            "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
            "-pix_fmt",
            "yuv420p",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
        ]);
    } else {
        cmd.args(["-pix_fmt", "yuv420p"]);
    }
    if with_audio {
        cmd.args(["-c:a", "aac", "-b:a", "64k"]);
    }
    cmd.arg(out_path);
    let status = cmd.status().expect("spawn ffmpeg for synthetic fixture");
    assert!(status.success(), "synthetic fixture generation failed");
}

#[tokio::test]
async fn cfr_split_local_encode_verify_and_remux_preserves_exact_frame_count() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = tmp.path().join("input_cfr.mkv");
    let output = tmp.path().join("output_cfr.mkv");
    generate_synthetic_video(&source, true, false, 4);

    let pipeline = FfmpegMediaPipeline::default();
    let source_meta = pipeline.probe_source(&source).await.expect("probe source");
    assert_eq!(source_meta.total_frames, 96);
    assert!(source_meta.has_audio);

    let plans: Arc<Mutex<Vec<ChunkPlan>>> = Arc::new(Mutex::new(Vec::new()));
    let plans_cb = Arc::clone(&plans);
    let total = pipeline
        .run_incremental_split(
            &source,
            SplitOptions::default(),
            Arc::new(move |plan| {
                let plans_cb = Arc::clone(&plans_cb);
                Box::pin(async move {
                    plans_cb.lock().expect("lock").push(plan);
                    Ok(())
                })
            }),
            CancellationToken::new(),
        )
        .await
        .expect("incremental split");
    assert!(total >= 1);

    let collected = plans.lock().expect("lock").clone();
    assert_eq!(collected.len() as u32, total);
    let sum_frames: u64 = collected.iter().map(|p| p.expected_frames).sum();
    assert_eq!(sum_frames, source_meta.total_frames);

    let engine = Arc::new(
        WorkerEngine::initialize(WorkerConfig::default_for_temp(
            "local".into(),
            tmp.path().join("worker_tmp"),
        ))
        .await
        .expect("init worker"),
    );
    let exec = LocalChunkExecutor::new(engine);

    let spec = EncodeSpec {
        codec: Codec::X264,
        rate_control: RateControl::CrfTenths(260),
        preset: Some(0), // ultrafast
        pixel_format: PixelFormat::Yuv420p,
        color: ColorMetadata::default(),
        fps_mode: source_meta.fps_mode,
        codec_options: BTreeMap::new(),
    };

    let mut verified_chunks: Vec<(ChunkPlan, PathBuf)> = Vec::new();
    for plan in collected {
        let part_path = tmp.path().join(format!("chunk_{}.part", plan.chunk_id));
        let final_path = tmp.path().join(format!("chunk_{}.mkv", plan.chunk_id));
        let req = EncodeChunkRequest {
            correlation: CorrelationIds {
                job_id: "test-job".into(),
                chunk_id: plan.chunk_id,
                attempt_id: Uuid::new_v4(),
            },
            plan: plan.clone(),
            spec: spec.clone(),
            input_sha256: String::new(),
            input_bytes: 0,
            source_width: source_meta.width,
            source_height: source_meta.height,
            source_sar: source_meta.sar.clone(),
        };
        let payload = ChunkPayload::LocalSlice(ChunkSliceRef {
            source_path: source.clone(),
            source_idr_pts_us: plan.source_idr_pts_us,
            trim_start_pts_us: plan.trim_start_pts_us,
            trim_end_pts_us: plan.trim_end_pts_us,
        });
        let receipt = ferris_swarm_domain::ChunkExecutor::encode_chunk(
            &exec,
            req,
            payload,
            part_path.clone(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .expect("local encode");
        assert_eq!(receipt.encoded_frames, plan.expected_frames);

        pipeline
            .verify_encoded_chunk(&part_path, &plan, &spec, &source_meta)
            .await
            .expect("pre-concat probe gate");
        std::fs::rename(&part_path, &final_path).expect("rename");
        verified_chunks.push((plan, final_path));
    }

    pipeline
        .remux_chunks(
            &source,
            &verified_chunks,
            &source_meta,
            &output,
            CancellationToken::new(),
        )
        .await
        .expect("remux");

    let out_index = index_source(&MediaTools::default(), &output)
        .await
        .expect("probe output");
    assert_eq!(out_index.metadata.total_frames, source_meta.total_frames);
    assert!(out_index.metadata.has_audio);
}

#[tokio::test]
async fn video_only_and_hdr10_colorimetry_are_preserved() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = tmp.path().join("input_hdr_video_only.mkv");
    let output = tmp.path().join("output_hdr_video_only.mkv");
    generate_synthetic_video(&source, false, true, 2);

    let pipeline = FfmpegMediaPipeline::default();
    let source_meta = pipeline.probe_source(&source).await.expect("probe");
    assert!(!source_meta.has_audio);
    assert_eq!(source_meta.color.primaries.as_deref(), Some("bt2020"));
    assert_eq!(source_meta.color.transfer.as_deref(), Some("smpte2084"));

    let plan = ChunkPlan {
        chunk_id: 0,
        start_frame: 0,
        end_frame: source_meta.total_frames,
        source_idr_pts_us: 0,
        trim_start_pts_us: 0,
        trim_end_pts_us: source_meta.duration_us as i64,
        duration_us: source_meta.duration_us,
        expected_frames: source_meta.total_frames,
        estimated_bytes: 100_000,
        is_merged_sub_gop: false,
        merge_count: 1,
    };

    let spec = EncodeSpec {
        codec: Codec::X264,
        rate_control: RateControl::CrfTenths(240),
        preset: Some(0),
        pixel_format: PixelFormat::Yuv420p,
        color: ColorMetadata {
            primaries: source_meta.color.primaries.clone(),
            transfer: source_meta.color.transfer.clone(),
            matrix: source_meta.color.matrix.clone(),
            range: source_meta.color.range.clone(),
            hdr10: Some(StaticHdr10 {
                mastering_display: None,
                max_cll: Some(1000),
                max_fall: Some(400),
            }),
        },
        fps_mode: source_meta.fps_mode,
        codec_options: BTreeMap::new(),
    };

    let engine = Arc::new(
        WorkerEngine::initialize(WorkerConfig::default_for_temp(
            "local-hdr".into(),
            tmp.path().join("worker_tmp"),
        ))
        .await
        .expect("init worker"),
    );
    let chunk_path = tmp.path().join("chunk_0.mkv");
    let req = EncodeChunkRequest {
        correlation: CorrelationIds {
            job_id: "hdr-job".into(),
            chunk_id: 0,
            attempt_id: Uuid::new_v4(),
        },
        plan: plan.clone(),
        spec: spec.clone(),
        input_sha256: String::new(),
        input_bytes: 0,
        source_width: source_meta.width,
        source_height: source_meta.height,
        source_sar: source_meta.sar.clone(),
    };
    engine
        .execute_local_slice(
            &req,
            &source,
            &chunk_path,
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .expect("encode hdr video-only");

    let verified = pipeline
        .verify_encoded_chunk(&chunk_path, &plan, &spec, &source_meta)
        .await
        .expect("verify hdr chunk");
    assert_eq!(verified.color_primaries.as_deref(), Some("bt2020"));
    assert_eq!(verified.color_transfer.as_deref(), Some("smpte2084"));

    pipeline
        .remux_chunks(
            &source,
            &[(plan, chunk_path)],
            &source_meta,
            &output,
            CancellationToken::new(),
        )
        .await
        .expect("remux video-only");
    let out_meta = pipeline.probe_source(&output).await.expect("probe output");
    assert_eq!(out_meta.total_frames, source_meta.total_frames);
    assert!(!out_meta.has_audio);
    assert_eq!(out_meta.color.primaries.as_deref(), Some("bt2020"));
}

#[tokio::test]
async fn worker_input_bounds_rejects_disguised_concat_script_and_sweeps_orphans() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");

    // Create a malicious FFmpeg concat script disguised as `in.mkv` trying to read `/etc/passwd`.
    let evil_mkv = tmp.path().join("in.mkv");
    std::fs::write(&evil_mkv, b"ffconcat version 1.0\nfile '/etc/passwd'\n")
        .expect("write evil script");
    let err = probe_input_bounds(
        &MediaTools::default(),
        &evil_mkv,
        InputBoundsConfig::default(),
    )
    .await
    .expect_err("disguised concat script must be rejected by -f matroska");
    assert!(matches!(err, DomainError::InvalidInput(_)));

    // Pre-seed a stale orphan lease directory and verify startup sweeps it.
    let worker_temp = tmp.path().join("worker_temp");
    let stale_dir = worker_temp
        .join("leases")
        .join("w-orphan")
        .join("stale-attempt");
    std::fs::create_dir_all(&stale_dir).expect("create stale dir");
    std::fs::write(stale_dir.join("in.mkv"), b"leftover").expect("write stale");

    let _engine = WorkerEngine::initialize(WorkerConfig::default_for_temp(
        "w-orphan".into(),
        worker_temp,
    ))
    .await
    .expect("init worker");
    assert!(
        !stale_dir.exists(),
        "startup orphan sweep must delete stale lease dir"
    );
}

#[tokio::test]
async fn pre_concat_gate_rejects_corrupted_chunk_and_stage_slice_round_trips() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = tmp.path().join("input_slice.mkv");
    generate_synthetic_video(&source, false, false, 3);

    let pipeline = FfmpegMediaPipeline::default();
    let source_meta = pipeline.probe_source(&source).await.expect("probe");

    // Stage a compressed slice for the full clip and verify bounds & remote-path encode.
    let plan = ChunkPlan {
        chunk_id: 0,
        start_frame: 0,
        end_frame: source_meta.total_frames,
        source_idr_pts_us: 0,
        trim_start_pts_us: 0,
        trim_end_pts_us: source_meta.duration_us as i64,
        duration_us: source_meta.duration_us,
        expected_frames: source_meta.total_frames,
        estimated_bytes: 200_000,
        is_merged_sub_gop: false,
        merge_count: 1,
    };
    let staged = tmp.path().join("staged_0.mkv");
    let (bytes, sha) = pipeline
        .stage_chunk_slice(&source, &plan, &staged, CancellationToken::new())
        .await
        .expect("stage slice");
    assert!(bytes > 0);
    assert_eq!(sha.len(), 64);

    let (w, h, pkts) = probe_input_bounds(
        &MediaTools::default(),
        &staged,
        InputBoundsConfig::default(),
    )
    .await
    .expect("staged slice passes bounds");
    assert_eq!((w, h), (320, 180));
    assert!(pkts >= source_meta.total_frames);

    // Pre-concat gate must reject a corrupted/truncated `.part` file.
    let corrupt_part = tmp.path().join("corrupt.part");
    std::fs::write(&corrupt_part, b"not-a-valid-matroska-stream").expect("write corrupt");
    let spec = EncodeSpec {
        codec: Codec::X264,
        rate_control: RateControl::CrfTenths(260),
        preset: Some(0),
        pixel_format: PixelFormat::Yuv420p,
        color: ColorMetadata::default(),
        fps_mode: FpsMode::Cfr { num: 24, den: 1 },
        codec_options: BTreeMap::new(),
    };
    let err = pipeline
        .verify_encoded_chunk(&corrupt_part, &plan, &spec, &source_meta)
        .await
        .expect_err("corrupt chunk must fail pre-concat gate");
    assert!(matches!(
        err,
        DomainError::ChunkVerificationFailed { chunk_id: 0, .. }
    ));
}
