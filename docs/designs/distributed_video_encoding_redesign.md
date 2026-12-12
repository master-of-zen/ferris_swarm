# Decentralized Distributed Video Encoding Redesign (`ferris_swarm`)

*   **Author:** master-of-zen
*   **Status:** Proposed (Reconciled Post-EGM Review)
*   **Date:** 2026-12-10

--------------------------------------------------------------------------------

## Overview

This design replaces the current 11-crate `ferris_swarm` prototype with a unified, asynchronous distributed video encoder packaged as a single binary (`ferris-swarm`). By default, a user can run `ferris-swarm encode input.mkv output.mkv` on one machine without running a daemon or creating configuration files, comparable to single-host scene-splitting tools such as Av1an. When additional machines are available on a home LAN or across a WAN (such as a WireGuard or Tailscale mesh, or behind a reverse proxy), the same binary runs as a worker daemon (`ferris-swarm worker`) and joins a client's active pool after a one-time pairing step (`ferris-swarm pair`).

The design serves two overlapping audiences: desktop users who offload heavy AV1/HEVC encodes from a laptop to a faster desktop PC on a home network, and homelab or multi-server operators running concurrent jobs across shared machines. Local and remote execution share one scheduling core (`JobRunner`) and one worker execution engine (`WorkerEngine`). Local encoding executes in-process directly on the source file without loopback serialization or slice copies on disk, while remote encoding transfers bounded compressed scene segments over authenticated TLS 1.3 HTTP/2 connections to workers that enforce their own CPU, memory, and disk limits.

## The Problem

Addressing the existing repository's defects requires breaking replacements across its control plane, network transport, media pipeline, and worker safety model:

1.  **Fragmented binaries and a split-brain control plane:** The workspace builds three separate binaries (`ferris_swarm_client`, `ferris_swarm_node`, `ferris_swarm_constellation`). `crates/constellation` serves an unauthenticated HTTP/WebSocket dashboard (`axum`) that `crates/client` never calls. `crates/orchestration` is a 29-line pass-through. `crates/discovery/src/discovery.rs` relies on query-only `mdns 3.0` (so its advertisement loop only sends queries and never announces services) and falls back to plaintext HTTP port-scanning of hardcoded LAN IP suffixes on port 3030.
2.  **Unsafe remote execution and broken transport:** Duplicate protobuf definitions exist at `proto/video_encoding.proto` and `crates/proto/proto/video_encoding.proto`. The single unary gRPC RPC (`EncodeChunk`) buffers up to 1 GB in memory with `gzip` compression enabled on already-compressed video payloads. `crates/node/src/service.rs` runs blocking `std::process::Command` directly on Tokio worker threads, writes chunks to colliding flat filenames (`chunk_{index}_received.mkv`), enforces zero server-side slot limits (trusting client-supplied `--slots`), and passes raw client `encoder_parameters` straight into `ffmpeg`—exposing workers to arbitrary file reads/writes, server-side request forgery (SSRF), and host resource exhaustion.
3.  **Corrupted video splitting and unresumable jobs:** `crates/video/src/segmenter.rs` splits video using fixed `-segment_time` into `.mp4`, reads output segment files in unsorted filesystem directory order (scrambling chunk indices), and fails on video-only files during non-video stream extraction. `crates/client/src/tasks.rs` retries failed chunks infinitely, deletes job temporary directories on failure (destroying completed work and preventing resume), and exits idle worker loops early while in-flight chunks can still fail and re-queue.
4.  **Broken diagnostics, stale toolchain baseline, and dependency conflicts:** `crates/logging/src/logging.rs` drops its `WorkerGuard` before `init_logging()` returns, shutting down file logging immediately. Invalid `config.toml` files are silently swallowed. The workspace targets Rust 2021 with 2023-era crates (`tokio 1.28`, `clap 4.3`, `uuid 1.3`, `tempfile 3.5`, `thiserror 1.0`) and splits across incompatible HTTP stacks: `tonic 0.9`, `prost 0.11`, and `reqwest 0.11` (`hyper 0.14` / `http 0.2`) conflict with `axum 0.7` (`hyper 1.x` / `http 1.x`).

User-facing impact: multi-machine setup requires manual TOML editing and per-node `--slots` guesswork, a single interrupted job discards all previously encoded chunks, long Group of Pictures (GOP) or non-MP4 sources corrupt chunk boundaries or fail, and running a worker on a shared network exposes the host to arbitrary `ffmpeg` command execution.

## Goals

*   **Single binary with default local execution:** Consolidate the workspace into one `ferris-swarm` binary (`encode`, `worker`, `workers`, `pair`, `clean`, `init`) where `ferris-swarm encode in.mkv out.mkv` runs locally without a daemon or configuration file.
*   **One shared execution and scheduling core:** Run local fallback through an in-process `WorkerEngine` driven by the same `JobRunner` scheduler used for remote peers, avoiding loopback serialization and duplicate local disk slices.
*   **Unified Rust 2024 stack on `hyper 1.x`:** Upgrade the workspace from Rust 2021 to Rust 2024 (MSRV 1.95) on a single `hyper 1.x` / `http 1.x` dependency graph, removing `tonic`, `prost`, `mdns 3.0`, and `constellation`.
*   **Encrypted, authenticated HTTP/2 streaming transport:** Standardize on TLS 1.3 HTTP/2 (`axum` + `reqwest`) with Bearer authentication (single-command LAN pairing via `ferris-swarm pair`, env/file token for WAN), standard `multipart/form-data` chunk uploads, zero `protoc` build requirement, and payload compression disabled on video routes.
*   **Worker-owned admission control and isolation:** Enforce server-side CPU slot limits with per-slot encoder thread clamping, atomic disk-headroom reservations, `429` backpressure with live capacity hints, HTTP/2 keepalives for liveness, per-attempt temporary directory isolation, `-f matroska` demuxer pinning, RAII child termination (`kill_on_drop`), and worker-locked startup orphan sweeping.
*   **Bounded compressed transfer with frame-exact output:** Index closed Instantaneous Decoder Refresh (IDR) keyframes and presentation timestamps (PTS) with streaming `ffprobe`, detect scene cuts incrementally with `av-scenechange`, merge high-overhead sub-GOP scenes inside GOP windows, and verify exact frame counts and stream properties before remuxing.
*   **Bitstream integrity across heterogeneous machines:** Fingerprint worker compatibility (encoder library version, FFmpeg major/minor version, pixel formats) so one job never mixes incompatible bitstreams, handle Variable Frame Rate (VFR) sources explicitly, preserve static HDR10 metadata and colorimetry, and lock the active compatibility cohort in the job manifest across resumes.
*   **Safe typed encoding and deterministic resume:** Replace raw CLI flag forwarding with a typed CPU `EncodeSpec` (`libsvtav1`, `libaom-av1`, `libx265`, `libx264`, and allowlisted `key=value` codec options compiled with `-nostdin -protocol_whitelist file,pipe`). Persist job progress atomically (`manifest.json` + exclusive job lock + SHA-256 and frame-count verified `.part` to `.mkv` rename), bound retries, cancel active attempts on `Ctrl+C`, and preserve committed chunks across interruptions.
*   **Layered peer discovery and explicit diagnostics:** Support local fallback (`--local auto|on|off`), static/paired peer lists, and `mdns-sd` LAN discovery (static capability TXT records only). Print active and excluded workers with reasons before chunk 0 dispatches, render TTY/plain/JSON progress, retain `LoggingGuard` for process lifetime, propagate correlation IDs (`job_id`, `chunk_id`, `attempt_id`), detect stalled encodes via `ffmpeg -progress pipe:1`, and expose `/healthz`, `/v1/capabilities`, and `ferris-swarm workers`.

## Non-Goals

*   **Whole-file cloud coordinator facade and object-storage pass-by-reference:** Deferred to v2. Accepting whole multi-GB uploads, managing storage quotas, and passing presigned S3/R2/MinIO byte ranges are a separate product surface.
*   **Hardware GPU encoders and GPU session pools:** Deferred to v1.1 until NVENC, VAAPI, QSV, and VideoToolbox pipelines and driver-version fingerprinting can be verified on target hardware.
*   **Two-phase reserve-then-stage WAN worker queue:** Deferred unless measured WAN workloads show upload head-of-line idle time requires replacing v1 connection-bound admission.
*   **Direct non-FFmpeg raw-pipe encoders and remote VapourSynth scripts:** Standalone binaries (`SvtAv1EncApp`, `aomenc`, `x265` CLI) and remote filter execution are deferred to v1.1+.
*   **Central discovery registry, built-in NAT relay, Prometheus exporter, and web dashboard UI:** `crates/constellation` and its HTML/WebSocket dashboard are removed. WAN operators connect over direct endpoints, reverse proxies, or WireGuard/Tailscale. Prometheus `/metrics` is deferred until fleet monitoring is needed.
*   **Multi-pass VBR and dynamic HDR sidecar slicing:** Global multi-chunk 2-pass VBR rate control, dynamic Dolby Vision Reference Processing Unit (RPU) and HDR10+ per-frame sidecar slicing are out of scope for v1.
*   **Multi-tenant accounts, mTLS client certificates, RBAC, and custom CA/PKI:** Deferred; v1 uses TLS 1.3 leaf pinning (LAN/direct WAN) or WebPKI (reverse-proxied WAN) with per-worker 256-bit Bearer tokens.

