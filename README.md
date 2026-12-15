# Ferris Swarm

Ferris Swarm splits video at scene boundaries, encodes the scenes on compatible CPUs, verifies the chunks, then remuxes the video with the original audio, subtitles and attachments into Matroska. The same binary runs locally, manages remote jobs and serves as a worker.

## First encode

Install Rust 1.95 or newer and put `ffmpeg` and `ffprobe` on your PATH. The default encoder is `libsvtav1`. Check the available encoders with `ffmpeg -encoders`. Building the TLS dependencies also needs a C compiler and CMake.

```sh
cargo build --release --locked --bin ferris-swarm
export PATH="$PWD/target/release:$PATH"
ferris-swarm encode input.mkv output.mkv
```

With no paired workers, encoding runs in process. The default is SVT-AV1 at CRF 28 with preset 6. The input determines frame cadence, color metadata and supported pixel format. Use a different output path from the input. A successful remux replaces the destination.

```sh
ferris-swarm encode input.mkv small.mkv --codec svt-av1 --crf 30 --preset 7
ferris-swarm encode input.mkv fast.mkv --codec x264 --preset 0 --pixel-format yuv420p
ferris-swarm encode input.mkv movie.mkv --codec x265 --codec-option keyint=120
ferris-swarm encode --help
```

Supported codecs are `svt-av1`, `aom-av1`, `x265` and `x264`. Each accepts a validated set of options in [spec.rs](crates/domain/src/spec.rs). Use `--progress plain` for line output or `--progress json` for one JSON event per line on stdout. Diagnostics go to stderr.

## Web UI prototype

Open [docs/designs/web-ui.html](docs/designs/web-ui.html) from a local checkout in a browser. Select **Demo** to advance the simulated queue. Select a machine and a segment to inspect the file, or use **Matrix** to see how workers share jobs. **Timing** compares transfer and encoding times. **Events** shows interruptions and retries.

The prototype runs offline and uses sample telemetry. File selection stays in the browser. It never uploads or encodes media or connects to workers. Reload the page to reset the demo.

## Add a worker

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
| `off` | Require a compatible remote pool. |

Repeat `--peer https://host:8443` to select specific saved endpoints. For an unsaved endpoint, supply `FERRIS_SWARM_TOKEN` and a publicly trusted TLS certificate. LAN discovery can refresh pinned peer addresses. Unknown peers appear as unpaired. Use `--no-mdns` for static networks. Workers own their CPU slots, reject oversized uploads and tell saturated clients when to retry.

Each worker divides the host's physical core count across its slots. For SVT-AV1, Ferris Swarm converts each slot's budget to a [parallelism level](https://gitlab.com/AOMediaCodec/SVT-AV1/-/merge_requests/2315) from 1 to 6. The level guides thread and buffer allocation. Actual thread counts can exceed the budget. Run one worker per host to avoid having several processes each budget for the entire CPU.

## Resume and cleanup

If a worker disconnects, the scheduler pauses uploads to that worker and checks its capacity and encoder compatibility. Other workers in the selected pool can finish interrupted chunks. In JSON progress, `worker_unavailable` gives the delay until the next check in `retry_in_ms`. A null delay means the worker is offline for the rest of this run. The client setting `max_chunk_retries` limits total attempts per chunk and consecutive failed connection checks separately (1–3, default 3). A busy response does not use a chunk attempt.

If every worker goes offline, the client exits with code 1. Restore a matching worker and rerun the same encode command. You can also press Ctrl+C and resume this way. The client records verified chunks before reporting completion and rechecks their hashes on restart, even after an abrupt client exit.

A settings mismatch prints the differences and exits with code 5. Use `--resume` to keep the saved settings or `--fresh` to discard that job's progress and start over. The job also retains the original encoder compatibility fingerprint. If the available encoder builds change, restore a matching worker or start fresh.

```sh
ferris-swarm encode input.mkv output.mkv --resume
ferris-swarm clean
ferris-swarm clean --remove "$JOB_KEY"
```

Set `JOB_KEY` to a full key from the listing. Removal deletes saved chunks, the manifest and attempt logs for that job. Active jobs are locked. The output file stays in place. Use the same `--work-dir` for encoding and cleanup.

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

The unified binary replaces the old gRPC client, node and constellation executables. Move legacy `nodes.toml` aside, replace old config files with `init` and pair each worker. Replace client `--slots` with worker `--cpu-slots`. Replace raw `--encoder-params` with typed flags. The legacy crates remain outside the Cargo workspace.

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

## Test recovery on one machine

On Unix with Python 3.11 or newer, run the release CLI against temporary workers. The test uses loopback, disables discovery and keeps pairing data in temporary directories. It stops only the process groups it starts.

```sh
cargo build --release --locked --bin ferris-swarm
python3 scripts/check_recovery.py
```

Run specific cases by appending their names, for example `python3 scripts/check_recovery.py crash client`. The test uses x264 by default. To check another installed encoder, run `python3 scripts/check_recovery.py --codec svt-av1 crash` or select `x265` or `aom-av1`.

| Case | Fault and expected recovery |
| --- | --- |
| `crash` | Kill one worker and delay the other for three seconds. The survivor finishes the job. |
| `upload`, `download` | Cut an encrypted connection during a transfer. Only the interrupted chunk retries. |
| `stall` | Stop forwarding traffic until HTTP/2 times out. The client reconnects. |
| `outage` | Kill the only worker. Restart it and rerun the encode with saved chunks. |
| `client` | Kill the client after its first completion. Restart it and check that the completed file stays unchanged. |

Each case checks chunk hashes, frame count, per-frame brightness differences, duration, AAC payload and cleanup of temporary attempts.
