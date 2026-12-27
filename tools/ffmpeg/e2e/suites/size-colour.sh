#!/usr/bin/env bash
# Suite: frame size and colour metadata. Sourced by run.sh.
#
# Several hardware encoders write a padded or aligned size into the bitstream
# while the container keeps the requested one, so the file looks right to ffprobe
# and wrong to a decoder. Each (encoder, size) encode is checked two ways:
#   container  what ffprobe reports for the stream
#   decoded    the size of the first frame the decoder produces
# The command line must name the forced encoder, except for a hardware AV1
# encoder that pads the size: then libsvtav1, with the reason in the log.
# Colour for a hardware AV1 encoder is checked at a size it writes exactly.
# Sizes: 640x360 and 1920x1080 (the heights AMD VCN pads), and 1000x562 (neither
# dimension aligned). Software encoders run too, as the control.
#
# Colour: a PQ/BT.2020 source kept as HDR (--hdr) must come out 10-bit with the
# same primaries, transfer and matrix, in the container and in the bitstream; an
# SDR BT.709 source must stay BT.709.

SIZES="640x360 1920x1080 1000x562"
FR=24

for sz in $SIZES; do
  w=${sz%x*}
  h=${sz#*x}
  gen_sdr "$w" "$h" $FR h264 "$WORK/src/sc-sdr-$sz-h264.mkv" || skip "sources $sz" "cannot make an H.264 source with $GEN_FFMPEG"
  gen_sdr "$w" "$h" $FR av1 "$WORK/src/sc-sdr-$sz-av1.mkv" || skip "sources $sz" "cannot make an AV1 source with $GEN_FFMPEG"
done

# colour_check <name> <file> <primaries> <transfer> <space> [xfail-reason]
colour_check() {
  local got
  got="$(probe_v "$2" color_primaries)/$(probe_v "$2" color_transfer)/$(probe_v "$2" color_space)"
  expect_eq "$1: container colour" "$got" "$3/$4/$5" "${6:-}"
  got="$(frame_v "$2" color_primaries)/$(frame_v "$2" color_transfer)/$(frame_v "$2" color_space)"
  expect_eq "$1: bitstream colour" "$got" "$3/$4/$5" "${6:-}"
}

for spec in \
  "h264 libx264 h264_vaapi h264_vulkan" \
  "hevc libx265 hevc_vaapi hevc_vulkan" \
  "av1 libsvtav1 av1_vaapi av1_vulkan"; do
  set -- $spec
  fam=$1
  shift
  for enc in "$@"; do
    if ! enc_usable "$enc"; then
      skip "$enc" "$(why_not "$enc")"
      continue
    fi
    fam_args="-c $fam"
    srcfam=h264
    if [ "$fam" = av1 ]; then fam_args="--preserve-av1"; srcfam=av1; fi

    for sz in $SIZES; do
      name="$enc $sz"
      # shellcheck disable=SC2086
      run_cli "sc-$enc-$sz" "$WORK/src/sc-sdr-$sz-$srcfam.mkv" $fam_args -e "$enc" -b 1
      cli_ok "$name" || continue
      want=$(expected_encoder "$enc" "${sz%x*}" "${sz#*x}")
      expect_encoder "$name" "$want"
      [ "$want" = "$enc" ] || expect_log "$name: the log gives the reason" "$enc cannot write $sz exactly - using $want"
      expect_eq "$name: container size" "$(probe_v "$CLI_OUT" width)x$(probe_v "$CLI_OUT" height)" "$sz"
      expect_eq "$name: decoded size" "$(frame_v "$CLI_OUT" width)x$(frame_v "$CLI_OUT" height)" "$sz"
    done

    # SDR and HDR colour, HDR for HEVC and AV1 only (no 10-bit H.264).
    csz=$(exact_size "$enc")
    if [ -z "$csz" ]; then
      skip "$enc colour" "no candidate size is written exactly"
      continue
    fi
    cw=${csz%x*}
    ch=${csz#*x}
    sdr="$WORK/src/sc-sdr-$csz-$srcfam.mkv"
    [ -f "$sdr" ] || gen_sdr "$cw" "$ch" $FR "$srcfam" "$sdr" || skip "sources $csz" "cannot make an SDR source with $GEN_FFMPEG"
    run_cli "sc-$enc-sdr-colour" "$sdr" $fam_args -e "$enc" -b 1
    if cli_ok "$enc SDR"; then
      expect_encoder "$enc SDR" "$enc"
      expect_eq "$enc SDR: pix_fmt" "$(probe_v "$CLI_OUT" pix_fmt)" yuv420p
      colour_check "$enc SDR" "$CLI_OUT" bt709 bt709 bt709
    fi
    [ "$fam" = h264 ] && continue
    pqfam=hevc
    [ "$fam" = av1 ] && pqfam=av1
    pq="$WORK/src/sc-pq-$csz-$pqfam.mkv"
    [ -f "$pq" ] || gen_pq "$cw" "$ch" $FR $pqfam "$pq" || skip "sources pq" "cannot make a PQ source with $GEN_FFMPEG"
    # shellcheck disable=SC2086
    run_cli "sc-$enc-hdr" "$pq" $fam_args -e "$enc" -b 1 --hdr
    if cli_ok "$enc HDR"; then
      expect_encoder "$enc HDR" "$enc"
      expect_eq "$enc HDR: pix_fmt" "$(probe_v "$CLI_OUT" pix_fmt)" yuv420p10le
      colour_check "$enc HDR" "$CLI_OUT" bt2020 smpte2084 bt2020nc
    fi
  done
done