## Open Questions

None. Key v1 architectural choices settled during design and EGM review:

*   **TLS Verification Model:** Per-worker leaf certificate SHA-256 pinning embedded in the pairing token for LAN and direct WAN peers, and standard system WebPKI roots for reverse-proxied WAN endpoints.
*   **Scene-Detection Dispatch Strategy:** Streaming `ffprobe` packet indexing followed by frame-by-frame incremental `av-scenechange` emission into `JobRunner`, with GOP-window sub-GOP merging and `last_emitted_end_pts`-anchored partial-scan resume.
*   **Workspace Crate Layout:** Six acyclic crates (`domain`, `media`, `worker`, `transport`, `scheduler`, `cli`) separating client/shared media pipeline logic from worker runtime isolation.

## Critical User Journeys (CUJs)

### CUJ 1: Single-Machine Local Encode (Default Mode)

*   **Given:** A user installs the `ferris-swarm` binary on a machine with `ffmpeg` and `ffprobe` in `PATH`, with no configuration files and no running worker daemon.
*   **When:** The user runs `ferris-swarm encode input.mkv output.mkv --codec svt-av1 --crf 28 --preset 6`.
*   **Then:** `ferris-swarm` detects no remote peers, activates the in-process local `WorkerEngine` using host CPU limits, prints the active local worker configuration, splits `input.mkv` at scene boundaries into closed-IDR segments, encodes chunks concurrently with live TTY progress (FPS, ETA, completed chunks), verifies every encoded chunk via the pre-concat probe gate, and remuxes video plus original audio/subtitle streams into `output.mkv`.

### CUJ 2: First-Time Home LAN Pairing and Distributed Encode

*   **Given:** A desktop PC and a laptop are on the same LAN. The user runs `ferris-swarm worker` on the desktop PC, which generates its Ed25519 TLS identity and prints a single-line pairing URI.
*   **When:** The user pairs the laptop via `ferris-swarm pair` (reading the URI from stdin, hidden prompt, or `--token-file`), then runs `ferris-swarm encode movie.mkv out.mkv --codec svt-av1 --local auto`.
*   **Then:** The laptop discovers the paired desktop via `mdns-sd`, verifies its pinned leaf certificate and Bearer token, checks compatibility fingerprint match, prints the active pool (using the desktop and keeping local encoding idle under `--local auto` when compatible remote peers are ready), uploads staged compressed `.mkv` slices over HTTP/2, receives verified encoded chunks, and produces a frame-exact `out.mkv` with no A/V drift.

### CUJ 3: Interrupted Job Resume and Settings-Mismatch Protection

*   **Given:** A multi-hour encode is 60% complete when the user presses `Ctrl+C` (or the laptop loses power).
*   **When:** On `Ctrl+C`, the client cancels active HTTP/2 chunk streams so remote workers terminate in-flight `ffmpeg` processes and delete per-attempt temp directories, while retaining the local job workdir and `manifest.json`. Later, the user re-runs the command—first accidentally with `--crf 24` instead of `--crf 28`, and then with matching flags.
*   **Then:** Because the workdir lookup key derives from the source fingerprint and canonical output path (not `EncodeSpec`), the mismatched run finds the existing manifest, prints a diff of changed settings (`crf: 28 -> 24`), and exits with code `5` until `--resume` (with original settings) or `--fresh` is passed. On the matching run, `ferris-swarm` verifies existing committed `.mkv` chunks against manifest hashes and locked compatibility hash, skips the completed 60%, and encodes only the remaining 40%.

### CUJ 4: Multi-Client Saturation and Unclean Client Disconnect

*   **Given:** Two clients submit jobs simultaneously to one shared worker with 2 CPU slots.
*   **When:** Client B submits a chunk while Client A occupies both CPU slots, and later Client A's network drops mid-chunk.
*   **Then:** The worker rejects Client B's request with HTTP `429` plus live capacity hints (`free_slots: 0`, `estimated_wait_ms`, `ewma_fps`) without oversubscribing CPU/RAM; Client B displays `busy 2/2 slots — waiting` rather than an error, backs off with jitter, and polls lightweight `GET /v1/capabilities` until a slot opens. When Client A's connection drops, HTTP/2 keepalives detect the dead stream within ~35 seconds, the worker terminates `ffmpeg` and deletes `<temp_dir>/leases/<worker_id>/<attempt_id>/`, releases the slot, and admits Client B's next request.

### CUJ 5: Incompatible Worker Cohort or Misconfigured Peer Diagnostics

*   **Given:** A cluster contains one up-to-date worker, one worker with an older incompatible `libsvtav1` build, and one static WAN peer with a bad token.
*   **When:** The operator runs `ferris-swarm workers` or starts an encode job.
*   **Then:** Before chunk 0 is dispatched, `ferris-swarm` prints a pool status table listing each peer's status and explicit reason (`ready`, `excluded: encoder compatibility mismatch (libsvtav1 2.1 vs 2.3)`, `error: authentication failed`), never mixes incompatible bitstreams, and exits with code `3` if zero compatible workers remain.

## Technical Plan (Architecture)

### 1. Workspace Structure and Dependency Graph

The workspace upgrades to **Rust 2024 edition (MSRV 1.95)** on a single `hyper 1.x` / `http 1.x` dependency graph and replaces the 11 legacy crates with six acyclic crates compiled into one binary (`ferris-swarm`). `crates/constellation`, `crates/orchestration`, `crates/logging`, `crates/proto`, and legacy `crates/discovery` are removed.

```text
                           +-----------------------+
                           |      crates/cli       |  (composition root: ferris-swarm)
                           |  clap, indicatif,     |
                           |  tracing WorkerGuard  |
                           +---+---+-------+---+---+
                               |   |       |   |
              +----------------+   |       |   +------------------+
              v                    v       v                      v
     +-----------------+  +------------------+  +------------------+
     |  crates/worker  |  | crates/scheduler |  | crates/transport |
     |  WorkerEngine,  |  | JobRunner,       |  | axum, reqwest,   |
     |  ResourcePools, |  | ManifestStore,   |  | rustls, rcgen,   |
     |  LocalChunkExec |  | CohortFilter     |  | mdns-sd, framing |
     +--------+--------+  +--------+---------+  +---------+--------+
              |                    |                      |
              +------+             |                      |
                     v             |                      |
            +-----------------+    |                      |
            |  crates/media   |    |                      |
            |  ffprobe, y4m,  |    |                      |
            |  av-scenechange,|    |                      |
            |  ffmpeg_cmd,    |    |                      |
            |  remux          |    |                      |
            +--------+--------+    |                      |
                     |             |                      |
                     +-------------+----------------------+
                                   v
                           +-----------------------+
                           |     crates/domain     |  (pure types, validation, traits)
                           | EncodeSpec, ChunkPlan |
                           | Capabilities, Receipt |
                           | DomainError, Pairing  |
                           +-----------------------+
```

*   **`crates/domain`:** Pure contracts, validation rules, `DomainError` (`thiserror`), compatibility fingerprinting, pairing URI codec, and focused async traits (`ChunkExecutor`, `MediaPipeline`, `WorkerBackend`, `PeerDiscovery`).
*   **`crates/media`:** All FFmpeg/ffprobe/scene-detection logic separated from worker execution: streaming CSV `ffprobe` demux indexing, hardened `probe_input_bounds()`, `verify_encoded_chunk()`, frame-by-frame `av_scenechange::SceneChangeDetector` splitting, GOP-window sub-GOP merging, staged `.mkv` slicing, safe `EncodeSpec` -> `ffmpeg` argv compilation, and VFR-aware concat remuxing.
*   **`crates/worker`:** `WorkerEngine`, CPU semaphore `ResourcePools` (`sysinfo`) with per-slot thread clamping and atomic `reserved_disk_bytes`, worker-locked `<temp_dir>/leases/<worker_id>/` orphan sweeping, `ffmpeg -progress pipe:1` stall watchdog (`kill_on_drop`), async cleanup task off `Drop`, and in-process `LocalChunkExecutor`.
*   **`crates/transport`:** TLS 1.3 HTTP/2 server (`axum` + `hyper-util` + `tokio-rustls`) and client (`reqwest` with `tls_backend_preconfigured`), `rcgen` (`aws_lc_rs` only) persistent Ed25519 identity, `PinnedOrWebPkiVerifier` (`rustls-platform-verifier`), constant-time Bearer auth (`subtle`), `multipart/form-data` uploads, unidirectional `LengthDelimitedCodec` response streaming, `mdns-sd` discovery, and `/healthz`.
*   **`crates/scheduler`:** `JobRunner` work-stealing dispatcher, deterministic compatibility cohort selector, exclusively locked `ManifestStore` with debounced atomic writes and `.part` verify-and-rename commits, bounded retries, and `CancellationToken` shutdown coordination.
*   **`crates/cli`:** Single `ferris-swarm` binary (`clap`), `#[serde(deny_unknown_fields)]` config/peers loader (`toml`), `indicatif` TTY + `--progress=plain|json` renderer, persistent `LoggingGuard`, legacy flag/`nodes.toml` migration errors, and subcommands `encode`, `worker`, `workers`, `pair`, `clean`, and `init`.

