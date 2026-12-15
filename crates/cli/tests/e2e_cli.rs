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
    fs::write(&peers, toml::to_string(&data).unwrap()).unwrap();
    let bad = run(&tmp, &["workers", "--no-mdns", "--local", "off"], 3);
    let status = String::from_utf8_lossy(&bad.stdout);
    assert!(status.contains("authentication failed") && !status.contains("invalid-secret"));

    let listing = run(&tmp, &["workers", "--saved"], 0);
    let listing = String::from_utf8(listing.stdout).unwrap();
    assert!(listing.contains("paired") && !listing.contains("invalid-secret"));
    let worker_id = listing.split_whitespace().next().unwrap();
    let before = fs::read(&peers).unwrap();
    run(&tmp, &["unpair", "wrong-id"], 2);
    assert_eq!(fs::read(&peers).unwrap(), before);
    run(&tmp, &["unpair", worker_id], 0);
    assert!(
        !fs::read_to_string(&peers)
            .unwrap()
            .contains("invalid-secret")
    );
    let empty = run(&tmp, &["workers", "--saved"], 0);
    assert!(String::from_utf8_lossy(&empty.stdout).contains("No saved workers"));
}

#[test]
fn local_only_ignores_peer_configuration_and_rejects_explicit_peers() {
    let tmp = tempdir().unwrap();
    let user = tmp.path().join("cfg/ferris-swarm");
    fs::create_dir_all(&user).unwrap();
    fs::write(user.join("peers.toml"), "broken file").unwrap();
    run(&tmp, &["workers", "--local", "only"], 0);
    run(
        &tmp,
        &["workers", "--local", "only", "--peer", "https://localhost"],
        2,
    );
    run(&tmp, &["workers", "--saved", "--codec", "x265"], 2);
    let invalid = run(
        &tmp,
        &[
            "workers",
            "--codec",
            "svt-av1",
            "--pixel-format",
            "yuv444p10le",
        ],
        2,
    );
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("--pixel-format yuv420p10le"));
}

