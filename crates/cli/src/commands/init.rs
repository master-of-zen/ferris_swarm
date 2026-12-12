use crate::{Result, config::EXAMPLE, invalid};
use std::{fs, io::Write, path::Path};

pub fn run(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::File::create_new(path)
        .map_err(|e| invalid(format!("cannot create {} ({e})", path.display())))?;
    file.write_all(EXAMPLE.as_bytes())?;
    println!("Created {}", path.display());
    Ok(())
}