### 2. Core Domain Contracts

*   **`EncodeSpec`:** Typed struct replacing raw `--encoder-params`:
    *   `codec`: `SvtAv1` (`libsvtav1`), `AomAv1` (`libaom-av1`), `X265` (`libx265`), `X264` (`libx264`).
    *   `rate_control`: `CrfTenths(u16)` (fixed-point tenths of CRF, e.g., `280` = CRF `28.0`, eliminating float `NaN`/`Inf`/`-0.0` hashing ambiguity; valid range `0..=630` for AV1, `0..=510` for x264/x265).
    *   `preset: Option<u8>`: `0..=13` for `SvtAv1`; `0..=8` for `AomAv1`; `0..=9` mapped to `ultrafast`..`placebo` for `X264`/`X265`.
    *   `pixel_format`: `Yuv420p`, `Yuv420p10le`, `Yuv422p10le`, `Yuv444p10le`.
    *   `color: ColorMetadata` (`primaries`, `transfer`, `matrix`, `range`, optional `StaticHdr10 { mastering_display, max_cll, max_fall }`).
    *   `fps_mode`: `Cfr { num: u32, den: u32 }` (Constant Frame Rate) or `VfrPassthrough` (Variable Frame Rate).
    *   `codec_options: BTreeMap<String, String>`: validated against per-codec allowlists of key names and value bounds (rejecting unknown keys, shell metacharacters, `:`/`=` injection, or path-like arguments).
    *   `canonical_hash()`: deterministic SHA-256 over normalized JSON.
    *   `diff(&other)`: field-by-field `Vec<SpecDiff>` for resume mismatch reporting.
*   **`ChunkPayload`:**
    *   `LocalSlice(ChunkSliceRef)` — `{ source_path, source_idr_pts_us, trim_start_pts_us, trim_end_pts_us }` consumed directly by `LocalChunkExecutor` in-process without disk slice duplication.
    *   `StagedFile { path, size_bytes, sha256 }` — client-staged compressed `.mkv` slice (capped at default `64 MiB`) uploaded via `multipart/form-data` with exact `Content-Length` and `input_sha256`, deleted once the chunk commits or cancels.
*   **`WorkerCapabilities` & `CompatibilityFingerprint`:** Workers probe local `ffmpeg` and per-codec encoder library versions on startup (via 1-frame null encode banner parsing) and report `worker_id`, `proto_version`, `ffmpeg_version`, `encoder_versions: BTreeMap<Codec, String>`, `pixel_formats`, and `cpu_pool: PoolCapacity`. `compatibility_hash(codec)` hashes `(codec, encoder_lib_version, ffmpeg_major_minor)` so one job dispatches only across bit-compatible workers.
*   **`ChunkReceipt`, `ChunkFailureReceipt`, & `CapacityHint`:** Workers populate `ChunkReceipt` (`job_id`, `chunk_id`, `attempt_id`, `worker_id`, `encoded_bytes`, `encoded_frames`, `output_sha256`, `upload_ms`, `encode_ms`, `avg_fps`, `worker_ffmpeg_version`, `sanitized_argv`, `stderr_tail` capped at 64 KiB with host paths redacted); clients augment `download_ms` after receiving payload bytes. Saturated workers return `CapacityHint` (`free_slots`, `total_slots`, `estimated_wait_ms`, `ewma_fps`).

### 3. Media Pipeline and Incremental Splitter

```text
source.mkv
  |
  +--> [1] Streaming ffprobe CSV demux index (keyframes, PTS, VFR check, HDR10, non-video streams)
  |
  +--> [2] ffmpeg (-threads 2, scale=640:-2, yuv420p) -> y4m -> SceneChangeDetector (frame-by-frame)
  |       |
  |       +--> buffer cuts within open GOP window -> merge sub-GOP if prefix > 1.5x bytes OR > 2.0x frames
  |       |    (capped at 600 frames or 64 MiB default)
  |       +--> emit ChunkPlan -> ManifestStore + JobRunner ready channel
  |
  +--> [3] On dispatch:
  |       |-- LocalChunkExecutor: -ss <idr_pts> -i source.mkv -copyts directly into local WorkerEngine
  |       |-- HttpChunkExecutor: slice [closed_IDR .. scene_end] (-copyts -c:v copy -f matroska)
  |           to temp file + SHA-256 -> POST /v1/chunks/encode (multipart/form-data)
  |
  +--> [4] WorkerEngine: ffprobe -f matroska bounds check -> safe ffmpeg argv + microsecond settb trim -> out.mkv
  |
  +--> [5] Client Pre-Concat Probe Gate (SHA-256 + ffprobe frame/codec/color check) -> atomic .part -> .mkv
  |
  +--> [6] Once scan_state == Complete && all chunks verified:
          ffmpeg concat demuxer (with VFR duration directives) + copy audio/subs/chapters -> atomic output.mkv
```

1.  **Streaming CSV Demux Index (`ffprobe`):** Runs `ffprobe` in compact CSV streaming mode (`-show_packets -select_streams v:0 -show_entries packet=pts_time,dts_time,pos,flags,size -of csv=p=0`) parsed line-by-line into a compact keyframe table and packet-size accumulator (avoiding 300 MiB JSON spikes). For HEVC open-GOP streams (Clean Random Access `CRA` / Random Access Skipped Leading `RASL` pictures detected via `-show_frames` / PTS reordering around keyframes), anchors the slice start one prior closed random-access point back so leading skipped frames do not corrupt display frame 0. Detects VFR by comparing `r_frame_rate` vs. `avg_frame_rate` (> 1% divergence) and PTS delta variance tolerant of 1 ms Matroska quantization (allowing ±1.5 ms jitter around `1/fps`). Records static HDR10 side data and handles video-only files by returning an empty non-video stream inventory without error.
2.  **Incremental Scene Emission & GOP-Window Sub-GOP Merging:** Spawns `ffmpeg -threads 2` downscaling to 8-bit `yuv420p` Y4M (`scale=640:-2`) piped into `y4m::Decoder` driven frame-by-frame through `av_scenechange::SceneChangeDetector` (using `av-scenechange` with `default-features = false, features = ["threading"]`, avoiding `nasm` build dependencies). On local runs, the splitter task holds 1 permit from the local CPU semaphore while `scan_state == Scanning` and drops it on EOF so scene analysis does not oversubscribe local encode slots. Cuts within an open GOP window are buffered until the next closed-IDR boundary or the ceiling (`600` frames or `64 MiB` default) is reached; adjacent sub-GOP scenes are merged whenever `prefix_bytes > 1.5 * scene_bytes` or `prefix_frames > 2.0 * scene_frames` within that ceiling.
3.  **Partial-Scan Resume Invariant:** `manifest.json` records `scan_state: Scanning { last_emitted_chunk_id, last_emitted_end_frame, last_emitted_end_pts_us }` while scanning and transitions to `Complete { total_chunks }` on EOF.
    *   If resumed in `Complete`, scene detection is skipped.
    *   If resumed in `Scanning`, `JobRunner` immediately dispatches chunks `0..=last_emitted_chunk_id` while the splitter re-runs `av-scenechange` from frame 0, skipping cuts `<= last_emitted_end_frame` and anchoring the next emitted chunk strictly at `last_emitted_end_frame + 1` / `last_emitted_end_pts_us` (so identical input, decoder output, and `splitter_version` never gap or duplicate frames).
4.  **Unified PTS-Exact Trimming & Safe FFmpeg Compilation:** Both remote slicing (`-ss <idr_sec> -i <source> -copyts -avoid_negative_ts disabled -c:v copy -an -sn -dn -f matroska`) and local execution (`-ss <idr_sec> -i <source> -copyts`) preserve source timestamps without rebasing to 0. On workers, every `ffmpeg` encode command starts with `-nostdin -protocol_whitelist file,pipe` and explicitly forces `-f matroska` on `in.mkv`. The video filtergraph normalizes stream timestamps to microseconds before trimming (`settb=1/1000000,trim=start_pts=<trim_start_pts_us>:end_pts=<trim_end_pts_us>,setpts=PTS-STARTPTS`) paired with `-frames:v <expected_frames>`, explicit Sample Aspect Ratio (SAR), pixel format, colorimetry, static HDR10 parameters, closed-GOP encoder flags, per-slot thread clamping, and `-fs <max_output_bytes>` (`max(32 MiB, 4 * input_bytes)`).
5.  **Pre-Concat Probe Gate & Atomic Remux:** Before renaming `chunks/<id>.part` to `chunks/<id>.mkv`, the client verifies streaming SHA-256 against `ChunkReceipt.output_sha256` and probes `<id>.part` with `ffprobe` to verify exact `expected_frames`, codec, pixel format, dimensions, SAR, and colorimetry. After all chunks pass verification, `remux.rs` writes an ordered `concat` demuxer list including explicit `duration` directives for VFR segments, runs `ffmpeg -nostdin -protocol_whitelist file,pipe -f concat -safe 0` copying original audio/subtitle/attachment/chapter streams into a sibling temporary file, syncs, and atomically renames to the final output path.

### 4. Worker Engine, Connection-Bound Admission, and Isolation