#[test]
fn offline_worker_management_preserves_static_records_and_does_not_require_ffmpeg() {
    let tmp = tempdir().unwrap();
    let user = tmp.path().join("cfg/ferris-swarm");
    fs::create_dir_all(&user).unwrap();
    let path = user.join("peers.toml");
    let peer = "[[peers]]\nworker_id='study'\nendpoint='https://example.invalid'\nsource='static'\ntoken_env='FERRIS_SWARM_TOKEN'\n";
    fs::write(&path, peer).unwrap();
    let saved = cli(&tmp)
        .env("PATH", tmp.path())
        .args(["workers", "--saved"])
        .output()
        .unwrap();
    assert!(saved.status.success());
    assert_eq!(
        String::from_utf8(saved.stdout).unwrap().trim(),
        "study  static  https://example.invalid"
    );
    let err = run(&tmp, &["unpair", "study"], 2);
    assert!(String::from_utf8_lossy(&err.stderr).contains("static worker"));
    assert_eq!(fs::read_to_string(path).unwrap(), peer);
    let missing = cli(&tmp)
        .env("PATH", tmp.path())
        .args(["workers", "--local", "only"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Install FFmpeg"));
}

#[cfg(unix)]
mod signals {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    // Intercept only one subprocess phase while leaving other tools intact.
    fn intercept(tmp: &TempDir, tool: &str, option: &str, script: &str) -> PathBuf {
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let shell = bin.join(tool);
        let probe = Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .unwrap();
        let real = String::from_utf8(probe.stdout).unwrap();
        fs::write(
            &shell,
            format!(
                r#"#!/bin/sh
case " $* " in
  *" {option} "*)
    {script}
    ;;
esac
exec '{}' "$@"
"#,
                real.trim()
            ),
        )
        .unwrap();
        fs::set_permissions(shell, fs::Permissions::from_mode(0o755)).unwrap();
        std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap()
        .into()
    }

    fn pause_encoder(tmp: &TempDir) -> PathBuf {
        fs::write(tmp.path().join("pause"), "").unwrap();
        intercept(
            tmp,
            "ffmpeg",
            "-progress",
            "if [ -f pause ]; then echo $$ > encoding.pid; exec sleep 30; fi",
        )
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
    fn interrupt_before_the_first_scene_frame() {
        let tmp = tempdir().unwrap();
        fixture(&tmp);
        let path = intercept(
            &tmp,
            "ffmpeg",
            "yuv4mpegpipe",
            "echo $$ > scanning.pid; exec sleep 30",
        );
        let mut client = Server(cli(&tmp).env("PATH", path).args(ARGS).spawn().unwrap());
        wait_for(|| tmp.path().join("scanning.pid").exists());
        signal(&mut client.0, "-INT");
        assert!(!tmp.path().join("result.mkv").exists());
    }

    #[test]
    fn noisy_media_tools_report_their_last_error_without_blocking() {
        for (tool, flag) in [("ffprobe", "-show_packets"), ("ffmpeg", "yuv4mpegpipe")] {
            let tmp = tempdir().unwrap();
            fixture(&tmp);
            fs::write(tmp.path().join("noise"), "bad frame\n".repeat(40_000)).unwrap();
            let path = intercept(
                &tmp,
                tool,
                flag,
                "cat noise >&2; echo final-diagnostic >&2; exit 23",
            );
            let log = tmp.path().join("error.log");
            let mut client = Server(
                cli(&tmp)
                    .env("PATH", path)
                    .args(ARGS)
                    .stderr(fs::File::create(&log).unwrap())
                    .spawn()
                    .unwrap(),
            );
            wait_for(|| client.0.try_wait().unwrap().is_some());
            assert_eq!(client.0.wait().unwrap().code(), Some(4));
            let error = fs::read_to_string(&log).unwrap();
            assert!(error.contains("final-diagnostic"), "{error}");
            assert!(error.len() < 4096);
            assert!(!tmp.path().join("result.mkv").exists());
        }
    }

    #[test]
    fn replacing_the_input_during_encoding_or_remux_does_not_publish_a_mixed_result() {
        for stage in ["-progress", "concat"] {
            let tmp = tempdir().unwrap();
            fixture(&tmp);
            media_tool(
                &tmp,
                "ffmpeg",
                &[
                    "-i",
                    "input.mkv",
                    "-map",
                    "0",
                    "-c",
                    "copy",
                    "-metadata",
                    "title=Replacement footage",
                    "replacement.mkv",
                ],
            );
            let previous = tmp.path().join("result.mkv");
            fs::write(&previous, b"earlier result").unwrap();
            let path = intercept(&tmp, "ffmpeg", stage, "cp replacement.mkv input.mkv");
            let out = cli(&tmp)
                .env("PATH", path)
                .args(ARGS)
                .arg("--overwrite")
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(4));
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.contains("changed") && error.contains("--fresh"),
                "{error}"
            );
            assert_eq!(fs::read(&previous).unwrap(), b"earlier result");
            if stage == "-progress" {
                let listing = run(&tmp, &["clean"], 0);
                assert!(String::from_utf8_lossy(&listing.stdout).contains("0/1 chunks recorded"));
            }
        }
    }

    #[test]
    fn output_created_during_encode_is_preserved_and_chunks_can_be_reused() {
        let tmp = tempdir().unwrap();
        fixture(&tmp);
        let path = intercept(&tmp, "ffmpeg", "-progress", "printf external > result.mkv");
        let out = cli(&tmp).env("PATH", path).args(ARGS).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("--overwrite"));
        assert_eq!(
            fs::read(tmp.path().join("result.mkv")).unwrap(),
            b"external"
        );
        let resumed = run(&tmp, &[&ARGS[..], &["--overwrite", "--resume"]].concat(), 0);
        assert!(String::from_utf8_lossy(&resumed.stdout).contains("reusing 1/1"));
        verify(&tmp, "result.mkv", "h264");
    }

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

