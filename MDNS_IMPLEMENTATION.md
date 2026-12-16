# Finding workers on a LAN

Ferris Swarm clients discover workers directly. The current workspace uses one `ferris-swarm` binary on both computers. The former constellation server and its registration API are retired.

## Connect from the dashboard

1. Open **Ferris Swarm** on both computers. On the computer offering CPU time, go to **Workers → Start worker**. Choose the slot limit and port. Enable **Allow other computers to connect** on a trusted network. Leaving it unchecked binds the worker to loopback for testing.
2. Select **Start worker**, then **Copy pairing code**. If your browser blocks clipboard access, select **Show private code** and copy the highlighted text. Transfer it to the client through a trusted channel. Anyone with the code can authenticate to that worker.
3. On the client, open **Workers**. Select **Pair** beside a discovered machine or **Pair worker** to enter the code directly. If needed, set **Endpoint override** to the reachable HTTPS address. Choose **Pair worker** to verify the identity and certificate before saving the connection.
4. Check the worker's free slots and encoder versions. The pencil button gives the worker a name on this client. When adding videos, select **Paired workers only** or another remote policy under **Encode on**. Check specific workers to limit the pool.
5. **Stop worker** stops the service on the host. **Forget** removes the client's saved connection. The worker's credentials remain valid on other paired clients. Statically configured workers are managed in the peers file.

The dashboard itself always stays on the local computer. Only the authenticated worker service listens on the network. When network access is enabled it binds to all IPv4 interfaces. Check the host firewall before offering slots. Keep the worker app running until the remote jobs finish.

## Pair a second computer from the CLI

1. Run `ferris-swarm worker` in a private terminal on the computer that will encode video. Keep its pairing information private.
2. Run `ferris-swarm workers` on the client. A worker that has announced itself can appear as **unpaired**.
3. Run `ferris-swarm pair` and paste the worker's pairing information into the hidden prompt. If the advertised address is unreachable, use `pair --endpoint https://host:8443` with the reachable host.
4. Check `ferris-swarm workers --codec x264 --local off`. Choose a codec installed on the worker. A ready worker shows its encoder build, available slots and thread budget.
5. Run `ferris-swarm encode input.mp4 output.mkv --codec x264 --local off --dry-run`. Remove `--dry-run` to encode.

See the [worker setup guide](docs/reference.md#add-a-worker) for selection policies, manual endpoints and credentials.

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
