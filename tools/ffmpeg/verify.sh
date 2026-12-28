#!/usr/bin/env bash
# Conformance check for a histv ffmpeg/ffprobe pair.
#
# Usage: verify.sh <dir-containing-ffmpeg-and-ffprobe> <linux|windows|macos>
#
# Checks that every component histv invokes is compiled in, that the platform
# HW encoders are listed (not run: CI has no GPU), that the binary links only
# system libraries, and runs tiny real jobs in the argument shapes histv uses
# (src-tauri/src/encoder.rs, hevc_utils.rs, webp_decode.rs, mkv_tags.rs,
# dovi_pipeline.rs, hdr10plus_pipeline.rs, probe.rs).
#
# HISTV_VERIFY_PINNED=1 leaves out what the sources here add but the pinned
# release does not have yet (section 6). For the jobs that check the download;
# drop it at the repin.
#
# Exits 0 when everything passes. Otherwise prints one "FAIL: ..." line per
# missing item and a summary line, and exits 1.
#
# Portability: must run under macOS bash 3.2 and MSYS2 bash. Native Windows
# ffmpeg cannot read MSYS /dev/* or /tmp paths, so every job runs inside a
# temporary working directory with relative file names only.

set -u

usage() {
  echo "usage: $0 <dir-containing-ffmpeg-and-ffprobe> <linux|windows|macos>" >&2
  exit 2
}

[ $# -eq 2 ] || usage
PLATFORM=$2
case "$PLATFORM" in
  linux | macos) EXE="" NULLDEV=/dev/null ;;
  windows) EXE=".exe" NULLDEV=NUL ;;
  *) usage ;;
esac

BIN_DIR=$(cd "$1" 2>/dev/null && pwd) || { echo "FAIL: no such directory: $1" >&2; exit 1; }
FF="$BIN_DIR/ffmpeg$EXE"
FP="$BIN_DIR/ffprobe$EXE"
for b in "$FF" "$FP"; do
  [ -x "$b" ] || { echo "FAIL: missing or not executable: $b" >&2; exit 1; }
done

WORK=$(mktemp -d "${TMPDIR:-/tmp}/histv-verify.XXXXXX") || { echo "FAIL: mktemp" >&2; exit 1; }
trap 'rm -rf "$WORK"' EXIT
cd "$WORK" || exit 1

PINNED=${HISTV_VERIFY_PINNED:-}
NPASS=0
NFAIL=0
FAILED=""

ok() { NPASS=$((NPASS + 1)); }
bad() {
  NFAIL=$((NFAIL + 1))
  FAILED="$FAILED${FAILED:+, }$1"
  echo "FAIL: $1" >&2
}

# --- 1. The binaries start -------------------------------------------------

if "$FF" -hide_banner -version >version.txt 2>&1; then
  ok
  tr -d '\r' <version.txt | sed -n '1p;/^configuration:/p'
else
  bad "ffmpeg -version does not run"
  tr -d '\r' <version.txt | tail -n 5 >&2
  echo "verify.sh: FAIL (binary does not start)" >&2
  exit 1
fi
if "$FP" -hide_banner -version >/dev/null 2>&1; then ok; else bad "ffprobe -version does not run"; fi

# --- 2. Compiled-in components ---------------------------------------------

# Write one component name per line for a listing kind into list_<kind>.txt.
list_names() {
  "$FF" -hide_banner "-$1" 2>/dev/null | tr -d '\r' >"raw_$1.txt"
  case "$1" in
    encoders | decoders | pix_fmts)
      # " V....D libx264   ..." after a " ------" separator.
      awk 'f && NF >= 2 { print $2 } /^ *-+$/ { f = 1 }' "raw_$1.txt" ;;
    muxers | demuxers)
      # " DEd name[,alias] ..." after " ---"; flags are fixed width, may hold spaces.
      awk 'f { n = split(substr($0, 6), w, " "); if (n) { k = split(w[1], a, ","); for (i = 1; i <= k; i++) print a[i] } }
           /^ *-+$/ { f = 1 }' "raw_$1.txt" ;;
    filters)
      # " TSC zscale  V->V  ..."
      awk '$3 ~ /->/ { print $2 }' "raw_$1.txt" ;;
    bsfs)
      awk 'NR > 1 && NF { print $1 }' "raw_$1.txt" ;;
    protocols)
      awk '/^ +[a-z]/ { print $1 }' "raw_$1.txt" ;;
  esac >"list_$1.txt"
}

# need <kind> <name>... : each name must appear in list_<kind>.txt.
need() {
  kind=$1
  shift
  label=$(echo "$kind" | sed 's/s$//')
  for n in "$@"; do
    if grep -qx "$n" "list_$kind.txt"; then ok; else bad "missing $label: $n"; fi
  done
}

for k in encoders decoders muxers demuxers filters bsfs protocols pix_fmts; do
  list_names "$k"
  [ -s "list_$k.txt" ] || bad "could not list $k"
done

# Software video encoders (encoder.rs priority tables) and everything the
# audio/subtitle/raw paths emit. "mp3" maps to libmp3lame at run time.
need encoders libx264 libx265 libsvtav1 \
  aac ac3 eac3 libopus libvorbis libmp3lame flac mp2 \
  pcm_s16le pcm_s24le pcm_s32le pcm_f32le pcm_s16be pcm_alaw pcm_mulaw \
  mov_text rawvideo gif apng
# Decoders for histv's accepted inputs (queue.rs extensions). libdav1d is the
# only software AV1 decoder: ffmpeg's native "av1" decoder is hwaccel-only.
need decoders h264 hevc libdav1d vp9 vp8 mpeg2video mpeg1video mpeg4 msmpeg4 \
  vc1 wmv3 rv40 prores dnxhd mjpeg gif apng webp png ffv1 rawvideo theora \
  aac ac3 eac3 mp3 mp2 alac flac opus vorbis truehd dca wmav2 cook \
  pcm_s16le pcm_s24le \
  subrip ass ssa mov_text pgssub dvdsub
need decoders libaribcaption libzvbi_teletextdec
need demuxers matroska mov avi mpegts asf flv ogg rm mpeg gif apng webp_pipe \
  image2 yuv4mpegpipe rawvideo hevc h264 lavfi aac ac3 mp3 wav srt ass
need muxers mp4 mov matroska hevc rawvideo null adts
need filters zscale tonemap format hwupload pad color scale aresample setparams
need bsfs hevc_mp4toannexb hevc_metadata h264_mp4toannexb aac_adtstoasc
need protocols file pipe
need pix_fmts yuv420p yuv420p10le p010le nv12 rgba rgb24

# Vulkan: the hwcontext must be compiled in (it is listed as a device type).
# The loader is dlopened, so on a host without libvulkan the device open then
# reports "Unable to open the libvulkan library" while everything else still
# works; that state is printed, not failed. No GPU or loader needed.
check_vulkan_hwcontext() {
  if "$FF" -hide_banner -init_hw_device list 2>/dev/null | tr -d '\r' | grep -qx 'vulkan'; then
    ok
  else
    bad "Vulkan hwcontext not compiled in"
    return
  fi
  if "$FF" -hide_banner -v verbose -init_hw_device vulkan=vk \
    -f lavfi -i nullsrc -frames:v 1 -f null - >vulkan.log 2>&1; then
    echo "vulkan: device created on this host"
  elif grep -q 'Unable to open the libvulkan library' vulkan.log; then
    echo "vulkan: compiled in, no loader on this host"
  else
    echo "vulkan: compiled in, no usable device on this host"
  fi
}

