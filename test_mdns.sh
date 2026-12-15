#!/usr/bin/env bash
# End-to-end discovery with two Linux network namespaces on an isolated link.
set -euo pipefail
cd "$(dirname "$0")"

if [[ ${1:-} != --isolated ]]; then
    for tool in cargo ffmpeg ffprobe python3 ip nsenter unshare; do
        if ! command -v "$tool" >/dev/null; then
            echo "This virtual LAN test needs $tool on PATH." >&2
            exit 1
        fi
    done
    if ! unshare --user --map-root-user --net true; then
        echo "This test needs Linux with unprivileged user and network namespaces enabled." >&2
        exit 77
    fi
    cargo build --release --locked --bin ferris-swarm
    bin="$(cd "${CARGO_TARGET_DIR:-target}/release" && pwd)/ferris-swarm"
    scratch="$(mktemp -d "${TMPDIR:-/tmp}/ferris-lan.XXXXXXXX")"
    trap 'rm -rf -- "$scratch"' EXIT
    env -i PATH="$PATH" unshare --user --map-root-user --net --mount --pid --fork --mount-proc \
        bash "$PWD/test_mdns.sh" --isolated "$bin" "$(cd "$scratch" && pwd)"
    exit 0
fi

# Never configure a link in the caller's namespace.
if [[ $$ != 1 || $EUID != 0 || $(ip -o link show | wc -l) != 1 || ! -e /proc/self/ns/net ]]; then
    echo "Start the test with ./test_mdns.sh" >&2
    exit 1
fi
bin=$2
root=$3
umask 077
cd "$root"
mkdir worker client
worker_pid=
network_pid=
stop_worker() {
    if [[ -n $worker_pid ]]; then
        kill -TERM "$worker_pid" 2>/dev/null || true
        wait "$worker_pid" 2>/dev/null || true
        worker_pid=
    fi
}
cleanup() {
    stop_worker
    if [[ -n $network_pid ]]; then
        kill -TERM "$network_pid" 2>/dev/null || true
        wait "$network_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM
wait_for_file() {
    for ((i=0; i<450; i++)); do
        [[ -s $1 ]] && return 0
        kill -0 "$2" 2>/dev/null || break
        sleep 0.1
    done
    echo "Failed waiting for $3 to start." >&2
    exit 1
}

unshare --net sh -c 'echo ready > network.ready; exec sleep 300' &
network_pid=$!
wait_for_file network.ready "$network_pid" "client network"
client_ns=(nsenter --target "$network_pid" --net --)
ip link add fsworker type veth peer name fsclient
ip link set fsclient netns "$network_pid"
ip link set lo up
ip addr add 192.0.2.10/24 dev fsworker
ip link set fsworker up
ip route add default dev fsworker
"${client_ns[@]}" ip link set lo up
"${client_ns[@]}" ip addr add 192.0.2.20/24 dev fsclient
"${client_ns[@]}" ip link set fsclient up
"${client_ns[@]}" ip route add default dev fsclient

start_worker() {
    : > worker.pair
    (cd worker && HOME="$PWD" exec "$bin" worker --bind "0.0.0.0:$1" --cpu-slots 1) \
        >worker.pair 2>worker.log &
    worker_pid=$!
    wait_for_file worker.pair "$worker_pid" "worker"
}
client_cli() {
    (cd client && HOME="$PWD" "${client_ns[@]}" "$bin" "$@")
}
expect_unpaired() {
    local code
    for attempt in 1 2; do
        code=0
        client_cli workers --codec x264 --local off >status.log 2>&1 || code=$?
        if [[ $code == 3 ]] && grep -q unpaired status.log; then return 0; fi
    done
    echo "Expected an unpaired worker with no usable remote slots." >&2
    exit 1
}

start_worker 8843
expect_unpaired
echo "PASS discovery leaves unknown workers unpaired"
client_cli pair <worker.pair > /dev/null
worker_id=$(client_cli workers --saved | awk '$2=="paired" {print $1}')
client_cli workers --local off --codec x264 >status.log
grep -q ready status.log
ffmpeg -nostdin -v error -f lavfi -i testsrc2=size=320x180:rate=24:duration=6 \
    -vf "negate=enable='gte(mod(t,4),2)'" -g 48 -c:v libx264 -preset ultrafast client/input.mkv
client_cli encode input.mkv output.mkv --codec x264 --preset 0 --progress json >events.jsonl
python3 - "$worker_id" <<'PY'
import json
import sys
from pathlib import Path

events = [json.loads(line) for line in Path('events.jsonl').read_text().splitlines()]
workers = {e['worker_id'] for e in events if e['event'] == 'chunk_dispatched'}
if workers != {sys.argv[1]} or events[-1]['event'] != 'job_completed':
    raise SystemExit('Expected the paired worker to finish every chunk in auto mode.')
PY
frames=$(ffprobe -v error -select_streams V:0 -count_frames -show_entries stream=nb_read_frames \
    -of csv=p=0 client/output.mkv)
[[ $frames == 144 ]]
echo "PASS auto mode selected the paired worker and produced all 144 frames"

stop_worker
start_worker 8844
code=0
client_cli workers --local off --codec x264 --no-mdns >status.log 2>&1 || code=$?
[[ $code == 3 ]]
client_cli workers --local off --codec x264 >status.log
grep -q ready status.log
echo "PASS discovery found the paired worker on a new port"
client_cli unpair "$worker_id" >/dev/null
expect_unpaired
echo "PASS unpair removed this client's access"
