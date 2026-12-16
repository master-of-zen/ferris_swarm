//! The managed web library never uses a browser filename as a path.
use std::{collections::HashSet, fs, io, path::Path, sync::Arc};

use ferris_swarm_domain::{Codec, DomainError, JobEvent, LocalMode, PixelFormat, chunk::FileStamp};
use ferris_swarm_scheduler::{ManifestStore, ResumePolicy};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    App,
    report::{Report, now},
};
use crate::{
    Result,
    cli::{Encode, Pool, Progress},
    commands::{encode, workers::Session},
    config::Config,
    invalid,
};

pub const SOURCE: &str = "source.media";
pub const OUTPUT: &str = "result.mkv";
const RECORD: &str = "job.json";
const SOURCE_CHANGED: &str =
    "The upload is missing or changed. Restore it or add the original video again.";
pub const OUTPUT_CHANGED: &str = "The saved MKV is missing or has changed. Restore the original output and try downloading again.";

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub codec: Codec,
    pub preset: u8,
    pub crf: f32,
    pub mode: LocalMode,
    pub pixel_format: Option<PixelFormat>,
    #[serde(default)]
    pub workers: Vec<String>,
    #[serde(default)]
    pub options: Vec<String>,
}

impl Settings {
    fn config(&self, defaults: &Config) -> Config {
        // The form uses the configured default when opened. Once saved, the
        // user's "Same as source" choice overrides that default, even on retry.
        let mut config = defaults.clone();
        config.media.pixel_format = self.pixel_format;
        config
    }

    fn args(&self, dir: &Path, fresh: bool) -> Encode {
        Encode {
            input: dir.join(SOURCE),
            output: dir.join(OUTPUT),
            pool: Pool {
                local: Some(self.mode),
                peers: vec![],
                codec: Some(self.codec),
                pixel_format: self.pixel_format,
            },
            crf: Some(self.crf),
            preset: Some(self.preset),
            options: self.options.clone(),
            resume: false,
            fresh,
            dry_run: false,
            overwrite: false,
            progress: Progress::Plain,
        }
    }

