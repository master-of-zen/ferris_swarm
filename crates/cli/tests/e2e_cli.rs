//! Exercise the installed command surface using isolated user and job directories.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use tempfile::{TempDir, tempdir};

fn cli(tmp: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ferris-swarm"));
    cmd.current_dir(tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("cfg"))
        .env("XDG_CACHE_HOME", tmp.path().join("cache"))
        .env("HOME", tmp.path())
        .env_remove("FERRIS_SWARM_TOKEN");
    cmd
}

fn run(tmp: &TempDir, args: &[&str], code: i32) -> Output {
    let out = cli(tmp).args(args).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn fixture(tmp: &TempDir) {
    assert!(
        Command::new("ffmpeg")
            .current_dir(tmp.path())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=24:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
                "input.mkv"
            ])
            .status()
            .unwrap()
            .success()
    );
}

fn verify(tmp: &TempDir, file: &str, codec: &str) {
    let out = Command::new("ffprobe")
        .current_dir(tmp.path())
        .args([
            "-v",
            "error",
            "-count_frames",
            "-show_entries",
            "stream=codec_name,nb_read_frames",
            "-of",
            "json",
            file,
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["streams"][0]["codec_name"], codec);
    assert_eq!(data["streams"][0]["nb_read_frames"], "48");
    assert_eq!(data["streams"][1]["codec_name"], "aac");
}

#[test]
fn zero_configuration_encode_resume_and_lock_aware_cleanup() {
    let tmp = tempdir().unwrap();
    fixture(&tmp);
    run(&tmp, &["encode", "input.mkv", "output.mkv"], 0);
    verify(&tmp, "output.mkv", "av1");
    let mismatch = run(
        &tmp,
        &[
            "encode",
            "input.mkv",
            "output.mkv",
            "--no-mdns",
            "--crf",
            "24",
        ],
        5,
    );
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("crf: 28 -> 24"));
    let resumed = run(
        &tmp,
        &[
            "encode",
            "input.mkv",
            "output.mkv",
            "--no-mdns",
            "--crf",
            "24",
            "--resume",
            "--progress=json",
        ],
        0,
    );
    let events: Vec<serde_json::Value> = String::from_utf8(resumed.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().all(|e| e["event"] != "chunk_dispatched"));
    assert_eq!(events.last().unwrap()["event"], "job_completed");
    let jobs = String::from_utf8(run(&tmp, &["clean"], 0).stdout).unwrap();
    let key = jobs.split_whitespace().next().unwrap();
    let dir = tmp.path().join("cache/ferris-swarm/jobs").join(key);
    let lock = ferris_swarm_scheduler::ManifestStore::try_lock(&dir).unwrap();
    run(&tmp, &["clean", "--remove", key], 1);
    drop(lock);
    run(&tmp, &["clean", "--remove", key], 0);
    assert!(!dir.exists());
    assert!(tmp.path().join("output.mkv").exists());
    assert!(
        fs::read_dir(tmp.path().join("cache/ferris-swarm/logs"))
            .unwrap()
            .any(|e| e.unwrap().metadata().unwrap().len() > 0)
    );
}

