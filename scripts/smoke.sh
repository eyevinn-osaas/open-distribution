#!/usr/bin/env bash
# End-to-end check on one host: two SRT listeners receive from the service, then the files are
# inspected. Usage: scripts/smoke.sh <out-dir> [command that runs the service ...]
# GRAPHICS=test (default) burns in a half transparent red layer; GRAPHICS=cef loads lower-third.
set -euo pipefail
OUT=$1; shift
[ $# -gt 0 ] || set -- target/debug/open-distribution
mkdir -p "$OUT"; rm -f "$OUT"/*.ts "$OUT"/*.log "$OUT"/*.png
GRAPHICS=${GRAPHICS:-test}
INPUT=${INPUT:-test://}
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done; wait 2>/dev/null || true; }
trap cleanup EXIT

listen() { # port file
  gst-launch-1.0 -q -e srtsrc uri="srt://127.0.0.1:$1?mode=listener" ! filesink location="$2" >"$2.log" 2>&1 &
  PIDS+=($!)
}
listen 19001 "$OUT/out1.ts"
listen 19002 "$OUT/out2.ts"

env INPUT_URL="$INPUT" VIDEO_BACKEND=${VIDEO_BACKEND:-cpu} VIDEO_FORMAT=1280x720@25 \
  OUTPUT1_URL=srt://127.0.0.1:19001 OUTPUT2_URL=srt://127.0.0.1:19002 OUTPUT2_SIZE=640x360 OUTPUT2_BITRATE_KBPS=1000 \
  GRAPHICS_SOURCE="$GRAPHICS" CONTROL_API_TOKEN=smoke-token HTTP_PORT=18080 RENDERER_PORT=18090 \
  "$@" >"$OUT/service.log" 2>&1 &
PIDS+=($!); SERVICE=$!

for _ in $(seq 60); do curl -fsS -o /dev/null http://127.0.0.1:18080/ready 2>/dev/null && break; sleep 0.5; done
curl -fsS http://127.0.0.1:18080/ready >/dev/null
auth=(-H "Authorization: Bearer smoke-token")
test "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18080/status)" = 401
if [ "$GRAPHICS" = cef ]; then
  curl -fsS "${auth[@]}" -H 'Content-Type: application/json' -o /dev/null \
    -d '{"template":"test-l3","data":{}}' http://127.0.0.1:18080/graphics/load
fi
sleep "${DURATION:-12}"
curl -fsS "${auth[@]}" http://127.0.0.1:18080/status >"$OUT/status.json"
# Monitor: the page is open, its data and stills need the token. Stills are made once asked for.
monitor=http://127.0.0.1:18080/monitor
curl -fsS -o /dev/null "$monitor"
curl -fsS -H 'X-Control-Token: smoke-token' -o /dev/null "$monitor/data"
test "$(curl -s -o /dev/null -w '%{http_code}' "$monitor/data")" = 401
test "$(curl -s -o /dev/null -w '%{http_code}' "$monitor/thumbnail/program")" = 401
for name in input program; do
  curl -fsS "${auth[@]}" -o /dev/null "$monitor/thumbnail/$name"
done
sleep 3
for name in input program; do
  curl -fsS "${auth[@]}" -o "$OUT/thumbnail-$name.h264" "$monitor/thumbnail/$name"
  test -s "$OUT/thumbnail-$name.h264"
done
curl -fsS "${auth[@]}" "$monitor/data" >"$OUT/monitor.json"
grep -q '"frameAgeMs":[0-9]' "$OUT/monitor.json"
if [ -r /sys/fs/cgroup/cpu.stat ]; then
  grep -q '"memoryBytes":[0-9]' "$OUT/monitor.json"
fi
ps -o pid,%cpu,rss,command -p "$SERVICE" >"$OUT/cpu.txt" || true
