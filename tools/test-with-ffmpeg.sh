#!/bin/sh
# Run the test suite on the ffmpeg in one folder.
#
#   tools/test-with-ffmpeg.sh FFMPEG_DIR [cargo test arguments]
#
# HISTV looks for ffmpeg beside its program, then in /usr/bin, before PATH, so
# PATH alone does not choose the version under test.
set -eu

[ $# -ge 1 ] || { echo "usage: $0 FFMPEG_DIR [cargo test arguments]" >&2; exit 2; }
dir=$(cd "$1" && pwd)
shift
for tool in ffmpeg ffprobe; do
    [ -x "$dir/$tool" ] || { echo "$dir/$tool: not found" >&2; exit 2; }
done
src=$(cd "$(dirname "$0")/../src-tauri" && pwd)
id=$(printf '%s' "$dir" | cksum | cut -d' ' -f1)
target=${CARGO_TARGET_DIR:-$src/target/with-ffmpeg-$id}
export CARGO_TARGET_DIR="$target"

# Unit tests run from deps, the command line tool from debug.
mkdir -p "$target/debug/deps"
for tool in ffmpeg ffprobe; do
    ln -sfn "$dir/$tool" "$target/debug/$tool"
    ln -sfn "$dir/$tool" "$target/debug/deps/$tool"
done
# The tests make their own inputs with the ffmpeg on PATH.
export PATH="$dir:$PATH"

cd "$src"
cargo build --features dovi,cli --bin histv-cli
wanted=$("$dir/ffmpeg" -version | head -n 1)
for tool in ffmpeg ffprobe; do
    # The paths are logged before the missing file is reported.
    found=$("$target/debug/histv-cli" "$target/no-such-file" 2>&1 |
        sed -n "s/.*\[ffmpeg\] $tool resolved: //p" | head -n 1) || true
    version=$("$found" -version 2>/dev/null | head -n 1) || true
    expected=$("$dir/$tool" -version | head -n 1)
    if [ -z "$found" ] || [ "$version" != "$expected" ]; then
        echo "HISTV runs '$found' ($version), not $dir/$tool ($expected)" >&2
        exit 1
    fi
done
echo "Testing with $wanted"

# A test that returns early still passes, so its skips are counted.
log="$target/test.log"
{
    status=0
    cargo test --features dovi,cli "$@" 2>&1 || status=$?
    echo "$status" > "$target/test.status"
} | tee "$log"
echo "Tests that skipped: $(grep -c '^skipped ' "$log" || true)"
exit "$(cat "$target/test.status")"