*   **CPU Resource Pool & Thread Clamping:** `WorkerEngine` sizes the CPU `Arc<Semaphore>` via `sysinfo` (`slots = max(1, min(physical_cores / 4, available_ram_gib / 2))`, configurable via `cpu_slots`). Each admitted encode clamps encoder threads to `max(1, physical_cores / total_cpu_slots)` (e.g., `lp` for SVT-AV1, `pools` for x265, `-threads` for x264/aom), reducing L3 cache contention and per-slot memory pressure.
*   **Admission Control & Atomic Disk Ledger:** On `POST /v1/chunks/encode`, the server validates the Bearer token in constant time (`subtle`), checks `available_disk_bytes - reserved_disk_bytes >= 2 * max_input_bytes + min_free_disk_gib`, reserves `2 * max_input_bytes` atomically in `reserved_disk_bytes: AtomicU64`, and calls `cpu_semaphore.clone().try_acquire_owned()`. If saturated, it releases the disk reservation and returns `429 Too Many Requests` with `CapacityHint` JSON.
*   **Per-Attempt Isolation & Input Bounds Check:** Admitted attempts create `<temp_dir>/leases/<worker_id>/<attempt_id>/` guarded by an RAII `AttemptGuard`. While streaming the `.mkv` multipart field to `in.mkv`, a byte counter aborts with `413 Payload Too Large` if bytes exceed `max_input_bytes` (default `64 MiB`) and verifies `input_sha256` (returning `400` on mismatch). Before encoding, the worker runs `ffprobe -f matroska -protocol_whitelist file,pipe` with a hard 15s timeout to reject non-Matroska containers, >1 video stream, any non-video streams, dimensions > `8192x4320`, or frames > `2000`.
*   **Permit Release Before Egress & Non-Blocking Cleanup:** `ffmpeg` spawns via `tokio::process::Command::kill_on_drop(true)` with `-progress pipe:1`. A watchdog parses `frame`/`out_time_us`/`speed` and enforces a stall timeout (default 60s without monotonic progress) and wall-clock deadline (default 3600s), capturing up to 64 KiB of path-redacted `stderr`. Immediately after `ffmpeg` exits `0` and `out.mkv` is hashed, the worker **drops the CPU `OwnedSemaphorePermit`** so the next encode starts while `out.mkv` streams back to the client. When `AttemptGuard` drops (on normal completion, client cancellation, or HTTP/2 keepalive timeout), it decrements `reserved_disk_bytes` and spawns an async cleanup task (`kill` + `wait` + `remove_dir_all`) rather than blocking Tokio worker threads in `Drop`. On startup, each worker acquires an exclusive lock (`<temp_dir>/leases/<worker_id>/.lock` via `File::try_lock_exclusive()`) before sweeping leftover attempt directories from prior crashes.

### 5. HTTP/2 Streaming Protocol, TLS Pinning, and Layered Discovery

#### Wire Endpoints (`crates/transport`)

| Method & Path | Auth | Compression | Purpose |
| :--- | :--- | :--- | :--- |
| `GET /healthz` | None | None | Liveness and `ffmpeg`/disk readiness probe (`200 OK` / `503 Service Unavailable`) |
| `GET /v1/capabilities` | Bearer | None | Static `WorkerCapabilities` + live `CapacityHint` (`CapabilitiesResponse` JSON) |
| `POST /v1/chunks/encode` | Bearer | Disabled | `multipart/form-data` chunk upload (`request` JSON + `payload` `.mkv`) and framed progress/receipt/output stream |

#### Streaming Lifecycle (`POST /v1/chunks/encode`)

```text
Client                                          Worker (axum + hyper HTTP/2, TLS 1.3)
  |                                               |
  |-- POST /v1/chunks/encode -------------------->|
  |   Headers: Authorization: Bearer <token>      |
  |            x-job-id, x-chunk-id, x-attempt-id |
  |   Body: multipart/form-data                   |
  |     part "request": EncodeChunkRequest JSON   |-- validate auth, disk ledger, try_acquire_owned()
  |     part "payload": staged .mkv (known len)   |
  |<-- 429 Too Many Requests + CapacityHint ------|   (if full; client polls GET /v1/capabilities)
  |                                               |-- stream to leases/<worker_id>/<attempt_id>/in.mkv
  |                                               |-- verify input_sha256 & ffprobe -f matroska bounds
  |<-- 200 OK (X-Accel-Buffering: no) ------------|   (unidirectional LengthDelimitedCodec stream)
  |<-- Frame 0x01 Progress (every ~2s) -----------|<-- ffmpeg -progress pipe:1
  |                                               |-- ffmpeg exits 0, hash out.mkv, DROP CPU PERMIT
  |<-- Frame 0x02 Receipt (ChunkReceipt JSON) ----|
  |<-- Frame 0x03 PayloadChunk (64 KiB slices) ---|<-- stream leases/<worker_id>/<attempt_id>/out.mkv
  |   (or Frame 0x04 Error + ChunkFailureReceipt) |
  |                                               |-- Drop AttemptGuard (spawn async rm -rf)
```

*   **Standard `multipart/form-data` requests:** Placing `EncodeChunkRequest` JSON in multipart part 1 avoids HTTP header-size limits on reverse proxies, carries `input_sha256` from the client-staged `.mkv` slice cleanly, and stays debuggable with `curl -F`.
*   **Unidirectional framed `200 OK` response:** `tokio_util::codec::LengthDelimitedCodec` frames `[u32 BE len][u8 tag][payload]` (max 128 KiB JSON frame, 64 KiB payload slice). `0x01 Progress` frames prevent reverse-proxy `504` timeouts (paired with `X-Accel-Buffering: no`, `Cache-Control: no-store`). `0x02 Receipt` precedes all `0x03 PayloadChunk` frames; client verifies `received_bytes == receipt.encoded_bytes` and streaming `SHA-256 == receipt.output_sha256` on EOF.
*   **HTTP Status Matrix:** `400` invalid spec / SHA-256 mismatch / input-bounds violation; `401` invalid Bearer token; `413` input exceeds `max_input_bytes`; `429` saturated (`CapacityHint` JSON); `503` low disk headroom (`DiskHeadroomLow`); `500` internal error.
*   **HTTP/2 Keepalives:** Both server (`hyper-util`) and client (`reqwest`) configure HTTP/2 PING keepalives (`interval = 15s`, `timeout = 20s`, `keep_alive_while_idle = true`; configurable for fast tests), detecting closed clients on frame write errors and silent link drops within ~35 seconds.

#### TLS 1.3 Pinning and Pairing Flow

*   On first startup, `ferris-swarm worker` generates a persistent Ed25519 self-signed X.509 certificate (`rcgen` with `default-features = false, features = ["aws_lc_rs"]`, 10-year validity), `worker_id` (UUID v4), and 256-bit random Bearer token (or loads a pre-provisioned token via `--token-file` / `FERRIS_SWARM_TOKEN`), written with `0600` permissions in `state_dir` (`cert.pem`, `key.pem`, `token`, `worker_id`). It resolves a LAN `endpoint_hint` via UDP local-socket routing (or explicit `--advertise-addr`) and prints:
    `fswarm://v1/<base64url_no_pad(json{ worker_id, cert_sha256_hex, token, endpoint_hint })>`
*   `ferris-swarm pair` reads the pairing URI from stdin/interactive hidden prompt or `--token-file` (avoiding `/proc/<pid>/cmdline` and shell-history leaks; an explicit positional URI is also supported with a stderr warning for non-sensitive test automation), connects via `PinnedOrWebPkiVerifier`, validates `GET /v1/capabilities`, and writes `~/.config/ferris-swarm/peers.toml` (`0600`).
*   **Pinned peers (LAN/direct WAN):** `PinnedOrWebPkiVerifier` enforces TLS 1.3 (`with_protocol_versions(&[&TLS13])`), verifies handshake signatures, and requires exact `SHA256(leaf_der) == cert_sha256` without IP SAN matching so LAN DHCP changes do not break authentication. Both `ServerConfig` and preconfigured `ClientConfig` explicitly set `alpn_protocols = vec![b"h2".to_vec()]`, and process startup installs `rustls::crypto::aws_lc_rs::default_provider().install_default()`.
*   **Unpinned WAN peers (reverse-proxied `https://`):** Configured in `peers.toml` with `cert_sha256 = None` and `token` or `token_env = "ENV_VAR"`, delegating TLS verification to system WebPKI roots (`rustls-platform-verifier`). Reverse proxies terminate public TLS and forward HTTPS/HTTP2 to the worker's TLS listener (or loopback with proxy buffering disabled: `proxy_buffering off; proxy_request_buffering off;`).

#### Layered `PeerDiscovery`

`PeerDiscovery` merges three sources:

1.  **Local in-process worker (`--local auto|on|off`):** In `auto` mode, local execution engages if and only if zero compatible remote peers are ready. `--local on` runs local alongside compatible remote peers; `--local off` forbids local execution.
2.  **Static and paired peers:** Loaded from `peers.toml` and explicit `--peer <https://host:port>` flags (with credentials sourced from `peers.toml` or `FERRIS_SWARM_TOKEN`).
3.  **LAN mDNS (`mdns-sd`):** Workers advertise `_ferris-swarm._tcp.local.` with TXT keys `worker_id`, `proto_version`, and `codecs` (never live slot counts). Clients browse for a configurable window (default 1.5s), filter out loopback/unreachable addresses, match discovered `worker_id` against locally paired `peers.toml` records to refresh LAN IP/port dynamically while preserving pinned `cert_sha256` and Bearer credentials, and report unknown LAN workers as `PeerStatus::Unpaired` without transmitting credentials.