# Native Dolby Vision RPU coding is an encoder option (needs a DV source to
# exercise end to end), so assert the option exists.
for enc in libx265 libsvtav1; do
  if "$FF" -hide_banner -h "encoder=$enc" 2>/dev/null | tr -d '\r' | grep -q '^ *-dolbyvision '; then
    ok
  else
    bad "$enc has no -dolbyvision option"
  fi
done

# NVENC H.264 10-bit is compiled in only with nv-codec-headers 13.0 or newer.
if [ "$PLATFORM" != macos ]; then
  if "$FF" -hide_banner -h encoder=h264_nvenc 2>/dev/null | tr -d '\r' | grep -q '^ *high10 '; then
    ok
  else
    bad "h264_nvenc has no high10 profile (nv-codec-headers older than 13.0)"
  fi
fi

# Platform HW encoders: listed only (compile-time proof; no GPU in CI).
case "$PLATFORM" in
  linux)
    need encoders h264_nvenc hevc_nvenc av1_nvenc h264_vaapi hevc_vaapi av1_vaapi \
      h264_amf hevc_amf av1_amf h264_qsv hevc_qsv av1_qsv \
      h264_vulkan hevc_vulkan av1_vulkan
    need filters scale_vaapi
    check_vulkan_hwcontext
    # VAAPI must reach a DRM render node. Without the DRM display path
    # (vaapi_drm) the encoders still list but every device open fails with
    # "No VA display found". A missing node path tells the two apart, no GPU
    # needed: only the DRM branch tries to open it as a DRM device node.
    "$FF" -hide_banner -v verbose -init_hw_device vaapi=va:histv-no-such-render-node \
      -f lavfi -i nullsrc -frames:v 1 -f null - >vaapi_drm.log 2>&1
    if grep -q 'as DRM device node' vaapi_drm.log; then ok; else bad "VAAPI built without the DRM display path (vaapi_drm)"; fi ;;
  windows)
    need encoders h264_nvenc hevc_nvenc av1_nvenc h264_amf hevc_amf av1_amf \
      h264_qsv hevc_qsv av1_qsv h264_vulkan hevc_vulkan av1_vulkan \
      h264_d3d12va hevc_d3d12va av1_d3d12va
    check_vulkan_hwcontext ;;
  macos)
    need encoders h264_videotoolbox hevc_videotoolbox ;;
esac

# Exact feature switches. Static libraries leave no trace in the DLL/dylib/ELF
# imports, so the configure line is what shows what was linked in: with
# --disable-autodetect (and --disable-iconv, which autodetect does not cover)
# only the --enable-* named here can be. Same external libraries everywhere;
# only the hardware APIs differ by platform.
want_config="--disable-autodetect --disable-iconv --enable-gpl --enable-version3
  --enable-static --enable-ffprobe --enable-indev=lavfi --enable-runtime-cpudetect
  --enable-zlib --enable-libx264 --enable-libx265 --enable-libsvtav1
  --enable-libdav1d --enable-libzimg --enable-libopus --enable-libvorbis
  --enable-libmp3lame --enable-libaribcaption --enable-libzvbi"
case "$PLATFORM" in
  linux) want_config="$want_config --enable-vaapi --enable-libdrm --enable-ffnvcodec
    --enable-cuda --enable-cuvid --enable-nvdec --enable-nvenc --enable-amf
    --enable-libvpl --enable-vulkan" ;;
  windows) want_config="$want_config --enable-ffnvcodec --enable-cuda --enable-cuvid
    --enable-nvdec --enable-nvenc --enable-d3d11va --enable-dxva2 --enable-d3d12va
    --enable-amf --enable-libvpl --enable-vulkan" ;;
  macos) want_config="$want_config --enable-videotoolbox --enable-audiotoolbox" ;;
esac
"$FF" -hide_banner -version | tr -d '\r' | sed -n 's/^configuration: //p' | tr ' ' '\n' |
  tr -d "'\"" | grep -E '^--enable-|^--disable-(autodetect|iconv)$' | LC_ALL=C sort -u >config_have.txt
printf '%s\n' $want_config | LC_ALL=C sort -u >config_want.txt
if cmp -s config_have.txt config_want.txt; then
  ok
else
  extra=$(LC_ALL=C comm -23 config_have.txt config_want.txt | tr '\n' ' ')
  lack=$(LC_ALL=C comm -13 config_have.txt config_want.txt | tr '\n' ' ')
  bad "configure switches differ (unexpected: ${extra:-none}; missing: ${lack:-none})"
fi

# --- 3. Links only system libraries ------------------------------------------

check_deps() {
  bin=$1
  case "$PLATFORM" in
    linux)
      command -v readelf >/dev/null 2>&1 || { bad "readelf not found, cannot check $bin"; return; }
      readelf -d "$bin" | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p' >deps.txt
      extra=$(grep -vxE 'libc\.so\.6|libm\.so\.6|libpthread\.so\.0|libdl\.so\.2|librt\.so\.1|ld-linux-x86-64\.so\.2|libmvec\.so\.1' deps.txt | tr '\n' ' ')
      ;;
    macos)
      otool -L "$bin" | tail -n +2 | awk '{ print $1 }' >deps.txt
      extra=$(grep -vE '^(/usr/lib/|/System/Library/)' deps.txt | tr '\n' ' ')
      ;;
    windows)
      command -v objdump >/dev/null 2>&1 || { bad "objdump not found, cannot check $bin"; return; }
      objdump -p "$bin" | tr -d '\r' | sed -n 's/.*DLL Name: *//p' >deps.txt
      # Anything from the MinGW/MSYS runtime or a third-party library would
      # have to ship next to the exe; system DLLs do not look like this.
      extra=$(grep -iE '^(lib.*|msys-.*|cyg.*|zlib.*|.*pthread.*|.*stdc\+\+.*|.*gcc.*)\.dll$' deps.txt | tr '\n' ' ')
      ;;
  esac
  echo "$(basename "$bin") links: $(tr '\n' ' ' <deps.txt)"
  if [ -n "$extra" ]; then bad "$(basename "$bin") links non-system libraries: $extra"; else ok; fi
}
check_deps "$FF"
check_deps "$FP"
if [ "$PLATFORM" = linux ] && command -v objdump >/dev/null 2>&1; then
  echo "highest glibc symbol: $(objdump -T "$FF" | grep -o 'GLIBC_[0-9.]*' | sort -t. -k1,1 -k2,2n -k3,3n | tail -n 1)"
fi
if [ "$PLATFORM" = macos ]; then
  echo "minimum macOS: $(otool -l "$FF" | awk '/LC_BUILD_VERSION/ { f = 1 } f && $1 == "minos" { print $2; exit }')"
fi

# --- 4. Real runs in histv's argument shapes --------------------------------

# run <label> <ffmpeg|ffprobe args...>: the command must exit 0.
run() {
  label=$1
  shift
  if "$@" >"log.txt" 2>&1; then
    ok
    return 0
  fi
  bad "$label"
  tr -d '\r' <log.txt | grep -v '^ *$' | tail -n 4 | sed 's/^/    /' >&2
  return 1
}

