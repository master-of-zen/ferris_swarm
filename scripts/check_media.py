"""Compare generated media with local and paired-worker encodes (Python 3.11+, Unix)."""

import asyncio
import json
import signal
import subprocess
import tempfile
from pathlib import Path

from check_recovery import BIN, HOST, cli, media


def fixtures(root):
    # Reverse the colors every two seconds to exercise scene splitting and reassembly.
    flip = "negate=enable='gte(mod(t,4),2)'"
    avc = ("-g", "48", "-c:v", "libx264", "-c:a", "aac")
    hevc = ("-c:v", "libx265", "-preset", "ultrafast", "-c:a", "aac")
    variable = ("-fps_mode", "vfr", "-enc_time_base:v", "1:1000")

    def clip(name, *args, filters=flip):
        path = root / name
        media(
            "-f", "lavfi", "-i", f"testsrc2=size=320x180:rate={rate}:duration={seconds}",
            "-f", "lavfi", "-i", f"sine=frequency=310:duration={seconds}",
            *args, "-vf", filters, path,
        )
        return path

    rate, seconds = "24000/1001", 14
    mp4 = clip("b-frames.mp4", *avc)
    yield mp4
    yield clip("10bit.mkv", *avc, filters=flip + ",format=yuv420p10le")
    yield clip("variable.mkv", *avc, *variable,
               filters=flip + ",settb=1/1000,setpts='PTS+if(eq(mod(N,7),0),8,0)'")
    yield clip("offset.ts", *avc)
    delayed = root / "delayed.mkv"
    media("-itsoffset", "0.5", "-i", mp4, "-i", mp4, "-map", "0:v", "-map", "1:a",
          "-c", "copy", delayed)
    yield delayed
    yield clip("open-gop.mkv", *hevc, "-x265-params", "log-level=error:pools=2:keyint=48:open-gop=1")

    rate, seconds = "24", 6
    yield clip("vp9.webm", "-c:v", "libvpx-vp9", "-g", "48", "-threads", "2",
               "-deadline", "realtime", "-cpu-used", "8", "-c:a", "libopus")
    yield clip("prores.mov", "-c:v", "prores_ks", "-threads", "2", "-c:a", "pcm_s16le",
               filters=flip + ",format=yuv422p10le")
    yield clip("hdr.mkv", *hevc, "-x265-params", "log-level=error:pools=2:keyint=48:"
               "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:hdr10=1:max-cll=1000,400",
               filters=flip + ",format=yuv420p10le")
    yield clip("pause.mkv", *avc, *variable,
               filters=flip + ",settb=1/1000,setpts='PTS+if(gte(N,64),200,0)'")
    yield clip("av1.webm", "-c:v", "libsvtav1", "-preset", "12", "-g", "48",
               "-svtav1-params", "lp=2", "-c:a", "libopus")
    yield clip("mpeg2.ts", "-c:v", "mpeg2video", "-g", "24", "-bf", "2", "-c:a", "mp2")
    yield clip("languages.mkv", "-f", "lavfi", "-i", "sine=frequency=570:duration=6",
               "-map", "0:v:0", "-map", "1:a:0", "-map", "2:a:0", *avc,
               "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=ukr",
               "-metadata:s:a:1", "title=Ukrainian", "-disposition:a:0", "0",
               "-disposition:a:1", "default")


