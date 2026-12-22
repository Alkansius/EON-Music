#!/usr/bin/env bash
# Standalone build script for EON Music (GTK4 + Libadwaita + Rust).
# Builds cleanly natively (if meson/cargo/gtk4-dev are installed) or inside the Alpine 3.25 musl container.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
EON_DE_DIR="${EON_DE_DIR:-$(cd "${ROOT_DIR}/../EON-DE" 2>/dev/null && pwd || true)}"

if [ ! -f /etc/alpine-release ] && [ -x "${EON_DE_DIR}/scripts/build-amberol.sh" ]; then
    exec "${EON_DE_DIR}/scripts/build-amberol.sh" "$@"
fi

BUILD_DIR="${ROOT_DIR}/build"
if [ ! -f "${BUILD_DIR}/build.ninja" ] || [ "${1:-}" = "--reconfigure" ]; then
    meson setup "${BUILD_DIR}" "${ROOT_DIR}" \
        --buildtype=release \
        --prefix=/usr \
        -Dprofile=default \
        ${1:+--reconfigure}
fi

meson compile -C "${BUILD_DIR}"
echo "[eon-music] Built successfully:"
echo "  Binary:   ${BUILD_DIR}/src/amberol"
echo "  Resource: ${BUILD_DIR}/src/amberol.gresource"