# probe_is <label> <file> <stream> <entry> <expected>
probe_is() {
  got=$("$FP" -v error -select_streams "$3" -show_entries "stream=$4" \
    -of default=nw=1:nk=1 "$2" 2>/dev/null | tr -d '\r' | head -n 1)
  if [ "$got" = "$5" ]; then ok; else bad "$1: $3 $4 is '$got', expected '$5'"; fi
}

Q="-hide_banner -nostdin -v error -y"
SRC_V="testsrc2=s=256x144:r=10:d=1"
SRC_A="sine=frequency=440:sample_rate=48000:duration=1"
TONEMAP="zscale=t=linear,tonemap=hable:desat=0,zscale=t=bt709:p=bt709:m=bt709:r=tv,format=yuv420p"

# Encoder detection probe (encoder.rs test_encoder), software path.
run "lavfi colour source + nv12 detection encode" \
  "$FF" $Q -f lavfi -i "color=black:s=256x256:d=0.04:r=25" -frames:v 1 -pix_fmt nv12 -c:v libx264 detect.mp4

# Video encoders.
run "libx264 encode" "$FF" $Q -f lavfi -i "$SRC_V" -c:v libx264 -preset ultrafast -pix_fmt yuv420p h264.mp4 &&
  probe_is "libx264 encode" h264.mp4 v:0 codec_name h264
run "libx265 8-bit encode" "$FF" $Q -f lavfi -i "$SRC_V" -c:v libx265 -preset ultrafast -pix_fmt yuv420p hevc8.mkv &&
  probe_is "libx265 8-bit encode" hevc8.mkv v:0 pix_fmt yuv420p
run "libx265 10-bit PQ encode" "$FF" $Q -f lavfi \
  -i "$SRC_V,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv" \
  -c:v libx265 -preset ultrafast -pix_fmt yuv420p10le \
  -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv hevc10.mkv &&
  probe_is "libx265 10-bit PQ encode" hevc10.mkv v:0 color_transfer smpte2084
run "libsvtav1 encode" "$FF" $Q -f lavfi -i "$SRC_V" -c:v libsvtav1 -preset 12 -crf 40 -pix_fmt yuv420p av1.mkv &&
  probe_is "libsvtav1 encode" av1.mkv v:0 codec_name av1
# No decoder forced, as in histv: the default AV1 decoder must work without a GPU.
run "AV1 software decode" "$FF" $Q -i av1.mkv -f null -

# HDR->SDR tonemap chain (encoder.rs TONEMAP) on the 10-bit PQ file.
run "zscale/tonemap chain" "$FF" $Q -i hevc10.mkv -vf "$TONEMAP" -c:v libx264 -preset ultrafast tonemap.mkv &&
  probe_is "zscale/tonemap chain" tonemap.mkv v:0 pix_fmt yuv420p

# MP4 output: faststart + hvc1 tag (encoder.rs container args).
run "mp4 +faststart -tag:v hvc1" "$FF" $Q -i hevc8.mkv -c:v copy -movflags +faststart -tag:v hvc1 hvc1.mp4 &&
  probe_is "mp4 +faststart -tag:v hvc1" hvc1.mp4 v:0 codec_tag_string hvc1

# Raw Annex B demux (hevc_utils.rs) and the hevc_metadata VAAPI crop fix.
run "hevc_mp4toannexb to raw hevc" "$FF" $Q -i hvc1.mp4 -c:v copy -bsf:v hevc_mp4toannexb -an -sn -f hevc annexb.hevc
run "hevc_metadata crop" "$FF" $Q -i hevc8.mkv -c:v copy -bsf:v hevc_metadata=crop_bottom=8 crop.mkv &&
  probe_is "hevc_metadata crop" crop.mkv v:0 height 136

# Audio encoders as histv emits them (encoder.rs build_audio_args_from_probe).
run "aac encode" "$FF" $Q -f lavfi -i "$SRC_A" -ac 2 -c:a:0 aac -b:a:0 640k aac.mp4
run "ac3 encode" "$FF" $Q -f lavfi -i "$SRC_A" -ac 2 -c:a:0 ac3 -b:a:0 640k ac3.mkv
run "eac3 encode" "$FF" $Q -f lavfi -i "$SRC_A" -ac 2 -c:a:0 eac3 -b:a:0 640k eac3.mp4
run "libopus encode" "$FF" $Q -f lavfi -i "$SRC_A" -ac 2 -c:a:0 libopus -b:a:0 512k opus.mkv &&
  probe_is "libopus encode" opus.mkv a:0 codec_name opus
run "libvorbis encode" "$FF" $Q -f lavfi -i "$SRC_A" -ac 2 -c:a:0 libvorbis -b:a:0 320k vorbis.mkv &&
  probe_is "libvorbis encode" vorbis.mkv a:0 codec_name vorbis
run "mp3 encode (-c:a mp3)" "$FF" $Q -f lavfi -i "$SRC_A" -ac 2 -c:a:0 mp3 -b:a:0 128k mp3.mkv &&
  probe_is "mp3 encode (-c:a mp3)" mp3.mkv a:0 codec_name mp3
run "flac encode" "$FF" $Q -f lavfi -i "$SRC_A" -ac 2 -c:a:0 flac flac.mkv

# DV pipeline audio extract to ADTS (dovi_pipeline.rs).
run "audio copy to .aac (adts)" "$FF" $Q -i aac.mp4 -vn -sn -c:a copy audio.aac

# HDR10+ remux shape (hdr10plus_pipeline.rs): raw hevc + audio/subs by copy.
# MP4 only: raw Annex B carries no timestamps and the matroska muxer rejects
# that with any ffmpeg build (an app-side issue, not a build property).
run "raw hevc remux with optional maps" "$FF" $Q -i annexb.hevc -i ac3.mkv \
  -map 0:v:0 -map "1:a?" -map "1:s?" -c copy remux.mp4

# Subtitles: text to mov_text in MP4, copy into MKV.
printf '1\r\n00:00:00,000 --> 00:00:00,800\r\nhello\r\n\r\n' >subs.srt
run "mov_text subtitles into mp4" "$FF" $Q -i h264.mp4 -i subs.srt -map 0:v -map 1:s \
  -c:v copy -c:s mov_text -disposition:s:0 default subs.mp4 &&
  probe_is "mov_text subtitles into mp4" subs.mp4 s:0 codec_name mov_text
run "subtitle copy into mkv" "$FF" $Q -i h264.mp4 -i subs.srt -map 0:v -map 1:s -c:v copy -c:s copy subs.mkv

# Image sources (gif/apng) with the even-dimension pad (encoder.rs).
run "gif encode" "$FF" $Q -f lavfi -i "testsrc2=s=63x47:r=5:d=1" gif.gif
run "apng encode" "$FF" $Q -f lavfi -i "testsrc2=s=63x47:r=5:d=1" -f apng anim.apng
run "gif decode + pad" "$FF" $Q -i gif.gif -vf "pad=ceil(iw/2)*2:ceil(ih/2)*2" -c:v libx264 -pix_fmt yuv420p gif.mp4
run "apng decode + pad" "$FF" $Q -i anim.apng -vf "pad=ceil(iw/2)*2:ceil(ih/2)*2" -c:v libx264 -pix_fmt yuv420p apng.mp4

