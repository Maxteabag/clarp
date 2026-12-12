#!/usr/bin/env bash
# Encode only the named capture. Discard audio, timestamps and device metadata.
set -euo pipefail
platform="${1:?Usage: scripts/readme-media/encode.sh desktop|ios RAW_DIRECTORY OUTPUT_DIRECTORY}"
raw=${2:?}
out=${3:?}
case "$platform" in
    desktop) width=1360; previews=(760 640); dither=bayer:bayer_scale=4; stills=(desktop) ;;
    ios) width=720; previews=(320 288); dither=none; stills=(ios chats) ;;
    *) echo 'Expected desktop or ios' >&2; exit 2 ;;
esac
mkdir -p "$out"
temp=$(mktemp -d)
trap 'rm -rf "$temp"' EXIT
encode() {
    ffmpeg -nostdin -hide_banner -loglevel error -xerror -i "$1" \
        -map 0:v:0 -map_metadata -1 -map_chapters -1 -an -sn -dn "${@:2}"
}
scale="scale=$width:-2:flags=lanczos,setsar=1"
still_filter=$scale
video_filter="fps=24,$scale"
if [[ $platform == ios ]]; then
    # Indexed color preserves the text edges and keeps the full-height stills small.
    still_filter="scale=864:-2:flags=lanczos,setsar=1,split[a][b];[a]palettegen=reserve_transparent=0[p];[b][p]paletteuse=dither=none,format=pal8"
    # Simulator records changes only. Keep the native transition and hold
    # the final frame if the display stopped changing before eight seconds.
    video_filter+=",tpad=stop_mode=clone:stop_duration=8,trim=duration=8"
fi
for still in "${stills[@]}"; do
    encode "$raw/$still.png" -vf "$still_filter" -frames:v 1 -compression_level 9 "$temp/$still.png"
done
encode "$raw/$platform.mov" -vf "$video_filter" -c:v libx264 -preset slow -crf 21 \
    -pix_fmt yuv420p -movflags +faststart "$temp/$platform.mp4"
# A take with more animation can need a smaller GIF. Keep the MP4 at full size.
for preview in "${previews[@]}"; do
    encode "$temp/$platform.mp4" -y -vf "fps=8,scale=$preview:-2:flags=lanczos,split[a][b];[a]palettegen=max_colors=128:stats_mode=diff[p];[b][p]paletteuse=dither=$dither:diff_mode=rectangle" \
        -loop 0 "$temp/$platform.gif"
    if (( $(stat -c %s "$temp/$platform.gif") < 500000 )); then break; fi
done
# Reject frozen or truncated takes, even if ffmpeg produced a valid container.
python3 - "$temp/$platform.mp4" <<'PYTHON'
import subprocess
import sys

samples = subprocess.check_output([
    "ffmpeg", "-v", "error", "-xerror", "-i", sys.argv[1], "-vf", "fps=2,scale=96:96",
    "-pix_fmt", "gray", "-f", "rawvideo", "-"
])
size = 96 * 96
if not 6 * size <= len(samples) <= 30 * size:
    raise SystemExit("Expected a 3–15 second walkthrough")
if sum(abs(a - b) > 12 for a, b in zip(samples[:size], samples[-size:])) < size * 0.035:
    raise SystemExit("The first and last scenes are too similar")
PYTHON
for file in "$temp"/*; do
    limit=500000
    if [[ $file == *.mp4 ]]; then limit=2000000; fi
    bytes=$(stat -c %s "$file")
    (( bytes > 0 && bytes < limit )) || { echo "$(basename "$file") is $bytes bytes, limit $limit" >&2; exit 1; }
    ffprobe -v error -show_entries stream=codec_name,width,height,duration,nb_frames -of csv "$file"
done
install -m 644 "$temp"/* "$out/"
