"""Exercise release CLI recovery with real worker processes on loopback (Python 3.11+, Unix)."""

import argparse
import asyncio
import base64
import hashlib
import json
import os
import signal
import subprocess
import tempfile
from contextlib import AsyncExitStack, asynccontextmanager
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "release/ferris-swarm"
HOST = "127.0.0.1"
PIPE = asyncio.subprocess.PIPE
SECONDS = 16
CASES = ("crash", "upload", "download", "outage", "client", "stall")


def media(*args):
    return subprocess.check_output(
        ["ffmpeg", "-nostdin", "-v", "error", "-xerror", *args], timeout=90
    )


def fixture(source):
    media(
        "-f", "lavfi", "-i", f"testsrc2=size=640x360:rate=24:duration={SECONDS}",
        "-f", "lavfi", "-i", f"sine=frequency=440:duration={SECONDS}",
        "-vf", "negate=enable='gte(mod(t,4),2)'",
        "-c:v", "libx264", "-preset", "veryfast", "-g", "48", "-bf", "0",
        "-c:a", "aac", source,
    )


def verify(source, output):
    def decode(path):
        audio = media("-i", path, "-map", "0:a", "-c", "copy", "-f", "data", "-")
        frames = media(
            "-i", path, "-vf", "scale=16:9:flags=area,format=gray",
            "-fps_mode", "passthrough", "-f", "rawvideo", "-",
        )
        assert audio and len(frames) == SECONDS * 24 * 144
        duration = subprocess.check_output(
            ["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", path],
            timeout=30,
        )
        return audio, frames, float(duration)

    audio, frames, duration = decode(source)
    sound, pixels, length = decode(output)
    assert sound == audio, "AAC packets changed"
    assert abs(duration - length) <= 1 / 24, "duration changed by more than a frame"
    for start in range(0, len(frames), 144):
        pairs = zip(frames[start:start + 144], pixels[start:start + 144])
        assert sum(abs(a - b) for a, b in pairs) < 10 * 144, f"frame {start // 144}"


async def kill_group(proc):
    # Only children started with start_new_session=True have their own group.
    if proc.returncode is None:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        await proc.wait()


@asynccontextmanager
async def cli(home, *args):
    home.mkdir(exist_ok=True)
    env = dict(
        os.environ, HOME=str(home), XDG_CONFIG_HOME=str(home / "cfg"),
        XDG_CACHE_HOME=str(home / "cache"), NO_PROXY=HOST, no_proxy=HOST,
    )
    env.pop("FERRIS_SWARM_TOKEN", None)
    proc = await asyncio.create_subprocess_exec(
        BIN, *args, "--no-mdns", cwd=home, env=env, start_new_session=True,
        stdin=PIPE, stdout=PIPE, stderr=asyncio.subprocess.DEVNULL,
    )
    try:
        yield proc
    finally:
        await kill_group(proc)


class Relay:
    """Forward encrypted traffic unchanged. Delay a busy peer or cut a single stream."""

    def __init__(self, port):
        self.port = port
        self.gate = asyncio.Event()
        self.gate.set()
        self.cut = None
        self.forwarded = 0
        self.dropped = False

    async def copy(self, reader, writer, direction):
        while data := await reader.read(16384):
            await self.gate.wait()
            if self.cut == direction:
                # Let part of the upload or response through before disconnecting.
                if self.forwarded >= 24 * 1024:
                    self.cut = None
                    self.dropped = True
                    return
                self.forwarded += len(data)
            writer.write(data)
            await writer.drain()

    async def connect(self, reader, writer):
        try:
            upstream, peer = await asyncio.open_connection(HOST, self.port)
        except OSError:
            writer.close()
            return
        tasks = [
            asyncio.create_task(self.copy(reader, peer, "upload")),
            asyncio.create_task(self.copy(upstream, writer, "download")),
        ]
        try:
            await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        finally:
            for task in tasks:
                task.cancel()
            writer.close()
            peer.close()
            await asyncio.gather(*tasks, return_exceptions=True)


async def worker(stack, home, client):
    proc = await stack.enter_async_context(
        cli(home, "worker", "--bind", f"{HOST}:0", "--cpu-slots", "1",
            "--temp-dir", home / "scratch", "--state-dir", home / "state")
    )
    uri = await proc.stdout.readline()
    assert uri.startswith(b"fswarm://v1/"), "worker startup failed"
    token = json.loads(base64.urlsafe_b64decode(uri.strip().split(b"/")[-1] + b"==="))
    relay = Relay(int(token["endpoint_hint"].rsplit(":", 1)[1]))
    server = await asyncio.start_server(relay.connect, HOST, 0)
    await stack.enter_async_context(server)
    stack.callback(relay.gate.set)
    endpoint = f"https://{HOST}:{server.sockets[0].getsockname()[1]}"
    async with cli(client, "pair", "--endpoint", endpoint) as pair:
        await pair.communicate(uri)
        assert pair.returncode == 0, "pairing failed"
    return token["worker_id"], proc, relay