# rawvideo RGBA over pipes (webp_decode.rs encoder side).
if (set -o pipefail
  "$FF" $Q -f lavfi -i "testsrc2=s=64x64:r=10:d=0.5" -f rawvideo -pix_fmt rgba pipe:1 2>pipe1.log |
    "$FF" $Q -f rawvideo -pix_fmt rgba -s 64x64 -r 10 -i pipe:0 -an -sn -c:v libx264 -pix_fmt yuv420p \
      -movflags +faststart pipe.mp4 2>pipe2.log); then
  ok
else
  bad "rawvideo over pipe:"
  cat pipe1.log pipe2.log | tr -d '\r' | tail -n 4 | sed 's/^/    /' >&2
fi

# x265 HDR10+ (ENABLE_HDR10_PLUS): dynamic metadata from an LLC-format JSON
# must come out as SMPTE 2094-40 side data on the decoded frames.
{
  printf '{"JSONInfo":{"HDR10plusProfile":"B","Version":"1.0"},"SceneInfo":['
  i=0
  while [ $i -lt 5 ]; do
    [ $i -gt 0 ] && printf ','
    printf '{"SceneFrameIndex":%d,"SceneId":0,"SequenceFrameIndex":%d,' $i $i
    printf '"LuminanceParameters":{"AverageRGB":120,"MaxScl":[900,800,700],'
    printf '"LuminanceDistributions":{"DistributionIndex":[1,5,10,25,50,75,90,95,99],'
    printf '"DistributionValues":[1,3,6,20,60,150,400,600,850]}},'
    printf '"NumberOfWindows":1,"TargetedSystemDisplayMaximumLuminance":400}'
    i=$((i + 1))
  done
  printf ']}'
} >hdr10plus.json
run "libx265 HDR10+ (dhdr10-info)" "$FF" $Q -i hevc10.mkv -frames:v 5 -c:v libx265 -preset ultrafast \
  -x265-params "dhdr10-info=hdr10plus.json" hdr10plus.mkv &&
  if "$FP" -v error -select_streams v:0 -read_intervals "%+#1" -show_frames \
    -show_entries frame_side_data=side_data_type hdr10plus.mkv 2>/dev/null | tr -d '\r' |
    grep -q 'SMPTE2094-40'; then
    ok
  else
    bad "libx265 HDR10+: no SMPTE 2094-40 side data in the output"
  fi

# Two-pass: pass 1 to the null device with a container format (encoder.rs).
run "two-pass pass 1 to $NULLDEV" "$FF" $Q -f lavfi -i "$SRC_V" -c:v libx264 -b:v 200k \
  -pass 1 -passlogfile twopass -an -sn -f mp4 "$NULLDEV" &&
  run "two-pass pass 2" "$FF" $Q -f lavfi -i "$SRC_V" -c:v libx264 -b:v 200k \
    -pass 2 -passlogfile twopass twopass.mp4

# Stream integrity check (mkv_tags.rs).
run "-f null - integrity check" "$FF" -v error -stats -i hevc8.mkv -map 0:v:0 -c copy -f null -

# ffprobe JSON (probe.rs).
if "$FP" -v error -show_streams -show_format -print_format json hvc1.mp4 >probe.json 2>&1 &&
  grep -q '"codec_name": "hevc"' probe.json && grep -q '"format_name"' probe.json; then
  ok
else
  bad "ffprobe -show_streams -show_format -print_format json"
fi

# --- 5. What tools/ffmpeg/patches/, libaribcaption and libzvbi add ------------------

# Season and episode numbers above 255, custom tags beside cover art.
run "cover picture" "$FF" $Q -f lavfi -i "color=red:s=64x64:d=0.04" -frames:v 1 cover.png
if run "mp4 with cover art and tags" "$FF" $Q -i h264.mp4 -i cover.png -map 0 -map 1 -c copy \
  -disposition:v:1 attached_pic -metadata title=Film -metadata "My Key=my value" \
  -metadata season_number=2020 -metadata episode_sort=300 tags.mp4; then
  "$FP" -v error -show_entries format_tags -of default=nw=1 tags.mp4 2>/dev/null | tr -d '\r' >tags.txt
  for want in title=Film season_number=2020 episode_sort=300 "My Key=my value"; do
    if grep -qxF "TAG:$want" tags.txt; then ok; else bad "mp4 tag not read back: $want"; fi
  done
  probe_is "cover art beside custom tags" tags.mp4 v:1 codec_name png
  # The bytes too, so that a reader and a writer wrong alike do not pass:
  # tvsn, data atom of 20 bytes, integer type, locale, 2020 in four bytes.
  if od -An -v -tx1 tags.mp4 | tr -d ' \n' | grep -q '7476736e00000014646174610000001500000000000007e4'; then
    ok
  else
    bad "mp4 tvsn does not hold 2020 in four bytes"
  fi
  # One freeform atom, for the one tag that has no atom of its own.
  n=$(LC_ALL=C grep -a -o 'com\.apple\.iTunes' tags.mp4 | wc -l | tr -d ' ')
  if [ "$n" = 1 ]; then ok; else bad "mp4 has $n freeform atoms, expected 1"; fi
fi

# A freeform atom under another mean is written back under it, and one that is
# not text is not rewritten as text. perl types "Bin" as binary and gives it a
# NUL, as neither can be asked of ffmpeg.
if run "mp4 with other freeform atoms" "$FF" $Q -i h264.mp4 -c copy \
  -metadata "----:org.example:Foreign=kept" -metadata "Bin=ab|cd" atoms.mp4; then
  perl -0777 -pi -e 's/(Bin....data)\x00\x00\x00\x01(....ab)\|/$1\x00\x00\x00\x00$2\x00/s' atoms.mp4
  "$FP" -v error -show_entries format_tags -of default=nw=1 atoms.mp4 2>/dev/null | tr -d '\r' >atoms.txt
  for want in "----:org.example:Foreign=kept" "----binary:com.apple.iTunes:Bin=ab"; do
    if grep -qxF "TAG:$want" atoms.txt; then ok; else bad "freeform atom not named: $want"; fi
  done
  if run "remux of other freeform atoms" "$FF" $Q -i atoms.mp4 -map 0 -c copy atoms2.mp4; then
    # A "mean" atom holding org.example.
    if od -An -v -tx1 atoms2.mp4 | tr -d ' \n' | grep -q '6d65616e000000006f72672e6578616d706c65'; then
      ok
    else
      bad "freeform atom under another mean not written back under it"
    fi
    if LC_ALL=C grep -aq 'Bin' atoms2.mp4; then bad "binary freeform atom rewritten"; else ok; fi
  fi
fi

# Keys that come from atoms the muxer does not write must not turn into freeform
# atoms. perl renames the atoms of an ffmpeg file, so that real ones go in; then
# every such key, set by name, beside one custom tag.
set -- "title sonm" "artist soar" "album soal" "album_artist soaa" "composer soco" \
  "show sosn" "grouping catg" "compilation rtng" "gapless_playback pcst" \
  "hd_video egid" "media_type akID" "lyrics apID" "description purd" \
  "copyright manu" "synopsis modl" "episode_id name" "comment \xa9dir" \
  "genre \xa9st3" "network \xa9prd" "keywords \xa9ope" "date \xa9mak"
