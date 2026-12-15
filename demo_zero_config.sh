#!/usr/bin/env bash
# A first encode in an isolated temporary home. No peers or personal media needed.
set -euo pipefail

cd "$(dirname "$0")"
codec=${1:-svt-av1}
case "$codec" in
    svt-av1|aom-av1) expected=av1 ;;
    x265) expected=hevc ;;
    x264) expected=h264 ;;
    *) echo "Usage: $0 [svt-av1|aom-av1|x265|x264]" >&2; exit 2 ;;
esac
for tool in cargo ffmpeg ffprobe; do
    if ! command -v "$tool" >/dev/null; then
        echo "Install $tool and add it to PATH to run this demo." >&2
        exit 1
    fi
done

cargo build --release --locked --bin ferris-swarm
bin="$(cd "${CARGO_TARGET_DIR:-target}/release" && pwd)/ferris-swarm"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/ferris-demo.XXXXXXXX")"
scratch="$(cd "$scratch" && pwd)"
trap 'rm -rf -- "$scratch"' EXIT
cd "$scratch"
export HOME="$PWD" XDG_CONFIG_HOME="$PWD/config" XDG_CACHE_HOME="$PWD/cache" TMPDIR="$PWD"
unset FERRIS_SWARM_TOKEN

echo "Creating a three-second test clip with audio in a temporary folder."
ffmpeg -nostdin -v error -f lavfi -i testsrc2=size=320x180:rate=24:duration=3 \
    -f lavfi -i sine=frequency=440:duration=3 -c:v ffv1 -c:a pcm_s16le input.mkv
echo "Encoding on this machine with $codec."
"$bin" encode input.mkv output.mkv --codec "$codec" --local only --progress plain

video="$(ffprobe -v error -select_streams V:0 -count_frames \
    -show_entries stream=codec_name,nb_read_frames -of csv=p=0 output.mkv)"
if [[ "$video" != "$expected,72" ]]; then
    echo "Verification failed. Expected $expected and 72 frames, got $video." >&2
    exit 1
fi
for name in input output; do
    ffmpeg -nostdin -v error -i "$name.mkv" -map 0:a:0 -c copy -f data "$name.pcm"
done
test -s input.pcm && cmp input.pcm output.pcm || { echo "Audio verification failed." >&2; exit 1; }
echo "Verified 72 $expected frames and identical audio."
echo "Saved job in the temporary cache"
"$bin" clean
echo "The demo files will be removed. To encode a file of your own, run"
printf '  %q encode input.mp4 output.mkv --codec %q --local only\n' "$bin" "$codec"
