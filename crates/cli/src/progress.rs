use std::{
    collections::BTreeMap,
    io::{self, IsTerminal},
    sync::{Arc, Mutex},
};

use ferris_swarm_domain::JobEvent;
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
            JobEvent::ChunkFailed {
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
                self.overall.set_style(
                    ProgressStyle::with_template(
                        "{bar:20} {pos}/{len} chunks · ETA {eta} · {prefix}",
                    )
                    .unwrap(),
                );
                None
            },
            JobEvent::RemuxStarted { .. } => {
                self.overall
                    .set_style(ProgressStyle::with_template("{spinner} {msg}").unwrap());
                None
            },
            _ => None,
        };
        let fps: f64 = self.rates.values().sum();
        self.overall.set_prefix(if fps > 0.0 {
            format!("{fps:.1} fps")
        } else {
            "— fps".to_owned()
        });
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

pub fn renderer(mode: Progress) -> JobEventCallback {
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
            JobEvent::PoolResolved {
                codec,
                active_workers,
                excluded_workers,
            } => {
                for id in active_workers {
                    println!("{id}  ready  {codec}");
                }
                for (id, why) in excluded_workers {
                    println!("{id}  excluded  {why}");
                }
                return;
            },
            JobEvent::ScanProgress {
                emitted_chunks,
                scanned_frames,
            } => format!("Scanned {scanned_frames} frames · {emitted_chunks} chunks"),
            JobEvent::ScanComplete { total_chunks } => {
                format!("Scan complete · {total_chunks} chunks")
            },
            JobEvent::ChunkDispatched {
                chunk_id,
                worker_id,
                attempt,
            } => format!("{worker_id} · chunk {chunk_id} · attempt {attempt}"),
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
            } => format!("{worker_id} · chunk {chunk_id} failed ({reason}) · retry {will_retry}"),
            JobEvent::RemuxStarted { total_chunks } => format!("Remuxing {total_chunks} chunks"),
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
                println!("Saved {} · {total_frames} frames", output_path.display());
                return;
            },
        };
        if let Some(ui) = &dashboard {
            ui.lock().unwrap().update(&event, line);
        } else {
            println!("{line}");
        }
    })
}