tags=()
renames=""
for pair; do
  key=${pair% *}
  tags+=(-metadata "$key=1")
  case $key in
    title) from='\xa9nam' ;; artist) from='\xa9ART' ;; album) from='\xa9alb' ;;
    album_artist) from=aART ;; composer) from='\xa9wrt' ;; show) from=tvsh ;;
    grouping) from='\xa9grp' ;; compilation) from=cpil ;; gapless_playback) from=pgap ;;
    hd_video) from=hdvd ;; media_type) from=stik ;; lyrics) from='\xa9lyr' ;;
    description) from=desc ;; copyright) from=cprt ;; synopsis) from=ldes ;;
    episode_id) from=tven ;; comment) from='\xa9cmt' ;; genre) from='\xa9gen' ;;
    network) from=tvnn ;; keywords) from=keyw ;; date) from='\xa9day' ;;
  esac
  renames="$renames s/$from(....data)/${pair#* }\$1/s;"
done
# freeform_count <file>: one "mean" atom holds com.apple.iTunes per freeform atom.
freeform_count() { LC_ALL=C grep -a -o 'com\.apple\.iTunes' "$1" | wc -l | tr -d ' '; }
if run "mp4 to rename atoms in" "$FF" $Q -i h264.mp4 -c copy "${tags[@]}" named.mp4; then
  perl -0777 -pi -e "$renames" named.mp4
  "$FP" -v error -show_entries format_tags -of default=nw=1 named.mp4 2>/dev/null | tr -d '\r' >named.txt
  for key in sort_name sort_artist sort_album sort_album_artist sort_composer sort_show \
    category rating podcast episode_uid account_type account_id purchase_date make model \
    name director subtitle producer original_artist; do
    if grep -q "^TAG:$key=" named.txt; then ok; else bad "atom not read as $key"; fi
  done
  if run "remux of named atoms" "$FF" $Q -i named.mp4 -map 0 -c copy named2.mp4; then
    n=$(freeform_count named2.mp4)
    if [ "$n" = 0 ]; then ok; else bad "$n named atoms rewritten as freeform"; fi
  fi
fi
tags=(-metadata "My Key=kept")
for key in account_id account_type category chapter director disclaimer edit_date \
  episode_uid firmware host_computer make model name original_artist original_format \
  original_source performers playback_requirements podcast premiere_version producer \
  purchase_date quicktime_version rating sort_album sort_album_artist sort_artist \
  sort_composer sort_name sort_show subtitle URL warning xmp director-eng \
  com.apple.quicktime.location.ISO6709; do
  tags+=(-metadata "$key=1")
done
if run "mp4 with keys of unwritten atoms" "$FF" $Q -i h264.mp4 -c copy "${tags[@]}" unwritten.mp4; then
  n=$(freeform_count unwritten.mp4)
  if [ "$n" = 1 ]; then ok; else bad "keys of unwritten atoms: $n freeform atoms, expected 1"; fi
fi

# A season or episode that is not a number is left out, not written as 0.
if run "mp4 with non-numeric season" "$FF" $Q -i h264.mp4 -c copy \
  -metadata season_number=S02 -metadata episode_sort=E05 words.mp4; then
  "$FP" -v error -show_entries format_tags -of default=nw=1 words.mp4 2>/dev/null | tr -d '\r' >words.txt
  if grep -qE '^TAG:(season_number|episode_sort)=' words.txt; then
    bad "non-numeric season or episode written as a number"
  else
    ok
  fi
fi

# A Dolby Vision RPU that is not the last NAL unit of its access unit. The RPU
# is profile 8.1, generated by tools/dv-compare (dvc-rpu gen).
rpu_nal() {
  printf '\x00\x00\x00\x01\x7c\x01\x19\x08\x09\x08\x40\x61\x36\x50\x6f\x00\x3f\xf8\x01\xff\xc0\x0f\xff\xd0'
  printf '\x00\x00\x08\x00\x00\x06\x80\x00\x00\x40\x00\x00\x34\x00\x00\x03\x02\x00\x00\x03\x01\xa2\x56\x60'
  printf '\x00\x03\x5e\xa2\x56\x6f\x9f\xce\xb1\xc2\x56\x64\x4c\xa0\x00\x00\x10\x00\x00\x03\x00\x80\x00\x00'
  printf '\x03\x00\x80\x00\x00\x03\x01\xc3\x62\x24\x30\x18\x60\xa5\xe3\x08\xe0\x51\x40\x00\x00\x1a\x63\xe5'
  printf '\xaf\xff\xf0\x00\x00\x03\x00\x00\x03\x00\x00\x03\x00\x06\x02\x00\xf8\x0e\x15\x18\x30\x08\x0a\x47'
  printf '\xe1\x2c\x00\xc0\x28\x21\x80\x08\x00\x80\x08\x00\x80\x04\x00\x02\x02\x41\xa2\x0d\x08\x05\x00\x00'
  printf '\x03\x00\x00\x03\x00\x00\x03\x00\x12\x0c\x07\xd0\x00\x02\x00\x00\x03\x00\x00\x40\x41\x20\x05\x0b'
  printf '\x01\x10\x00\x00\x7f\xc0\x00\x40\x99\x14\x38\x0d\x80'
}
# Suffix SEI: unregistered user data, a zero UUID.
suffix_sei() {
  printf '\x00\x00\x00\x01\x50\x01\x05\x10\x00\x00\x03\x00\x00\x03\x00\x00\x03\x00\x00\x03\x00\x00\x03\x00\x00\x03\x00\x00\x03\x00\x00\x80'
}
# has_rpu <file>: the decoder attaches the RPU to the frame.
has_rpu() {
  "$FP" -v error -select_streams v:0 -show_frames -show_entries frame_side_data=side_data_type "$1" 2>/dev/null |
    tr -d '\r' | grep -q 'Dolby Vision RPU Data'
}
if run "one-frame raw hevc" "$FF" $Q -f lavfi -i "$SRC_V" -frames:v 1 -c:v libx265 -preset ultrafast \
  -pix_fmt yuv420p10le -f hevc one.hevc; then
  { cat one.hevc; rpu_nal; } >rpu_last.hevc
  { cat one.hevc; rpu_nal; suffix_sei; } >rpu_inner.hevc
  if has_rpu rpu_last.hevc; then ok; else bad "DV RPU as the last NAL is not read"; fi
  if has_rpu rpu_inner.hevc; then ok; else bad "DV RPU followed by another NAL is not read"; fi
fi

