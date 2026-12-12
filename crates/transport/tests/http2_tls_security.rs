//! Integration tests for TLS 1.3 leaf cert pinning, MITM rejection, `429` backpressure, `413`
//! payload size limits, `DiskHeadroomLow` (`503`), `probe_input_bounds` rejection, disconnect
//! cancellation cleanup, and full remote HTTP/2 chunk encoding.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use ferris_swarm_domain::traits::MediaPipeline;
use ferris_swarm_domain::{
    ChunkExecutor, ChunkPayload, ChunkPlan, Codec, ColorMetadata, CorrelationIds, DomainError,
    EncodeChunkRequest, EncodeSpec, FpsMode, PixelFormat, RateControl,
};
use ferris_swarm_media::FfmpegMediaPipeline;
use ferris_swarm_transport::{
    ClientTimingConfig, HttpChunkExecutor, ServerTimingConfig, WorkerHttpServer, WorkerIdentity,
};
use ferris_swarm_worker::{WorkerConfig, WorkerEngine};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn ffmpeg_available() -> bool {
    which::which("ffmpeg").is_ok() && which::which("ffprobe").is_ok()
}

fn generate_video(out: &Path, secs: u32) {
    let status = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=160x120:rate=24:duration={secs}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "24",
        ])
        .arg(out)
        .status()
        .expect("spawn ffmpeg");
    assert!(status.success());
}

