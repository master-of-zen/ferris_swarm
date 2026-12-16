# Ferris Swarm user walkthrough

Open **Ferris Swarm** from the applications menu and [add videos in the browser](../README.md#browser-dashboard). The dashboard checks the settings and available space before uploading, then checks for a readable video stream before creating a job.

In the original CLI walkthrough, a read-only folder cost all seven chunks of one test run. Another job encoded 96 frames before FFmpeg rejected its MP4 subtitles. For CLI use, the first step for a new source is now a preview.

```sh
ferris-swarm encode input.mp4 output.mkv --local only --dry-run
```

Check the selected worker, frame size, cadence, pixel format and codec. Remove `--dry-run` to proceed. The preview reads the input and checks the destination directory. It cannot prove that the entire source will decode or that every stream will mux successfully.

## What a user encounters

| Task | What went wrong | What changed |
| --- | --- | --- |
| Try the software | The demo invoked retired programs. | [The local demo](../demo_zero_config.sh) builds the current CLI, creates a temporary clip and verifies video and audio. |
| Keep a video on this machine | `--local on` also used paired workers. | `--local only` skips peer configuration and discovery. The default remains `auto`. |
| Choose an output | A Matroska file could be named `.mp4`. An existing file could be replaced silently. | The CLI requires `.mkv`. Replacing an unrelated result requires `--overwrite`. Publication checks for files that appeared or changed during encoding. |
| Encode a phone clip | Rotation broke verification, the video could start too early, and timed text could block the final merge. | The preview uses display dimensions. The encoder preserves relative start times and converts MP4 timed text to SubRip. Styling may change. |
| Encode a recording | A transport stream lost 34 of the last 48 frames during seeking. A variable-rate clip lost timestamp detail. | The encoder trims once, preserves varying frame times and uses the original cut boundaries during the merge. |
| Work with multiple streams | Cover art could be treated as video. Extra video tracks were omitted without warning. | The plan warns when more than one video track exists. Only the first is encoded. Cover images are attached separately. |
| Resume or clean up | The listing conflated a completed scan with a finished encode. A preview could accept an incompatible saved job. | `clean` reports recorded chunks, cache size and output state. A real resume checks hashes and reports reuse and repairs. `--fresh` discards progress independently of `--overwrite`. |
| Stop an encode | A blocked scene decoder could ignore Ctrl+C. Large diagnostics could fill a pipe and freeze progress. | The process can be interrupted before the first frame. Diagnostic output is drained while frames are read. |
| Manage workers | Removing a stale pairing required editing a credentials file. | `workers --saved` lists saved entries offline. `unpair WORKER_ID` forgets a pairing on this client. Static entries stay under manual control. |
| Use the browser | The offline prototype could only simulate an upload. | [The dashboard](../README.md#browser-dashboard) streams real files to the local service, runs the scheduler and offers verified results for download. |
| Submit a batch | One missing input blocked later jobs. Duplicate names looked identical, and upload errors could be hidden on narrow screens. | Each ready video can start independently. The picker keeps failed files selected, reports the number added and numbers duplicate names in the queue and downloads. |
| Fix a recording | Unsupported source formats failed after scheduling. Rotated phone videos showed the wrong dimensions. | [Review a saved upload](reference.md#when-a-video-needs-attention) and choose a compatible format without transferring the file again. The queue shows the display dimensions. |
| Compare encoder settings | Switching encoders reset quality and carried incompatible options across codecs. | Each encoder keeps its own draft while the form is open. A stale tab cannot silently overwrite newer edits. |
| Recover interrupted work | A forced exit could hide saved segments and let a settings change discard them. | The dashboard reads committed segments after a restart. Resume verifies them. A change that discards progress requires **Start over**. |
| Retrieve a finished video | A missing result replaced the dashboard with an error response. | The error stays on the job. Restore the original result to retry the download. New jobs check file size and modification time. Older records only have size information. |
| Close the tab or quit | The demo lost its queue on reload. | Closing the tab leaves active encodes running. Quitting pauses them. Reopen the app to resume or download finished jobs. |
| Connect computers | Pairing and starting a worker required a terminal. | [Workers](../MDNS_IMPLEMENTATION.md#connect-from-the-dashboard) supports pairing, local names, discovery, starting and stopping a worker, and forgetting saved connections. |

## Checks to repeat

- Run `./demo_zero_config.sh x264` or substitute another installed codec. The demo checks 72 decoded frames and byte-identical PCM audio.
- Run `cargo test --workspace --locked`. The [CLI tests](../crates/cli/tests/e2e_cli.rs) include changes to the source and destination during encoding, resume mismatches, cancellation, rotated video, covers, subtitles and timestamp comparisons.
- Run `python3 scripts/check_media.py` after the [release build](../README.md#try-it-on-this-computer) to repeat the [local and remote media comparison](reference.md#check-media-on-one-machine). It generates its own clips and starts a temporary worker on loopback.
- Run `./test_mdns.sh` on a Linux host with [namespace support](../MDNS_IMPLEMENTATION.md#test-without-a-second-computer). It exercises two isolated network stacks, pairing, a remote encode, a port change and unpairing.
- Run the [recovery scenarios](reference.md#test-recovery-on-one-machine) to interrupt real transfers and processes. Run `node scripts/check_web_ui.cjs` with Playwright and Chromium for the live dashboard. The test starts two isolated services, checks real local and remote downloads and restores the saved queue.

## Limits of the walkthrough

The local and remote comparison used 13 generated sources. Across 26 outputs it accounted for 6,048 frames, with a maximum difference of 1 ms in relative frame timestamps rounded to milliseconds. All 28 audio track payloads matched after normalizing AAC transport headers. These checks cover timing and stream handling. Lossy video quality still depends on the material, codec and settings.

File-change checks use size and modification time. Keep the source stable and keep originals. A legacy x264 job can require its previous worker if its saved fingerprint predates encoder revision detection. LAN checks used isolated virtual hosts. A physical network, public proxy and running Docker image remain separate deployment checks.
