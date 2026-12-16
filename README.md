# Ferris Swarm

Ferris Swarm splits video into scenes so multiple CPU cores or computers can encode them in parallel. It verifies each scene, then saves a single `.mkv` file with compatible audio and subtitles.

## Try it on this computer

- **Build tools** — Rust 1.95 or newer, a C compiler, and CMake.
- **Video tools** — `ffmpeg` and `ffprobe` on your `PATH`. The examples use `libsvtav1` by default. Ferris Swarm also supports `libx264`, `libx265`, and `libaom-av1`.

In Bash, build from the repository root and add Ferris Swarm to the current shell's `PATH`.

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
```

For a quick test, `./demo_zero_config.sh` creates, encodes, and verifies a three-second clip locally. Use `./demo_zero_config.sh x264` for H.264.

## Browser dashboard

Run `ferris-swarm web` to open the dashboard. On Linux you can also [install an app launcher](docs/reference.md#linux-launcher).

1. Select **Add videos** or drop files onto **Queue**.
2. Leave **Encode on** set to **This computer only** and select **Start encoding**.
3. Open **Finished** and select **Download** to save the MKV.

Once uploads finish, you can close the tab. Encoding continues in the background.

## Encode from the command line

Replace `input.mp4` with your video and choose a new `.mkv` filename. Preview the job with `--dry-run`, then run it without that flag. For H.264, add `--codec x264` to both commands.

```sh
ferris-swarm encode input.mp4 output.mkv --local only --dry-run
ferris-swarm encode input.mp4 output.mkv --local only
```

`--local only` keeps the video on this computer. By default, the CLI prefers compatible remote workers. To resume an interrupted job, rerun the same command.

## Add a worker

[Pair another computer](MDNS_IMPLEMENTATION.md) from the dashboard or command line. Keep the pairing code private. To use both computers, choose **This computer and paired workers** under **Encode on** or use `--local on`.

## More help

- [Encoder settings](docs/reference.md#choose-speed-and-quality) and [configuration](docs/reference.md#configuration-and-storage)
- [Dashboard troubleshooting](docs/reference.md#when-a-video-needs-attention) and [resuming or cleaning up jobs](docs/reference.md#resume-and-cleanup)
- [Full reference](docs/reference.md) and [known limits](docs/user-walkthrough.md#limits-of-the-walkthrough)
