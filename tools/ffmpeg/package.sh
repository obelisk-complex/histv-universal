#!/usr/bin/env bash
# Package a verified ffmpeg/ffprobe pair into a flat histv release archive.
#
# Usage: package.sh <stage-dir> <ffmpeg-source-dir> <archive-path> <linux|windows|macos>
#
# <stage-dir> already holds the stripped ffmpeg and ffprobe (.exe on Windows).
# Adds LICENSE.txt (COPYING.GPLv3 from the ffmpeg tree), BUILDINFO.txt and
# SHA256SUMS, then writes <archive-path> (.tar.gz or .zip) with no top-level
# directory. BUILDINFO.txt lists every source pin from the workflow's env block
# (values from the environment), the sources fetch.sh recorded in
# $HISTV_SOURCES, the configure line, and where the corresponding source is.
# Packaging fails if a pin that applies to this platform is missing from
# BUILDINFO.txt or differs from the workflow. Runs under macOS bash 3.2 and MSYS2.

set -euo pipefail
# Bytes, not characters: some notices are Latin-1, which macOS awk refuses.
export LC_ALL=C

[ $# -eq 4 ] || { echo "usage: $0 <stage-dir> <ffmpeg-source-dir> <archive-path> <linux|windows|macos>" >&2; exit 2; }
stage=$1
ffsrc=$2
archive=$3
platform=$4
case "$platform" in
  linux | macos) exe="" ;;
  windows) exe=".exe" ;;
  *) echo "unknown platform: $platform" >&2; exit 2 ;;
esac

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

# Pins that do not apply to a platform are left out of its BUILDINFO.
skip_pin() {
  case "$platform:$1" in
    macos:NVHEADERS_* | macos:AMF_* | macos:LIBVPL_* | macos:VULKAN_*) return 0 ;;
    macos:ZLIB_* | macos:LIBDRM_* | macos:LIBVA_*) return 0 ;;
    linux:LIBICONV_* | macos:LIBICONV_*) return 0 ;;
    windows:LIBDRM_* | windows:LIBVA_*) return 0 ;;
  esac
  return 1
}

workflow="$(cd "$(dirname "$0")/../.." && pwd)/.github/workflows/build-ffmpeg.yml"
[ -f "$workflow" ] || { echo "package: missing $workflow" >&2; exit 1; }
[ -s "${HISTV_SOURCES:-}" ] || { echo "package: HISTV_SOURCES is unset or empty (fetch.sh records sources there)" >&2; exit 1; }

