use std::{
    collections::BTreeMap,
    io::{self, IsTerminal},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ferris_swarm_domain::{FpsMode, JobEvent};
use ferris_swarm_scheduler::JobEventCallback;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use crate::cli::Progress;

struct Dashboard {
    display: MultiProgress,
    overall: ProgressBar,
    workers: BTreeMap<String, ProgressBar>,
    rates: BTreeMap<u32, f64>,
}

impl Dashboard {
    fn new() -> Self {
        let display = MultiProgress::new();
        let overall = display.add(ProgressBar::new_spinner());
        overall.set_style(ProgressStyle::with_template("{spinner} {msg}").unwrap());
        Self {
            display,
            overall,
            workers: BTreeMap::new(),
            rates: BTreeMap::new(),
        }
    }

    fn update(&mut self, event: &JobEvent, line: String) {
        let worker = match event {
            JobEvent::SavedChunksChecked { reused_chunks, .. } => {
                self.overall.set_position(u64::from(*reused_chunks));
                None
            },
            JobEvent::ChunkProgress {
                worker_id,
                chunk_id,
                fps,
                ..
            } => {
                self.rates.insert(*chunk_id, *fps);
                Some(worker_id)
            },
            JobEvent::ChunkCompleted {
                worker_id,
                chunk_id,
                completed_chunks,
                ..
            } => {
                self.rates.remove(chunk_id);
                self.overall.set_position(u64::from(*completed_chunks));
                Some(worker_id)
            },
            JobEvent::ChunkDeferred {
                worker_id,
                chunk_id,
            }
            | JobEvent::ChunkFailed {
                worker_id,
                chunk_id,
                ..
            } => {
                self.rates.remove(chunk_id);
                Some(worker_id)
            },
            JobEvent::ChunkDispatched { worker_id, .. }
            | JobEvent::WorkerUnavailable { worker_id, .. }
            | JobEvent::WorkerBusy { worker_id, .. } => Some(worker_id),
            JobEvent::ScanComplete { total_chunks } => {
                self.overall.set_length(u64::from(*total_chunks));
                self.overall.reset_eta();
                self.overall.set_style(
                    ProgressStyle::with_template(if *total_chunks == 1 {
                        "{bar:20} {pos}/{len} chunk{prefix}"
                    } else {
                        "{bar:20} {pos}/{len} chunks{prefix}"
                    })
                    .unwrap(),
                );
                None
            },
            JobEvent::RemuxStarted { .. } => {
                for row in self.workers.values() {
                    row.finish_and_clear();
                }
                self.overall
                    .set_style(ProgressStyle::with_template("{spinner} {msg}").unwrap());
                None
            },
            _ => None,
        };
        let fps: f64 = self.rates.values().sum();
        let mut detail = String::new();
        if self.overall.position() > 0 && self.overall.eta().as_secs() > 0 {
            detail = format!(" · ETA {:#}", indicatif::HumanDuration(self.overall.eta()));
        }
        if fps > 0.0 {
            use std::fmt::Write;
            let _ = write!(detail, " · {fps:.1} fps");
        }
        self.overall.set_prefix(detail);
        if let Some(id) = worker {
            let row = self.workers.entry(id.clone()).or_insert_with(|| {
                let row = self.display.add(ProgressBar::new_spinner());
                row.set_style(ProgressStyle::with_template("{wide_msg}").unwrap());
                row
            });
            row.set_message(line);
        } else {
            self.overall.set_message(line);
        }
    }
}

pub fn renderer(mode: Progress, dry_run: bool) -> JobEventCallback {
    let start = Instant::now();
    let dashboard = (matches!(mode, Progress::Auto) && io::stderr().is_terminal())
        .then(|| Mutex::new(Dashboard::new()));
    Arc::new(move |event| {
        tracing::info!(?event);
        if matches!(mode, Progress::Json) {
            println!(
                "{}",
                serde_json::to_string(&event).expect("serializable job event")
            );
            return;
        }
        let line = match &event {
            JobEvent::Preparing {
                input_path,
                output_path,
            } => {
                format!(
                    "Checking {} → {}",
                    input_path.display(),
                    output_path.display()
                )
            },
            JobEvent::EncodePlan {
                width,
                height,
                total_frames,
                source_format,
                spec,
                timed_text_tracks,
                video_tracks,
            } => {
                let cadence = match spec.fps_mode {
                    FpsMode::Cfr { num, den } => {
                        format!("{:.3} fps", f64::from(num) / f64::from(den))
                    },
                    FpsMode::VfrPassthrough => "variable frame rate".into(),
                };
                let format = if *source_format == spec.pixel_format.ffmpeg_name() {
                    source_format.clone()
                } else {
                    format!("{source_format} → {}", spec.pixel_format)
                };
                let captions = if *timed_text_tracks > 0 {
                    format!(" · MP4 timed text → SubRip ({timed_text_tracks})")
                } else {
                    String::new()
                };
                let mut plan = format!(
                    "{width}×{height} · {total_frames} frames · {cadence} · {format} · {} · CRF {} · preset {}{captions}",
                    spec.codec,
                    spec.rate_control.format_crf(),
                    spec.preset.unwrap_or_else(|| spec.codec.default_preset())
                );
                if *video_tracks > 1 {
                    use std::fmt::Write;
                    let _ = write!(
                        plan,
                        "\nOnly the first of {video_tracks} video tracks will be kept."
                    );
                }
                plan
            },
            JobEvent::DryRunComplete { saved_chunks } => {
                if let Some(ui) = &dashboard {
                    ui.lock().unwrap().overall.finish_and_clear();
                }
                println!(
                    "Dry run passed · {} recorded · no video uploaded or encoded",
                    chunks(*saved_chunks as u32)
                );
                return;
            },
            JobEvent::SavedChunksChecked {
                reused_chunks,
                invalid_chunks,
                known_chunks,
                ..
            } => {
                let mut detail =
                    format!("Resuming · reusing {reused_chunks}/{known_chunks} verified chunks");
                if *invalid_chunks > 0 {
                    use std::fmt::Write;
                    let _ = write!(detail, " · re-encoding {invalid_chunks} missing or damaged");
                }
                detail
            },
            JobEvent::PoolResolved {
                codec,
                active_workers,
                excluded_workers,
            } => {
                for id in active_workers {
                    println!("{id}  selected  {codec}");
                }
                for (id, why) in excluded_workers {
                    println!("{id}  excluded  {why}");
                }
                // Worker diagnostics above are plain lines on stdout/stderr. Start
                // the live region only after those lines have been printed.
                if let Some(ui) = &dashboard
                    && !dry_run
                    && !active_workers.is_empty()
                {
                    let ui = ui.lock().unwrap();
                    ui.overall
                        .set_message("Checking saved chunks and scanning scenes");
                    ui.overall.enable_steady_tick(Duration::from_millis(120));
                }
                return;
            },
            JobEvent::ScanProgress {
                emitted_chunks,
                scanned_frames,
            } => format!(
                "Scanned {scanned_frames} frames · {}",
                chunks(*emitted_chunks)
            ),
            JobEvent::ScanComplete { total_chunks } => {
                format!("Scan complete · {}", chunks(*total_chunks))
            },
            JobEvent::ChunkDispatched {
                chunk_id,
                worker_id,
                attempt,
                ..
            } => format!("{worker_id} · chunk {chunk_id} · attempt {attempt}"),
            JobEvent::ChunkDeferred {
                chunk_id,
                worker_id,
            } => {
                format!("{worker_id} busy · chunk {chunk_id} returned to the queue")
            },
            JobEvent::ChunkProgress {
                worker_id,
                chunk_id,
                frame,
                expected_frames,
                fps,
            } => format!(
                "{worker_id} · chunk {chunk_id} · frame {frame}/{expected_frames} · {fps:.1} fps"
            ),
            JobEvent::WorkerBusy {
                worker_id,
                free_slots,
                total_slots,
                wait_ms,
            } => format!(
                "{worker_id} busy {}/{total_slots} slots — waiting {wait_ms} ms",
                total_slots.saturating_sub(*free_slots)
            ),
            JobEvent::WorkerUnavailable {
                worker_id,
                retry_in_ms,
            } => match retry_in_ms {
                Some(ms) => format!("{worker_id} unreachable · checking again in {ms} ms"),
                None => format!("{worker_id} offline · excluded for this run"),
            },
            JobEvent::ChunkCompleted {
                completed_chunks,
                known_total_chunks,
                avg_fps,
                worker_id,
                ..
            } => {
                format!(
                    "{worker_id} · completed {completed_chunks}/{known_total_chunks} · {avg_fps:.1} fps"
                )
            },
            JobEvent::ChunkFailed {
                worker_id,
                chunk_id,
                reason,
                will_retry,
                ..
            } => format!(
                "{worker_id} · chunk {chunk_id} failed ({reason}){}",
                if *will_retry { " · retrying" } else { "" }
            ),
            JobEvent::RemuxStarted { total_chunks } => {
                format!("Remuxing {}", chunks(*total_chunks))
            },
            JobEvent::JobCompleted {
                output_path,
                total_frames,
                ..
            } => {
                if let Some(ui) = &dashboard {
                    let ui = ui.lock().unwrap();
                    for row in ui.workers.values() {
                        row.finish_and_clear();
                    }
                    ui.overall.finish_and_clear();
                }
                let size = output_path
                    .metadata()
                    .map(|m| format!(" · {:.2} MiB", m.len() as f64 / 1_048_576.0))
                    .unwrap_or_default();
                println!(
                    "Saved {} · {total_frames} frames{size} · {:.1}s",
                    output_path.display(),
                    start.elapsed().as_secs_f64()
                );
                return;
            },
        };
        if matches!(
            event,
            JobEvent::Preparing { .. } | JobEvent::EncodePlan { .. }
        ) {
            println!("{line}");
        } else if let Some(ui) = &dashboard {
            let mut ui = ui.lock().unwrap();
            if matches!(
                event,
                JobEvent::SavedChunksChecked { .. } | JobEvent::ChunkFailed { .. }
            ) {
                ui.display.suspend(|| println!("{line}"));
            }
            ui.update(&event, line);
        } else {
            println!("{line}");
        }
    })
}

fn chunks(count: u32) -> String {
    format!("{count} {}", if count == 1 { "chunk" } else { "chunks" })
}
