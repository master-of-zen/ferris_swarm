# Ferris Swarm

Ferris Swarm splits video at scene boundaries, encodes the scenes on compatible CPUs, verifies the chunks, then remuxes the video with the original audio, subtitles and attachments into Matroska. The same binary runs locally, manages remote jobs and serves as a worker.

[Use the dashboard](#browser-dashboard) · [Worker discovery](MDNS_IMPLEMENTATION.md) · [User walkthrough and known limits](docs/user-walkthrough.md)

## Browser dashboard

Open **Ferris Swarm** in your applications menu. The app starts a private local server and opens your browser. Launch it again to reconnect to the same queue.

1. Drop videos onto **Queue** or select **Add videos**. Choose a codec, quality and speed preset. The default **This computer only** keeps video on this machine.
2. Select **Start encoding** to begin immediately, or **Add to queue** to save the settings and start later. **Start all ready** skips jobs that need attention. **Concurrent jobs** controls how many videos can run together. Local jobs share the CPU pool.
3. Select a filename to see verified frames, active segments, speed, estimated time left and worker assignments. The browser tab title tracks progress in the background. **Matrix** breaks down work by computer. **Timing** shows the latest 100 segment receipts for a video. **Events** shows progress, interruptions and retries. A page refresh keeps your place and filters.
4. Use **Pause** or **Cancel job** to stop an encode. **Resume** and **Retry** check saved segments before continuing. Edit settings to choose another worker. Select **Start over** if changing settings requires discarding existing work.
5. In **Finished**, select **Download** to save the MKV using your browser. **Remove job** deletes the managed job files, including its stored output. Your original file and downloaded copies stay in place.

Finish uploading before closing the tab. Encodes continue in the background. The power button quits the dashboard, pauses active jobs and stops any worker started there. Reopen the app and resume when ready.

### When a video needs attention

- **Review** means the upload is saved. Choose **Fix settings**, select a compatible pixel format or encoder and choose **Save and start**. For a screen recording, 4:4:4 keeps fine color detail when available.
- **Stop upload** leaves accepted videos in the queue. If some files fail, the picker keeps only the files still to add. Repeated filenames receive numbers in the queue and suggested download names. Expand the job to check the original name.
- If the app stops unexpectedly, **Resume** rechecks saved segments before reusing them. To keep that work, leave the encode settings unchanged. If another tab edits a job, reopen its settings to review the newer values.
- A missing or changed MKV leaves an error on its row. Restore the managed output and try **Download** again, or add the original video to encode it again.

### Workers and CPU limits

To distribute work, [connect a worker in the browser](MDNS_IMPLEMENTATION.md#connect-from-the-dashboard). The **Workers** view probes saved workers and, when enabled, looks for LAN announcements. Only paired or statically configured workers can receive segments. You can restrict a job to specific workers in the **Encode on** menu.

Use **Workers → Set CPU limit** to control the total number of segments this computer can encode at once. Pause active jobs and stop sharing first. A shared worker uses a subset of the same CPU slots. For example, a four-slot computer offering two slots to other machines can still run four local segments when no incoming work is using them.

### Where files go

The file picker streams each source to a separate private job folder on the same computer. Allow space for that copy, intermediate segments and the output. A successful job releases its upload and segment cache. Pending, paused, canceled and failed jobs retain their inputs for recovery. The browser library is separate from CLI jobs. On Linux it defaults to `~/.local/share/ferris-swarm/web/` and honors `XDG_DATA_HOME`.

The dashboard listens on IPv4 loopback and uses a new private key per launch. Keep the generated `open.html` shortcut private. Use the application launcher to reopen a tab. A bookmark without that session cannot grant access. Starting a network worker is a separate, explicit action.

## Try it on this computer

Install Rust 1.95 or newer, a C compiler and CMake. Put `ffmpeg` and `ffprobe` on your PATH. Check `ffmpeg -encoders` for `libsvtav1` (default), `libaom-av1`, `libx264` or `libx265`.

For a one-time Linux installation from source, run `python3 scripts/install_desktop.py`. It builds the release binary and installs a per-user launcher, icon and executable. Re-run it after rebuilding from a newer checkout. For an existing binary, use `python3 scripts/install_desktop.py --binary target/release/ferris-swarm`. The desktop launcher needs `xdg-open` and a browser. No JavaScript build or Node.js runtime is needed.

On other desktops, start the same interface with `ferris-swarm web` after building the binary. Use `web --data-dir PATH` to choose another private storage directory, `--port N` to choose a loopback port or `--no-open` to create the private shortcut without launching a browser. Use `--no-mdns` to disable discovery. The old standalone demo is archived in tag `0.3.0`. The live dashboard is embedded in the binary.

For a first run without personal media, run `./demo_zero_config.sh` from this checkout in Bash. It builds the binary, creates a three-second test video, encodes it locally, checks all 72 frames and compares the audio byte for byte. It removes its temporary files on exit. Use `./demo_zero_config.sh x264` if you have libx264 instead of SVT-AV1.

## Encode your own file

Start with a preview. Replace `input.mp4` with a file you have and choose a new `.mkv` destination.

```sh
cargo build --release --locked --bin ferris-swarm
export PATH="$PWD/target/release:$PATH"
ferris-swarm encode input.mp4 output.mkv --local only --dry-run
ferris-swarm encode input.mp4 output.mkv --local only
```

The preview scans the input packets, checks settings and compatible workers and reports the planned conversion. It tests write access with a temporary file in the nearest existing output directory. It sends no video, creates no job or destination, and skips scene detection and final muxing. Saved chunk counts come from the job record. The actual encode verifies their hashes. `--local only` skips saved peers and LAN discovery. Omitting it allows compatible remote workers by default.

Ferris Swarm encodes the first video track other than cover art. It keeps the source timing, applies display rotation, copies compatible audio, subtitles, chapters and attachments, and preserves embedded covers. MP4 timed text (`mov_text`) is converted to SubRip in Matroska. Some styling may be lost. Additional video angles are omitted.

**Existing files are protected.** Choose a different filename or pass `--overwrite` to replace an existing destination after a successful remux. A rerun can replace its own previous result when the job record, file size and modification time still match. Older jobs without this record need explicit permission. The input and output must be different files.

Finish copying or recording the source before starting. If its size or modification time changes during the job, Ferris Swarm stops before publishing the new output. Once the source is stable, use `--fresh` to rebuild the job.

## Choose speed and quality

The default is SVT-AV1 at CRF 28 with preset 6. Lower CRF usually keeps more detail and produces larger files. CRF values are specific to each codec.

| Codec | CRF | Preset range | Default preset | Faster direction |
| --- | --- | --- | --- | --- |
| `svt-av1` | 0–63, whole numbers | 0–13 | 6 | Higher |
| `aom-av1` | 0–63, whole numbers | 0–8 | 4 | Higher |
| `x264` or `x265` | 0–51, tenths allowed | 0–9 | 5 (medium) | Lower |

The source sets the color metadata and pixel format when supported. Both `yuv420p` and `yuv420p10le` work with all four codecs. Non-SVT encoders also accept `yuv422p10le` and `yuv444p10le`. Use `--pixel-format` to convert explicitly.

```sh
ferris-swarm encode input.mkv small.mkv --codec svt-av1 --crf 30 --preset 7
ferris-swarm encode input.mkv fast.mkv --codec x264 --preset 0 --pixel-format yuv420p
ferris-swarm encode input.mkv movie.mkv --codec x265 --codec-option keyint=120
ferris-swarm encode --help
```

Repeat `--codec-option KEY=VALUE` for additional settings. Examples include `film-grain=8` for SVT, `tune=ssim` for AOM and `keyint=120` for x264 or x265. See [spec.rs](crates/domain/src/spec.rs) for all allowed options and ranges.

Use `--progress plain` for line output or `--progress json` for one JSON event per line on stdout. Diagnostics go to stderr. A preview ends with `dry_run_complete`. On a real run, `saved_chunks_checked` reports how many verified chunks will be reused and how many need repair.

## Add a worker

For the dashboard, see [Connect from the dashboard](MDNS_IMPLEMENTATION.md#connect-from-the-dashboard). For CLI discovery troubleshooting, see [Finding workers on a LAN](MDNS_IMPLEMENTATION.md) or run `./test_mdns.sh` on Linux to try pairing and a remote encode on an isolated virtual network.

On the encoding host, run the worker in a private terminal.

```sh
ferris-swarm worker --cpu-slots 2
```

The worker listens on TCP 8443 by default. It prints a single pairing URI containing a reusable bearer credential and the certificate fingerprint. Keep it private, including any captured service or container logs. To override the advertised address, pass `--advertise-addr 192.168.1.5:8443`. Set the raw bearer token with `--token-file` or `FERRIS_SWARM_TOKEN` on the worker, or let it generate a persistent token.

On the client, run `pair` and paste the URI into the hidden prompt. The client verifies the pinned certificate, worker ID, protocol and credentials before saving the peer. For automation, pipe the URI to stdin or use `pair --token-file /path/to/pairing-uri`.

```sh
ferris-swarm pair
ferris-swarm workers --codec svt-av1
ferris-swarm encode input.mkv distributed.mkv --local auto
```

| Local policy | Worker selection |
| --- | --- |
| `auto` | Prefer compatible remote workers, with a local fallback when none are ready at startup. |
| `on` | Require the local encoder and include matching peers. |
| `only` | Use this computer alone, ignoring saved workers and skipping discovery. |
| `off` | Require a compatible remote pool. |

Repeat `--peer https://host:8443` to select specific saved endpoints. For an unsaved endpoint, supply `FERRIS_SWARM_TOKEN` and a publicly trusted TLS certificate. LAN discovery can refresh pinned peer addresses. Unknown peers appear as unpaired. Use `--no-mdns` for static networks. Workers own their CPU slots, reject oversized uploads and tell saturated clients when to retry.

Run `ferris-swarm workers --saved` to list saved IDs and endpoints offline. Use `ferris-swarm unpair WORKER_ID` with the full ID to remove a pairing on this client. The worker's credentials stay valid. Manage static entries directly in `peers.toml`.

Each worker divides the host's physical core count across its slots. For SVT-AV1, Ferris Swarm converts each slot's budget to a [parallelism level](https://gitlab.com/AOMediaCodec/SVT-AV1/-/merge_requests/2315) from 1 to 6. The level guides thread and buffer allocation. Actual thread counts can exceed the budget. Run one worker per host to avoid having several processes each budget for the entire CPU.

## Resume and cleanup

If a worker disconnects, the scheduler pauses uploads to that worker and checks its capacity and encoder compatibility. Other workers in the selected pool can finish interrupted chunks. In JSON progress, `worker_unavailable` gives the delay until the next check in `retry_in_ms`. A null delay means the worker is offline for the rest of this run. The client setting `max_chunk_retries` limits total attempts per chunk and consecutive failed connection checks separately (1–3, default 3). A busy response does not use a chunk attempt.

If every worker goes offline, the client exits with code 1. Restore a matching worker and rerun the same encode command. You can also press Ctrl+C and resume this way. The client records verified chunks before reporting completion and rechecks their hashes on restart, even after an abrupt client exit.

A settings mismatch prints the differences and exits with code 5. Use `--resume` to keep an existing job's settings, or `--fresh` to discard its progress and start over. Use the same source, destination and work directory. The job also retains the original encoder compatibility fingerprint. If the available encoder builds change, restore a matching worker or start fresh. `--fresh` alone never authorizes replacing an unrelated file.

```sh
ferris-swarm encode input.mp4 output.mkv --local only --resume
ferris-swarm clean
ferris-swarm clean --remove "$JOB_KEY"
```

The listing shows source and destination, settings, recorded chunks, job status and cache size. Set `JOB_KEY` to the full key at the start of a job's line. Removal deletes saved chunks, the manifest and attempt logs for that job. Active jobs are locked. The output file stays in place. Use the same `--work-dir` for encoding and cleanup.

## Configuration and storage

`ferris-swarm init` creates a starter `config.toml` in the current directory and refuses to overwrite an existing file. Use `init --config PATH` to write elsewhere. Settings load from the first available source in this order.

1. An explicit `--config PATH`
2. `./config.toml`
3. The user configuration directory's `ferris-swarm/config.toml`
4. Built-in defaults

See [config.toml](config.toml) for all sections. CLI flags override their corresponding settings. Relative paths resolve from the current working directory. On Linux, configuration defaults to `~/.config/ferris-swarm/` and cache data to `~/.cache/ferris-swarm/`, honoring XDG overrides. The config directory holds `peers.toml` and `worker/` identity files. The cache holds `jobs/`, `worker/` scratch space and daily `logs/`. Pairing saves credentials with mode 0600 on Unix.

## WAN and containers

A private routed network can use the same pairing flow as a LAN. For a public HTTPS endpoint, configure a reverse proxy that accepts TLS 1.3 with HTTP/2 and forwards streaming HTTP/2 over TLS to the worker. Verify the upstream certificate, allow the configured upload size plus multipart overhead and set timeouts long enough for a full encode. Disable request and response buffering. For Nginx, use a build supporting HTTP/2 upstream proxying and set both `proxy_request_buffering off` and `proxy_buffering off`. Verify that the proxy forwards the authorization header and progress frames.

A static peer with a system-trusted certificate can use this entry in `peers.toml`. Substitute the actual worker ID and set the indicated environment variable on the client.

```toml
[[peers]]
worker_id = "replace-with-worker-id"
endpoint = "https://encoder.example.org"
source = "static"
token_env = "FERRIS_SWARM_TOKEN"
```

For a container worker, persist its home directory and advertise the reachable host address.

```sh
docker build -t ferris-swarm .
docker run --rm -p 8443:8443 -v swarm-data:/data ferris-swarm \
  worker --no-mdns --advertise-addr 192.168.1.5:8443
```

## Migration and diagnostics

The unified binary replaces the old gRPC client, node and constellation executables. Move legacy `nodes.toml` aside, replace old config files with `init` and pair each worker. Replace client `--slots` with worker `--cpu-slots`. Replace raw `--encoder-params` with typed flags. The legacy crates remain outside the Cargo workspace. Scripts referring to those executables, including `deploy_nodes.sh` and the old `entrypoint.sh`, belong to that previous architecture. Use the commands above for this workspace.

For x264, `workers --codec x264` now reports the encoder core and revision when available. A job saved with only an FFmpeg version as its fingerprint can require the previous worker build to finish. Use `--fresh` if you intend to re-encode that job. Keep the client and workers on the same version when using the timing and rotation fixes.

| Exit | Meaning |
| --- | --- |
| 0 | Success |
| 1 | I/O, transport or runtime failure |
| 2 | Invalid arguments, settings or legacy configuration |
| 3 | No compatible worker pool |
| 4 | Media, input, verification or encoder failure |
| 5 | Resume settings mismatch |
| 130 | Cancelled by Ctrl+C or SIGTERM on Unix |

Run `cargo test --workspace --locked` with FFmpeg including libx264 and libsvtav1, ffprobe and permission to bind loopback sockets. The transport and CLI tests start isolated workers on ephemeral ports.

For browser checks, build the release binary and run `node scripts/check_web_ui.cjs` with Playwright, Chromium and FFmpeg including 10-bit libx264, libx265, libsvtav1, libaom-av1, FFV1 and AAC. Set `FERRIS_SWARM_BIN` or `CHROMIUM_BIN` to override the executables. The test launches temporary dashboards on loopback. It exercises all four encoders, partial uploads, drag-and-drop, pairing, CPU limits, concurrent jobs, conflicting edits, forced shutdown, resume and download recovery. It checks decoded video and audio and tests the interface at four widths.

## Check media on one machine

After building the release binary, run `python3 scripts/check_media.py` on Unix with Python 3.11 or newer. This optional check needs FFmpeg with libx264 including 10-bit support, libx265, libvpx-vp9, libsvtav1, libopus, ProRes and the standard audio and video encoders.

The script generates 13 clips in a temporary directory, including a delayed video track, a recording with a pause, 10-bit HDR material and two languages. It encodes each to H.264 locally and on a paired loopback worker. It compares frame counts, relative timestamps, decoded brightness, color tags, audio start times and audio payloads. For multiple audio tracks it also checks language, title and default selection. No personal media or existing worker configuration is used.

## Test recovery on one machine

On Unix with Python 3.11 or newer, run the release CLI against temporary workers. The test uses loopback, disables discovery and keeps pairing data in temporary directories. It stops only the process groups it starts.

```sh
cargo build --release --locked --bin ferris-swarm
python3 scripts/check_recovery.py
```

Run specific cases by appending their names, for example `python3 scripts/check_recovery.py crash client`. The test uses x264 by default. To check another installed encoder, run `python3 scripts/check_recovery.py --codec svt-av1 crash` or select `x265` or `aom-av1`.

The limit is 180 seconds per case. For a slower encoder, give the test more time with `python3 scripts/check_recovery.py --codec aom-av1 --timeout 480 stall`.

| Case | Fault and expected recovery |
| --- | --- |
| `crash` | Kill one worker and delay the other for three seconds. The survivor finishes the job. |
| `upload`, `download` | Cut an encrypted connection during a transfer. Only the interrupted chunk retries. |
| `stall` | Stop forwarding traffic until HTTP/2 times out. The client reconnects. |
| `outage` | Kill the only worker. Restart it and rerun the encode with saved chunks. |
| `client` | Kill the client after its first completion. Restart it and check that the completed file stays unchanged. |

Each case checks chunk hashes, frame count, per-frame brightness differences, duration, AAC payload and cleanup of temporary attempts.
