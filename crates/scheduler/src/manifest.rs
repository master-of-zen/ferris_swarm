//! Durable job state. The job lock remains held through verification and final remux.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferris_swarm_domain::chunk::FileStamp;
use ferris_swarm_domain::traits::SplitOptions;
use ferris_swarm_domain::{
    ChunkPlan, ChunkReceipt, DomainError, EncodeSpec, JobConfig, MediaPipeline, SPLITTER_VERSION,
    ScanState, SourceMetadata,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::ResumePolicy;

// Stored alongside the chunks so --fresh discards both together.
const COMMIT_LOG: &str = "chunks/commits.jsonl";

#[derive(Debug)]
struct Identity {
    source: PathBuf,
    output: PathBuf,
    size: u64,
    fingerprint: String,
    key: String,
}

impl Identity {
    fn read(source: &Path, output: &Path) -> io::Result<Self> {
        const WINDOW: u64 = 64 * 1024;
        let source = source.canonicalize()?;
        let output = output_location(output)?;
        if source == output || output.is_dir() {
            return Err(io::Error::other(
                "output must be a file distinct from the source",
            ));
        }
        let mut file = File::open(&source)?;
        let size = file.metadata()?.len();
        let mut sample = Vec::with_capacity((3 * WINDOW) as usize);
        if size < 3 * WINDOW {
            file.take(3 * WINDOW).read_to_end(&mut sample)?;
        } else {
            for offset in [0, (size - WINDOW) / 2, size - WINDOW] {
                file.seek(SeekFrom::Start(offset))?;
                let start = sample.len();
                sample.resize(start + WINDOW as usize, 0);
                file.read_exact(&mut sample[start..])?;
            }
        }
        let digest = Sha256::digest(&sample);
        let key = Sha256::new()
            .chain_update(size.to_be_bytes())
            .chain_update(digest)
            .chain_update(output.as_os_str().as_encoded_bytes())
            .finalize();
        Ok(Self {
            source,
            output,
            size,
            fingerprint: hex::encode(digest),
            key: hex::encode(key),
        })
    }
}

// Deriving a job key for a preview must not create output directories. Resolve
// symlinks in the existing ancestor, then append the still-missing components.
fn output_location(output: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(output)?;
    let mut ancestor = absolute.as_path();
    while !ancestor.try_exists()? {
        ancestor = ancestor
            .parent()
            .ok_or_else(|| io::Error::other("missing output parent"))?;
    }
    if ancestor != absolute && !ancestor.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            ancestor.display()
        )));
    }
    let mut resolved = ancestor.canonicalize()?;
    for component in absolute
        .strip_prefix(ancestor)
        .expect("ancestor is a prefix")
        .components()
    {
        if component == std::path::Component::ParentDir {
            resolved.pop();
        } else {
            resolved.push(component);
        }
    }
    Ok(resolved)
}