### 6. Fault-Tolerant Scheduler, Atomic Resume, and Observability

*   **Deterministic Compatibility Cohort Gate:** Before chunk 0 dispatches, `JobRunner` queries `GET /v1/capabilities` concurrently across all candidate peers, checks locked `compatibility_hash` on `--resume`, or groups peers by `compatibility_hash(encode_spec.codec)` and selects the winning cohort deterministically: (1) anchor on local if `--local on`, else (2) cohort with the highest sum of `total_slots`, tie-breaking by newest encoder version string then lexicographical hash. Prints the full pool status table (`ready`, `excluded: <reason>`, `unpaired`, `error: <reason>`) and exits with code `3` if zero compatible workers remain.
*   **Work-Stealing Dispatch & Backpressure:** `JobRunner` pulls emitted `ChunkPlan`s into a FIFO ready queue consumed by per-worker actors.
    *   **Backpressure (`429`):** Sets a jittered cooldown (`clamp(estimated_wait_ms, 250ms..=10_000ms) ± 25%`) and polls lightweight `GET /v1/capabilities` until `free_slots > 0` before uploading—displaying `busy X/Y slots — waiting` without incrementing chunk failure counts.
    *   **Bounded Retries & Deterministic Abort:** Transient faults (transport drop, stall, `5xx`) retry up to `max_chunk_retries` (default 3) preferring distinct workers (or the same worker with backoff when `pool.len() == 1`). Deterministic failures (`400` spec/probe rejection, non-zero FFmpeg codec error) abort the job after failing on 2 distinct workers (or 2 consecutive attempts when `pool.len() == 1`).
    *   **Idle-Worker Exit Condition:** Worker loops wait on `tokio::sync::Notify` and exit only when `scan_state == Complete && in_flight == 0 && ready.is_empty()`.
*   **Atomic Resume Store (`ManifestStore`):**
    *   **Workdir key:** `job_key = SHA-256(source_size || sha256_head_mid_tail_64KiB || canonical_output_path)` (files `< 192 KiB` hash their full bytes). Because `EncodeSpec` is excluded from `job_key`, re-running with modified flags finds `<work_dir>/<job_key>/manifest.json` deterministically, displays `SpecDiff`, and exits with code `5` until `--resume` or `--fresh` is supplied.
    *   **Exclusive Lock & Write Efficiency:** Acquires `<work_dir>/<job_key>/.lock` via `std::fs::File::try_lock_exclusive()` on job startup (and `clean` checks this lock before deleting directories). `manifest.json` stores `job_id`, `source_path`, `output_path`, `source_size`, `source_fingerprint`, `splitter_version`, `encode_spec`, `locked_compatibility_hash`, `scan_state`, and compact `ChunkRecord`s (excluding `stderr_tail`, which is written only on failure to `logs/<chunk_id>_<attempt_id>.log`). Manifest updates debounce atomic `NamedTempFile` + `sync_all()` + `persist()` writes (every 2s or on phase transitions/shutdown), avoiding $O(N^2)$ `fsync` amplification.
    *   **Graceful Interruption:** On `Ctrl+C`/`SIGTERM`, the root `CancellationToken` cancels active attempts, flushes `manifest.json`, retains all committed chunks, deletes temporary staged slices, and exits with code `130`.
*   **Observability & CLI Diagnostics:** `init_logging()` returns `LoggingGuard(Option<WorkerGuard>)` retained in `main()` for the full process lifetime. `job_id`, `chunk_id`, and `attempt_id` propagate through `tracing` spans, HTTP headers, worker lease directories, and `ChunkReceipt` records. `indicatif` renders a live TTY view with `--progress=plain` and `--progress=json` (newline-delimited JSON `JobEvent`s) alternatives.

## Alternatives Considered

### Alternative A: Client-Controlled Remote `--slots` (Legacy Codebase)

*   **Pros:** Simple client-side configuration with no server-side admission control or backpressure protocol.
*   **Cons:** Multiple independent clients targeting one worker oversubscribe CPU and RAM, causing OOM kills and throughput degradation.
*   **Reason for Rejection:** Workers must own and enforce their own CPU, memory, and disk limits regardless of how many clients submit jobs.

### Alternative B: Unary gRPC with 1 GB Message Limits and `gzip` (Legacy `video_encoding.proto`)

*   **Pros:** Single request/response RPC handler with minimal streaming state.
*   **Cons:** Buffers entire chunks in memory (failing on 4K/high-bitrate segments), blocks live progress and backpressure signaling during long encodes, and wastes CPU compressing already-compressed video payloads.
*   **Reason for Rejection:** Chunk transfer must stream bounded `.mkv` payloads without whole-chunk RAM buffering or payload compression.

### Alternative C: Upgraded `tonic` gRPC Streaming or QUIC/HTTP/3 (`quinn` / `iroh`) Instead of HTTP/2 (`axum` + `reqwest`)

*   **Pros:** `tonic` provides schema-generated protobuf streams; QUIC/HTTP/3 eliminates TCP head-of-line blocking on lossy WAN links and (`iroh`) adds NAT hole-punching.
*   **Cons:** `tonic` requires `protoc` build tooling and duplicates HTTP endpoints needed for `/healthz`. QUIC/HTTP/3 fails on networks that block or throttle UDP, loses direct compatibility with standard HTTP/2 TLS reverse proxies (Nginx/Caddy) and debugging with `curl`, and `iroh` introduces external relay infrastructure dependencies.
*   **Reason for Rejection:** Standard HTTP/2 with `multipart/form-data` uploads and unidirectional framed responses over `axum` and `reqwest` unifies the workspace on `hyper 1.x`, works behind standard WAN reverse proxies, avoids `protoc`, and requires no relay servers.

### Alternative D: Two-Phase Lease Table and Bounded Worker Staging Queue in v1

*   **Pros:** Separates upload staging from compute slots so worker CPUs do not sit idle during slow WAN uploads, and enables Deficit Round Robin fairness across competing clients.
*   **Cons:** Introduces a distributed lease state machine, staging-disk reservation accounting, separate control heartbeat channels, and zombie-lease reaper edge cases before real WAN upload idle time has been measured.
*   **Reason for Rejection:** Deferred to v1.1+: connection-bound admission (`try_acquire_owned()` + `429` + `GET /v1/capabilities` polling + dropping the compute permit before download egress + HTTP/2 keepalives) avoids lease-table split-brain until measured WAN workloads justify staging queues.

### Alternative E: Forwarding Raw `encoder_parameters: Vec<String>` to Remote Workers (Legacy Codebase)

*   **Pros:** Exposes every FFmpeg flag immediately without maintaining a typed schema.
*   **Cons:** Allows remote clients to inject arbitrary FFmpeg inputs, outputs, filters, or network protocols—enabling arbitrary file reads/writes, SSRF, and host resource exhaustion. Regex-filtering raw CLI strings leaves ongoing bypass risk and maintenance burden.
*   **Reason for Rejection:** Remote workers must execute only schema-validated `EncodeSpec` arguments compiled with `-nostdin -protocol_whitelist file,pipe -f matroska`.

### Alternative F: Self-Hosted Cluster Root CA or Unverified Self-Signed LAN TLS

*   **Pros:** A cluster root CA lets clients trust newly added workers without per-worker pairing. Unverified self-signed LAN TLS avoids certificate verification code and fingerprint storage.
*   **Cons:** A self-hosted CA requires multi-step cert signing/key distribution (breaking single-command LAN pairing), risks full-cluster compromise if `ca.key` leaks, and breaks on LAN DHCP IP changes unless SANs are maintained. Unverified LAN TLS lets any mDNS spoofer terminate TLS and steal the Bearer token during the initial connection.
*   **Reason for Rejection:** Per-worker leaf cert SHA-256 pinning inside the pairing token prevents LAN MITM impersonation and credential interception, tolerates DHCP IP changes, and coexists with WebPKI for reverse-proxied WAN endpoints.

### Alternative G: Upfront Whole-File Scene Detection or Coarse-GOP Distributed Pre-Analysis

*   **Pros:** Upfront whole-file analysis freezes the full `manifest.json` before chunk 0. Coarse-GOP distributed pre-analysis offloads 4K pixel scanning from weak laptops.
*   **Cons:** Upfront scanning leaves fast remote workers idle for minutes while a slow laptop analyzes a long 4K movie. Coarse-GOP pre-analysis transfers source video over the network twice and adds a second worker RPC/admission class in v1.
*   **Reason for Rejection:** Streaming `ffprobe` indexing plus frame-by-frame incremental `av-scenechange` emission dispatches work as soon as each GOP window closes while partial-scan resume preserves determinism.

### Alternative H: Direct Raw-Pipe Encoders (`SvtAv1EncApp`, `aomenc`, `x265`) and GPU Backends in v1

*   **Pros:** Exposes encoder-specific flags not yet exposed in FFmpeg and utilizes hardware encoders.
*   **Cons:** Doubles worker Y4M piping, hardware filtergraph setup, driver fingerprinting, and subprocess sandboxing in v1 without hardware test coverage.
*   **Reason for Rejection:** Deferred to v1.1+: FFmpeg CPU encoders (`libsvtav1`, `libaom-av1`, `libx265`, `libx264`) establish a tested baseline behind `WorkerEngine`.

