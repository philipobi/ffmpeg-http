#!/bin/sh
# Build the ffmpeg-http container image.
#
# With Apple `container`, passes --dns 1.1.1.1 to the builder: the builder
# VM's stub resolver (192.168.64.1) refuses DNS queries, so cargo cannot
# reach index.crates.io during the image build. Override with e.g.
# `DNS=8.8.8.8 ./build-container.sh` to use a different resolver.
#
# With Docker, builds plainly (no DNS workaround needed there).
set -eu
cd "$(dirname "$0")"

tag="${1:-ffmpeg-http:local}"

if command -v container >/dev/null 2>&1; then
    exec container build --dns "${DNS:-1.1.1.1}" -t "$tag" .
elif command -v docker >/dev/null 2>&1; then
    exec docker build -t "$tag" .
else
    echo "error: neither \`container\` nor \`docker\` found on PATH" >&2
    exit 1
fi
