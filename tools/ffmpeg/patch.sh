#!/usr/bin/env bash
# Apply patches, in name order, to a fetched source tree: tools/ffmpeg/patches/
# *.patch to ffmpeg, or patches/<name>/*.patch to the library <name>.
# Every patch must apply exactly (git apply takes no fuzz); if one does not,
# nothing is changed and the script fails.
#
# Usage: patch.sh <source-dir> [name]
#
# Runs under macOS bash 3.2 and MSYS2.

set -euo pipefail

[ $# -eq 1 ] || [ $# -eq 2 ] || { echo "usage: $0 <source-dir> [name]" >&2; exit 2; }
patches=$(cd "$(dirname "$0")/patches/${2:-}" && pwd)
cd "$1"
# Outside its own repository git apply skips every hunk and exits 0.
[ -e .git ] || { echo "patch: $1 is not a git checkout" >&2; exit 1; }
git apply --verbose "$patches"/*.patch