/// Computes the stable work directory name, independent of encoding flags.
pub fn compute_job_key(source: &Path, output: &Path) -> Result<String, DomainError> {
    Identity::read(source, output)
        .map(|id| id.key)
        .map_err(Into::into)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChunkRecord {
    pub plan: ChunkPlan,
    pub output_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub job_id: String,
    pub source_path: PathBuf,
    pub output_path: PathBuf,
    source_size: u64,
    source_fingerprint: String,
    splitter_version: u32,
    pub split_options: SplitOptions,
    pub encode_spec: EncodeSpec,
    pub locked_compatibility_hash: Option<String>,
    pub scan_state: ScanState,
    pub chunks: Vec<ChunkRecord>,
    #[serde(default)]
    pub published_output: Option<FileStamp>,
}

/// A read-only view of saved progress, including completions recorded between snapshots.
/// Counts describe the journal. Resuming separately rechecks the files on disk.
#[derive(Debug)]
pub struct SavedJob {
    pub source: PathBuf,
    pub output: PathBuf,
    pub spec: EncodeSpec,
    pub compatibility_hash: Option<String>,
    pub scan_complete: bool,
    pub planned: usize,
    pub committed: usize,
    pub published_output: Option<FileStamp>,
}

impl Manifest {
    /// Replay verified completions since the last snapshot. A crash after publishing
    /// the snapshot but before removing the log can leave the same records in both.
    fn replay_commits(&mut self, dir: &Path) -> Result<(), DomainError> {
        let bytes = match fs::read(dir.join(COMMIT_LOG)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if !line.ends_with(b"\n") {
                break; // Incomplete final write, never acknowledged to the caller.
            }
            let record: ChunkRecord = serde_json::from_slice(line)
                .map_err(|e| DomainError::InvalidInput(format!("invalid chunk commit: {e}")))?;
            let id = record.plan.chunk_id as usize;
            if id == self.chunks.len() && matches!(self.scan_state, ScanState::Scanning { .. }) {
                self.append(record.plan)?;
            } else if self.chunks.get(id).is_none_or(|r| r.plan != record.plan) {
                return Err(DomainError::InvalidInput(
                    "chunk commit does not match scan".into(),
                ));
            }
            if record.output_sha256.is_some() {
                // prepare() re-hashes these files just like all other saved chunks.
                self.chunks[id].output_sha256 = record.output_sha256;
            }
        }
        Ok(())
    }

    fn scanning_state(&self) -> ScanState {
        let last = self.chunks.last().map(|r| &r.plan);
        ScanState::Scanning {
            last_emitted_chunk_id: last.map(|p| p.chunk_id),
            last_emitted_end_frame: last.map_or(0, |p| p.end_frame),
            last_emitted_end_pts_us: last.map_or(0, |p| p.trim_end_pts_us),
        }
    }

    fn check_resume_compatibility(&self, id: &Identity) -> Result<(), DomainError> {
        if self.job_id != id.key
            || self.output_path != id.output
            || self.source_size != id.size
            || self.source_fingerprint != id.fingerprint
            || self.splitter_version != SPLITTER_VERSION
            || self
                .locked_compatibility_hash
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err(DomainError::InvalidInput(
                "incompatible manifest, use --fresh".into(),
            ));
        }
        for (i, record) in self.chunks.iter().enumerate() {
            check_plan(&self.chunks[..i], &record.plan)?;
        }
        let valid = match self.scan_state {
            ScanState::Complete { total_chunks } => {
                total_chunks > 0 && total_chunks as usize == self.chunks.len()
            },
            ScanState::Scanning { .. } => self.scan_state == self.scanning_state(),
        };
        if !valid {
            return Err(DomainError::InvalidInput(
                "inconsistent manifest scan state".into(),
            ));
        }
        Ok(())
    }

    pub fn append(&mut self, plan: ChunkPlan) -> Result<(), DomainError> {
        check_plan(&self.chunks, &plan)?;
        self.chunks.push(ChunkRecord {
            plan,
            output_sha256: None,
        });
        self.scan_state = self.scanning_state();
        Ok(())
    }

    pub fn check_end(&self, total: u32, frames: u64) -> Result<(), DomainError> {
        if total as usize != self.chunks.len()
            || self
                .chunks
                .last()
                .is_none_or(|r| r.plan.end_frame != frames)
        {
            return Err(DomainError::InvalidInput(
                "scan does not cover the source exactly".into(),
            ));
        }
        Ok(())
    }
}

fn check_plan(previous: &[ChunkRecord], plan: &ChunkPlan) -> Result<(), DomainError> {
    // end_frame is exclusive. Replaying the splitter must produce the exact same next cut.
    if plan.chunk_id as usize != previous.len()
        || plan.start_frame != previous.last().map_or(0, |r| r.plan.end_frame)
        || previous
            .last()
            .is_some_and(|r| r.plan.trim_end_pts_us != plan.trim_start_pts_us)
        || plan.expected_frames == 0
        || plan.end_frame.checked_sub(plan.start_frame) != Some(plan.expected_frames)
    {
        return Err(DomainError::InvalidInput(format!(
            "non-contiguous scan at chunk {}",
            plan.chunk_id
        )));
    }
    Ok(())
}

