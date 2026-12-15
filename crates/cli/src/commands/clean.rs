use std::{fs, io, path::Path};

use ferris_swarm_domain::chunk::FileStamp;
use ferris_swarm_scheduler::{ManifestStore, manifest::SavedJob};

use crate::{Result, invalid};

// Only count regular files under this job. Do not follow links to source media.
fn cache_size(dir: &Path) -> io::Result<u64> {
    let mut bytes = 0_u64;
    let mut dirs = vec![dir.to_owned()];
    while let Some(path) = dirs.pop() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                bytes = bytes.saturating_add(entry.metadata()?.len());
            }
        }
    }
    Ok(bytes)
}

fn status(job: &SavedJob) -> &'static str {
    if !job.scan_complete {
        "scan incomplete"
    } else if job.committed < job.planned {
        "encode incomplete"
    } else if let Some(stamp) = job.published_output {
        if FileStamp::read(&job.output).ok() == Some(stamp) {
            "finished"
        } else {
            "output changed or missing"
        }
    } else {
        "all chunks recorded"
    }
}

pub fn run(root: &Path, remove: Option<&str>) -> Result<()> {
    let mut entries = match fs::read_dir(root) {
        Ok(entries) => entries.collect::<io::Result<Vec<_>>>()?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err.into()),
    };
    entries.sort_by_key(fs::DirEntry::file_name);
    let mut found = false;
    for entry in entries {
        let Some(key) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if key.len() != 64
            || !key.bytes().all(|b| b.is_ascii_hexdigit())
            || !entry.file_type()?.is_dir()
            || remove.is_some_and(|id| id != key)
        {
            continue;
        }
        let dir = entry.path();
        let path = dir.join("manifest.json");
        if !path.is_file() || path.is_symlink() {
            continue;
        }
        found = true;
        let guard = match ManifestStore::try_lock(&dir) {
            Ok(lock) => lock,
            Err(e) if remove.is_some() => return Err(e),
            Err(_) => {
                println!("{key}  locked");
                continue;
            },
        };
        let job = match guard.inspect() {
            Ok(saved) => saved,
            Err(e) if remove.is_some() => return Err(e),
            Err(e) => {
                eprintln!("{key}  unreadable  {e}");
                continue;
            },
        };
        if remove.is_some() {
            fs::remove_dir_all(dir)?;
            println!("Removed saved chunks and logs for {key}.");
            return Ok(());
        }
        let size = cache_size(&dir).map_or_else(
            |_| "unknown size".into(),
            |bytes| format!("{:.2} MiB", bytes as f64 / 1_048_576.0),
        );
        println!(
            "{key}  {}  {}/{} chunks recorded  {size}\n  {} · CRF {}  {} → {}",
            status(&job),
            job.committed,
            job.planned,
            job.spec.codec,
            job.spec.rate_control.format_crf(),
            job.source.display(),
            job.output.display()
        );
    }
    if remove.is_some() {
        return Err(invalid(
            "provide a full job key listed by ferris-swarm clean with the same --work-dir",
        ));
    }
    if !found {
        println!("No saved jobs in {}.", root.display());
    }
    Ok(())
}