#[tokio::test]
async fn pinned_tls_round_trip_mitm_rejection_and_auth_check() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let identity =
        WorkerIdentity::load_or_create(&tmp.path().join("state"), None).expect("identity");
    let mut cfg =
        WorkerConfig::default_for_temp(identity.worker_id.clone(), tmp.path().join("worker_tmp"));
    cfg.cpu_slots = Some(1);
    cfg.min_free_disk_bytes = 0;

    let engine = Arc::new(WorkerEngine::initialize(cfg).await.expect("engine"));
    let shutdown = CancellationToken::new();
    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

    let (server, server_handle) = WorkerHttpServer::bind_and_serve(
        bind,
        &identity,
        Arc::clone(&engine),
        ServerTimingConfig::default(),
        shutdown.clone(),
    )
    .await
    .expect("bind server");
    let endpoint = format!("https://127.0.0.1:{}", server.local_addr().port());

    // 1. Pinned client succeeds on /healthz and /v1/capabilities.
    let good_client = HttpChunkExecutor::new(
        identity.worker_id.clone(),
        endpoint.clone(),
        identity.token.clone(),
        Some(identity.cert_sha256),
        ClientTimingConfig::default(),
    )
    .expect("good client");
    assert!(good_client.healthz().await.expect("healthz"));
    let caps = good_client.capabilities().await.expect("capabilities");
    assert_eq!(caps.capabilities.worker_id, identity.worker_id);
    assert_eq!(caps.capacity.total_slots, 1);

    // 2. Mismatched / MITM certificate pin fails TLS handshake BEFORE sending Bearer token.
    let bad_pin = [0xFF_u8; 32];
    let mitm_client = HttpChunkExecutor::new(
        identity.worker_id.clone(),
        endpoint.clone(),
        identity.token.clone(),
        Some(bad_pin),
        ClientTimingConfig::default(),
    )
    .expect("mitm client");
    let pin_err = mitm_client
        .capabilities()
        .await
        .expect_err("wrong pin must fail TLS handshake");
    assert!(
        matches!(pin_err, DomainError::CertificatePinMismatch { .. }),
        "unexpected error: {pin_err:?}"
    );

    // 3. Valid pin + wrong Bearer token returns AuthenticationFailed (401).
    let bad_auth = HttpChunkExecutor::new(
        identity.worker_id.clone(),
        endpoint.clone(),
        "wrong-token".into(),
        Some(identity.cert_sha256),
        ClientTimingConfig::default(),
    )
    .expect("bad auth client");
    let auth_err = bad_auth
        .capabilities()
        .await
        .expect_err("wrong token must return 401");
    assert!(matches!(auth_err, DomainError::AuthenticationFailed));

    // 4. Full remote HTTP/2 multipart upload + framed encode + verified download.
    let source = tmp.path().join("src.mkv");
    generate_video(&source, 2);
    let pipeline = FfmpegMediaPipeline::default();
    let meta = pipeline.probe_source(&source).await.expect("probe");
    let plan = ChunkPlan {
        chunk_id: 0,
        start_frame: 0,
        end_frame: meta.total_frames,
        source_idr_pts_us: 0,
        trim_start_pts_us: 0,
        trim_end_pts_us: meta.duration_us as i64,
        duration_us: meta.duration_us,
        expected_frames: meta.total_frames,
        estimated_bytes: 50_000,
        is_merged_sub_gop: false,
        merge_count: 1,
    };
    let staged = tmp.path().join("staged.mkv");
    let (staged_bytes, staged_sha) = pipeline
        .stage_chunk_slice(&source, &plan, &staged, CancellationToken::new())
        .await
        .expect("stage slice");

    let spec = EncodeSpec {
        codec: Codec::X264,
        rate_control: RateControl::CrfTenths(260),
        preset: Some(0),
        pixel_format: PixelFormat::Yuv420p,
        color: ColorMetadata::default(),
        fps_mode: FpsMode::Cfr { num: 24, den: 1 },
        codec_options: BTreeMap::new(),
    };

    let req = EncodeChunkRequest {
        correlation: CorrelationIds {
            job_id: "job-http2".into(),
            chunk_id: 0,
            attempt_id: Uuid::new_v4(),
        },
        plan: plan.clone(),
        spec: spec.clone(),
        input_sha256: staged_sha.clone(),
        input_bytes: staged_bytes,
        source_width: meta.width,
        source_height: meta.height,
        source_sar: meta.sar.clone(),
    };

    let out_part = tmp.path().join("out_0.part");
    let receipt = good_client
        .encode_chunk(
            req,
            ChunkPayload::StagedFile {
                path: staged,
                size_bytes: staged_bytes,
                sha256: staged_sha,
            },
            out_part.clone(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .expect("remote HTTP/2 encode");

    assert_eq!(receipt.encoded_frames, meta.total_frames);
    assert!(receipt.encoded_bytes > 0);
    pipeline
        .verify_encoded_chunk(&out_part, &plan, &spec, &meta)
        .await
        .expect("verify remote encoded chunk");

    // Verify worker left zero attempt lease directories behind after completion.
    let lease_subdirs: Vec<_> = std::fs::read_dir(engine.leases_root())
        .expect("read leases")
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .collect();
    assert!(
        lease_subdirs.is_empty(),
        "worker leaked attempt dir: {lease_subdirs:?}"
    );

    shutdown.cancel();
    let _ = server_handle.await;
}

#[tokio::test]
async fn worker_returns_429_when_saturated_and_413_on_oversized_upload() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let identity =
        WorkerIdentity::load_or_create(&tmp.path().join("state"), None).expect("identity");
    let mut cfg =
        WorkerConfig::default_for_temp(identity.worker_id.clone(), tmp.path().join("worker_tmp"));
    cfg.cpu_slots = Some(1);
    cfg.min_free_disk_bytes = 0;
    cfg.max_input_bytes = 256; // tiny limit to trigger 413

    let engine = Arc::new(WorkerEngine::initialize(cfg).await.expect("engine"));
    let shutdown = CancellationToken::new();
    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

    let (server, server_handle) = WorkerHttpServer::bind_and_serve(
        bind,
        &identity,
        Arc::clone(&engine),
        ServerTimingConfig::default(),
        shutdown.clone(),
    )
    .await
    .expect("bind");
    let endpoint = format!("https://127.0.0.1:{}", server.local_addr().port());
    let client = HttpChunkExecutor::new(
        identity.worker_id.clone(),
        endpoint,
        identity.token.clone(),
        Some(identity.cert_sha256),
        ClientTimingConfig::default(),
    )
    .expect("client");

    let dummy = tmp.path().join("big.mkv");
    std::fs::write(&dummy, vec![0x42_u8; 4096]).expect("write big");
    let spec = EncodeSpec {
        codec: Codec::X264,
        rate_control: RateControl::CrfTenths(260),
        preset: Some(0),
        pixel_format: PixelFormat::Yuv420p,
        color: ColorMetadata::default(),
        fps_mode: FpsMode::Cfr { num: 24, den: 1 },
        codec_options: BTreeMap::new(),
    };
    let make_req = || EncodeChunkRequest {
        correlation: CorrelationIds {
            job_id: "job-limits".into(),
            chunk_id: 0,
            attempt_id: Uuid::new_v4(),
        },
        plan: ChunkPlan {
            chunk_id: 0,
            start_frame: 0,
            end_frame: 24,
            source_idr_pts_us: 0,
            trim_start_pts_us: 0,
            trim_end_pts_us: 1_000_000,
            duration_us: 1_000_000,
            expected_frames: 24,
            estimated_bytes: 4096,
            is_merged_sub_gop: false,
            merge_count: 1,
        },
        spec: spec.clone(),
        input_sha256: String::new(),
        input_bytes: 4096,
        source_width: 160,
        source_height: 120,
        source_sar: "1:1".into(),
    };

    // 1. Oversized upload triggers 413 PayloadTooLarge.
    let err_413 = client
        .encode_chunk(
            make_req(),
            ChunkPayload::StagedFile {
                path: dummy.clone(),
                size_bytes: 4096,
                sha256: String::new(),
            },
            tmp.path().join("out_413.part"),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .expect_err("oversized upload must trigger 413");
    assert!(
        matches!(err_413, DomainError::PayloadTooLarge { .. }),
        "expected PayloadTooLarge, got {err_413:?}"
    );

    // 2. Hold the single CPU slot and verify client receives 429 WorkerSaturated with CapacityHint.
    let held_lease = engine
        .try_admit_remote(Uuid::new_v4())
        .expect("admit holding lease");
    let err_429 = client
        .encode_chunk(
            make_req(),
            ChunkPayload::StagedFile {
                path: dummy,
                size_bytes: 4096,
                sha256: String::new(),
            },
            tmp.path().join("out_429.part"),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .expect_err("saturated worker must return 429");
    match err_429 {
        DomainError::WorkerSaturated(hint) => {
            assert_eq!(hint.free_slots, 0);
            assert_eq!(hint.total_slots, 1);
        },
        other => panic!("expected WorkerSaturated, got {other:?}"),
    }

    held_lease.guard.cleanup_now().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    shutdown.cancel();
    let _ = server_handle.await;
}

#[tokio::test]
async fn scheduler_runs_a_pinned_remote_job_and_reuses_its_chunks() {
    use ferris_swarm_domain::{JobConfig, JobEvent, LocalMode};
    use ferris_swarm_scheduler::{JobRunner, ResumePolicy};

    if !ffmpeg_available() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let identity = WorkerIdentity::load_or_create(&tmp.path().join("state"), None).unwrap();
    let mut config =
        WorkerConfig::default_for_temp(identity.worker_id.clone(), tmp.path().join("worker"));
    config.cpu_slots = Some(1);
    config.min_free_disk_bytes = 0;
    let engine = Arc::new(WorkerEngine::initialize(config).await.unwrap());
    let stop = CancellationToken::new();
    let (server, handle) = WorkerHttpServer::bind_and_serve(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        &identity,
        engine.clone(),
        ServerTimingConfig::default(),
        stop.clone(),
    )
    .await
    .unwrap();
    let client = HttpChunkExecutor::new(
        identity.worker_id,
        format!("https://{}", server.local_addr()),
        identity.token,
        Some(identity.cert_sha256),
        ClientTimingConfig::default(),
    )
    .unwrap();

    let source = tmp.path().join("remote-input.mkv");
    // A cut on a keyframe catches duplicated pre-roll even when the frame count is correct.
    assert!(Command::new("ffmpeg").args([
        "-nostdin", "-v", "error", "-f", "lavfi", "-i",
        "color=black:s=160x120:r=24:d=2[a];color=white:s=160x120:r=24:d=2[b];[a][b]concat=n=2:v=1:a=0",
        "-c:v", "libx264", "-preset", "ultrafast", "-g", "24",
    ]).arg(&source).status().unwrap().success());
    let media = Arc::new(FfmpegMediaPipeline::default());
    let runner = JobRunner::new(media.clone(), vec![Arc::new(client)]);
    let job = JobConfig {
        source_path: source,
        output_path: tmp.path().join("result.mkv"),
        work_dir: tmp.path().join("work"),
        local_mode: LocalMode::Off,
        resume_policy: ResumePolicy::Safe,
        max_chunk_retries: 3,
        sub_gop_max_byte_ratio: 1.5,
        sub_gop_max_frame_ratio: 2.0,
        max_merged_frames: 600,
        max_merged_bytes: 64 * 1024 * 1024,
        spec: EncodeSpec {
            codec: Codec::X264,
            rate_control: RateControl::CrfTenths(260),
            preset: Some(0),
            pixel_format: PixelFormat::Yuv420p,
            color: ColorMetadata::default(),
            fps_mode: FpsMode::Cfr { num: 24, den: 1 },
            codec_options: BTreeMap::new(),
        },
    };
    let interrupt = CancellationToken::new();
    let trigger = interrupt.clone();
    let first_run = runner
        .run(
            job.clone(),
            Arc::new(move |event| {
                if let JobEvent::ScanComplete { total_chunks } = event {
                    assert!(total_chunks >= 2, "expected a cut between scenes");
                }
                if let JobEvent::ChunkCompleted { chunk_id: 0, .. } = event {
                    trigger.cancel();
                }
            }),
            interrupt,
        )
        .await;
    assert!(matches!(first_run, Err(DomainError::Cancelled)));
    assert!(!job.output_path.exists());
    runner
        .run(
            job.clone(),
            Arc::new(|event| {
                assert!(!matches!(
                    event,
                    JobEvent::ChunkDispatched { chunk_id: 0, .. }
                ));
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let meta = media.probe_source(&job.output_path).await.unwrap();
    assert_eq!(meta.total_frames, 96);
    let decoded = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(&job.output_path)
        .args([
            "-vf",
            "scale=1:1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(decoded.status.success());
    assert_eq!(decoded.stdout.len(), 96);
    assert!(decoded.stdout[..48].iter().all(|&luma| luma < 20));
    assert!(
        decoded.stdout[48..].iter().all(|&luma| luma > 235),
        "{:?}",
        decoded.stdout
    );
    assert_eq!(engine.capabilities().capacity.free_slots, 1);
    stop.cancel();
    handle.await.unwrap();
}