/// Releases the job lock when the last owner finishes using the job directory.
#[derive(Debug)]
pub struct JobLock {
    file: File,
    dir: PathBuf,
}

impl Drop for JobLock {
    fn drop(&mut self) {
        // A concurrent subprocess launch can briefly inherit the descriptor before exec.
        // Unlock explicitly so an immediate resume need not wait for that copy to close.
        if let Err(error) = self.file.unlock() {
            tracing::warn!(%error, "failed to unlock job");
        }
    }
}

/// Exclusive owner of one job's manifest, committed chunks and attempt logs.
#[derive(Debug)]
pub struct ManifestStore {
    pub(crate) dir: PathBuf,
    lock: Arc<JobLock>,
    pub(crate) data: Manifest,
    recorded_plans: usize,
}

impl JobLock {
    // Use the locked directory for all reads, including read-only inspection.
    fn snapshot(&self) -> Result<Manifest, DomainError> {
        let path = self.dir.join("manifest.json");
        if !path.symlink_metadata()?.is_file() {
            return Err(DomainError::InvalidInput(
                "expected a regular manifest file".into(),
            ));
        }
        let saved: Manifest = serde_json::from_slice(&fs::read(path)?).map_err(|e| {
            DomainError::InvalidInput(format!("invalid manifest: {e}. Use --fresh to start over."))
        })?;
        if self.dir.file_name().and_then(|n| n.to_str()) != Some(saved.job_id.as_str()) {
            return Err(DomainError::InvalidInput(
                "job ID does not match its directory".into(),
            ));
        }
        Ok(saved)
    }

    fn resumable(&self, id: &Identity) -> Result<Manifest, DomainError> {
        let mut saved = self.snapshot()?;
        saved.check_resume_compatibility(id)?;
        saved.replay_commits(&self.dir)?;
        Ok(saved)
    }

    /// Inspect the on-disk records even when the source has been moved or deleted.
    pub fn inspect(&self) -> Result<SavedJob, DomainError> {
        let mut saved = self.snapshot()?;
        saved.replay_commits(&self.dir)?;
        Ok(saved.into())
    }
}

impl From<Manifest> for SavedJob {
    fn from(saved: Manifest) -> Self {
        Self {
            source: saved.source_path,
            output: saved.output_path,
            spec: saved.encode_spec,
            compatibility_hash: saved.locked_compatibility_hash,
            scan_complete: matches!(saved.scan_state, ScanState::Complete { .. }),
            planned: saved.chunks.len(),
            committed: saved
                .chunks
                .iter()
                .filter(|c| c.output_sha256.is_some())
                .count(),
            published_output: saved.published_output,
        }
    }
}

impl ManifestStore {
    /// Check the same source identity, scan and journal as a real resume, without
    /// creating a job or output directory. A fresh run only needs the output stamp.
    pub fn preview(
        root: &Path,
        source: &Path,
        output: &Path,
        policy: ResumePolicy,
    ) -> Result<Option<SavedJob>, DomainError> {
        let id = Identity::read(source, output)?;
        let dir = root.join(&id.key);
        if !dir.join("manifest.json").try_exists()? {
            return Ok(None);
        }
        let lock = Self::try_lock(&dir)?;
        let saved = if policy == ResumePolicy::Fresh {
            lock.snapshot()?
        } else {
            lock.resumable(&id)?
        };
        Ok(Some(saved.into()))
    }

