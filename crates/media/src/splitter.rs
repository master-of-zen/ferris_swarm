//! Incremental `av-scenechange` scene splitter with GOP-window sub-GOP merging and staged `.mkv`
//! slicing.

use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use av_scenechange::av_decoders::{Decoder, DecoderError, DecoderImpl};
use av_scenechange::{DetectionOptions, SceneDetectionSpeed, new_detector};
use ferris_swarm_domain::traits::{ChunkPlanCallback, SplitOptions};
use ferris_swarm_domain::{ChunkPlan, DomainError};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::MediaTools;
use crate::ffmpeg_cmd::{capture_stderr, diagnostic, format_us_as_seconds};
use crate::probe::{SourceIndex, index_source};

/// Represents one raw scene interval `[start_frame .. end_frame)` before sub-GOP merging.
#[derive(Debug, Clone, Copy)]
struct RawScene {
    start_frame: u64,
    end_frame: u64,
}

/// Runs streaming `ffprobe` indexing followed by incremental frame-by-frame `av-scenechange`
/// scene detection, emitting merged [`ChunkPlan`]s through `on_chunk` as each GOP window closes.
pub async fn run_incremental_split(
    tools: &MediaTools,
    source: &Path,
    options: SplitOptions,
    on_chunk: ChunkPlanCallback,
    cancel: CancellationToken,
) -> Result<u32, DomainError> {
    let index = index_source(tools, source).await?;
    split_indexed(tools, source, &index, options, on_chunk, cancel).await
}

pub(crate) async fn split_indexed(
    tools: &MediaTools,
    source: &Path,
    index: &SourceIndex,
    options: SplitOptions,
    on_chunk: ChunkPlanCallback,
    cancel: CancellationToken,
) -> Result<u32, DomainError> {
    let total_frames = index.metadata.total_frames;
    if total_frames == 0 {
        return Err(DomainError::MediaProbeFailed(
            "source video contains 0 frames".into(),
        ));
    }

    // Channel receiving newly detected scene cut frame indices (excluding 0) in strictly
    // increasing order as `av-scenechange` streams through the Y4M pipe.
    let (cut_tx, mut cut_rx) = mpsc::channel::<u64>(64);
    let ffmpeg_bin = tools.ffmpeg_bin.clone();
    let source_path = source.to_path_buf();
    let cancel_bg = cancel.child_token();
    let _stop_scan = cancel_bg.clone().drop_guard();

    let scan_handle = tokio::spawn(async move {
        detect_cuts_incremental(&ffmpeg_bin, &source_path, cut_tx, cancel_bg).await
    });

    // GOP-window sub-GOP merging state.
    let mut next_chunk_id: u32 = 0;
    let mut pending_scenes: Vec<RawScene> = Vec::new();
    let mut current_scene_start: u64 = 0;

    let flush_pending = |pending: &mut Vec<RawScene>, next_id: &mut u32| -> Vec<ChunkPlan> {
        let plans = merge_gop_window(index, pending, &options, next_id);
        pending.clear();
        plans
    };

    let mut emitted_total: u32 = 0;

    while let Some(cut_frame) = cut_rx.recv().await {
        if cancel.is_cancelled() {
            return Err(DomainError::Cancelled);
        }
        if cut_frame <= current_scene_start || cut_frame >= total_frames {
            continue;
        }
        let scene = RawScene {
            start_frame: current_scene_start,
            end_frame: cut_frame,
        };
        current_scene_start = cut_frame;

        // Flush pending scenes whenever we cross into a new closed-IDR GOP or exceed caps.
        let should_flush = if let Some(first) = pending_scenes.first() {
            let first_idr = index.enclosing_closed_idr(first.start_frame).frame_index;
            let new_idr = index.enclosing_closed_idr(scene.start_frame).frame_index;
            let pending_frames = scene.end_frame - first.start_frame;
            let pending_bytes = index.range_bytes(first_idr, scene.end_frame);
            new_idr != first_idr
                || pending_frames > options.max_merged_frames
                || pending_bytes > options.max_merged_bytes
        } else {
            false
        };

        if should_flush {
            let plans = flush_pending(&mut pending_scenes, &mut next_chunk_id);
            for plan in plans {
                emitted_total += 1;
                if should_emit(&plan, options.resume_after_frame) {
                    on_chunk(plan).await?;
                }
            }
        }
        pending_scenes.push(scene);
    }

    // Join background scanner and propagate errors.
    match scan_handle.await {
        Ok(Ok(())) => {},
        Ok(Err(err)) => return Err(err),
        Err(join_err) => {
            return Err(DomainError::MediaProbeFailed(format!(
                "scene detection task panicked: {join_err}"
            )));
        },
    }

    if cancel.is_cancelled() {
        return Err(DomainError::Cancelled);
    }

    // Emit final scene up to `total_frames`.
    if current_scene_start < total_frames {
        pending_scenes.push(RawScene {
            start_frame: current_scene_start,
            end_frame: total_frames,
        });
    }

    let final_plans = flush_pending(&mut pending_scenes, &mut next_chunk_id);
    for plan in final_plans {
        emitted_total += 1;
        if should_emit(&plan, options.resume_after_frame) {
            on_chunk(plan).await?;
        }
    }

    debug!(
        total_chunks = emitted_total,
        total_frames, "incremental split complete"
    );
    Ok(emitted_total)
}

