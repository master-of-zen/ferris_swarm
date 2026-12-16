//! Keep browser snapshots bounded even for a feature-length encode.
use std::{
    collections::{BTreeMap, VecDeque},
    time::{SystemTime, UNIX_EPOCH},
};

use ferris_swarm_domain::JobEvent;
use serde::{Deserialize, Serialize};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Report {
    phase: String,
    width: u32,
    height: u32,
    format: String,
    frames: u64,
    scanned: u64,
    pub verified_frames: u64,
    pub verified: u32,
    /// Recorded on disk but not yet rechecked by the new run.
    #[serde(default)]
    pub saved: u32,
    reused: u32,
    #[serde(default)]
    reused_frames: u64,
    known: u32,
    total: Option<u32>,
    workers: Vec<String>,
    active: BTreeMap<u32, Assignment>,
    contributions: BTreeMap<String, u32>,
    timings: VecDeque<Timing>,
    events: VecDeque<Event>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Assignment {
    worker: String,
    attempt: u32,
    frame: u64,
    expected: u64,
    fps: f64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Timing {
    chunk: u32,
    worker: String,
    upload_ms: u64,
    encode_ms: u64,
    download_ms: u64,
    frames: u64,
    bytes: u64,
    fps: f64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Event {
    time: u64,
    issue: bool,
    message: String,
}

impl Report {
    pub fn note(&mut self, message: impl Into<String>, issue: bool) {
        let message = message.into().chars().take(640).collect();
        self.events.push_front(Event {
            time: now(),
            issue,
            message,
        });
        self.events.truncate(80);
    }

    pub fn reset_metrics(&mut self) {
        let events = std::mem::take(&mut self.events);
        *self = Self {
            events,
            ..Self::default()
        };
    }

    pub fn begin(&mut self) {
        let saved = self.saved.max(self.verified);
        self.reset_metrics();
        self.saved = saved;
        self.phase = "Checking video".into();
    }

    pub fn stop(&mut self) {
        self.active.clear();
        self.phase.clear();
    }

    fn refresh_phase(&mut self) {
        self.phase = if self.active.is_empty() {
            if self.total.is_some() {
                "Waiting for a slot"
            } else {
                "Scanning scenes"
            }
        } else {
            "Encoding"
        }
        .into();
    }

    pub fn update(&mut self, event: JobEvent) {
        match event {
            JobEvent::Preparing { .. } | JobEvent::DryRunComplete { .. } => (),
            JobEvent::EncodePlan {
                width,
                height,
                total_frames,
                spec,
                timed_text_tracks,
                video_tracks,
                ..
            } => {
                self.width = width;
                self.height = height;
                self.frames = total_frames;
                self.format = spec.pixel_format.to_string();
                self.phase = "Selecting workers".into();
                self.note(
                    format!("{width}×{height} · {total_frames} frames · {}", spec.codec),
                    false,
                );
                if timed_text_tracks > 0 {
                    self.note(
                        "MP4 timed text converts to SubRip. Styling may change.",
                        false,
                    );
                }
                if video_tracks > 1 {
                    self.note(
                        format!("Only the first of {video_tracks} video tracks will be encoded."),
                        true,
                    );
                }
            },
            JobEvent::PoolResolved {
                active_workers,
                excluded_workers,
                ..
            } => {
                for (id, reason) in excluded_workers {
                    self.note(format!("{id} excluded · {reason}"), true);
                }
                self.note(format!("Selected {}", active_workers.join(", ")), false);
                self.workers = active_workers;
                self.phase = "Scanning scenes".into();
            },
            JobEvent::SavedChunksChecked {
                reused_chunks,
                reused_frames,
                invalid_chunks,
                known_chunks,
            } => {
                self.saved = 0;
                self.verified = reused_chunks;
                self.verified_frames = reused_frames;
                self.known = known_chunks;
                self.reused = reused_chunks;
                self.reused_frames = reused_frames;
                self.note(
                    format!(
                        "{reused_chunks} saved segments verified · {invalid_chunks} need repair"
                    ),
                    invalid_chunks > 0,
                );
            },
            JobEvent::ScanProgress {
                emitted_chunks,
                scanned_frames,
            } => {
                self.saved = 0;
                self.known = emitted_chunks;
                self.scanned = scanned_frames;
            },
            JobEvent::ScanComplete { total_chunks } => {
                self.saved = 0;
                self.total = Some(total_chunks);
                self.known = total_chunks;
                self.scanned = self.frames;
                self.note(
                    format!("Scene scan complete · {total_chunks} segments"),
                    false,
                );
                self.refresh_phase();
            },
            JobEvent::ChunkDispatched {
                chunk_id,
                worker_id,
                attempt,
                expected_frames,
            } => {
                self.active.insert(
                    chunk_id,
                    Assignment {
                        worker: worker_id,
                        attempt,
                        expected: expected_frames,
                        frame: 0,
                        fps: 0.0,
                    },
                );
                self.refresh_phase();
            },
            JobEvent::ChunkProgress {
                chunk_id,
                worker_id,
                frame,
                fps,
                ..
            } => {
                if let Some(slot) = self.active.get_mut(&chunk_id)
                    && slot.worker == worker_id
                {
                    slot.frame = frame.min(slot.expected);
                    slot.fps = if fps.is_finite() { fps.max(0.0) } else { 0.0 };
                }
            },
            JobEvent::ChunkDeferred { chunk_id, .. } => {
                self.active.remove(&chunk_id);
                self.refresh_phase();
            },
            JobEvent::WorkerBusy {
                worker_id, wait_ms, ..
            } => {
                if self.active.is_empty() {
                    self.phase = "Waiting for a slot".into();
                }
                self.note(
                    format!("{worker_id} is busy · checking again in {wait_ms} ms"),
                    false,
                );
            },
            JobEvent::WorkerUnavailable {
                worker_id,
                retry_in_ms,
            } => {
                let action = retry_in_ms.map_or_else(
                    || "excluded for this run".into(),
                    |ms| format!("retry in {ms} ms"),
                );
                self.note(format!("{worker_id} unavailable · {action}"), true);
            },
            JobEvent::ChunkCompleted {
                chunk_id,
                worker_id,
                encoded_bytes,
                encoded_frames,
                avg_fps,
                completed_chunks,
                known_total_chunks,
                upload_ms,
                encode_ms,
                download_ms,
            } => {
                self.active.remove(&chunk_id);
                self.verified = completed_chunks;
                self.known = known_total_chunks;
                self.verified_frames += encoded_frames;
                *self.contributions.entry(worker_id.clone()).or_default() += 1;
                self.note(
                    format!(
                        "{worker_id} verified segment {} · {encoded_frames} frames",
                        chunk_id + 1
                    ),
                    false,
                );
                self.timings.push_front(Timing {
                    chunk: chunk_id,
                    worker: worker_id,
                    upload_ms,
                    encode_ms,
                    download_ms,
                    frames: encoded_frames,
                    bytes: encoded_bytes,
                    fps: if avg_fps.is_finite() && avg_fps > 0.0 {
                        avg_fps
                    } else if encode_ms > 0 {
                        encoded_frames as f64 * 1000.0 / encode_ms as f64
                    } else {
                        0.0
                    },
                });
                self.timings.truncate(100);
                self.refresh_phase();
            },
            JobEvent::ChunkFailed {
                chunk_id,
                worker_id,
                reason,
                will_retry,
                ..
            } => {
                self.active.remove(&chunk_id);
                let retry = if will_retry { " · retrying" } else { "" };
                self.note(
                    format!(
                        "{worker_id} failed segment {} · {reason}{retry}",
                        chunk_id + 1
                    ),
                    true,
                );
                self.refresh_phase();
            },
            JobEvent::RemuxStarted { .. } => {
                self.phase = "Combining streams".into();
                self.active.clear();
                self.note("Combining verified video with the original streams", false);
            },
            JobEvent::JobCompleted {
                total_frames,
                total_chunks,
                ..
            } => {
                self.verified_frames = total_frames;
                self.verified = total_chunks;
                self.total = Some(total_chunks);
            },
        }
    }
}