def snapshot(job, index):
    path = job / "chunks" / f"{index}.mkv"
    return hashlib.sha256(path.read_bytes()).hexdigest(), path.stat().st_mtime_ns


def committed(job):
    manifest = json.loads((job / "manifest.json").read_text())
    files = {}
    for chunk in manifest["chunks"]:
        if digest := chunk["output_sha256"]:
            index = chunk["plan"]["chunk_id"]
            files[index] = snapshot(job, index)
            assert files[index][0] == digest
    assert not any((job / "attempts").iterdir())
    assert not (job / "chunks/commits.jsonl").exists()
    return files


async def scenario(root, source, case, codec):
    client = root / "client"
    output = client / "out.mkv"
    args = (
        "encode", source, output, "--codec", codec, "--local", "off",
        "--progress=json", "--work-dir", client / "jobs",
    )
    done, failed, saved = set(), [], {}
    injected = None
    restart = case in ("client", "outage")
    async with AsyncExitStack() as stack:
        target, proc, relay = await worker(stack, root / "first", client)
        if case == "crash":
            survivor, _, slow = await worker(stack, root / "second", client)
        for attempt in range(2 if restart else 1):
            async with cli(client, *args) as encoder:
                async for line in encoder.stdout:
                    event = json.loads(line)
                    name = event["event"]
                    index = event.get("chunk_id")
                    if name == "chunk_completed":
                        assert index not in done, "duplicate completion"
                        done.add(index)
                        if case == "crash" and index == injected:
                            assert event["worker_id"] == survivor, "wrong worker recovered the chunk"
                        if case == "client" and injected is None:
                            injected = index
                            await kill_group(encoder)
                            break
                    if name == "chunk_failed":
                        assert event["will_retry"]
                        failed.append(index)
                        relay.gate.set()
                    if name == "chunk_dispatched":
                        assert index not in done, "rescheduled committed chunk"
                    if injected is not None or not done or event.get("worker_id") != target:
                        continue
                    if case in ("crash", "outage") and name == "chunk_progress":
                        if case == "crash":
                            slow.gate.clear()
                            asyncio.get_running_loop().call_later(3, slow.gate.set)
                        await kill_group(proc)
                        injected = index
                    elif case in ("upload", "download") and name == "chunk_dispatched":
                        relay.cut = case
                        injected = index
                    elif case == "stall" and name == "chunk_progress":
                        relay.gate.clear()
                        injected = index
                code = await encoder.wait()
            job, = (client / "jobs").iterdir()
            print(f"{case}: exit={code}, completed={len(done)}, failed chunks={failed}", flush=True)
            assert injected is not None
            assert failed == ([] if case == "client" else [injected])
            if case == "client" and attempt == 0:
                assert code == -signal.SIGKILL and not output.exists()
                saved = {i: snapshot(job, i) for i in done}
                continue
            files = committed(job)
            assert set(files) == done
            if case == "outage" and attempt == 0:
                assert code == 1 and not output.exists() and done
                saved = files
                restarted, _, _ = await worker(stack, root / "first", client)
                assert restarted == target
                continue
            assert code == 0 and event["event"] == "job_completed"
            assert event["total_chunks"] == SECONDS // 2
            assert done == set(range(event["total_chunks"]))
            assert event["total_frames"] == SECONDS * 24
            assert saved.items() <= files.items(), "saved chunks changed during recovery"
            if case in ("upload", "download"):
                assert relay.dropped
            verify(source, output)
            for home in ("first", "second"):
                if home == "first" and case == "crash":
                    continue  # The crashed process sweeps its scratch space at next startup.
                leases = root / home / "scratch/leases"
                assert not any(path.is_dir() for path in leases.glob("*/*")), "leaked lease"


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--codec", choices=("x264", "x265", "svt-av1", "aom-av1"), default="x264")
    parser.add_argument("--timeout", type=int, default=180, help="Seconds allowed per case (default 180)")
    parser.add_argument("cases", nargs="*", metavar="CASE", help=", ".join(CASES))
    args = parser.parse_args()
    if not set(args.cases).issubset(CASES):
        parser.error("choose from " + ", ".join(CASES))
    if args.timeout < 1:
        parser.error("--timeout must be a positive number of seconds")
    if not __debug__:
        parser.error("assertions must be enabled")
    if not BIN.exists():
        raise SystemExit("Build ferris-swarm with cargo build --release --locked first")
    # Each test worker runs in a separate session. Unwind the exit stack
    # on termination so a stopped test cannot leave a worker listening.
    asyncio.get_running_loop().add_signal_handler(signal.SIGTERM, asyncio.current_task().cancel)
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        source = root / "input.mkv"
        fixture(source)
        for case in args.cases or CASES:
            with tempfile.TemporaryDirectory(dir=root) as workspace:
                async with asyncio.timeout(args.timeout):
                    await scenario(Path(workspace), source, case, args.codec)
            print(f"PASS {args.codec} {case}", flush=True)


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except asyncio.CancelledError:
        raise SystemExit(128 + signal.SIGTERM) from None
    except KeyboardInterrupt:
        raise SystemExit(128 + signal.SIGINT) from None
