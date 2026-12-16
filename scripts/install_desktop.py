#!/usr/bin/env python3
"""Install or refresh the Ferris Swarm launcher for the current Linux desktop."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
MARKER = "# Installed by Ferris Swarm"
APP_ID = "io.github.master_of_zen.FerrisSwarm"


def desktop_path(path, *, command=False):
    value = str(path)
    if any(c in value for c in "\r\n"):
        raise SystemExit("Choose a data directory without line breaks.")
    if command:
        # Quote a single Exec argument according to the Desktop Entry specification.
        value = "".join("\\" + c if c in '\\$"' + chr(96) else c for c in value)
        value = '"' + value.replace("%", "%%") + '"'
    return value.replace("\\", "\\\\")


def replace_file(source, target, mode):
    # Atomic replacement lets a running server finish with its current binary.
    with tempfile.TemporaryDirectory(dir=target.parent) as directory:
        staged = Path(directory) / target.name
        shutil.copyfile(source, staged)
        staged.chmod(mode)
        staged.replace(target)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Install a prebuilt ferris-swarm binary")
    args = parser.parse_args()
    if not sys.platform.startswith("linux"):
        parser.error("This desktop installer is for Linux. Use the web subcommand on other systems.")
    for tool in ("ffmpeg", "ffprobe", "xdg-open"):
        if not shutil.which(tool):
            parser.error(f"Install {tool} before installing the dashboard.")

    data = Path(os.getenv("XDG_DATA_HOME") or Path.home() / ".local/share").resolve()
    app = data / "ferris-swarm" / "desktop"
    executable = app / "ferris-swarm"
    icon = app / "ferris-swarm.svg"
    entry = data / "applications" / (APP_ID + ".desktop")
    if entry.is_symlink() or (entry.exists() and not entry.read_text().startswith(MARKER + "\n")):
        parser.error(f"A different launcher already exists at {entry}")
    if app.is_symlink() or (app.exists() and any(app.iterdir()) and not (app / ".managed").is_file()):
        parser.error(f"Choose another data directory. Existing files in {app} are unmanaged.")

    source = args.binary
    if source is None:
        target = Path(os.getenv("CARGO_TARGET_DIR") or ROOT / "target").resolve()
        env = dict(os.environ, CARGO_TARGET_DIR=str(target))
        subprocess.run(["cargo", "build", "--release", "--locked", "--bin", "ferris-swarm"],
                       cwd=ROOT, check=True, env=env)
        source = target / "release" / "ferris-swarm"
    subprocess.run([source.resolve(), "web", "--help"], stdout=subprocess.DEVNULL, check=True)

    content = f"""{MARKER}
[Desktop Entry]
Type=Application
Name=Ferris Swarm
GenericName=Video Encoder
Comment=Encode videos and manage workers in your browser
Exec={desktop_path(executable, command=True)} web
Path={desktop_path(app)}
Icon={desktop_path(icon)}
Terminal=false
Categories=AudioVideo;Video;AudioVideoEditing;
Keywords=encoding;video;AV1;H264;HEVC;FFmpeg;
"""
    with tempfile.TemporaryDirectory() as temp:
        desktop = Path(temp) / entry.name
        desktop.write_text(content)
        if shutil.which("desktop-file-validate"):
            subprocess.run(["desktop-file-validate", desktop], check=True)
        app.mkdir(parents=True, exist_ok=True)
        entry.parent.mkdir(parents=True, exist_ok=True)
        (app / ".managed").touch()
        replace_file(source, executable, 0o755)
        replace_file(ROOT / "crates/cli/src/web/app.svg", icon, 0o644)
        replace_file(desktop, entry, 0o644)
    print(f"Installed {entry}")
    print("Open Ferris Swarm from Applications to start or reconnect to the dashboard.")


if __name__ == "__main__":
    main()