# Pin names and values as written in the workflow's top-level env block.
workflow_pins() {
  awk '
    /^env:/ { inenv = 1; next }
    inenv && /^[^ #]/ { exit }
    inenv && /^  [A-Z0-9_]+: / {
      key = $1; sub(/:$/, "", key)
      if (key !~ /_(TAG|COMMIT|VER|URL|SHA256)$/) next
      val = $0; sub(/^[^"]*"/, "", val); sub(/".*$/, "", val)
      print key "=" val
    }' "$workflow"
}

# The GPL, then the notices of what is linked or compiled in whose licence asks
# for them to travel with binaries. The libraries are fetched beside the ffmpeg
# tree; a missing file fails the packaging. x264, x265 and LAME need nothing
# beyond the GPL text.
src="$ffsrc/.."

notice() { # <title> <file>...
  printf '\n\n---- %s ----\n\n' "$1"
  shift
  cat "$@"
}

# For a licence that is only in a source file's header comment.
header_notice() { # <title> <file>
  printf '\n\n---- %s ----\n\n' "$1"
  awk '/\/\*/ { inc = 1; block = "" }
    inc { block = block $0 "\n" }
    inc && /\*\// {
      inc = 0
      if (block ~ /[Pp]ermission (is hereby granted|to use, copy)/) { printf "%s", block; found = 1; exit }
    }
    END { exit !found }' "$2"
}

{
  cat "$ffsrc/COPYING.GPLv3"
  printf '\n\n---- FFmpeg ----\n\n'
  echo "This software is based in part on the work of the Independent JPEG Group."
  notice "SVT-AV1" "$src/SVT-AV1/LICENSE.md" "$src/SVT-AV1/LICENSE-BSD2.md" "$src/SVT-AV1/PATENTS.md"
  notice "fastfeat, in SVT-AV1" "$src/SVT-AV1/third_party/fastfeat/LICENSE"
  notice "safestringlib, in SVT-AV1" "$src/SVT-AV1/third_party/safestringlib/LICENSE"
  notice "dav1d" "$src/dav1d/COPYING"
  notice "zimg" "$src/zimg/COPYING"
  notice "Opus" "$src/opus/COPYING"
  notice "libogg" "$src/ogg/COPYING"
  notice "libvorbis" "$src/vorbis/COPYING"
  notice "libaribcaption (ARIB caption decoder)" "$src/libaribcaption/LICENSE"
  header_notice "libaribcaption, source file notice" "$src/libaribcaption/src/decoder/decoder.cpp"
  header_notice "libzvbi (teletext decoder), LGPL-2+, built without its GPL-2.0-only files; src/ure.c" "$src/zvbi/src/ure.c"
  if [ "$platform" != macos ]; then
    notice "zlib" "$src/zlib/LICENSE"
    notice "libvpl" "$src/libvpl/LICENSE"
    notice "AMD AMF headers" "$src/AMF/LICENSE.txt"
    header_notice "NVIDIA codec API headers" "$src/nv-codec-headers/include/ffnvcodec/nvEncodeAPI.h"
    header_notice "nv-codec-headers loader" "$src/nv-codec-headers/include/ffnvcodec/dynlink_loader.h"
    notice "Vulkan headers" "$src/Vulkan-Headers/LICENSE.md" \
      "$src/Vulkan-Headers/LICENSES/Apache-2.0.txt" "$src/Vulkan-Headers/LICENSES/MIT.txt"
  fi
  if [ "$platform" = linux ]; then
    notice "libva" "$src/libva/COPYING"
    header_notice "libdrm, xf86drm.c" "$src/libdrm/xf86drm.c"
    header_notice "libdrm, xf86drmMode.c" "$src/libdrm/xf86drmMode.c"
  fi
  if [ "$platform" = windows ]; then
    mingw="${MINGW_PREFIX:-/mingw64}/share/licenses"
    notice "MinGW-w64 runtime" "$mingw/crt/COPYING.MinGW-w64-runtime.txt"
    notice "winpthreads" "$mingw/winpthreads/COPYING"
  fi
} >"$stage/LICENSE.txt"

config=$("$stage/ffmpeg$exe" -hide_banner -version | tr -d '\r' | sed -n 's/^configuration: //p')
version=$("$stage/ffmpeg$exe" -hide_banner -version | tr -d '\r' | sed -n '1p')
compiler=$(cc --version 2>/dev/null | head -n 1 || true)

{
  echo "histv ffmpeg build ($(basename "$archive"))"
  echo
  echo "$version"
  echo "histv build revision: ${HISTV_FFMPEG_REV:-unset}"
  echo "built: $(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  echo "runner: ${ImageOS:-local} ${ImageVersion:-}"
  echo "compiler: $compiler"
  if [ -n "${GITHUB_REPOSITORY:-}" ]; then
    echo "build recipe: ${GITHUB_SERVER_URL:-https://github.com}/$GITHUB_REPOSITORY/blob/${GITHUB_SHA:-}/.github/workflows/build-ffmpeg.yml"
    echo "build run: ${GITHUB_SERVER_URL:-https://github.com}/$GITHUB_REPOSITORY/actions/runs/${GITHUB_RUN_ID:-}"
  fi
  echo
  echo "Source pins (all upstream; patches are listed below):"
  workflow_pins | LC_ALL=C sort | while IFS= read -r pin; do
    key=${pin%%=*}
    skip_pin "$key" && continue
    eval "val=\${$key:-}"
    echo "  $key=$val"
  done
  echo
  echo "Sources fetched for this build (git: resolved commit; tarball: verified SHA-256):"
  while IFS="$(printf '\t')" read -r kind dest a b c; do
    case "$kind" in
      git) echo "  $(basename "$dest"): $a tag $b commit $c" ;;
      tarball) echo "  $(basename "$dest"): $b sha256 $c" ;;
    esac
  done <"$HISTV_SOURCES"
  echo
  echo "Patches applied (SHA-256, under tools/ffmpeg/patches/; a directory names"
  echo "the library, the rest are for ffmpeg):"
  (cd "$(dirname "$0")/patches" && for p in *.patch */*.patch; do
    echo "  $(sha256 "$p" | awk '{ print $1 }')  $p"
  done)
  echo
  echo "ffmpeg configuration:"
  echo "  $config"
  echo
  echo "Corresponding source: histv-ffmpeg-sources.tar, published with this"
  echo "archive (same release), holds every source above as fetched (tarballs) or"
  echo "as a git archive at the listed commit, plus the build recipe and the"
  echo "patches. This binary is built only from those sources and patches."
  echo "LICENSE.txt is the GNU GPL v3, under which the combined binary is"
  echo "distributed, followed by third-party notices."
} >"$stage/BUILDINFO.txt"

# Every pin that applies here must appear in BUILDINFO.txt with the workflow's value.
missing=""
while IFS= read -r pin; do
  skip_pin "${pin%%=*}" && continue
  grep -qxF "  $pin" "$stage/BUILDINFO.txt" || missing="$missing ${pin%%=*}"
done <<EOF
$(workflow_pins)
EOF
if [ -n "$missing" ]; then
  echo "package: BUILDINFO.txt lacks or disagrees with workflow pins:$missing" >&2
  exit 1
fi

files="ffmpeg$exe ffprobe$exe LICENSE.txt BUILDINFO.txt"
(cd "$stage" && sha256 $files >SHA256SUMS)

mkdir -p "$(dirname "$archive")"
archive_abs="$(cd "$(dirname "$archive")" && pwd)/$(basename "$archive")"
rm -f "$archive_abs"
case "$archive_abs" in
  *.tar.gz) tar -C "$stage" -czf "$archive_abs" $files SHA256SUMS ;;
  *.zip) (cd "$stage" && zip -X -q "$archive_abs" $files SHA256SUMS) ;;
  *) echo "unsupported archive type: $archive" >&2; exit 2 ;;
esac

echo "packaged $archive_abs"
cat "$stage/SHA256SUMS"
