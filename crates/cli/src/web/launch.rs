use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use super::App;
use crate::{Result, invalid};

const MARKER: &str = "<!doctype html><!-- Ferris Swarm private launch shortcut -->";

pub struct Instance {
    _lock: File,
    shortcut: PathBuf,
    published: Option<String>,
}

fn open(path: &Path, no_open: bool) {
    println!(
        "Ferris Swarm · open the private shortcut at {}",
        path.display()
    );
    if no_open {
        return;
    }
    let browser = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer.exe"
    } else {
        "xdg-open"
    };
    // A private file avoids putting the access secret on the command line.
    if let Ok(mut child) = Command::new(browser).arg(path).spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    } else {
        eprintln!("Could not start the browser. Open the shortcut above.");
    }
}

pub fn acquire(root: &Path, no_open: bool) -> Result<Option<Instance>> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("web.lock"))?;
    let shortcut = root.join("open.html");
    if let Ok(meta) = shortcut.symlink_metadata()
        && (!meta.is_file()
            || meta.len() > 2048
            || !fs::read_to_string(&shortcut)?.starts_with(MARKER))
    {
        return Err(invalid(
            "The web data directory already contains an unrelated open.html. Choose another directory.",
        ));
    }
    match lock.try_lock() {
        Ok(()) => {
            if shortcut.is_file() {
                fs::remove_file(&shortcut)?;
            }
            Ok(Some(Instance {
                _lock: lock,
                shortcut,
                published: None,
            }))
        },
        Err(std::fs::TryLockError::WouldBlock) => {
            if !shortcut.is_file() {
                return Err(invalid(
                    "Ferris Swarm is starting. Try opening it again in a moment.",
                ));
            }
            open(&shortcut, no_open);
            Ok(None)
        },
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

impl Instance {
    pub fn publish(&mut self, app: &App, no_open: bool) -> Result<()> {
        // The random, per-process key is sent only in the fragment. The browser
        // exchanges it for tab-local state and immediately removes the fragment.
        let mut file = tempfile::NamedTempFile::new_in(&app.root)?;
        let url = format!("http://{}/#{}", app.authority, app.session);
        let page = format!(
            r#"{MARKER}<meta charset="utf-8"><meta name="referrer" content="no-referrer"><meta http-equiv="refresh" content="0; url={url}"><title>Ferris Swarm</title><a href="{url}">Open Ferris Swarm</a>"#
        );
        file.write_all(page.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(&self.shortcut)
            .map_err(|e| e.error)?;
        self.published = Some(page);
        open(&self.shortcut, no_open);
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(page) = &self.published
            && let Ok(meta) = self.shortcut.symlink_metadata()
            && meta.is_file()
            && meta.len() == page.len() as u64
            && fs::read_to_string(&self.shortcut).as_ref().ok() == Some(page)
        {
            let _ = fs::remove_file(&self.shortcut);
        }
    }
}
