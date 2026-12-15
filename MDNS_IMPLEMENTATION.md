# Finding workers on a LAN

Ferris Swarm clients discover workers directly. The current workspace uses one `ferris-swarm` binary on both computers. The former constellation server and its registration API are retired.

## Pair a second computer

1. Run `ferris-swarm worker` in a private terminal on the computer that will encode video. Keep its pairing information private.
2. Run `ferris-swarm workers` on the client. A worker that has announced itself can appear as **unpaired**.
3. Run `ferris-swarm pair` and paste the worker's pairing information into the hidden prompt. If the advertised address is unreachable, use `pair --endpoint https://host:8443` with the reachable host.
4. Check `ferris-swarm workers --codec x264 --local off`. Choose a codec installed on the worker. A ready worker shows its encoder build, available slots and thread budget.
5. Run `ferris-swarm encode input.mp4 output.mkv --codec x264 --local off --dry-run`. Remove `--dry-run` to encode.

See the [worker setup guide](README.md#add-a-worker) for selection policies, manual endpoints and credentials.

## What discovery changes

Workers advertise the service `_ferris-swarm._tcp.local.` with a worker ID, protocol version and available codecs. No pairing credential is advertised. Clients browse for up to 1.5 seconds and then check actual capacity and encoder compatibility with the worker.

- An unknown announcement can appear in diagnostics. The client sends video only to configured or paired workers.
- A pinned pairing can use a newly advertised address or port for the current run. Its saved certificate fingerprint and credentials stay in effect. The saved endpoint on disk stays unchanged.
- Static entries keep their configured endpoints. Explicit `--peer` selections skip discovery.
- `--no-mdns` disables discovery or advertising for that command. Configured workers are still usable. `--local only` skips remote workers entirely.

## Troubleshooting

| Observation | Next check |
| --- | --- |
| No LAN listing | Check both machines are on the same multicast-capable network, and that discovery is enabled on each. Use a reachable endpoint directly on routed networks. |
| Worker appears as unpaired | Run `pair` on the client. Check the saved ID with `workers --saved`. |
| Worker is found only with discovery enabled | Check the saved host and port. Pair again to save the current endpoint for use without discovery. |
| Worker is busy | Check the free slots reported by `workers`. Running encodes retry when capacity becomes available. |
| Worker is excluded | Compare the requested codec, pixel format and encoder builds. A resumed job also requires its saved compatibility fingerprint. |
| Old pairing is no longer wanted | Use `unpair WORKER_ID` to forget it on this client. The worker's own credentials remain valid. |

## Test without a second computer

On Linux, run `./test_mdns.sh` from the checkout. `./test_discovery.sh` runs the same test. It needs Bash, the [build prerequisites](README.md#try-it-on-this-computer), libx264, Python 3, iproute2 and util-linux with unprivileged user and network namespaces enabled.

The test builds the release binary, creates two isolated network namespaces and joins them with a virtual Ethernet pair. It checks discovery before pairing, a remote encode in automatic mode, a worker port change with and without discovery, and unpairing. All video, logs and pairing data live in a temporary directory. The virtual link is separate from the host LAN.

The implementation is in [discovery.rs](crates/transport/src/discovery.rs). The [CLI worker selection code](crates/cli/src/commands/workers.rs) decides when to use it.
