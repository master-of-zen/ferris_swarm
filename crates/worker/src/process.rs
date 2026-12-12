//! FFmpeg subprocess runner with `kill_on_drop`, `-progress pipe:1` stall watchdog, wall-clock
//! deadline, and path-redacted bounded stderr capture.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use ferris_swarm_domain::chunk::truncate_tail_utf8;
use ferris_swarm_domain::{ChunkProgress, DomainError, MAX_STDERR_TAIL_BYTES, ProgressCallback};
use ferris_swarm_media::ffmpeg_cmd::redact_host_paths;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Result of a completed FFmpeg execution.
#[derive(Debug)]
pub struct FfmpegRunOutput {
    pub encode_ms: u64,
    pub last_frame: u64,
    pub stderr_tail: String,
}

/// Runs `ffmpeg` with `-progress pipe:1` stall monitoring, wall-clock ceiling, cancellation, and
/// bounded path-redacted stderr capture.
#[allow(clippy::too_many_arguments)]
pub async fn run_ffmpeg_with_progress(
    ffmpeg_bin: &Path,
    argv: &[String],
    attempt_id: Uuid,
    stall_timeout: Duration,
    wall_timeout: Duration,
    sensitive_dirs: &[&Path],
    on_progress: ProgressCallback,
    cancel: CancellationToken,
) -> Result<FfmpegRunOutput, DomainError> {
    let started = Instant::now();
    let mut child = Command::new(ffmpeg_bin)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| DomainError::Io(format!("failed spawning ffmpeg: {err}")))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| DomainError::Io("ffmpeg stdout unavailable".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| DomainError::Io("ffmpeg stderr unavailable".into()))?;

    // Drain stderr concurrently into a bounded buffer so the child never blocks on a full pipe.
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 8192];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > MAX_STDERR_TAIL_BYTES * 2 {
                        let drop_len = buf.len() - MAX_STDERR_TAIL_BYTES;
                        buf.drain(..drop_len);
                    }
                },
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut cur = ChunkProgress {
        frame: 0,
        out_time_us: 0,
        fps: 0.0,
        speed: 0.0,
    };
    let mut max_frame: u64 = 0;
    let mut max_out_time_us: i64 = 0;
    let mut last_movement = Instant::now();
    let wall_deadline = started + wall_timeout;
    let mut check_tick = tokio::time::interval(Duration::from_millis(250));
    check_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                stderr_task.abort();
                return Err(DomainError::Cancelled);
            }
            _ = check_tick.tick() => {
                let now = Instant::now();
                if now >= wall_deadline || now.duration_since(last_movement) >= stall_timeout {
                    let stalled_secs = now.duration_since(last_movement).as_secs().max(1);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    stderr_task.abort();
                    return Err(DomainError::StalledEncode {
                        attempt_id,
                        stalled_secs,
                    });
                }
            }
            line_res = lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        if let Some((k, v)) = line.trim().split_once('=') {
                            match k {
                                "frame" => {
                                    if let Ok(f) = v.trim().parse::<u64>() {
                                        if f > max_frame {
                                            max_frame = f;
                                            last_movement = Instant::now();
                                        }
                                        cur.frame = f;
                                    }
                                }
                                "out_time_us" | "out_time_ms" => {
                                    if let Ok(us) = v.trim().parse::<i64>() {
                                        if us > max_out_time_us {
                                            max_out_time_us = us;
                                            last_movement = Instant::now();
                                        }
                                        cur.out_time_us = us;
                                    }
                                }
                                "fps" => {
                                    if let Ok(fps) = v.trim().parse::<f64>()
                                        && fps.is_finite()
                                    {
                                        cur.fps = fps;
                                    }
                                }
                                "speed" => {
                                    let cleaned = v.trim().trim_end_matches('x');
                                    if let Ok(sp) = cleaned.parse::<f64>()
                                        && sp.is_finite()
                                    {
                                        cur.speed = sp;
                                    }
                                }
                                "progress" => {
                                    on_progress(cur.clone());
                                    if v.trim() == "end" {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        stderr_task.abort();
                        return Err(DomainError::Io(format!("error reading ffmpeg progress: {err}")));
                    }
                }
            }
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|err| DomainError::Io(format!("failed waiting on ffmpeg: {err}")))?;
    let raw_stderr = stderr_task.await.unwrap_or_default();
    let redacted = redact_host_paths(&raw_stderr, sensitive_dirs);
    let stderr_tail = truncate_tail_utf8(&redacted, MAX_STDERR_TAIL_BYTES);

    if !status.success() {
        let deterministic = is_deterministic_ffmpeg_error(&stderr_tail);
        return Err(DomainError::EncodeFailed {
            exit_code: status.code(),
            stderr_tail,
            deterministic,
        });
    }

    Ok(FfmpegRunOutput {
        encode_ms: started.elapsed().as_millis() as u64,
        last_frame: max_frame,
        stderr_tail,
    })
}

fn is_deterministic_ffmpeg_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown encoder")
        || lower.contains("invalid argument")
        || lower.contains("invalid option")
        || lower.contains("incompatible pixel format")
        || lower.contains("invalid data found when processing input")
        || lower.contains("unrecognized option")
}
