use crate::{Result, invalid};
use ferris_swarm_scheduler::ManifestStore;
use std::{fs, io::ErrorKind, path::Path};

pub fn run(root: &Path, remove: Option<&str>) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound && remove.is_none() => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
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
        let _guard = match ManifestStore::try_lock(&dir) {
            Ok(lock) => lock,
            Err(e) if remove.is_some() => return Err(e),
            Err(_) => {
                println!("{key}  locked");
                continue;
            },
        };
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(path)?)
            .map_err(|_| invalid(format!("invalid manifest in {key}")))?;
        if saved["job_id"].as_str() != Some(&key) || !saved["chunks"].is_array() {
            continue;
        }
        if remove.is_some() {
            fs::remove_dir_all(dir)?;
            println!("Removed {key}");
            return Ok(());
        }
        let status = saved["scan_state"]["status"].as_str().unwrap_or("unknown");
        let output = saved["output_path"].as_str().unwrap_or("unknown");
        println!("{key}  scan {status}  {output}");
    }
    if remove.is_some() {
        return Err(invalid(
            "provide a full job key listed by ferris-swarm clean",
        ));
    }
    Ok(())
}
