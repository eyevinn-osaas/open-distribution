#!/usr/bin/env bash
# Verifies that the test-l3 OGraf graphic is burned into a received stream with working alpha:
# the picture (colour bars) shows around it, the box at (100,100 200x100) is opaque red, and the box
# at (400,100) is half transparent red over the same bar as the pixel above it. Needs ffmpeg.
set -euo pipefail
FILE=$1
FRAME=$(mktemp)
ffmpeg -v error -y -ss 8 -i "$FILE" -frames:v 1 -f rawvideo -pix_fmt rgb24 "$FRAME"
pixel() { dd if="$FRAME" bs=1 skip=$((($2 * 1280 + $1) * 3)) count=3 2>/dev/null | od -An -tu1 | xargs; }
fail() { echo "FAIL: $*" >&2; exit 1; }

colours=$(for x in 40 220 400 580 760 940 1120; do pixel "$x" 40; done | sort -u | wc -l)
echo "distinct colours in the picture row: $colours"
[ "$colours" -ge 4 ] || fail "the picture does not show through the graphics layer"

read -r r g b <<<"$(pixel 200 150)"
echo "opaque box: $r $g $b"
[ "$r" -gt 220 ] && [ "$g" -lt 40 ] && [ "$b" -lt 40 ] || fail "no opaque red box"

near() { local d=$(($1 - $2)); [ "${d#-}" -le 30 ]; }
# The bars move, so a fixed column sometimes lands on an edge between two of them, where chroma from
# the neighbour bleeds in. Sample only where the picture is the same colour on both sides.
flat() {
  local r g b r2 g2 b2 x
  read -r r g b <<<"$(pixel "$1" 40)"
  for x in $(($1 - 8)) $(($1 + 8)); do
    read -r r2 g2 b2 <<<"$(pixel "$x" 40)"
    near "$r" "$r2" && near "$g" "$g2" && near "$b" "$b2" || return 1
  done
}

checked=0
for x in 416 440 464 488 512 536 560 584; do
  flat "$x" || continue
  read -r r0 g0 b0 <<<"$(pixel "$x" 40)"
  read -r r g b <<<"$(pixel "$x" 150)"
  echo "half transparent box at x=$x: picture $r0 $g0 $b0, blended $r $g $b"
  near "$r" $(((r0 + 255) / 2)) && near "$g" $((g0 / 2)) && near "$b" $((b0 / 2)) || fail "alpha blend is wrong"
  checked=$((checked + 1))
done
[ "$checked" -ge 3 ] || fail "only $checked columns away from the edges of the bars"
rm -f "$FRAME"