fn media_tool(tmp: &TempDir, command: &str, args: &[&str]) -> Vec<u8> {
    let output = Command::new(command)
        .current_dir(tmp.path())
        .args(["-v", "error"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn stream_info(tmp: &TempDir, filename: &str) -> serde_json::Value {
    let json = media_tool(
        tmp,
        "ffprobe",
        &[
            "-of",
            "json",
            "-count_frames",
            "-show_streams",
            "-show_chapters",
            "-show_format",
            filename,
        ],
    );
    serde_json::from_slice(&json).unwrap()
}

fn video_timeline_ms(tmp: &TempDir, filename: &str) -> Vec<i64> {
    let json = media_tool(
        tmp,
        "ffprobe",
        &[
            "-of",
            "json",
            "-select_streams",
            "V:0",
            "-show_entries",
            "frame=pts_time",
            filename,
        ],
    );
    let info: serde_json::Value = serde_json::from_slice(&json).unwrap();
    let pts: Vec<_> = info["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| frame["pts_time"].as_str().unwrap().parse::<f64>().unwrap())
        .collect();
    pts.iter()
        .map(|t| ((t - pts[0]) * 1000.0).round() as i64)
        .collect()
}

#[test]
fn multi_scene_video_keeps_variable_timing_and_nonzero_transport_stream_starts() {
    let tmp = tempdir().unwrap();
    let _worker = worker(&tmp, None);
    for (input, filters) in [
        ("stream.ts", "negate=enable='gte(t,2)'"),
        (
            "variable.mkv",
            "negate=enable='gte(t,2)',settb=1/1000,setpts='PTS+if(eq(mod(N,7),0),8,0)'",
        ),
    ] {
        let mut args = vec![
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=25:duration=4",
            "-vf",
            filters,
            "-c:v",
            "libx264",
            "-g",
            "50",
            "-threads",
            "2",
        ];
        if input == "variable.mkv" {
            args.extend(["-fps_mode", "passthrough", "-enc_time_base:v", "1:1000"]);
        }
        args.push(input);
        media_tool(&tmp, "ffmpeg", &args);
        let expected = video_timeline_ms(&tmp, input);
        assert_eq!(expected.len(), 100);
        if input == "variable.mkv" {
            assert_eq!(expected[1], 32);
        }
        for mode in ["only", "off"] {
            let output = format!("{input}.{mode}.mkv");
            let result = run(
                &tmp,
                &[
                    "encode",
                    input,
                    &output,
                    "--local",
                    mode,
                    "--no-mdns",
                    "--codec",
                    "x264",
                    "--preset",
                    "0",
                    "--progress=json",
                ],
                0,
            );
            let summary: serde_json::Value = serde_json::from_str(
                String::from_utf8_lossy(&result.stdout)
                    .lines()
                    .last()
                    .unwrap(),
            )
            .unwrap();
            assert!(summary["total_chunks"].as_u64().unwrap() >= 2);
            assert_eq!(video_timeline_ms(&tmp, &output), expected, "{output}");
        }
    }
}

#[test]
fn phone_video_keeps_rotation_timing_title_and_timed_text() {
    let tmp = tempdir().unwrap();
    fixture(&tmp);
    fs::write(
        tmp.path().join("caption.srt"),
        "1\n00:00:00,100 --> 00:00:01,000\nHello world!\n",
    )
    .unwrap();
    media_tool(
        &tmp,
        "ffmpeg",
        &[
            "-itsoffset",
            "0.5",
            "-display_rotation:v:0",
            "90",
            "-i",
            "input.mkv",
            "-i",
            "input.mkv",
            "-i",
            "caption.srt",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:s",
            "-c",
            "copy",
            "-c:s",
            "mov_text",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata",
            "title=Phone clip",
            "input.mp4",
        ],
    );
    let _worker = worker(&tmp, None);
    for (mode, file) in [("off", "remote.mkv"), ("only", "local.mkv")] {
        run(
            &tmp,
            &[
                "encode",
                "input.mp4",
                file,
                "--no-mdns",
                "--codec",
                "x264",
                "--local",
                mode,
            ],
            0,
        );
        let info = stream_info(&tmp, file);
        let v = &info["streams"][0];
        assert_eq!(
            (v["width"].as_u64(), v["height"].as_u64()),
            (Some(120), Some(160))
        );
        assert_eq!(v["nb_read_frames"], "48");
        assert_eq!(v["start_time"], "0.500000");
        assert_eq!(info["streams"][1]["codec_name"], "aac");
        assert_eq!(info["streams"][2]["codec_name"], "subrip");
        assert_eq!(info["streams"][2]["tags"]["language"], "eng");
        assert_eq!(info["format"]["tags"]["title"], "Phone clip");
        let sub = media_tool(
            &tmp,
            "ffmpeg",
            &["-i", file, "-map", "0:s:0", "-f", "srt", "-"],
        );
        assert!(String::from_utf8_lossy(&sub).contains("Hello world!"));
    }
}

#[test]
fn video_with_chapters_and_cover_keeps_the_original_attachment() {
    let tmp = tempdir().unwrap();
    fixture(&tmp);
    fs::write(
        tmp.path().join("chapters.txt"),
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=Introduction\n",
    )
    .unwrap();
    media_tool(
        &tmp,
        "ffmpeg",
        &[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=64x64",
            "-frames:v",
            "1",
            "-update",
            "1",
            "cover.jpg",
        ],
    );
    media_tool(
        &tmp,
        "ffmpeg",
        &[
            "-i",
            "input.mkv",
            "-i",
            "chapters.txt",
            "-map",
            "0:v",
            "-map",
            "0:v",
            "-map_chapters",
            "1",
            "-metadata:s:v:0",
            "title=Feature",
            "-c",
            "copy",
            "-attach",
            "cover.jpg",
            "-metadata:s:t",
            "mimetype=image/jpeg",
            "source.mkv",
        ],
    );
    let encoded = run(
        &tmp,
        &[
            "encode",
            "source.mkv",
            "result.mkv",
            "--codec",
            "x264",
            "--no-mdns",
        ],
        0,
    );
    assert!(String::from_utf8_lossy(&encoded.stdout).contains("first of 2 video tracks"));
    let info = stream_info(&tmp, "result.mkv");
    assert_eq!(info["chapters"][0]["tags"]["title"], "Introduction");
    assert_eq!(info["streams"][0]["tags"]["title"], "Feature");
    assert_eq!(info["streams"][1]["disposition"]["attached_pic"], 1);
    let cover = media_tool(
        &tmp,
        "ffmpeg",
        &[
            "-i",
            "result.mkv",
            "-map",
            "0:1",
            "-c",
            "copy",
            "-frames:v",
            "1",
            "-f",
            "data",
            "-",
        ],
    );
    assert_eq!(cover, fs::read(tmp.path().join("cover.jpg")).unwrap());
}

#[test]
fn preview_validates_without_dispatch_and_replacement_requires_consent() {
    let tmp = tempdir().unwrap();
    fixture(&tmp);
    let dir = tmp.path();
    let empty = run(&tmp, &["clean"], 0);
    assert!(String::from_utf8_lossy(&empty.stdout).contains("No saved jobs"));
    let args = [
        "encode",
        "input.mkv",
        "out/a.mkv",
        "--codec",
        "x264",
        "--local",
        "only",
    ];
    let preview = run(
        &tmp,
        &[&args[..], &["--dry-run", "--progress=json"]].concat(),
        0,
    );
    let events = String::from_utf8(preview.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["event"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        events,
        [
            "preparing",
            "encode_plan",
            "pool_resolved",
            "dry_run_complete"
        ]
    );
    assert!(!dir.join("out").exists());
    assert!(!dir.join("cache/ferris-swarm/jobs").exists());
    run(&tmp, &[&args[..], &["--resume"]].concat(), 2);
    run(&tmp, &["encode", "input.mkv", "file.mp4"], 2);
    run(
        &tmp,
        &["encode", "input.mkv", "input.mkv", "--overwrite"],
        2,
    );
    run(&tmp, &[&args[..], &["--preset", "11"]].concat(), 2);
    assert!(!dir.join("out").exists());
    assert!(!dir.join("file.mp4").exists());

    fs::create_dir(dir.join("out")).unwrap();
    let out = dir.join("out/a.mkv");
    fs::write(&out, b"another video").unwrap();
    let error = run(&tmp, &args, 2);
    assert!(String::from_utf8_lossy(&error.stderr).contains("--overwrite"));
    assert_eq!(fs::read(&out).unwrap(), b"another video");
    run(&tmp, &[&args[..], &["--overwrite"]].concat(), 0);
    verify(&tmp, "out/a.mkv", "h264");
    let jobs = String::from_utf8(run(&tmp, &["clean"], 0).stdout).unwrap();
    assert!(
        jobs.contains("finished") && jobs.contains("1/1 chunks recorded") && jobs.contains("MiB")
    );
    let saved = fs::read(&out).unwrap();
    let key = jobs.split_whitespace().next().unwrap();
    let manifest = dir
        .join("cache/ferris-swarm/jobs")
        .join(key)
        .join("manifest.json");
    let original = fs::read(&manifest).unwrap();
    let mut prior: serde_json::Value = serde_json::from_slice(&original).unwrap();
    prior["splitter_version"] = 0.into();
    let incompatible = serde_json::to_vec(&prior).unwrap();
    fs::write(&manifest, &incompatible).unwrap();
    for extra in [&["--dry-run"][..], &[]] {
        let error = run(&tmp, &[&args[..], extra].concat(), 4);
        assert!(String::from_utf8_lossy(&error.stderr).contains("--fresh"));
    }
    run(&tmp, &[&args[..], &["--fresh", "--dry-run"]].concat(), 0);
    assert_eq!(fs::read(&out).unwrap(), saved);
    assert_eq!(fs::read(&manifest).unwrap(), incompatible);
    fs::write(&manifest, original).unwrap();
    let resumed = run(&tmp, &[&args[..], &["--preset", "5"]].concat(), 0);
    assert!(String::from_utf8_lossy(&resumed.stdout).contains("reusing 1/1"));
    fs::write(&out, b"new content").unwrap();
    run(&tmp, &[&args[..], &["--fresh"]].concat(), 2);
    run(&tmp, &[&args[..], &["--resume"]].concat(), 2);
    assert_eq!(fs::read(&out).unwrap(), b"new content");
    let listing = run(&tmp, &["clean"], 0);
    assert!(String::from_utf8_lossy(&listing.stdout).contains("output changed or missing"));
}

#[test]
fn preview_catches_unsupported_source_dimensions_and_suggests_a_working_format() {
    let tmp = tempdir().unwrap();
    media_tool(
        &tmp,
        "ffmpeg",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=161x121:rate=24:duration=1",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "yuv444p10le",
            "odd.mkv",
        ],
    );
    let args = [
        "encode",
        "odd.mkv",
        "result.mkv",
        "--codec",
        "x264",
        "--local",
        "only",
    ];
    let error = run(
        &tmp,
        &[&args[..], &["--dry-run", "--pixel-format", "yuv420p"]].concat(),
        2,
    );
    let message = String::from_utf8_lossy(&error.stderr);
    assert!(message.contains("161×121") && message.contains("--pixel-format yuv444p10le"));
    assert!(!tmp.path().join("cache/ferris-swarm/jobs").exists());
    run(
        &tmp,
        &[&args[..], &["--pixel-format", "yuv444p10le"]].concat(),
        0,
    );
    let info = stream_info(&tmp, "result.mkv");
    assert_eq!(info["streams"][0]["width"], 161);
    assert_eq!(info["streams"][0]["height"], 121);
    assert_eq!(info["streams"][0]["nb_read_frames"], "24");
}

#[cfg(unix)]
#[test]
fn json_progress_handles_an_unrepresentable_filename_without_panicking() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempdir().unwrap();
    let name = std::ffi::OsStr::from_bytes(b"odd-\xff.mkv");
    fs::write(tmp.path().join(name), []).unwrap();
    let out = cli(&tmp)
        .arg("encode")
        .arg(name)
        .args(["out.mkv", "--local", "only", "--progress=json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("UTF-8"));
    assert_eq!(out.stdout, b"");
}