fn should_emit(plan: &ChunkPlan, resume_after_frame: Option<u64>) -> bool {
    match resume_after_frame {
        Some(done_end) => plan.end_frame > done_end,
        None => true,
    }
}

/// Merges adjacent scenes inside the same closed-IDR GOP window whenever prefix overhead exceeds
/// `sub_gop_max_byte_ratio` or `sub_gop_max_frame_ratio` (bounded by `max_merged_frames` and
/// `max_merged_bytes`).
fn merge_gop_window(
    index: &SourceIndex,
    scenes: &[RawScene],
    options: &SplitOptions,
    next_chunk_id: &mut u32,
) -> Vec<ChunkPlan> {
    if scenes.is_empty() {
        return Vec::new();
    }

    let mut groups: Vec<(u64, u64, u32)> = Vec::new();
    for scene in scenes {
        let idr = index.enclosing_closed_idr(scene.start_frame);
        let prefix_frames = scene.start_frame.saturating_sub(idr.frame_index);
        let scene_frames = scene.end_frame.saturating_sub(scene.start_frame).max(1);
        let prefix_bytes = index.range_bytes(idr.frame_index, scene.start_frame);
        let scene_bytes = index.range_bytes(scene.start_frame, scene.end_frame).max(1);

        let high_overhead = (prefix_bytes as f64)
            > options.sub_gop_max_byte_ratio * (scene_bytes as f64)
            || (prefix_frames as f64) > options.sub_gop_max_frame_ratio * (scene_frames as f64);

        if high_overhead && let Some(prev) = groups.last_mut() {
            let prev_idr = index.enclosing_closed_idr(prev.0).frame_index;
            let merged_frames = scene.end_frame.saturating_sub(prev.0);
            let merged_bytes = index.range_bytes(prev_idr, scene.end_frame);
            if prev_idr == idr.frame_index
                && merged_frames <= options.max_merged_frames
                && merged_bytes <= options.max_merged_bytes
            {
                prev.1 = scene.end_frame;
                prev.2 += 1;
                continue;
            }
        }
        groups.push((scene.start_frame, scene.end_frame, 1));
    }

    let mut plans = Vec::with_capacity(groups.len());
    for (start_frame, end_frame, merge_count) in groups {
        let idr = index.enclosing_closed_idr(start_frame);
        let trim_start_pts_us = index.frame_pts_or_end(start_frame);
        let trim_end_pts_us = index.frame_pts_or_end(end_frame);
        let duration_us = trim_end_pts_us.saturating_sub(trim_start_pts_us).max(1) as u64;
        let estimated_bytes = index.range_bytes(idr.frame_index, end_frame);
        let chunk_id = *next_chunk_id;
        *next_chunk_id += 1;

        plans.push(ChunkPlan {
            chunk_id,
            start_frame,
            end_frame,
            source_idr_pts_us: idr.pts_us,
            trim_start_pts_us,
            trim_end_pts_us,
            duration_us,
            expected_frames: end_frame.saturating_sub(start_frame),
            estimated_bytes,
            is_merged_sub_gop: merge_count > 1,
            merge_count,
        });
    }
    plans
}