### Alternative I: Keeping 11 Crates and `constellation`, or Collapsing to 1–2 Crates

*   **Pros:** Keeping existing crates avoids repository restructuring; collapsing to 1–2 crates minimizes `Cargo.toml` boilerplate.
*   **Cons:** The 11-crate layout maintains dead crates (`constellation`, `orchestration`, broken `logging`/`discovery`), splits HTTP dependencies, and fragments three binaries. A 1–2 crate layout relies on review discipline rather than Cargo DAG edges to isolate pure domain types and media tooling from HTTP, TLS, and scheduling code.
*   **Reason for Rejection:** Six acyclic crates (`domain`, `media`, `worker`, `transport`, `scheduler`, `cli`) remove all dead components while aligning crate boundaries with actual runtime roles.

### Alternative J: Fixed-Duration `-segment_time` Splitting into `.mp4` (Legacy `segmenter.rs`)

*   **Pros:** Single short FFmpeg command with no upfront keyframe indexing or scene analysis.
*   **Cons:** Splits mid-scene (hurting compression efficiency), rejects non-MP4 codecs, drops container metadata/attachments, fails on video-only sources, and reads output files in unsorted filesystem order.
*   **Reason for Rejection:** Streaming `ffprobe` demux indexing plus incremental `av-scenechange` closed-IDR `.mkv` segments with microsecond-normalized PTS trimming and sub-GOP merging prevent frame corruption and cut-boundary artifacts.

### Alternative K: Keeping `mdns 3.0` with Hardcoded Subnet HTTP Port Scanning (`crates/discovery`)

*   **Pros:** Reuses existing code without migrating to `mdns-sd`.
*   **Cons:** `mdns 3.0` is query-only and cannot advertise worker services; scanning hardcoded `.1/.10/.100/.101/.200` IPs on plaintext port 3030 is fragile, unsafe on shared networks, and targeted the removed Constellation server.
*   **Reason for Rejection:** `mdns-sd` provides service advertisement and browsing matched against locally paired `worker_id` records.

### Alternative L: Building the Whole-File Cloud Coordinator Facade in v1

*   **Pros:** Allows thin clients to upload a whole video once and disconnect while a cloud server orchestrates encoding.
*   **Cons:** Introduces resumable multi-GB uploads, multi-tenant storage quotas, artifact retention, and up to 4x network transfer amplification unless object-storage pass-by-reference is built simultaneously.
*   **Reason for Rejection:** Deferred to v2: keeping `JobRunner` decoupled from transport allows v2 to add a cloud coordinator without rewriting core scheduling.

## Non-Functional Requirements

*   **Security & Privacy:**
    *   All `/v1/*` client-worker HTTP/2 control and chunk-transfer traffic runs over TLS 1.3 (`rustls` with `aws-lc-rs`) with constant-time Bearer authentication. Unauthenticated traffic is restricted to `/healthz` and LAN mDNS endpoint broadcasts (which carry no credentials).
    *   Private keys, Bearer tokens, and `peers.toml` are written with `0600` permissions; `ferris-swarm pair` supports stdin/prompt/file input to avoid leaking tokens in process lists or shell history.
    *   Pinned leaf cert SHA-256 verification prevents LAN MITM impersonation and credential interception on paired connections; unpaired mDNS peers never receive credentials.
    *   Workers never accept raw CLI flags; both worker `ffprobe` and `ffmpeg` invocations enforce `-nostdin -protocol_whitelist file,pipe -f matroska`, upload byte caps (`413`), container/stream/resolution/frame limits, output caps (`-fs`, `-frames:v`), stall/wall-clock timeouts, and atomic disk-headroom reservations.
*   **Performance & Latency:**
    *   Local fallback executes in-process via `LocalChunkExecutor` directly against `source_path` (`-ss` + `-copyts`) with no loopback serialization or temporary slice duplication.
    *   Payload compression (`gzip`/`br`/`zstd`) is disabled on `/v1/chunks/encode`.
    *   Streaming CSV `ffprobe` keeps indexing RAM bounded (~2 MiB per feature film); GOP-window sub-GOP merging reduces prefix overhead above 1.5x bytes or 2.0x frames up to the configured `600`-frame / `64 MiB` ceiling; per-slot thread clamping reduces L3 cache contention and per-slot memory pressure.
*   **Rollout & Rollback:**
    *   This redesign is a breaking change (`/v1/` HTTP/2 wire protocol, Rust 2024 / MSRV 1.95, single `ferris-swarm` binary).
    *   Deprecated `nodes.toml`, client `--slots`, and raw `--encoder-params` exit with code `2` and print migration instructions (replacement flags and worker-owned concurrency notes).
    *   Operators requiring the legacy prototype can roll back by checking out the pre-redesign Git tag/commit.

## Risks & Mitigations