    pub fn validate(&self, config: &Config, video: Option<&Video>) -> Result<()> {
        if self.mode == LocalMode::Only && !self.workers.is_empty() {
            return Err(invalid("Choose this computer or select a worker pool."));
        }
        if self.workers.len() > 128
            || self
                .workers
                .iter()
                .any(|id| id.is_empty() || id.len() > 256)
            || self.options.len() > 32
            || self.options.iter().any(|s| s.len() > 256)
        {
            return Err(invalid("Too many options or invalid worker selection."));
        }
        if self.options.iter().any(|opt| !opt.contains('=')) {
            return Err(invalid("Enter one encoder option per line as key=value."));
        }
        let mut spec =
            encode::requested_spec(&self.config(config), &self.args(Path::new(""), false))?;
        if let Some(video) = video {
            if self.pixel_format.is_none() {
                spec.pixel_format = video.format.parse().map_err(|_| invalid(format!(
                    "Choose a new pixel format. This encoder cannot keep the source format ({}).",
                    video.format
                )))?;
            }
            spec.validate()?;
            spec.validate_dimensions(video.width, video.height)?;
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Video {
    /// Zero for older records that have not been probed again.
    #[serde(default)]
    pub track_count: usize,
    pub width: u32,
    pub height: u32,
    pub duration: Option<f64>,
    pub codec: String,
    pub format: String,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    NeedsSettings,
    Ready,
    Queued,
    Running,
    Pausing,
    Paused,
    Canceling,
    Canceled,
    Failed,
    Finished,
}

impl Status {
    pub fn active(self) -> bool {
        matches!(self, Self::Running | Self::Pausing | Self::Canceling)
    }

    pub fn startable(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Paused | Self::Failed | Self::Canceled
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    /// Incremented for user actions, independent of live progress updates.
    #[serde(default)]
    pub revision: u64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub bytes: u64,
    pub video: Video,
    pub settings: Settings,
    pub status: Status,
    pub output_bytes: Option<u64>,
    // Jobs created before these stamps were recorded still use a size check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_stamp: Option<FileStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_stamp: Option<FileStamp>,
    pub created: u64,
    pub started: Option<u64>,
    pub stopped: Option<u64>,
    pub error: Option<String>,
    pub report: Report,
    fresh: bool,
    #[serde(skip)]
    cancel: Option<CancellationToken>,
}

pub fn save_json(path: &Path, data: &impl Serialize) -> io::Result<()> {
    let file = tempfile::NamedTempFile::new_in(path.parent().expect("managed file has a parent"))?;
    serde_json::to_writer(file.as_file(), data)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn regular(path: &Path) -> Option<u64> {
    path.symlink_metadata()
        .ok()
        .filter(fs::Metadata::is_file)
        .map(|m| m.len())
}

impl Job {
    pub fn new(
        name: String,
        source: FileStamp,
        video: Video,
        settings: Settings,
        start: bool,
        config: &Config,
    ) -> Self {
        let mut report = Report::default();
        report.note("Video added", false);
        // Keep the uploaded source when the chosen settings cannot encode it.
        // A user can correct just this row in a batch without another upload.
        let error = settings
            .validate(config, Some(&video))
            .err()
            .map(|err| settings_message(&err));
        let status = if let Some(reason) = &error {
            report.note(reason.clone(), true);
            Status::NeedsSettings
        } else if start {
            Status::Queued
        } else {
            Status::Ready
        };
        Self {
            id: Uuid::new_v4(),
            revision: 0,
            name,
            label: None,
            bytes: source.bytes,
            source_stamp: Some(source),
            output_stamp: None,
            video,
            settings,
            status,
            created: now(),
            started: None,
            stopped: None,
            error,
            output_bytes: None,
            report,
            fresh: false,
            cancel: None,
        }
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        save_json(&dir.join(RECORD), self)
    }

    pub fn output_stem(&self) -> &str {
        Path::new(self.label.as_ref().unwrap_or(&self.name))
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video")
    }

    // The label is only for display and the suggested download filename.
    // All disk paths still use the job ID. Keep the original name for details.
    pub fn assign_label(&mut self, used: &mut HashSet<String>) {
        let stem = self.output_stem();
        if used.insert(stem.to_lowercase()) {
            return;
        }
        let extension = Path::new(&self.name)
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy()))
            .unwrap_or_default();
        for n in 2.. {
            let numbered = format!("{stem} ({n})");
            if used.insert(numbered.to_lowercase()) {
                self.label = Some(format!("{numbered}{extension}"));
                break;
            }
        }
    }

    fn source_matches(&self, dir: &Path) -> bool {
        FileStamp::read(&dir.join(SOURCE)).is_ok_and(|current| {
            current.bytes == self.bytes && self.source_stamp.is_none_or(|saved| saved == current)
        })
    }

    pub fn output_matches(&self, current: FileStamp) -> bool {
        Some(current.bytes) == self.output_bytes
            && self.output_stamp.is_none_or(|saved| saved == current)
    }

    fn require_source(&mut self, dir: &Path) -> Result<()> {
        if self.source_matches(dir) {
            return Ok(());
        }
        // Keep the reason on this row, even when Start all advances to the next
        // job. Recheck the filesystem on retry and on every app launch.
        self.status = Status::Failed;
        if self.error.as_deref() != Some(SOURCE_CHANGED) {
            self.error = Some(SOURCE_CHANGED.into());
            self.report.note(SOURCE_CHANGED, true);
        }
        Err(invalid(SOURCE_CHANGED))
    }

    // A stopped app must not silently resume a remote transfer on the next launch.
    fn recover(&mut self, dir: &Path, config: &Config) {
        if self.status.active() || self.status == Status::Queued {
            self.report.stop();
            if self.status.active() {
                self.stopped = Some(now());
            }
            // The app may have stopped between the scheduler's atomic publish
            // and saving job.json. Do not treat an unrelated MKV as our output.
            let output = dir.join(OUTPUT);
            let saved = if !self.fresh && self.status.active() && self.source_matches(dir) {
                ManifestStore::preview(
                    &dir.join("work"),
                    &dir.join(SOURCE),
                    &output,
                    ResumePolicy::Safe,
                )
                .ok()
                .flatten()
            } else {
                None
            };
            if self.status.active()
                && let Ok(stamp) = FileStamp::read(&output)
                && saved.as_ref().and_then(|job| job.published_output) == Some(stamp)
            {
                self.status = Status::Finished;
                self.report.saved = 0;
                self.output_bytes = Some(stamp.bytes);
                self.output_stamp = Some(stamp);
                self.report.note("Recovered finished output", false);
            } else {
                if let Some(saved) = saved {
                    self.report.saved = saved.committed as u32;
                }
                self.status = if self.status == Status::Canceling {
                    Status::Canceled
                } else {
                    Status::Paused
                };
                self.report
                    .note("App restarted · resume to check saved segments", false);
            }
        }
        if self.status == Status::Finished {
            if !FileStamp::read(&dir.join(OUTPUT)).is_ok_and(|current| self.output_matches(current))
            {
                self.error = Some(OUTPUT_CHANGED.into());
            }
        } else if self.require_source(dir).is_ok()
            && self.status == Status::Ready
            && let Err(error) = self.settings.validate(config, Some(&self.video))
        {
            // A queue from an earlier version may not have had a media check.
            self.status = Status::NeedsSettings;
            self.error = Some(settings_message(&error));
        }
    }

    // Persist changes before acknowledging them or sending a cancellation.
    pub fn action(&mut self, dir: &Path, request: Action) -> Result<()> {
        let mut next = self.clone();
        let mut stop = false;
        match request {
            Action::Start if self.status.startable() => {
                self.require_source(dir)?;
                next.status = Status::Queued;
                next.error = None;
                next.report.note("Queued", false);
            },
            Action::Pause if self.status == Status::Running => {
                next.status = Status::Pausing;
                stop = true;
            },
            Action::Pause if self.status == Status::Queued => {
                next.status = Status::Paused;
                next.report.note("Paused before encoding", false);
            },
            Action::Cancel if self.status == Status::Running => {
                next.status = Status::Canceling;
                stop = true;
            },
            Action::Cancel
                if matches!(self.status, Status::Queued | Status::Ready | Status::Paused) =>
            {
                next.status = Status::Canceled;
                next.report.note("Canceled", false);
            },
            Action::Configure {
                settings,
                restart,
                start,
            } if self.status.startable() || self.status == Status::NeedsSettings => {
                self.require_source(dir)?;
                let mut same_encode = self.settings.clone();
                same_encode.mode = settings.mode;
                same_encode.workers.clone_from(&settings.workers);
                let changed = same_encode != settings;
                if !restart && changed && (self.report.verified > 0 || self.report.saved > 0) {
                    return Err(invalid(
                        "Saved segments use the previous settings. Select Start over to discard them, or keep the original settings.",
                    ));
                }
                next.fresh |= changed || restart;
                next.settings = settings;
                next.status = if start { Status::Queued } else { Status::Ready };
                next.error = None;
                if next.fresh {
                    next.report.reset_metrics();
                    next.started = None;
                    next.stopped = None;
                }
                next.report.note(
                    if start {
                        "Settings saved and job queued"
                    } else {
                        "Settings saved"
                    },
                    false,
                );
            },
            _ => {
                return Err(invalid(
                    "This action is no longer available. Check the current job status.",
                ));
            },
        }
        next.revision = self.revision.wrapping_add(1);
        next.save(dir)?;
        *self = next;
        if stop && let Some(token) = &self.cancel {
            token.cancel();
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Start,
    Pause,
    Cancel,
    Configure {
        settings: Settings,
        restart: bool,
        #[serde(default)]
        start: bool,
    },
}

pub struct Queue {
    pub jobs: Vec<Job>,
    pub limit: usize,
}

impl Queue {
    pub fn load(root: &Path, config: &Config) -> Result<Self> {
        let mut jobs = vec![];
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() else {
                continue;
            };
            let path = entry.path();
            let record = path.join(RECORD);
            if regular(&record).is_none() {
                continue;
            }
            let Ok(mut job) = serde_json::from_reader::<_, Job>(fs::File::open(record)?) else {
                tracing::warn!(%id, "skipping unreadable web job record");
                continue;
            };
            if id != job.id || id.to_string() != entry.file_name().to_string_lossy() {
                continue;
            }
            job.recover(&path, config);
            jobs.push(job);
        }
        jobs.sort_by_key(|j| (j.created, j.id));
        let mut used = HashSet::new();
        for job in &mut jobs {
            job.assign_label(&mut used);
        }
        let limit = fs::read(root.join("concurrency.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice::<usize>(&raw).ok())
            .filter(|n| (1..=8).contains(n))
            .unwrap_or(1);
        Ok(Self { jobs, limit })
    }

    fn running(&self) -> usize {
        self.jobs.iter().filter(|job| job.status.active()).count()
    }
}

pub fn settings_message(error: &DomainError) -> String {
    let text = match error {
        DomainError::UnsupportedCodecOption { codec, key, reason } => {
            if reason.contains("allowlist") {
                format!("Remove “{key}” from Encoder options. It is not supported by {codec}.")
            } else {
                format!("Check “{key}” in Encoder options for {codec} ({reason}).")
            }
        },
        DomainError::InvalidEncodeSpec(message) | DomainError::InvalidInput(message) => {
            message.clone()
        },
        other => other.to_string(),
    };
    text.replace("--pixel-format", "Pixel format")
        .replace("--codec ", "Video encoder ")
        .replace("--crf", "Quality (CRF)")
}

fn describe(error: &DomainError, dir: &Path, settings: &Settings) -> String {
    let text = match error {
        DomainError::InvalidEncodeSpec(message) | DomainError::InvalidInput(message) => {
            message.clone()
        },
        DomainError::EncodeFailed { stderr_tail, .. } => {
            let hint = stderr_tail.lines().rev().take(3).collect::<Vec<_>>();
            format!("{error} · {}", hint.join(" "))
        },
        DomainError::ResumeSpecMismatch { .. } => {
            "Saved settings differ. Edit the job and select Start over.".into()
        },
        DomainError::IncompatibleCohort(_) => {
            let pool = match settings.mode {
                LocalMode::Only => "on this computer",
                LocalMode::Off => "among the selected paired workers",
                _ => "in the selected pool",
            };
            format!(
                "No compatible {} encoder is available {pool}. Check Workers or edit the job settings. Saved segments require a matching encoder build.",
                settings.codec
            )
        },
        _ => error.to_string(),
    };
    text.replace(&*dir.to_string_lossy(), "job")
        .replace("--pixel-format", "Advanced settings → Pixel format")
        .replace("--fresh", "Start over")
        .chars()
        .take(1200)
        .collect()
}

async fn execute(app: &App, job: Job, token: CancellationToken) -> Result<()> {
    let id = job.id;
    let dir = app.job_dir(id);
    if !job.source_matches(&dir) {
        return Err(invalid(SOURCE_CHANGED));
    }
    let mut config = job.settings.config(&app.config);
    config.client.work_dir = dir.join("work");
    let local = app.local().ok_or_else(|| {
        invalid("Local media tools are unavailable. Check FFmpeg and restart Ferris Swarm.")
    })?;
    let session = Session {
        local: &local,
        worker_ids: &job.settings.workers,
    };
    let args = job.settings.args(&dir, job.fresh);
    let target = app.clone();
    let emit = Arc::new(move |event| {
        let mut queue = target.queue.lock().unwrap();
        if let Some(job) = queue.jobs.iter_mut().find(|job| job.id == id) {
            if let JobEvent::EncodePlan { video_tracks, .. } = &event {
                job.video.track_count = *video_tracks;
            }
            // A fresh run only replaces the old manifest after successful
            // worker selection. Keep that intent if probing fails or is paused.
            let initialized = job.fresh
                && matches!(
                    event,
                    JobEvent::ScanProgress { .. } | JobEvent::ScanComplete { .. }
                );
            job.report.update(event);
            if initialized {
                job.fresh = false;
                if let Err(error) = job.save(&target.job_dir(id)) {
                    tracing::warn!(%id, %error, "could not save new job settings");
                }
            }
        }
    });
    encode::execute(&config, args, token, emit, Some(session)).await
}

fn finish(app: &App, id: Uuid, result: Result<()>) -> bool {
    let dir = app.job_dir(id);
    let mut queue = app.queue.lock().unwrap();
    let job = queue
        .jobs
        .iter_mut()
        .find(|job| job.id == id)
        .expect("active job");
    job.stopped = Some(now());
    job.cancel = None;
    job.report.stop();
    match result {
        Ok(()) if let Ok(stamp) = FileStamp::read(&dir.join(OUTPUT)) => {
            job.output_stamp = Some(stamp);
            job.output_bytes = Some(stamp.bytes);
            job.status = Status::Finished;
            job.report.note("Output ready for download", false);
        },
        Ok(()) => {
            job.status = Status::Failed;
            let message =
                "The output could not be found. The uploaded video is still available for retry.";
            job.error = Some(message.into());
            job.report.note(message, true);
        },
        Err(DomainError::Cancelled) => {
            if job.status == Status::Canceling {
                job.status = Status::Canceled;
                job.report
                    .note("Canceled · verified segments kept for retry", false);
            } else {
                job.status = Status::Paused;
                job.report.note("Paused · verified segments saved", false);
            }
        },
        Err(error) => {
            let message = describe(&error, &dir, &job.settings);
            job.status = Status::Failed;
            job.error = Some(message.clone());
            job.report.note(message, true);
        },
    }
    if let Err(error) = job.save(&dir) {
        job.error = Some(format!("Could not save queue state ({error})."));
        return false;
    }
    job.status == Status::Finished
}

fn start_jobs(app: &App, tasks: &mut JoinSet<()>) {
    let mut queue = app.queue.lock().unwrap();
    let mut available = queue.limit.saturating_sub(queue.running());
    if available == 0 {
        return;
    }
    // Pairings can change while waiting behind another job. Do not start the
    // encoder or consume a slot when no selected identity is still available.
    let issues = super::workers::pairing_issues(
        app,
        queue.jobs.iter().filter(|job| job.status == Status::Queued),
    );
    for job in queue.jobs.iter_mut().filter(|j| j.status == Status::Queued) {
        if available == 0 {
            break;
        }
        let id = job.id;
        if let Some(&reason) = issues.get(&id) {
            job.status = Status::Failed;
            job.error = Some(reason.into());
            job.report.note(reason, true);
            if let Err(error) = job.save(&app.job_dir(id)) {
                job.error = Some(format!("Unable to save the job ({error})."));
            }
            continue;
        }
        let token = app.cancel.child_token();
        job.cancel = Some(token.clone());
        job.status = Status::Running;
        job.started = Some(now());
        job.stopped = None;
        job.report.begin();
        job.report.note("Started", false);
        let spec = job.clone();
        if let Err(e) = job.save(&app.job_dir(id)) {
            job.status = Status::Failed;
            job.cancel = None;
            job.error = Some(format!("Unable to save the job ({e})."));
            continue;
        }
        let target = app.clone();
        available -= 1;
        tasks.spawn(async move {
            use futures::FutureExt;
            let result = std::panic::AssertUnwindSafe(execute(&target, spec, token))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err(invalid("The encoder stopped unexpectedly.")));
            if finish(&target, id, result) {
                let dir = target.job_dir(id);
                // Keep the published file, release temporary video and verified segments.
                let _ = tokio::fs::remove_file(dir.join(SOURCE)).await;
                let _ = tokio::fs::remove_dir_all(dir.join("work")).await;
            }
        });
    }
}

pub async fn drive(app: App) {
    let mut tasks = JoinSet::new();
    while !app.cancel.is_cancelled() {
        start_jobs(&app, &mut tasks);
        tokio::select! {
            () = app.cancel.cancelled() => break,
            () = app.wake.notified() => (),
            Some(_) = tasks.join_next() => (),
        }
    }
    while tasks.join_next().await.is_some() {}
}