# ARIB captions: five transport stream packets (PAT, PMT with the ARIB data
# component descriptor, caption management, "HISTV", clear screen).
ff_bytes() { # <n>: n bytes of 0xff
  i=0
  while [ "$i" -lt "$1" ]; do
    printf '\xff'
    i=$((i + 1))
  done
}
arib_ts() {
  printf '\x47\x40\x00\x10\x00\x00\xb0\x0d\x00\x01\xc1\x00\x00\x00\x01\xf0\x00\x2a\xb1\x04\xb2'
  ff_bytes 167
  printf '\x47\x50\x00\x10\x00\x02\xb0\x1a\x00\x01\xc1\x00\x00\xe1\x00\xf0\x00\x06\xe1\x00\xf0\x08\x52\x01\x30\xfd\x03\x00\x08\x3d\x5c\x1d\x76\xe3'
  ff_bytes 154
  printf '\x47\x41\x00\x10\x00\x00\x01\xbd\x00\x1c\x80\x80\x05\x21\x00\x05\xbf\x21\x80\xff\xf0\x00\x00\x00\x00\x0a\x3f\x01\x1a\x6a\x70\x6e\x80\x00\x00\x00\xb0\x78'
  ff_bytes 150
  printf '\x47\x41\x00\x11\x00\x00\x01\xbd\x00\x23\x80\x80\x05\x21\x00\x07\x05\x71\x80\xff\xf0\x04\x00\x00\x00\x11\x3f\x00\x00\x0d\x1f\x20\x00\x00\x08\x0c\x0e\x89\x48\x49\x53\x54\x56\x41\xa1'
  ff_bytes 143
  printf '\x47\x41\x00\x12\x00\x00\x01\xbd\x00\x1c\x80\x80\x05\x21\x00\x11\x3d\x61\x80\xff\xf0\x04\x00\x00\x00\x0a\x3f\x00\x00\x06\x1f\x20\x00\x00\x01\x0c\xe6\x0e'
  ff_bytes 150
}
arib_ts >arib.ts
if run "ARIB caption to srt" "$FF" $Q -i arib.ts -map 0:s:0 -c:s srt arib.srt; then
  if grep -q 'HISTV' arib.srt; then ok; else bad "ARIB caption text not decoded"; fi
fi

# Teletext: PAT, PMT with the teletext descriptor, subtitle page 888 showing one
# row, then the same page erased.
ttx_ts() {
  printf '\x47\x40\x00\x10\x00\x00\xb0\x0d\x00\x01\xc1\x00\x00\x00\x01\xf0\x00\x2a\xb1\x04\xb2'
  ff_bytes 167
  printf '\x47\x50\x00\x10\x00\x02\xb0\x19\x00\x01\xc1\x00\x00\xe1\x00\xf0\x00\x06\xe1\x00\xf0\x07\x56\x05\x65\x6e\x67\x10\x88\x1a\x46\xa0\x9d'
  ff_bytes 155
  printf '\x47\x01\x00\x20\xb7\x10\x00\x00\xa9\xec\x7e\x00'
  ff_bytes 176
  printf '\x47\x41\x00\x10\x00\x00\x01\xbd\x00\xb2\x80\x84\x24\x21\x00\x05\xbf\x21\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x10\x03\x2c\xe7\xe4\xa8\xa8\x0b\x0b\xa8\x0b\xa8\x0b\x40\xa8\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x03\x2c\xe8\xe4\xa8\x31\xd0\xd0\x13\x92\xcb\x2a\x6b\x04\x2f\xa7\x37\xa7\x2f\xa7\x1f\x2f\x51\x51\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x03\x2c\xe9\xe4\xa8\xa8\x57\x57\xa8\xa8\xa8\x0b\x40\xa8\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04'
  printf '\x47\x01\x00\x20\xb7\x10\x00\x02\x09\x7c\x7e\x00'
  ff_bytes 176
  printf '\x47\x41\x00\x11\x00\x00\x01\xbd\x00\xb2\x80\x84\x24\x21\x00\x11\x3d\x61\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x10\x03\x2c\xe7\xe4\xa8\xa8\x0b\x0b\xa8\x0b\xa8\x0b\x40\xa8\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x03\x2c\xe8\xe4\xa8\xa8\x57\x57\xa8\xa8\xa8\x0b\x40\xa8\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\x04\xff\x2c'
  ff_bytes 44
}
ttx_ts >ttx.ts
if run "teletext to srt" "$FF" $Q -txt_page subtitle -txt_format text -i ttx.ts -map 0:s:0 -c:s srt ttx.srt; then
  if grep -q 'HISTV teletext' ttx.srt; then ok; else bad "teletext page text not decoded"; fi
fi

if [ -z "$PINNED" ]; then

# --- 6. iTunes atoms, AV1 captions and subtitle colour -----------------------

