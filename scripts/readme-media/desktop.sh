#!/usr/bin/env bash
# Use the exact desktop release for this checkout. No compiler or user profile.
set -euo pipefail
out="${1:?Usage: scripts/readme-media/desktop.sh RAW_DIRECTORY [DESKTOP_COMMIT]}"
sha=${2:-$(git log -1 --format=%H -- desktop-rs)}
[[ $sha =~ ^[0-9a-f]{40}$ ]]
asset="clarp-slint-$sha-x86_64-linux.gz"
temp=$(mktemp -d)
trap 'rm -rf "$temp"' EXIT
echo "Desktop source $sha"
for file in "$asset" "$asset.sha256"; do
    curl -fsSL --retry 3 -o "$temp/$file" "https://github.com/Maxteabag/pod/releases/download/desktop-builds/$file"
done
grep -Fx "$(sha256sum < "$temp/$asset" | cut -d" " -f1)  $asset" "$temp/$asset.sha256"
gzip -dc "$temp/$asset" > "$temp/desktop"
chmod +x "$temp/desktop"
python3 scripts/readme-media/desktop.py "$temp/desktop" "$out"