| Risk / Limit | Impact | Mitigation |
| :--- | :--- | :--- |
| **Worker host RAM exhaustion (encoder OOM)** | High-resolution `libsvtav1`/`libaom-av1` lookahead buffers can exceed available RAM and trigger OS OOM kill. | Size default CPU slots conservatively (`min(cores/4, ram_gib/2)`), clamp per-slot encoder threads, and reject inputs exceeding `8192x4320` or `2000` frames in `probe_input_bounds()`. |
| **WAN upload idle time under connection-bound admission** | Slow WAN uplinks hold a compute permit while uploading `in.mkv` (up to `64 MiB`), reducing worker utilization. | Cap default chunk size to `64 MiB` (staying under Cloudflare's 100 MiB / 100s limit), drop the compute permit immediately after `ffmpeg` exits `0` (before download egress), and defer two-phase staging queues until field telemetry justifies them. |
| **Single-token blast radius on compromised client** | Each worker uses one shared Bearer token; revoking a lost laptop requires regenerating the worker's token and re-pairing remaining clients. | Protect tokens with `0600` file perms, stdin/file pairing, and pinned TLS 1.3; document manual token reset (`rm <state_dir>/token` + worker restart) and defer per-client tokens to v1.1+. |
| **Reverse-proxy request/response buffering** | Default Nginx/Caddy buffering can stall 2-second `0x01 Progress` frames or trigger `504` timeouts on long encodes. | Emit `X-Accel-Buffering: no` and `Cache-Control: no-store` on `POST /v1/chunks/encode` responses and document required reverse-proxy config (`proxy_buffering off; proxy_request_buffering off;`) in `README.md`. |
| **Native build dependency (`aws-lc-sys`)** | While `protoc` and `nasm` are eliminated, `aws-lc-rs` requires a C compiler and `cmake` on targets without prebuilt bindings (such as Alpine/musl). | Install `cmake`, `build-base`, and `musl-dev` explicitly in `Dockerfile` and document the requirement for source builds. |
| **Heterogeneous encoder cohort fragmentation** | Mixed FFmpeg/encoder library versions across LAN hosts split peers into incompatible cohorts, leaving older workers excluded. | Print exact exclusion reasons before chunk 0 dispatches (`ferris-swarm workers` and `encode`) and recommend matching container/FFmpeg versions across cluster peers. |
| **Partial-scan resume CPU re-decode cost** | Interrupting a job while `scan_state == Scanning` re-decodes frames `0..last_emitted_end_frame` on resume. | Anchor chunk emission strictly to `last_emitted_end_frame + 1` / `last_emitted_end_pts_us` to guarantee frame continuity while already-emitted chunks encode concurrently. |

## Additional Resources

*   Predecessor ideation brief: [concepts_brief.md](../../concepts_brief.md)
*   Existing workspace manifest audited during design: [Cargo.toml](../../Cargo.toml)

## Future Improvements

*   **v1.1 Hardware GPU Encoders & Direct Raw-Pipe Backends:** Add tested NVENC/VAAPI/QSV/VideoToolbox backends (with GPU session pools and architecture/driver fingerprinting) plus `SvtAv1EncApp`/`aomenc`/`x265` raw Y4M pipe backends behind `WorkerEngine`.
*   **v1.1+ Per-Client Token Revocation, mTLS, & Prometheus `/metrics`:** Add multi-client credential management, optional client-certificate auth, and OpenMetrics telemetry when fleet deployments need them.
*   **v2 Cloud Coordinator & Object-Storage Pass-by-Reference:** Wrap `crates/scheduler` (`JobRunner`) in a coordinator API where workers pull source slices and write encoded chunks directly against presigned S3/R2/MinIO URLs, eliminating up to 4x transfer amplification.
*   **Optional Two-Phase WAN Staging Queue:** If measured CPU idle time during uploads exceeds target slot utilization, add a bounded staging ticket tier ahead of compute slots with per-client Deficit Round Robin.
*   **Dynamic HDR Sidecar Slicing:** Support frame-accurate Dolby Vision RPU and HDR10+ JSON metadata splitting and re-injection across chunk boundaries.

--------------------------------------------------------------------------------

## Detailed Implementation Plan

The redesign is partitioned into five incremental, buildable, and testable phases. Each phase leaves the workspace compiling cleanly with passing tests before proceeding.

### Phase 0: Workspace Reset, Tooling Hygiene, and `crates/domain`

#### 1. `.gitignore`, `rustfmt.toml`, and Legacy Cleanup (Modify / Delete)
*   Remove `Cargo.lock` from `.gitignore` so the executable workspace tracks `Cargo.lock` for `cargo build --locked`.
*   Clean `rustfmt.toml` to stable Rust 2024 options (`edition = "2024"`, `max_width = 100`, `newline_style = "Unix"`, `tab_spaces = 4`, `use_field_init_shorthand = true`, `use_try_shorthand = true`, `reorder_imports = true`, `reorder_modules = true`) removing the 21 nightly-only unstable keys.
*   Delete the 11 replaced crate directories (`crates/core/`, `crates/proto/`, `crates/video/`, `crates/config/`, `crates/discovery/`, `crates/logging/`, `crates/orchestration/`, `crates/client/`, `crates/node/`, `crates/constellation/`, `crates/tests/`), obsolete root directories (`proto/`, `static/`), and legacy root files (`Cargo.toml.backup`, `constellation.toml`, `nodes.toml`, `MDNS_IMPLEMENTATION.md`, `entrypoint.sh`, `demo_zero_config.sh`, `deploy_nodes.sh`, `test_auto_registration.sh`, `test_constellation.sh`, `test_discovery.sh`, `test_mdns.sh`). Retain `presentation/main.jpg`.

#### 2. `Cargo.toml` (Modify)
*   Upgrade `[workspace.package]` to `edition = "2024"` and `rust-version = "1.95"`, `resolver = "3"`.
*   Set `members = ["crates/domain", "crates/media", "crates/worker", "crates/transport", "crates/scheduler", "crates/cli"]` and `default-members = ["crates/cli"]`.
*   Define workspace path dependencies for all 5 library crates (`ferris-swarm-domain`, `ferris-swarm-media`, `ferris-swarm-worker`, `ferris-swarm-transport`, `ferris-swarm-scheduler`) and exact pinned `[workspace.dependencies]` with explicit features:
    *   `tokio = { version = "1.54", features = ["rt-multi-thread", "macros", "sync", "time", "process", "fs", "io-util", "signal", "net"] }`
    *   `tokio-util = { version = "0.7", features = ["rt", "io", "codec"] }`
    *   `axum = { version = "0.8", features = ["http2", "multipart", "json"] }`
    *   `hyper = { version = "1", features = ["http2", "server"] }`
    *   `hyper-util = { version = "0.1", features = ["tokio", "server", "server-auto", "http2", "service"] }`
    *   `tower = { version = "0.5", features = ["util"] }`
    *   `tower-http = { version = "0.7", features = ["trace", "limit"] }`
    *   `reqwest = { version = "0.13", default-features = false, features = ["http2", "rustls", "stream", "json", "multipart"] }`
    *   `rustls = { version = "0.23", default-features = false, features = ["aws-lc-rs", "std", "tls12"] }`
    *   `tokio-rustls = { version = "0.26", default-features = false, features = ["aws-lc-rs"] }`
    *   `rustls-platform-verifier = "0.7"`
    *   `rcgen = { version = "0.14", default-features = false, features = ["aws_lc_rs"] }`
    *   `mdns-sd = "0.22"`
    *   `av-scenechange = { version = "0.25", default-features = false, features = ["threading"] }`
    *   `y4m = "0.8"`
    *   `sysinfo = "0.40"`
    *   `clap = { version = "4.6", features = ["derive", "env"] }`
    *   `indicatif = "0.18"`
    *   `thiserror = "2.0"`
    *   `serde = { version = "1", features = ["derive"] }`
    *   `serde_json = "1"`
    *   `toml = "1.2"`
    *   `tempfile = "3.27"`
    *   `sha2 = "0.11"`
    *   `uuid = { version = "1.29", features = ["v4", "serde"] }`
    *   `tracing = "0.1"`
    *   `tracing-subscriber = { version = "0.3", features = ["env-filter"] }`
    *   `tracing-appender = "0.2"`
    *   `base64 = "0.22"`
    *   `hex = "0.4"`
    *   `which = "7"`
    *   `dirs = "6"`
    *   `futures-core = "0.3"`
    *   `futures = "0.3"`
    *   `bytes = "1"`
    *   `subtle = "2"`
    *   `rand = "0.9"`
    *   Remove all legacy deps: `tonic`, `prost`, `tonic-build`, `askama`, `tokio-tungstenite`, `mdns`, `config`, `num_cpus`, `if-addrs`, `anyhow`, `chrono`, `hostname`, and the 10 legacy `ferris-swarm-*` entries.

#### 3. `crates/domain` (`Cargo.toml`, `src/{lib,error,spec,chunk,capability,pairing,traits}.rs`) (Create)
*   `lib.rs`: `PROTOCOL_VERSION = "v1"`, `SPLITTER_VERSION = 1`, module re-exports.
*   `error.rs`: `DomainError` (`thiserror`) with `is_deterministic()` and `is_retryable()` classifiers.
*   `spec.rs`: `Codec` (`SvtAv1`, `AomAv1`, `X265`, `X264`), `RateControl::CrfTenths(u16)`, `PixelFormat`, `ColorMetadata`, `StaticHdr10`, `FpsMode`, `EncodeSpec`, `SpecDiff`, per-codec allowlisted `codec_options` validation, `canonical_hash()`, and `diff()`.
*   `chunk.rs`: `CorrelationIds`, `ChunkPlan` (`chunk_id`, `source_idr_pts_us`, `trim_start_pts_us`, `trim_end_pts_us`, `expected_frames`, `estimated_bytes`, `duration_us`, `is_merged_sub_gop`, `merge_count`), `ChunkSliceRef`, `ChunkPayload` (`LocalSlice` | `StagedFile`), `EncodeChunkRequest`, `ChunkProgress`, `ChunkReceipt`, `ChunkFailureReceipt`, `JobConfig`, `JobEvent`.
*   `capability.rs`: `PoolCapacity`, `CapacityHint`, `WorkerCapabilities`, `CapabilitiesResponse`, `compatibility_hash(codec)`.
*   `pairing.rs`: `PairingTokenV1` (`encode_uri`/`decode_uri` using `URL_SAFE_NO_PAD`), `PeerRecord`, `PeerSource`, `DiscoveredPeer`, `PeerStatus`.
*   `traits.rs`: Object-safe async traits with explicit method signatures (`BoxFuture<'a, T>`): `ChunkExecutor`, `MediaPipeline`, `WorkerBackend` (with `AdmittedAttempt`), and `PeerDiscovery`.
*   Unit tests covering `EncodeSpec::validate()`, allowlist/injection rejection, `canonical_hash()` determinism, `SpecDiff`, `PairingTokenV1` round-trip, and `compatibility_hash()`.
*   **Phase 0 Gate:** `cargo test -p ferris-swarm-domain && cargo clippy -p ferris-swarm-domain --all-targets -- -D warnings`.

---

### Phase 1: `crates/media` and `crates/worker` (Media Pipeline & Local Engine)

#### 4. `crates/media` (`Cargo.toml`, `src/{lib,probe,splitter,ffmpeg_cmd,remux}.rs`) (Create)
*   `probe.rs`: Streaming CSV `ffprobe` indexer (`SourceIndex`, closed-IDR table, HEVC open-GOP pre-roll, 1ms-jitter-tolerant VFR detection, static HDR10/colorimetry, video-only stream inventory), hardened `probe_input_bounds()` (`-f matroska -protocol_whitelist file,pipe` + 15s timeout + stream/resolution/frame bounds), and `verify_encoded_chunk()` pre-concat gate.
*   `splitter.rs`: Incremental frame-by-frame `av_scenechange::SceneChangeDetector` loop over `y4m::Decoder` (`ffmpeg -threads 2` downscaled `scale=640:-2,format=yuv420p`), GOP-window sub-GOP merging (`> 1.5x bytes` or `> 2.0x frames`, capped at `600` frames or `64 MiB`), `last_emitted_end_frame`-anchored partial-scan resume, and `stage_chunk_slice()` (`-ss ... -i ... -copyts -avoid_negative_ts disabled -c:v copy -an -sn -dn -f matroska` + SHA-256).
*   `ffmpeg_cmd.rs`: Safe `EncodeSpec` -> `ffmpeg` argv compiler (`-nostdin -protocol_whitelist file,pipe`, `-f matroska` on remote `in.mkv`, `-ss` + `-copyts` on `LocalSlice`, `settb=1/1000000,trim=start_pts=...:end_pts=...,setpts=PTS-STARTPTS`, `-frames:v`, `-fps_mode`, colorimetry/HDR10, closed-GOP flags, thread clamp, `-fs <max_output_bytes>`, `-progress pipe:1`, `sanitize_argv()`).
*   `remux.rs`: Ordered `concat` demuxer with VFR `duration` directives + original audio/subtitle/attachment/chapter copy into sibling temp file + atomic rename.

#### 5. `crates/worker` (`Cargo.toml`, `src/{lib,pools,process,engine}.rs`) (Create)
*   `pools.rs`: CPU `Arc<Semaphore>` (`sysinfo` sizing, per-slot thread clamp), atomic `reserved_disk_bytes`, EWMA FPS (`alpha = 0.25`), `CapacityHint` generation.
*   `process.rs`: `tokio::process::Command::kill_on_drop(true)`, async `-progress pipe:1` parser + stall watchdog (configurable timeout, default 60s) + wall-clock deadline + path-redacted 64 KiB `stderr` ring buffer.
*   `engine.rs`: Startup `ffmpeg` + per-codec library version prober, worker-locked `<temp_dir>/leases/<worker_id>/.lock` startup orphan sweeper, `WorkerEngine` implementing `WorkerBackend` (admission before bulk write, dropping compute permit immediately after `ffmpeg` exits `0`, async cleanup task on `AttemptGuard` drop), and `LocalChunkExecutor` wrapping `Arc<WorkerEngine>` directly over `ChunkPayload::LocalSlice`.
*   Integration tests in `crates/worker/tests/media_pipeline.rs` (synthetic FFmpeg fixtures: CFR frame-exactness, VFR passthrough, video-only remux, HDR10 colorimetry, sub-GOP merge, pre-concat corruption rejection, `EncodeSpec` injection rejection, and `probe_input_bounds` demuxer-lock rejection).
*   **Phase 1 Gate:** `cargo test -p ferris-swarm-media -p ferris-swarm-worker && cargo clippy -p ferris-swarm-media -p ferris-swarm-worker --all-targets -- -D warnings`.

---

### Phase 2: `crates/transport` (TLS 1.3 HTTP/2, Framing, Discovery)

#### 6. `crates/transport` (`Cargo.toml`, `src/{lib,tls,framing,server,client,discovery}.rs`) (Create)
*   `tls.rs`: `install_crypto_provider()`, persistent Ed25519 cert/key (`rcgen` `aws_lc_rs`) + 256-bit Bearer token (`0600`), `PinnedOrWebPkiVerifier` (TLS 1.3 only, pinned leaf SHA-256 or `rustls-platform-verifier` WebPKI), explicit `alpn_protocols = vec![b"h2".to_vec()]` on both `ServerConfig` and `ClientConfig`, LAN `endpoint_hint` resolution.
*   `framing.rs`: Unidirectional `LengthDelimitedCodec` framing (`0x01 Progress`, `0x02 Receipt`, `0x03 PayloadChunk`, `0x04 Error`, size caps 128 KiB / 64 KiB).
*   `server.rs`: `axum` + `hyper-util` + `tokio-rustls` HTTP/2 server (`GET /healthz`, `GET /v1/capabilities`, `POST /v1/chunks/encode` `multipart/form-data`, constant-time Bearer auth via `subtle`, `429`/`413`/`400`/`503` status matrix, `X-Accel-Buffering: no`, `Cache-Control: no-store`, configurable HTTP/2 keepalives).
*   `client.rs`: `reqwest` (`tls_backend_preconfigured`) `HttpChunkExecutor` streaming staged `.mkv` multipart uploads, decoding framed `200 OK` responses directly to `.part` with streaming SHA-256 and client `download_ms`, mapping `429`/`401`/`413`/`400`/`503` cleanly.
*   `discovery.rs`: `MdnsAdvertiser` (`_ferris-swarm._tcp.local.` static TXT) and `LayeredPeerDiscovery` merging `peers.toml`, `--peer`, and mDNS browse results.
*   Integration tests in `crates/transport/tests/http2_tls_security.rs`: pinned TLS success, MITM cert rejection before token send, `429` `CapacityHint`, `413` oversized upload, `DiskHeadroomLow` (`503`), `probe_input_bounds` rejection (`400`), stall timeout, dropped HTTP/2 stream killing `ffmpeg` and deleting lease dir, and startup orphan sweep.
*   **Phase 2 Gate:** `cargo test -p ferris-swarm-transport && cargo clippy -p ferris-swarm-transport --all-targets -- -D warnings`.

---

### Phase 3: `crates/scheduler` (Work-Stealing Orchestrator, Atomic Resume, Cohort Gate)

#### 7. `crates/scheduler` (`Cargo.toml`, `src/{lib,manifest,cohort,runner}.rs`) (Create)
*   `manifest.rs`: `compute_job_key()` (`SHA-256(source_size || sha256_head_mid_tail_64KiB || canonical_output_path)`), exclusive `.lock` file, `check_resume_compatibility()` (`SpecDiff` + locked `compatibility_hash`), debounced atomic `manifest.json` persistence, failure log separation (`logs/`), and `commit_chunk_part()` (SHA-256 + `verify_encoded_chunk()` + atomic rename).
*   `cohort.rs`: Concurrent capability probing, deterministic cohort selection, `--local auto|on|off` enforcement, and `IncompatibleCohort` error on empty pool.
*   `runner.rs`: Work-stealing FIFO ready queue, `429` jittered cooldown polling `GET /v1/capabilities`, bounded retries (max 3 attempts; abort on deterministic failure across 2 distinct workers or 2 consecutive attempts on 1 worker), idle-worker exit condition (`scan_state == Complete && in_flight == 0 && ready.is_empty()`), `CancellationToken` teardown preserving committed chunks, final remux, and `JobEvent` emissions.
*   Integration tests in `crates/scheduler/tests/resume_and_scheduling.rs`: incremental emission, partial-scan resume (`Scanning` -> exact continuation), `Complete` resume skipping committed chunks, `EncodeSpec` mismatch diff (`exit 5`) + `--resume`/`--fresh`, cohort lock enforcement, idle-worker retention on in-flight retry, bounded retry/deterministic abort (multi-worker and single-worker), and `429` capability-poll backoff.
*   **Phase 3 Gate:** `cargo test -p ferris-swarm-scheduler && cargo clippy -p ferris-swarm-scheduler --all-targets -- -D warnings`.

---

### Phase 4: `crates/cli`, Config, Dockerfile, README, and End-to-End Verification

#### 8. `crates/cli` (`Cargo.toml`, `src/{main,cli,config,logging,progress}.rs`, `src/commands/{mod,encode,worker,workers,pair,clean,init}.rs`) (Create)
*   `Cargo.toml`: `[[bin]] name = "ferris-swarm"`.
*   `cli.rs` & `main.rs`: `clap` subcommands (`encode`, `worker`, `workers`, `pair`, `clean`, `init`), legacy `--slots`/`--encoder-params`/`nodes.toml` detection (`exit 2`), `LoggingGuard` lifetime retention, `Ctrl+C`/`SIGTERM` -> `CancellationToken`, complete exit code mapping (`0`, `1`, `2`, `3`, `4`, `5`, `130`).
*   `config.rs` & `logging.rs`: `#[serde(deny_unknown_fields)]` `config.toml` and `peers.toml` (`0600`), config precedence (`--config` > `./config.toml` > XDG > defaults), `LoggingGuard`.
*   `progress.rs`: `indicatif` TTY dashboard + `--progress=plain|json`.
*   `commands/*.rs`: Subcommand wiring (including stdin/prompt/`--token-file` pairing and lock-aware `clean`).
*   End-to-end binary tests in `crates/cli/tests/e2e_cli.rs` exercising CUJs 1–5, legacy migration failures (`exit 2`), and non-empty log file verification.

#### 9. `config.toml`, `Dockerfile`, and `README.md` (Modify)
*   `config.toml`: Complete typed v1 example matching `#[serde(deny_unknown_fields)]`.
*   `Dockerfile`: `rust:1.95-alpine3.21` builder with `cmake`, `musl-dev`, `build-base`, `pkgconf` compiling `cargo build --release --bin ferris-swarm --locked`; matching Alpine FFmpeg runtime with `ca-certificates`, `EXPOSE 8443`, `ENTRYPOINT ["ferris-swarm"]`, `CMD ["worker", "--config", "/app/config.toml"]`.
*   `README.md`: Single-binary usage, default local encoding, single-command LAN pairing, WAN reverse-proxy setup (`proxy_buffering off; proxy_request_buffering off;`), and breaking-change migration notes.

### Verification Plan

*   **Compilation/Build:**
    *   `cargo check --workspace --all-targets`
    *   `cargo build --release --bin ferris-swarm`
*   **Static Analysis & Linting:**
    *   `cargo fmt --all -- --check`
    *   `cargo clippy --workspace --all-targets -- -D warnings`
    *   `cargo tree -d` (confirm no duplicate `hyper`/`http` versions) and `cargo tree -i tonic`, `cargo tree -i prost`, `cargo tree -i mdns` (confirm none remain in the graph)
*   **Unit & Integration Tests:**
    *   `cargo test --workspace` (requires `ffmpeg` with `libx264` or `libsvtav1` and `ffprobe` in `PATH`)
*   **E2E/Acceptance Checks (CUJ 1–5):**
    *   Zero orphaned `ffmpeg` child processes and zero leftover directories in `<temp_dir>/leases/<worker_id>/` after normal completion, `SIGINT`, and dropped HTTP/2 streams.
    *   Output video frame count (`ffprobe -count_frames`), pixel format, colorimetry, and audio stream count match source input exactly across CFR, VFR, video-only, and HDR10 fixtures, with container duration within one frame duration.
    *   `GET /healthz` returns `200 OK` (or `503` when unhealthy); `GET /v1/capabilities` returns `200 OK` with valid Bearer token and `401 Unauthorized` without it.

--------------------------------------------------------------------------------

<!-- Provenance: Reconciled after 5-stage EGM Goldfish review. -->

*Drafted and reconciled with EGM*