def measure(path):
    info = json.loads(subprocess.check_output(
        ["ffprobe", "-v", "error", "-show_packets", "-show_streams", "-of", "json", path],
        timeout=30,
    ))

    def timestamps(stream):
        return sorted(round(float(p["pts_time"]) * 1000) for p in info["packets"]
                      if p["stream_index"] == stream["index"] and "pts_time" in p)

    video, = (s for s in info["streams"] if s["codec_type"] == "video")
    fields = ("width", "height", "pix_fmt", "color_primaries", "color_transfer", "color_space")
    picture = tuple(video.get(key) for key in fields)
    times = timestamps(video)
    pixels = media("-i", path, "-map", "0:V:0", "-vf", "scale=16:9:flags=area,format=gray",
                   "-fps_mode", "passthrough", "-f", "rawvideo", "-")
    assert times and len(pixels) == len(times) * 144, f"{path.name} decoded frame count"
    audio = [s for s in info["streams"] if s["codec_type"] == "audio"]
    tracks = []
    for i, stream in enumerate(audio):
        codec = stream["codec_name"]
        # Compare AAC payloads without the transport-specific ADTS headers.
        filters = ("-bsf:a", "aac_adtstoasc") if codec == "aac" else ()
        data = media("-i", path, "-map", f"0:a:{i}", "-c", "copy", *filters, "-f", "data", "-")
        assert data, f"{path.name} empty audio track {i}"
        tags = stream.get("tags", {})
        selection = (tags.get("language"), tags.get("title"), stream["disposition"]["default"])
        tracks.append((timestamps(stream)[0] - times[0], codec, data, selection if len(audio) > 1 else None))
    assert tracks, f"{path.name} missing audio"
    return picture, times, pixels, tracks


def verify(source, output):
    picture, times, pixels, tracks = source
    result, pts, decoded, audio = measure(output)
    assert result == picture, f"{output.name} dimensions, pixel format or color tags changed"
    assert len(pts) == len(times), f"{output.name} frame count changed"
    delta = max(abs((a - times[0]) - (b - pts[0])) for a, b in zip(times, pts))
    assert delta <= 1, f"{output.name} frame time shifted by {delta} ms"
    for start in range(0, len(pixels), 144):
        pairs = zip(pixels[start:start + 144], decoded[start:start + 144])
        assert sum(abs(a - b) for a, b in pairs) < 10 * 144, f"{output.name} frame {start // 144}"
    assert len(tracks) == len(audio), f"{output.name} audio track count changed"
    for i, (before, after) in enumerate(zip(tracks, audio)):
        assert abs(before[0] - after[0]) <= 1, f"{output.name} track {i} start time shifted"
        assert before[1:] == after[1:], f"{output.name} track {i} audio or metadata changed"
    return len(pts), len(audio), delta


async def compare(root):
    client = root / "client"
    outputs = frames = tracks = max_delta = 0
    async with cli(root / "worker", "worker", "--bind", f"{HOST}:0", "--cpu-slots", "2") as worker:
        async with asyncio.timeout(90):
            uri = await worker.stdout.readline()
            assert uri, "worker startup failed"
            async with cli(client, "pair") as pair:
                await pair.communicate(uri)
                assert pair.returncode == 0, "pairing failed"
        for path in fixtures(root):
            original = measure(path)
            for mode in ("only", "off"):
                output = root / f"{path.name}.{mode}.mkv"
                async with asyncio.timeout(180), cli(
                    client, "encode", path, output, "--local", mode, "--codec", "x264",
                    "--preset", "0", "--progress", "json",
                ) as proc:
                    await proc.communicate()
                    assert proc.returncode == 0, f"{output.name} encode failed (exit {proc.returncode})"
                count, audio, delta = verify(original, output)
                outputs += 1
                frames += count
                tracks += audio
                max_delta = max(max_delta, delta)
            print(f"PASS {path.name} locally and on a paired worker", flush=True)
    print(f"Verified {outputs} outputs, {frames} frames, {tracks} audio tracks, "
          f"maximum relative frame timestamp difference {max_delta} ms")


async def main():
    if not __debug__ or not BIN.is_file():
        raise SystemExit("Build the release binary first and run Python with assertions enabled")
    asyncio.get_running_loop().add_signal_handler(signal.SIGTERM, asyncio.current_task().cancel)
    with tempfile.TemporaryDirectory() as directory:
        await compare(Path(directory).resolve())


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except asyncio.CancelledError:
        raise SystemExit(128 + signal.SIGTERM) from None
    except KeyboardInterrupt:
        raise SystemExit(128 + signal.SIGINT) from None