# be32 <number>: four big-endian bytes.
be32() {
  printf "$(printf '\\x%02x\\x%02x\\x%02x\\x%02x' \
    $(($1 >> 24 & 255)) $(($1 >> 16 & 255)) $(($1 >> 8 & 255)) $(($1 & 255)))"
}
# item <fourcc> <data type> <payload>: an ilst item as iTunes writes it. The
# fourcc and the payload are printf formats.
item() {
  len=$(printf "$3" | wc -c)
  be32 $((len + 24))
  printf "$1"
  be32 $((len + 16))
  printf data
  be32 "$2"
  be32 0
  printf "$3"
}
# add_items <mp4> <items>: append to the ilst, which ends an ffmpeg file written
# without faststart.
add_items() {
  perl -0777 -e '
    my ($file, $items) = @ARGV;
    local $/;
    open my $in, "<:raw", $file or die; my $data = <$in>;
    open my $add, "<:raw", $items or die; my $new = <$add>;
    for my $name (qw(moov udta meta ilst)) {
      my $at = rindex($data, $name) - 4;
      die "no $name" if $at < 0;
      substr($data, $at, 4) = pack("N", unpack("N", substr($data, $at, 4)) + length $new);
    }
    open my $out, ">:raw", $file or die; print $out $data, $new;
  ' "$1" "$2"
}
hex() { od -An -v -tx1 "$@" | tr -d ' \n'; }
# freeform <name> <value>: a "----" item under com.apple.iTunes, UTF-8 text.
freeform() { # <name> <value>
  be32 $((8 + 28 + 12 + ${#1} + 16 + ${#2}))
  printf -- '----'
  be32 28; printf 'mean'; be32 0; printf 'com.apple.iTunes'
  be32 $((12 + ${#1})); printf 'name'; be32 0; printf '%s' "$1"
  be32 $((16 + ${#2})); printf 'data'; be32 1; be32 0; printf '%s' "$2"
}

# "key|fourcc|data type|payload|value read back"
atom_cases() {
  for c in sort_name:sonm sort_artist:soar sort_album:soal sort_album_artist:soaa \
    sort_composer:soco sort_show:sosn category:catg account_id:apID purchase_date:purd \
    store_description:sdes owner:ownr 'xid:xid ' product_id:prID release_date:rldt \
    rating_percent:rate 'work:\xa9wrk' 'movement_name:\xa9mvn' 'narrator:\xa9nrt' \
    'publisher:\xa9pub' 'conductor:\xa9con' 'soloist:\xa9sol' 'arranger:\xa9arg' \
    'art_director:\xa9ard' 'sound_engineer:\xa9sne' 'executive_producer:\xa9xpd' \
    'song_description:\xa9des' 'acknowledgement:\xa9cak' 'equalizer:\xa9equ' \
    'liner_notes:\xa9lnt' 'phonogram_rights:\xa9phg' 'thanks:\xa9thx' 'lyricist:\xa9aut' \
    'encoded_by:\xa9enc' 'director:\xa9dir' 'subtitle:\xa9st3' 'original_artist:\xa9ope' \
    'producer:\xa9prd' 'performers:\xa9prf' 'make:\xa9mak' 'model:\xa9mod' \
    'original_source:\xa9src' 'original_format:\xa9fmt' 'playback_requirements:\xa9req' \
    'disclaimer:\xa9dis' 'host_computer:\xa9hst' 'warning:\xa9wrn' 'URL:\xa9url' \
    'edit_date:\xa9ed1' 'chapter:\xa9chp'; do
    printf '%s|%s|1|v-%s|v-%s\n' "${c%%:*}" "${c#*:}" "${c%%:*}" "${c%%:*}"
  done
  cat <<'CASES'
podcast_url|purl|1|http://example.org/\xc3\xa9|http://example.org/é
episode_uid|egid|1|guid-1|guid-1
account_type|akID|21|\x01|1
rating|rtng|21|\x04|4
podcast|pcst|21|\x01|1
itunes_u|itnu|21|\x01|1
show_movement|shwm|21|\x01|1
movement|\xa9mvi|21|\x01\x2c|300
movement_count|\xa9mvc|21|\x01\x90|400
tmpo|tmpo|21|\x01\x2c|300
itunes_catalog_id|cnID|21|\xfe\xdc\xba\x98|4275878552
itunes_artist_id|atID|21|\x01\x02\x03\x04|16909060
itunes_genre_id|geID|21|\x00\x00\x10\x00|4096
itunes_storefront_id|sfID|21|\x00\x02\x30\x5f|143455
itunes_composer_id|cmID|21|\x00\x00\x01\x00|256
itunes_album_id|plID|21|\x00\x00\x00\x01\x00\x00\x00\x02|4294967298
CASES
}

if run "mp4 to add atoms to" "$FF" $Q -i h264.mp4 -c copy -metadata title=Film itunes.mp4; then
  atom_cases >cases.txt
  : >items.bin
  while IFS='|' read -r key fourcc type payload value; do
    item "$fourcc" "$type" "$payload" >>items.bin
  done <cases.txt
  # Freeform atoms named like a key stay freeform, beside the atom or alone.
  freeform CONDUCTOR other >ff1.bin
  freeform isrc abc >ff2.bin
  freeform sort_name alone >ff3.bin
  cat ff1.bin ff2.bin ff3.bin >>items.bin
  # ... and one that comes before the atom whose key it differs from in case.
  freeform NARRATOR first >ff4.bin
  cat ff4.bin items.bin >ordered.bin && mv ordered.bin items.bin
  add_items itunes.mp4 items.bin
  "$FP" -v error -show_entries format_tags -of default=nw=1 itunes.mp4 2>/dev/null | tr -d '\r' >itunes.txt
  while IFS='|' read -r key fourcc type payload value; do
    if grep -qxF "TAG:$key=$value" itunes.txt; then ok; else bad "atom not read as $key=$value"; fi
  done <cases.txt
  if run "remux of iTunes atoms" "$FF" $Q -i itunes.mp4 -map 0 -c copy itunes2.mp4; then
    hex itunes2.mp4 >out.hex
    while IFS='|' read -r key fourcc type payload value; do
      if grep -qF "$(item "$fourcc" "$type" "$payload" | hex)" out.hex; then
        ok
      else
        bad "$key atom not written back byte for byte"
      fi
    done <cases.txt
    for f in ff1 ff2 ff3 ff4; do
      if grep -qF "$(hex $f.bin)" out.hex; then ok; else bad "freeform atom $f not written back"; fi
    done
  fi
fi

# purl and egid under type 0, as AtomicParsley writes them, are UTF-8 too.
if run "mp4 to add type 0 text to" "$FF" $Q -i h264.mp4 -c copy -metadata title=Film zero.mp4; then
  { item purl 0 'http://example.org/\xc3\xa9'; item egid 0 '\xc3\xa9'; } >items.bin
  add_items zero.mp4 items.bin
  "$FP" -v error -show_entries format_tags -of default=nw=1 zero.mp4 2>/dev/null | tr -d '\r' >zero.txt
  for want in podcast_url=http://example.org/é episode_uid=é; do
    if grep -qxF "TAG:$want" zero.txt; then ok; else bad "type 0 text not read: $want"; fi
  done
fi

# Integers are read whole at any width, and written at the width iTunes uses.
if run "mp4 to add wide integers to" "$FF" $Q -i h264.mp4 -c copy -metadata title=Film wide.mp4; then
  { item stik 21 '\x00\x00\x00\x0a'; item cpil 21 '\x00\x01'; item tmpo 21 '\x00\x01\x00\x00'
    item tvsn 21 '\x00\x00\x00\x00\x00\x00\x07\xe4'; } >items.bin
  add_items wide.mp4 items.bin
  "$FP" -v error -show_entries format_tags -of default=nw=1 wide.mp4 2>/dev/null | tr -d '\r' >wide.txt
  for want in media_type=10 compilation=1 tmpo=65536 season_number=2020; do
    if grep -qxF "TAG:$want" wide.txt; then ok; else bad "wide integer not read: $want"; fi
  done
  if run "remux of wide integers" "$FF" $Q -i wide.mp4 -map 0 -c copy wide2.mp4; then
    hex wide2.mp4 >out.hex
    for want in "$(item stik 21 '\x0a' | hex)" "$(item cpil 21 '\x01' | hex)" \
      "$(item tmpo 21 '\x00\x01\x00\x00' | hex)" "$(item tvsn 21 '\x00\x00\x07\xe4' | hex)"; do
      if grep -qF "$want" out.hex; then ok; else bad "integer atom not written: $want"; fi
    done
  fi
fi

# disk is six bytes of data, trkn eight; a total without a number is kept.
if run "mp4 track and disc totals" "$FF" $Q -i h264.mp4 -c copy \
  -metadata track=0/12 -metadata disc=1/2 totals.mp4; then
  hex totals.mp4 >out.hex
  for want in "$(item trkn 0 '\x00\x00\x00\x00\x00\x0c\x00\x00' | hex)" \
    "$(item disk 0 '\x00\x00\x00\x01\x00\x02' | hex)"; do
    if grep -qF "$want" out.hex; then ok; else bad "track or disc atom not written: $want"; fi
  done
fi

# A value that is not a number is left out of an integer atom.
if run "mp4 with non-numeric rating" "$FF" $Q -i h264.mp4 -c copy -metadata rating=PG pg.mp4; then
  if LC_ALL=C grep -aqE 'rtng|PG' pg.mp4; then bad "non-numeric rating written"; else ok; fi
fi

# Closed captions survive an AV1 encode, each on its own frame. The source is
# one H.264 picture, nine times over, each behind an ATSC A/53 SEI holding a
# caption pair of its own.
a53_sei() { # <n>: 1 to 9
  printf '\x00\x00\x00\x01\x06\x04\x0e\xb5\x00\x31GA94\x03\x41\xff\xfc\x20'
  printf "\\x2$1"
  printf '\xff\x80'
}
# captioned <file>: the number of frames the decoder attaches captions to.
captioned() {
  "$FP" -v error -select_streams v:0 -show_frames -show_entries frame_side_data=side_data_type "$1" 2>/dev/null |
    grep -c 'Closed Captions'
}
# cc_pairs <file>: the caption bytes of all frames, in display order.
cc_pairs() {
  "$FF" $Q -f lavfi -i "movie=$1[out0+subcc]" -map 0:s -c copy -f data - 2>/dev/null | hex
}
if run "one-picture raw h264" "$FF" $Q -f lavfi -i "$SRC_V" -frames:v 1 -c:v libx264 -preset ultrafast \
  -pix_fmt yuv420p -f h264 one.h264; then
  for i in 1 2 3 4 5 6 7 8 9; do a53_sei $i; cat one.h264; done >captions.h264
  if [ "$(captioned captions.h264)" = 9 ]; then ok; else bad "caption source not read"; fi
  if run "libsvtav1 encode of captions" "$FF" $Q -i captions.h264 -c:v libsvtav1 -preset 12 -crf 40 captions.mkv; then
    n=$(captioned captions.mkv)
    if [ "$n" = 9 ]; then ok; else bad "captions on $n of 9 AV1 frames"; fi
    want=$(cc_pairs captions.h264)
    case $want in
      *fc2021*fc2029*) ok ;;
      *) bad "caption source pairs not extracted" ;;
    esac
    if [ "$(cc_pairs captions.mkv)" = "$want" ]; then ok; else bad "AV1 captions changed or reordered"; fi
  fi
  if run "libsvtav1 encode without captions" "$FF" $Q -i captions.h264 -c:v libsvtav1 -preset 12 -crf 40 \
    -a53cc 0 nocaptions.mkv; then
    n=$(captioned nocaptions.mkv)
    if [ "$n" = 0 ]; then ok; else bad "-a53cc 0 left captions on $n frames"; fi
  fi
fi

# SRT font colours reach the mov_text style records, and tags inside and around
# them keep their own face.
printf '%s\r\n' 1 '00:00:00,000 --> 00:00:00,200' '<font color="#ff0000">red</font>' '' \
  2 '00:00:00,200 --> 00:00:00,400' '<font color="#00ff00"><i>ab</i>cd</font>' '' \
  3 '00:00:00,400 --> 00:00:00,600' '<i><font color="#0000ff">ef</font>gh</i>' '' >colour.srt
if run "coloured srt to mov_text" "$FF" $Q -i colour.srt -c:s mov_text colour.mp4; then
  hex colour.mp4 >colour.hex
  # start, end, font, face, size, RGBA
  for want in 000000030001'00..'ff0000ff 000000020001'02..'00ff00ff 000200040001'00..'00ff00ff \
    000000020001'02..'0000ffff 000200040001'02..'ffffffff; do
    if grep -q "$want" colour.hex; then ok; else bad "mov_text style record missing: $want"; fi
  done
fi

# A closed tag, or a reset, goes back to the style: never to size 0, and never
# keeping what came before. Each file is one cue; "styl" counts its records.
printf '%s\r\n' 1 '00:00:00,000 --> 00:00:00,200' '<font size="30">ab</font>cd <b>e</b>f' '' >size.srt
ass_cue() { # <text>: a one-cue script in a plain style of size 16
  printf '%s\n' '[Script Info]' 'ScriptType: v4.00+' '' '[V4+ Styles]' \
    'Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding' \
    'Style: Default,Arial,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1' \
    '' '[Events]' 'Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text'
  printf 'Dialogue: 0,0:00:00.00,0:00:00.20,Default,,0,0,0,,%s\n' "$1"
}
ass_cue '{\fs40}ab{\fs}cd {\b1}e{\b0}f' >fs.ass
ass_cue '{\i1\c&H0000FF&}ab{\rNope}cd' >reset.ass
# styles <label> <file> <record count> <record>...
styles() {
  label=$1 src=$2 count=$3
  shift 3
  run "$label to mov_text" "$FF" $Q -i "$src" -c:s mov_text styles.mp4 || return
  hex styles.mp4 >styles.hex
  if grep -q "7374796c000$count" styles.hex; then ok; else bad "$label: not $count style records"; fi
  for want; do
    if grep -q "$want" styles.hex; then ok; else bad "$label: style record missing: $want"; fi
  done
}
styles "font size then plain" size.srt 2 00000002000100'1e'ffffffff 00050006000101'10'ffffffff
styles "\\fs with no value" fs.ass 2 00000002000100'28'ffffffff 00050006000101'10'ffffffff
styles "\\r to an unknown style" reset.ass 1 00000002000102'10'ff0000ff

# A freeform atom named like a key is still com.apple.iTunes after a trip
# through Matroska, which puts tag names in capitals.
if run "mp4 to add freeform atoms to" "$FF" $Q -i h264.mp4 -c copy -metadata title=Film names.mp4; then
  { freeform publisher Acme; freeform director Jane; freeform subtitle Sub; } >items.bin
  add_items names.mp4 items.bin
  if run "freeform atoms into mkv" "$FF" $Q -i names.mp4 -map 0 -c copy names.mkv &&
    run "freeform atoms back into mp4" "$FF" $Q -i names.mkv -map 0 -c copy names2.mp4; then
    hex names2.mp4 >out.hex
    for f in "publisher Acme" "director Jane" "subtitle Sub"; do
      freeform $f >ff.bin
      if grep -qF "$(hex ff.bin)" out.hex; then ok; else bad "freeform atom changed by mkv: $f"; fi
    done
  fi
fi

# Type 0 text in an ilst is UTF-8 where it can be; MacRoman only where not.
if run "mp4 to add type 0 titles to" "$FF" $Q -i h264.mp4 -c copy -metadata title=Film plain.mp4; then
  { item '\xa9wrk' 0 'Caf\xc3\xa9'; item '\xa9mvn' 0 'Caf\x8e'; } >items.bin
  add_items plain.mp4 items.bin
  "$FP" -v error -show_entries format_tags -of default=nw=1 plain.mp4 2>/dev/null | tr -d '\r' >plain.txt
  for want in work=Café movement_name=Café; do
    if grep -qxF "TAG:$want" plain.txt; then ok; else bad "type 0 text not read: $want"; fi
  done
fi

# A beats-per-minute value with a fraction keeps its whole number.
if run "mp4 with fractional tmpo" "$FF" $Q -i h264.mp4 -c copy -metadata tmpo=120.5 bpm.mp4; then
  if hex bpm.mp4 | grep -qF "$(item tmpo 21 '\x00\x78' | hex)"; then ok; else bad "tmpo=120.5 not written as 120"; fi
fi

# A freeform atom is not lost to a number or track atom read after it under a
# name differing only in case.
if run "mp4 to add rating atoms to" "$FF" $Q -i h264.mp4 -c copy -metadata title=Film rated.mp4; then
  { freeform RATING PG-13; freeform TRACK x; item rtng 21 '\x04'
    item trkn 0 '\x00\x00\x00\x01\x00\x02\x00\x00'; } >items.bin
  add_items rated.mp4 items.bin
  if run "remux of rating atoms" "$FF" $Q -i rated.mp4 -map 0 -c copy rated2.mp4; then
    hex rated2.mp4 >out.hex
    for f in "RATING PG-13" "TRACK x"; do
      freeform $f >ff.bin
      if grep -qF "$(hex ff.bin)" out.hex; then ok; else bad "freeform atom lost: $f"; fi
    done
  fi
fi

fi # HISTV_VERIFY_PINNED

# --- Summary ------------------------------------------------------------------

TOTAL=$((NPASS + NFAIL))
if [ "$NFAIL" -eq 0 ]; then
  echo "verify.sh: PASS ($NPASS/$TOTAL checks, $PLATFORM)"
  exit 0
fi
echo "verify.sh: FAIL ($NFAIL of $TOTAL checks, $PLATFORM): $FAILED" >&2
exit 1