/// Runs `ffmpeg` downscaled Y4M pipe into `av_scenechange::SceneChangeDetector` frame-by-frame,
/// emitting scene cut frame indices incrementally over `cut_tx`.
async fn detect_cuts_incremental(
    ffmpeg_bin: &Path,
    source: &Path,
    cut_tx: mpsc::Sender<u64>,
    cancel: CancellationToken,
) -> Result<(), DomainError> {
    // Keep the process in the async task so Ctrl+C can interrupt a decoder
    // blocked before its first frame. The Y4M reader itself uses blocking I/O.
    let (reader, writer) = std::io::pipe()?;
    let mut child = Command::new(ffmpeg_bin)
        .kill_on_drop(true)
        .args(["-nostdin", "-v", "error", "-threads", "2", "-i"])
        .arg(source)
        .args([
            "-map",
            "0:V:0",
            "-fps_mode",
            "passthrough",
            "-vf",
            "scale=640:-2,format=yuv420p",
            "-f",
            "yuv4mpegpipe",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            DomainError::MediaProbeFailed(format!("failed spawning y4m decoder ffmpeg: {err}"))
        })?;

    let stderr_task = capture_stderr(&mut child)?;
    let scan_cancel = cancel.clone();
    let frames = tokio::task::spawn_blocking(move || analyze_frames(reader, &cut_tx, &scan_cancel));
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(DomainError::Cancelled),
        result = async {
            let analysis = frames.await.map_err(|err| {
                DomainError::MediaProbeFailed(format!("scene detector failed: {err}"))
            })?;
            if analysis.is_err() {
                let _ = child.start_kill();
            }
            let status = child.wait().await?;
            let stderr = stderr_task.await.unwrap_or_default();
            if !status.success() && (!stderr.trim().is_empty() || analysis.is_ok()) {
                return Err(DomainError::MediaProbeFailed(format!(
                    "scene decoder failed ({status}) {}", diagnostic(&stderr)
                )));
            }
            analysis
        } => result,
    }
}

fn analyze_frames(
    stdout: impl Read + 'static,
    cut_tx: &mpsc::Sender<u64>,
    cancel: &CancellationToken,
) -> Result<(), DomainError> {
    let y4m_dec =
        y4m::decode(Box::new(BufReader::new(stdout)) as Box<dyn Read>).map_err(|err| {
            DomainError::MediaProbeFailed(format!("failed initializing y4m decoder: {err}"))
        })?;

    let mut decoder = Decoder::from_decoder_impl(DecoderImpl::Y4m(y4m_dec)).map_err(|err| {
        DomainError::MediaProbeFailed(format!("failed initializing av-decoders wrapper: {err}"))
    })?;

    let opts = DetectionOptions {
        analysis_speed: SceneDetectionSpeed::Fast,
        detect_flashes: true,
        min_scenecut_distance: Some(24),
        max_scenecut_distance: Some(240),
        lookahead_distance: 5,
    };

    let mut detector = new_detector::<u8>(&mut decoder, opts).map_err(|err| {
        DomainError::MediaProbeFailed(format!("failed creating scene detector: {err}"))
    })?;

    let mut frame_queue = BTreeMap::new();
    let mut read_index: usize = 0;
    let mut analyze_index: usize = 0;
    let mut last_keyframe: usize = 0;
    let mut eof = false;

    loop {
        if cancel.is_cancelled() {
            return Err(DomainError::Cancelled);
        }

        let needed_up_to = analyze_index + opts.lookahead_distance + 1;
        while !eof && read_index <= needed_up_to {
            match decoder.read_video_frame::<u8>() {
                Ok(frame) => {
                    frame_queue.insert(read_index, Arc::new(frame));
                    read_index += 1;
                },
                Err(DecoderError::EndOfFile) => {
                    eof = true;
                },
                Err(err) => {
                    return Err(DomainError::MediaProbeFailed(format!(
                        "y4m frame read error: {err}"
                    )));
                },
            }
        }

        if analyze_index >= read_index {
            break;
        }

        if analyze_index > 0 {
            let frame_set: Vec<&_> = frame_queue
                .values()
                .take(opts.lookahead_distance + 2)
                .collect();
            if frame_set.len() < 2 {
                break;
            }
            let (is_cut, _score) =
                detector.analyze_next_frame(&frame_set, analyze_index, last_keyframe);
            if is_cut {
                last_keyframe = analyze_index;
                if cut_tx.blocking_send(analyze_index as u64).is_err() {
                    return Ok(());
                }
            }
        }

        if analyze_index > 0 {
            frame_queue.remove(&(analyze_index - 1));
        }
        analyze_index += 1;
    }

    Ok(())
}

