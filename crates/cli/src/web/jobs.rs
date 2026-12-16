//! The managed web library never uses a browser filename as a path.
use std::{fs, io, path::Path, sync::Arc};

use ferris_swarm_domain::{Codec, DomainError, JobEvent, LocalMode, PixelFormat};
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

    pub fn validate(&self, config: &Config) -> Result<()> {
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
        encode::requested_spec(&self.config(config), &self.args(Path::new(""), false))?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Video {
    pub width: u32,
    pub height: u32,
    pub duration: Option<f64>,
    pub codec: String,
    pub format: String,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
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

    fn startable(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Paused | Self::Failed | Self::Canceled
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    pub name: String,
    pub bytes: u64,
    pub video: Video,
    pub settings: Settings,
    pub status: Status,
    pub output_bytes: Option<u64>,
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
    pub fn new(name: String, bytes: u64, video: Video, settings: Settings, start: bool) -> Self {
        let mut report = Report::default();
        report.note("Video added", false);
        Self {
            id: Uuid::new_v4(),
            name,
            bytes,
            video,
            settings,
            status: if start { Status::Queued } else { Status::Ready },
            created: now(),
            started: None,
            stopped: None,
            error: None,
            output_bytes: None,
            report,
            fresh: false,
            cancel: None,
        }
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        save_json(&dir.join(RECORD), self)
    }

    // A stopped app must not silently resume a remote transfer on the next launch.
    fn recover(&mut self, dir: &Path) {
        if self.status.active() || self.status == Status::Queued {
            self.report.stop();
            self.stopped = Some(now());
            if let Some(size) = regular(&dir.join(OUTPUT)).filter(|n| *n > 0) {
                // Only the final atomic remux creates this file.
                self.status = Status::Finished;
                self.output_bytes = Some(size);
            } else {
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
            if regular(&dir.join(OUTPUT)) != self.output_bytes || self.output_bytes.is_none() {
                self.error = Some("The saved output is missing or has changed.".into());
            }
        } else if regular(&dir.join(SOURCE)) != Some(self.bytes) {
            self.status = Status::Failed;
            self.error = Some(
                "The uploaded video is missing or changed. Add the original file again.".into(),
            );
        }
    }

    // Persist changes before acknowledging them or sending a cancellation.
    pub fn action(&mut self, dir: &Path, request: Action) -> Result<()> {
        let mut next = self.clone();
        let mut stop = false;
        match request {
            Action::Start if self.status.startable() => {
                if regular(&dir.join(SOURCE)) != Some(self.bytes) {
                    return Err(invalid(
                        "The uploaded file is missing. Add the original video again.",
                    ));
                }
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
            Action::Configure { settings, restart } if self.status.startable() => {
                let mut same_encode = self.settings.clone();
                same_encode.mode = settings.mode;
                same_encode.workers.clone_from(&settings.workers);
                let changed = same_encode != settings;
                if !restart && changed && self.report.verified > 0 {
                    return Err(invalid(
                        "Changing the encode settings requires starting over.",
                    ));
                }
                next.fresh |= changed || restart;
                next.settings = settings;
                next.status = Status::Ready;
                next.error = None;
                if next.fresh {
                    next.report = Report::default();
                    next.started = None;
                    next.stopped = None;
                }
                next.report.note("Settings saved", false);
            },
            _ => {
                return Err(invalid(
                    "This action is no longer available. Check the current job status.",
                ));
            },
        }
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
    Configure { settings: Settings, restart: bool },
}

pub struct Queue {
    pub jobs: Vec<Job>,
    pub limit: usize,
}

impl Queue {
    pub fn load(root: &Path) -> Result<Self> {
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
            job.recover(&path);
            jobs.push(job);
        }
        jobs.sort_by_key(|j| j.created);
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
    if regular(&dir.join(SOURCE)) != Some(job.bytes) {
        return Err(invalid(
            "Uploaded video changed or went missing. Add it again.",
        ));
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
        Ok(()) => {
            job.output_bytes = regular(&dir.join(OUTPUT));
            job.status = Status::Finished;
            job.report.note("Output ready for download", false);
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
    let available = queue.limit.saturating_sub(queue.running());
    for job in queue
        .jobs
        .iter_mut()
        .filter(|j| j.status == Status::Queued)
        .take(available)
    {
        let id = job.id;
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