    /// Acquires the same non-blocking lock used by a running job. Keep it alive while cleaning.
    pub fn try_lock(dir: &Path) -> Result<JobLock, DomainError> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".lock"))?;
        file.try_lock()
            .map_err(|err| DomainError::Io(format!("cannot lock {}: {err}", dir.display())))?;
        Ok(JobLock {
            file,
            dir: dir.to_owned(),
        })
    }

    pub(crate) fn open(cfg: &JobConfig) -> Result<Self, DomainError> {
        if let Some(parent) = cfg.output_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                DomainError::Io(format!(
                    "cannot create output directory {} ({err})",
                    parent.display()
                ))
            })?;
        }
        let id = Identity::read(&cfg.source_path, &cfg.output_path)?;
        let dir = cfg.work_dir.join(&id.key);
        fs::create_dir_all(&dir)?;
        let dir = dir.canonicalize()?;
        if id.source.starts_with(&dir) || id.output.starts_with(&dir) {
            return Err(DomainError::InvalidInput(
                "source and output must be outside the job directory".into(),
            ));
        }
        let lock = Arc::new(Self::try_lock(&dir)?);
        let path = dir.join("manifest.json");
        let data = if cfg.resume_policy != ResumePolicy::Fresh && path.try_exists()? {
            let mut saved = lock.resumable(&id)?;
            if cfg.resume_policy == ResumePolicy::Safe {
                let diffs = saved.encode_spec.diff(&cfg.spec);
                if !diffs.is_empty() {
                    return Err(DomainError::ResumeSpecMismatch { diffs });
                }
            }
            saved.source_path = id.source;
            saved
        } else if cfg.resume_policy == ResumePolicy::UseManifestSpec {
            return Err(DomainError::InvalidEncodeSpec(
                "no saved job for these paths. Check --work-dir or omit --resume to start a new job.".into(),
            ));
        } else {
            Manifest {
                job_id: id.key,
                source_path: id.source,
                output_path: id.output,
                source_size: id.size,
                source_fingerprint: id.fingerprint,
                splitter_version: SPLITTER_VERSION,
                encode_spec: cfg.spec.clone(),
                locked_compatibility_hash: None,
                split_options: SplitOptions {
                    resume_after_frame: None,
                    sub_gop_max_byte_ratio: cfg.sub_gop_max_byte_ratio,
                    sub_gop_max_frame_ratio: cfg.sub_gop_max_frame_ratio,
                    max_merged_frames: cfg.max_merged_frames,
                    max_merged_bytes: cfg.max_merged_bytes,
                },
                scan_state: ScanState::Scanning {
                    last_emitted_chunk_id: None,
                    last_emitted_end_frame: 0,
                    last_emitted_end_pts_us: 0,
                },
                chunks: Vec::new(),
                published_output: None,
            }
        };
        data.encode_spec.validate()?;
        Ok(Self {
            dir,
            lock,
            recorded_plans: data.chunks.len(),
            data,
        })
    }

    /// Persist just the completed record and any missing scan prefix. A later chunk
    /// can finish first, so include preceding plans without marking them as encoded.
    pub(crate) async fn complete(&mut self, chunk: u32, hash: String) -> Result<(), DomainError> {
        let id = chunk as usize;
        let mut bytes = Vec::new();
        let mut completed = self.data.chunks[id].clone();
        completed.output_sha256 = Some(hash);
        let start = self.recorded_plans.min(id);
        for record in self.data.chunks[start..id].iter().chain([&completed]) {
            serde_json::to_writer(&mut bytes, record).map_err(io::Error::other)?;
            bytes.push(b'\n');
        }
        let path = self.dir.join(COMMIT_LOG);
        let lock = self.lock.clone();
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            let _lock = lock;
            let mut log = File::options().append(true).create(true).open(path)?;
            log.write_all(&bytes)?;
            log.sync_data()
        })
        .await
        .map_err(|e| DomainError::Io(e.to_string()))??;
        self.recorded_plans = self.recorded_plans.max(id + 1);
        self.data.chunks[id] = completed;
        Ok(())
    }

    pub(crate) async fn flush(&mut self) -> Result<(), DomainError> {
        let data = self.data.clone();
        let dir = self.dir.clone();
        let lock = self.lock.clone();
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            // Keep the lock even if the caller drops the future while fsync is pending.
            let _lock = lock;
            let mut tmp = NamedTempFile::new_in(&dir)?;
            {
                let mut writer = io::BufWriter::new(&mut tmp);
                serde_json::to_writer(&mut writer, &data)?;
                writer.flush()?;
            }
            tmp.as_file().sync_all()?;
            tmp.persist(dir.join("manifest.json"))?;
            #[cfg(unix)]
            File::open(&dir)?.sync_all()?;
            match fs::remove_file(dir.join(COMMIT_LOG)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            }
        })
        .await
        .map_err(|e| DomainError::Io(e.to_string()))??;
        self.recorded_plans = self.data.chunks.len();
        Ok(())
    }

    pub(crate) async fn prepare(&mut self, fresh: bool) -> Result<(), DomainError> {
        for name in ["attempts", "chunks", "logs"] {
            let path = self.dir.join(name);
            if fresh || name == "attempts" {
                match tokio::fs::remove_dir_all(&path).await {
                    Ok(()) => (),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            tokio::fs::create_dir_all(path).await?;
        }
        for record in &mut self.data.chunks {
            if let Some(expected) = &record.output_sha256 {
                let path = chunk_path(&self.dir, record.plan.chunk_id);
                match hash_file(&path).await {
                    Ok((_, actual)) if actual == *expected => (),
                    Ok(_) => record.output_sha256 = None,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => record.output_sha256 = None,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn log_failure(
        &self,
        chunk: u32,
        attempt: Uuid,
        error: &DomainError,
    ) -> Result<(), DomainError> {
        let path = self.dir.join("logs").join(format!("{chunk}_{attempt}.log"));
        let detail = match error {
            DomainError::EncodeFailed { stderr_tail, .. } => format!("{error}\n{stderr_tail}"),
            _ => error.to_string(),
        };
        tokio::fs::write(path, detail).await.map_err(Into::into)
    }
}

pub(crate) fn chunk_path(dir: &Path, id: u32) -> PathBuf {
    dir.join("chunks").join(format!("{id}.mkv"))
}

async fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 65536];
    let mut size = 0;
    loop {
        let count = file.read(&mut buf).await?;
        if count == 0 {
            break;
        }
        hash.update(&buf[..count]);
        size += count as u64;
    }
    Ok((size, hex::encode(hash.finalize())))
}

pub(crate) async fn commit_chunk_part(
    media: &dyn MediaPipeline,
    part: &Path,
    destination: &Path,
    plan: &ChunkPlan,
    spec: &EncodeSpec,
    meta: &SourceMetadata,
    receipt: &ChunkReceipt,
) -> Result<(), DomainError> {
    let (size, hash) = hash_file(part).await?;
    if size == 0
        || size != receipt.encoded_bytes
        || hash != receipt.output_sha256
        || receipt.encoded_frames != plan.expected_frames
    {
        return Err(DomainError::ChunkVerificationFailed {
            chunk_id: plan.chunk_id,
            reason: "encoded bytes, hash or frames differ from receipt".into(),
        });
    }
    let info = media.verify_encoded_chunk(part, plan, spec, meta).await?;
    if info.frame_count != plan.expected_frames {
        return Err(DomainError::ChunkVerificationFailed {
            chunk_id: plan.chunk_id,
            reason: "incorrect frame count".into(),
        });
    }
    // No cancellation point between publishing the file and recording its hash in the dispatcher.
    fs::rename(part, destination).map_err(Into::into)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn duplicate_descriptor_does_not_hold_a_finished_jobs_lock() {
        let dir = tempfile::tempdir().unwrap();
        let owner = ManifestStore::try_lock(dir.path()).unwrap();
        let inherited = owner.file.try_clone().unwrap();
        assert!(ManifestStore::try_lock(dir.path()).is_err());
        drop(owner);
        let resumed = ManifestStore::try_lock(dir.path()).unwrap();
        drop(inherited);
        assert!(ManifestStore::try_lock(dir.path()).is_err());
        drop(resumed);
    }
}