/// Stages a compressed `.mkv` slice (`[source_idr_pts_us .. trim_end_pts_us + pad]`) for remote
/// upload while preserving source PTS (`-copyts`) and computing `(size_bytes, sha256_hex)`.
pub async fn stage_chunk_slice(
    tools: &MediaTools,
    source: &Path,
    plan: &ChunkPlan,
    dest_path: &Path,
    cancel: CancellationToken,
) -> Result<(u64, String), DomainError> {
    let mut cmd = Command::new(&tools.ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "file,pipe",
    ]);

    if plan.source_idr_pts_us > 0 {
        let seek_us = (plan.source_idr_pts_us - 50_000).max(0);
        cmd.args(["-seek_timestamp", "1", "-ss"])
            .arg(format_us_as_seconds(seek_us));
    }

    cmd.arg("-copyts").arg("-i").arg(source);

    // Pad end timestamp by 500 ms so trailing B-frames belonging to `expected_frames` are never
    // truncated before worker-side exact `-frames:v` trimming.
    let end_us = plan.trim_end_pts_us.saturating_add(500_000);
    cmd.args([
        "-map",
        "0:V:0",
        "-map_metadata",
        "-1",
        "-map_metadata:s",
        "-1",
        "-map_chapters",
        "-1",
        "-to",
        &format_us_as_seconds(end_us),
        "-avoid_negative_ts",
        "disabled",
        "-c:v",
        "copy",
        "-an",
        "-sn",
        "-dn",
        "-f",
        "matroska",
    ])
    .arg(dest_path)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = cmd.spawn().map_err(|err| {
        DomainError::MediaProbeFailed(format!("failed spawning slice ffmpeg: {err}"))
    })?;

    let out = tokio::select! {
        () = cancel.cancelled() => {
            return Err(DomainError::Cancelled);
        }
        res = child.wait_with_output() => {
            res.map_err(|err| DomainError::Io(format!("slice ffmpeg wait failed: {err}")))?
        }
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(DomainError::MediaProbeFailed(format!(
            "chunk {} slicing failed: {}",
            plan.chunk_id,
            stderr.trim()
        )));
    }

    let dest = dest_path.to_path_buf();
    tokio::task::spawn_blocking(move || hash_file_sha256(&dest))
        .await
        .map_err(|err| DomainError::Io(format!("hash task failed: {err}")))?
}

/// Streams a file from disk to compute `(size_bytes, sha256_hex)`.
pub fn hash_file_sha256(path: &Path) -> Result<(u64, String), DomainError> {
    let mut file = std::fs::File::open(path)
        .map_err(|err| DomainError::Io(format!("failed opening {}: {err}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| DomainError::Io(format!("failed reading {}: {err}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use ferris_swarm_domain::{ColorMetadata, FpsMode, SourceMetadata};

    use super::*;
    use crate::probe::KeyframeEntry;

    #[test]
    fn sub_gop_merges_high_prefix_overhead_scenes_within_cap() {
        // Single closed-IDR keyframe at frame 0, two scenes: [0..50] and [50..60].
        // Scene 2 has prefix = 50 frames > 2.0 * 10 frames -> should merge into [0..60].
        let index = SourceIndex {
            metadata: SourceMetadata {
                width: 640,
                height: 360,
                sar: "1:1".into(),
                pixel_format: "yuv420p".into(),
                fps_mode: FpsMode::Cfr { num: 24, den: 1 },
                total_frames: 60,
                duration_us: 2_500_000,
                color: ColorMetadata::default(),
                has_audio: false,
                has_subtitles: false,
                has_attachments: false,
                remux: ferris_swarm_domain::chunk::RemuxMetadata::default(),
            },
            keyframes: vec![KeyframeEntry {
                frame_index: 0,
                pts_us: 0,
                is_open_gop: false,
            }],
            frame_pts_us: (0..60).map(|i| i * 41_667).collect(),
            frame_sizes: vec![10_000; 60],
        };
        let scenes = vec![
            RawScene {
                start_frame: 0,
                end_frame: 50,
            },
            RawScene {
                start_frame: 50,
                end_frame: 60,
            },
        ];
        let mut next_id = 0;
        let plans = merge_gop_window(&index, &scenes, &SplitOptions::default(), &mut next_id);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].start_frame, 0);
        assert_eq!(plans[0].end_frame, 60);
        assert!(plans[0].is_merged_sub_gop);
        assert_eq!(plans[0].merge_count, 2);
    }
}