#[test]
fn migration_config_precedence_and_unpaired_diagnostics() {
    let tmp = tempdir().unwrap();
    for legacy in ["--slots", "--encoder-params"] {
        let out = run(&tmp, &["encode", "a", "b", legacy, "1"], 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("replace"));
    }
    let user = tmp.path().join("cfg/ferris-swarm");
    fs::create_dir_all(&user).unwrap();
    fs::write(user.join("config.toml"), "[node]\naddress = 'legacy'").unwrap();
    run(&tmp, &["clean"], 2);
    run(&tmp, &["init"], 0);
    run(&tmp, &["init"], 2);
    run(&tmp, &["clean"], 0);
    run(&tmp, &["workers", "--local", "off", "--no-mdns"], 3);
    fs::write(tmp.path().join("bad.toml"), "[worker]\nunknown = true").unwrap();
    run(&tmp, &["clean", "--config", "bad.toml"], 2);
    fs::write(
        user.join("peers.toml"),
        "[[peers]]\nworker_id='wrong'\nendpoint='http://localhost:8443'\ntoken='private'",
    )
    .unwrap();
    let out = run(&tmp, &["workers", "--no-mdns", "--local", "off"], 2);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private"));
    fs::write(tmp.path().join("nodes.toml"), "").unwrap();
    run(&tmp, &["workers"], 2);
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn worker(tmp: &TempDir, path: Option<&Path>) -> Server {
    let mut cmd = cli(tmp);
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    let mut server = Server(
        cmd.args([
            "worker",
            "--bind",
            "127.0.0.1:0",
            "--cpu-slots",
            "1",
            "--no-mdns",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap(),
    );
    let mut uri = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut uri)
        .unwrap();
    assert!(uri.starts_with("fswarm://v1/"), "worker did not start");
    let mut pair = cli(tmp).arg("pair").stdin(Stdio::piped()).spawn().unwrap();
    pair.stdin
        .take()
        .unwrap()
        .write_all(uri.as_bytes())
        .unwrap();
    assert!(pair.wait().unwrap().success());
    server
}

#[test]
fn two_scenes_use_both_local_and_paired_workers() {
    let tmp = tempdir().unwrap();
    let _worker = worker(&tmp, None);
    assert!(Command::new("ffmpeg").current_dir(tmp.path()).args([
        "-v","error","-f","lavfi","-i",
        "color=black:s=160x120:r=24:d=2[a];color=white:s=160x120:r=24:d=2[b];[a][b]concat=n=2:v=1:a=0",
        "-c:v","libx264","-preset","ultrafast","-g","24","cut.mkv",
    ]).status().unwrap().success());
    let out = run(
        &tmp,
        &[
            "encode",
            "cut.mkv",
            "both.mkv",
            "--local",
            "on",
            "--codec",
            "x264",
            "--no-mdns",
            "--progress=json",
        ],
        0,
    );
    let events: Vec<serde_json::Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let ids: std::collections::BTreeSet<_> = events
        .iter()
        .filter(|e| e["event"] == "chunk_completed")
        .map(|e| e["worker_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains("local"));
    assert_eq!(events.last().unwrap()["total_frames"], 96);
}

#[test]
fn pinned_pairing_remote_encode_and_wrong_token_diagnostic() {
    let tmp = tempdir().unwrap();
    fixture(&tmp);
    let _worker = worker(&tmp, None);
    let peers = tmp.path().join("cfg/ferris-swarm/peers.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&peers).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let listing = run(
        &tmp,
        &["workers", "--no-mdns", "--local", "off", "--codec", "x264"],
        0,
    );
    assert!(String::from_utf8_lossy(&listing.stdout).contains("1/1 slots free"));
    run(
        &tmp,
        &[
            "encode",
            "input.mkv",
            "remote.mkv",
            "--local",
            "off",
            "--codec",
            "x264",
            "--no-mdns",
        ],
        0,
    );
    verify(&tmp, "remote.mkv", "h264");
    let mut data: toml::Value = toml::from_str(&fs::read_to_string(&peers).unwrap()).unwrap();
    data["peers"][0]["token"] = toml::Value::String("invalid-secret".into());
    fs::write(peers, toml::to_string(&data).unwrap()).unwrap();
    let bad = run(&tmp, &["workers", "--no-mdns", "--local", "off"], 3);
    let status = String::from_utf8_lossy(&bad.stdout);
    assert!(status.contains("authentication failed") && !status.contains("invalid-secret"));
}

#[cfg(unix)]
mod signals {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    // Pause the actual encode command, leaving probes and scene detection untouched.
    fn pause_encoder(tmp: &TempDir) -> PathBuf {
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let shell = bin.join("ffmpeg");
        let ffmpeg = Command::new("sh")
            .args(["-c", "command -v ffmpeg"])
            .output()
            .unwrap();
        let real = String::from_utf8(ffmpeg.stdout).unwrap();
        fs::write(
            &shell,
            format!(
                r#"#!/bin/sh
case " $* " in
  *" -progress "*)
    if [ -f pause ]; then
      echo $$ > encoding.pid
      exec sleep 30
    fi
    ;;
esac
exec '{}' "$@"
"#,
                real.trim()
            ),
        )
        .unwrap();
        fs::set_permissions(shell, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(tmp.path().join("pause"), "").unwrap();
        std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap()
        .into()
    }

    fn wait_for(mut check: impl FnMut() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "timed out waiting for child process"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn signal(child: &mut Child, name: &str) {
        assert!(
            Command::new("kill")
                .arg(name)
                .arg(child.id().to_string())
                .status()
                .unwrap()
                .success()
        );
        wait_for(|| child.try_wait().unwrap().is_some());
        assert_eq!(child.wait().unwrap().code(), Some(130));
    }

    const ARGS: [&str; 6] = [
        "encode",
        "input.mkv",
        "result.mkv",
        "--codec",
        "x264",
        "--no-mdns",
    ];

    #[test]
    fn interrupt_then_resume() {
        let tmp = tempdir().unwrap();
        fixture(&tmp);
        let mut client = Server(
            cli(&tmp)
                .env("PATH", pause_encoder(&tmp))
                .args(ARGS)
                .spawn()
                .unwrap(),
        );
        wait_for(|| tmp.path().join("encoding.pid").exists());
        signal(&mut client.0, "-INT");
        assert!(!tmp.path().join("result.mkv").exists());
        run(&tmp, &ARGS, 0);
        verify(&tmp, "result.mkv", "h264");
    }

    #[test]
    fn disconnected_client_releases_saturated_worker_for_second_client() {
        let tmp = tempdir().unwrap();
        fixture(&tmp);
        let mut service = worker(&tmp, Some(&pause_encoder(&tmp)));
        let mut first = Server(
            cli(&tmp)
                .args(ARGS)
                .args(["--local", "off"])
                .spawn()
                .unwrap(),
        );
        wait_for(|| tmp.path().join("encoding.pid").exists());
        let log = tmp.path().join("second.jsonl");
        let mut second = Server(
            cli(&tmp)
                .args([
                    "encode",
                    "input.mkv",
                    "second.mkv",
                    "--codec",
                    "x264",
                    "--no-mdns",
                    "--progress=json",
                    "--local",
                    "off",
                ])
                .stdout(fs::File::create(&log).unwrap())
                .spawn()
                .unwrap(),
        );
        wait_for(|| fs::read_to_string(&log).unwrap().contains("worker_busy"));
        fs::remove_file(tmp.path().join("pause")).unwrap();
        first.0.kill().unwrap();
        first.0.wait().unwrap();
        wait_for(|| second.0.try_wait().unwrap().is_some());
        assert!(second.0.wait().unwrap().success());
        verify(&tmp, "second.mkv", "h264");
        signal(&mut service.0, "-TERM");
        for root in fs::read_dir(tmp.path().join("cache/ferris-swarm/worker/leases")).unwrap() {
            assert!(
                fs::read_dir(root.unwrap().path())
                    .unwrap()
                    .all(|p| !p.unwrap().path().is_dir())
            );
        }
    }
}
