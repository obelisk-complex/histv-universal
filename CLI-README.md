# histv-cli

Command-line batch video encoder - the headless companion to [Honey, I Shrunk The Vids](https://github.com/obelisk-complex/histv-universal).

It uses the same encoding engine as the desktop app. It picks the codec and container for each file, keeps Dolby Vision and HDR10+ metadata, uses your GPU if available, handles each audio track separately, copies network files locally in groups before encoding, watches disk space and checks output sizes. It is intended for servers and scripts.

The full reference is the man page: [`man/histv-cli.1`](man/histv-cli.1) (`man -l man/histv-cli.1`).

In a terminal, the CLI shows a queue table during encoding with the GUI's columns: file, sizes, resolution, HDR, bitrates and status. `verbose` and `quiet` log levels print line by line instead.

#### Sonarr and Radarr

See the [Sonarr and Radarr guide](Sonarr-Radarr-Integration.md).

## Installation

Download the binary from the [Releases page](https://github.com/obelisk-complex/histv-universal/releases) and place it on your PATH. On Linux and macOS, run `chmod +x histv-cli-*`. The Linux and macOS `-full` archives include the man page.

**Requirements:** ffmpeg and ffprobe, on your PATH or beside `histv-cli` (the `-full` archives include them). The CLI does not download ffmpeg; install it with your package manager. Dolby Vision profile 7, and any Dolby Vision file when your ffmpeg cannot write Dolby Vision itself, also need MP4Box (GPAC) on your PATH (`apt install gpac`, `brew install gpac`, etc.). Without it those files fall back to HDR10. HISTV's own ffmpeg build can write Dolby Vision itself.

<details>
<summary><strong>Building from source</strong></summary>

```bash
cargo build --manifest-path src-tauri/Cargo.toml --release --bin histv-cli --no-default-features --features cli
```

No dependency on Tauri, GTK, WebKit, or any GUI framework.

</details>

## Quick start

```bash
# Encode a folder with defaults (auto codec, 4Mbps)
histv-cli /path/to/videos/

# Print the plan without encoding
histv-cli --dry-run /path/to/videos/

# Custom settings
histv-cli --codec hevc --bitrate 3 --output /encoded/ /path/to/videos/

# Multiple inputs
histv-cli --bitrate 3 file1.mkv file2.mp4 /folder/

# Precision mode with CRF
histv-cli --precision --rc crf --bitrate 3 /path/to/videos/

# H.264, AAC, MP4 for device compatibility
histv-cli --compat /path/to/videos/

# Keep AV1 sources as AV1
histv-cli --preserve-av1 /path/to/videos/

# From a saved job file
histv-cli --job batch.json

# Unattended (scripts, cron)
histv-cli --overwrite skip --fallback yes /path/to/videos/ 2>&1 | tee encode.log
```

## What it does with each file

The target codec follows the source:

| Source codec | Target codec |
|-------------|-------------|
| H.264 | H.264 |
| HEVC | HEVC |
| AV1 (with `--preserve-av1`) | AV1 |
| AV1 (without `--preserve-av1`) | HEVC |
| Anything else (MPEG-2, VP9, etc.) | HEVC |
| Any, with `--compat` | H.264 |

Then the bitrate decides:

| Source | Result |
|-----------|-------------|
| At or below the target bitrate, any codec | Video **copied** |
| Up to 15% above the target, already in the target codec | Video **copied** |
| Above that | **Encoded** to the target bitrate (VBR) |
| Unknown bitrate | **Encoded** at constant quality (QP or CRF) |
| GIF, APNG or animated WebP | **Encoded** at constant quality, or to the target bitrate if above it |

With `--compat`, a source that is not 8-bit 4:2:0 H.264 is always re-encoded. Converting HDR to SDR also re-encodes. Without `--compat`, sources with more than 8 bits are written as 10-bit; hardware H.264 encoders cannot, so libx264 is used. If an output has fewer bits than the original (12-bit and 16-bit sources are written as 10-bit), the original is kept.

If an encode is larger than its source by more than the expected container overhead, the CLI discards it and remuxes the source into the new container.

### Dolby Vision and HDR10+

Unless `--no-hdr` is given, the CLI keeps Dolby Vision and HDR10+ metadata through re-encoding:

| Source | Tools needed | Result |
|--------|-------------|--------|
| Dolby Vision profile 5 or 8, libx265 | ffmpeg with native Dolby Vision coding (HISTV's own build) | ffmpeg writes the Dolby Vision data. Audio, subtitles and the MKV container are kept. Profile 5 stays profile 5. |
| Dolby Vision profile 5, 7 or 8, hardware HEVC encoder | MP4Box on PATH | The hardware encoder is kept and a re-encoded file is written as MP4. Profile 5 and 7 are written as profile 8.1. |
| Dolby Vision profile 7, or profile 5 or 8 with an ffmpeg that cannot write Dolby Vision | MP4Box on PATH | A re-encoded file is written as MP4. Profile 5 and 7 are written as profile 8.1. |
| Dolby Vision without the tools above | None | Falls back to the HDR10 base layer. Warning logged. Profile 5 has no HDR10 base layer, so that fallback does not look right. |
| HDR10+, libx265 | An ffmpeg whose libx265 can write HDR10+ (HISTV's own build can) | libx265 writes the dynamic metadata. |
| HDR10+, hardware HEVC encoder | None | The metadata is injected after encoding. |
| HDR10+, H.264 or AV1 output | None | Static HDR10 only. |
| HDR10 / HLG | None | Preserved as-is. |

A re-encode that does not keep all of a file's Dolby Vision or HDR10+ metadata never removes the original. This covers a failed or incomplete step, a missing tool, an encoder or codec that cannot carry the metadata, and `--no-hdr` or `--compat`. A Dolby Vision or HDR10+ step also fails if the packaged output changes the picture or sound timing or lacks an audio or subtitle track, or if the picture count does not match the HDR10+ metadata. A variable frame rate source cannot be kept by HDR10+ injection or MP4Box packaging for this reason. A stream copy keeps the metadata and is not affected.

- `--output-mode replace`: nothing is replaced, no output is left, the file is shown as `Not converted` and counts as failed (exit code 1).
- `--output-mode folder` or `beside`: the output is written with a warning and the file is shown as `Metadata lost`. `--delete-source` and `--disk-limit` do not delete its source.

Before `--output-mode replace` or `--delete-source` removes an original, the whole original is decoded and compared with the output. On a read error, a short output, a missing track or a lost forced subtitle flag, the original is kept, the file is shown as `Original kept`, and it counts as failed.

`--compat` writes subtitles into the MP4 as plain timed text: ASS/SSA styling, positioning and attached fonts are not carried, and lines that overlap are merged so each stays up for its full time. Originals are still replaced or deleted. With `--container mp4` alone, a file with ASS/SSA subtitles or attached fonts keeps its original.

A Dolby Vision file that only needs copying goes in the `--container` asked for, without MP4Box. The CLI checks that the copy still has its Dolby Vision record. If your ffmpeg cannot write the record into that container (ffmpeg 4.4 writes none into MKV), the file is left as it is and shown as "Not converted".

On Linux, a VAAPI encoder is replaced by libx265 for Dolby Vision. See the [main README](README.md#dolby-vision-and-hdr10) for the full routing table.

The plan table shows each file's source size, estimated output size, resolution, HDR type (DV5, DV7, DV8, HDR10+, HDR10, HLG, SDR), source bitrate and target bitrate. Below it, warnings list files that will lose Dolby Vision or HDR10+ metadata.

## Options

<details>
<summary><strong>Input</strong></summary>

| Flag | Description |
|------|-------------|
| `[INPUTS]...` | Files and folders to encode |
| `-j, --job <FILE>` | Load settings and files from a JSON job file |
| `--export-job <FILE>` | Write the current flags and inputs to a job file, then exit |

</details>

<details>
<summary><strong>Video</strong></summary>

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --codec <CODEC>` | `auto` | `auto` (follow the source), `hevc` or `h264` |
| `-e, --encoder <NAME>` | auto | Use one encoder for every file (e.g. `hevc_nvenc`, `hevc_vulkan`, `hevc_d3d12va`, `libx265`) |
| `--device <CARD>` | auto | Encode on one graphics card (Linux). The run stops if it is absent or cannot encode. Without it, a short speed test picks the fastest card and the result is kept. |
| `--list-devices` | | List the graphics cards and exit |
| `-b, --bitrate <MBPS>` | `4` | Target video bitrate in Mbps |
| `--peak-multiplier <MULT>` | `1.5` | VBR peak as a multiple of the target (1 or less means 1.5) |
| `--rc <MODE>` | `qp` | Constant-quality mode: `qp` or `crf` |
| `--qp-i <N>` | `20` | QP for I-frames, 0-51 (lower: better quality, larger file) |
| `--qp-p <N>` | `22` | QP for P-frames, 0-51 |
| `--crf <N>` | `20` | CRF, 0-51, software encoders only |
| `--hdr` | on | Keep HDR |
| `--no-hdr` | | Convert HDR to SDR with tone mapping |
| `--compat` | | H.264 video and AAC audio in MP4. Conflicts with `--preserve-av1`. |
| `--preserve-av1` | | Keep AV1 sources as AV1. Conflicts with `--compat`. |
| `--full-colour` | `preserve` | Full colour (4:4:4) source with a GPU encoder chosen. `preserve` encodes on the CPU: preserves all colour data, takes longer than the GPU. `fast` encodes on the GPU: fast, loses 75% of the colour data. |
| `--interlaced` | `h264` | Interlaced source headed for HEVC or AV1, which drop the interlaced label. `h264`: stays interlaced, larger file. `keep-codec`: smaller file, but moving edges can show comb-shaped lines. `skip`: the file is not converted. |
| `--data-loss` | `keep` | With replace or delete source, a file that would lose extra data (colour detail, captions, transparency, subtitle styling and forced marks, picture subtitles in MP4, track names and tags, Dolby Vision, HDR10+, 3D layout, data tracks, attached files). `keep`: writes a new file and keeps the original. `convert`: goes ahead and loses it. `skip`: the file is not converted. |

</details>

<details>
<summary><strong>Audio</strong></summary>

| Flag | Default | Description |
|------|---------|-------------|
| `-a, --audio <CODEC>` | `auto` | `auto`, `copy`, `ac3`, `eac3` or `aac`. See below. |
| `--audio-cap <KBPS>` | `640` | Highest audio bitrate per track. `--audio copy` ignores it. |

- `auto`: tracks at or below the cap are copied. Tracks above it are re-encoded in the same codec at the cap. Codecs with no ffmpeg encoder (DTS, TrueHD), and codecs MP4 cannot hold, become EAC3.
- `copy`: every track is copied. In MP4, a track MP4 cannot hold becomes EAC3 at the cap. In MKV, Blu-ray, DVD and other PCM that MKV cannot hold becomes FLAC (at most 24 bits).
- `ac3`, `eac3`: a track already in that codec, at or below the cap, is copied. Others are converted at their own bitrate, at least 192 kbps (448 kbps above stereo), never above the cap (AC3 stops at 640 kbps). A track of unknown bitrate is converted at the cap. These codecs stop at 5.1 and lack some layouts (6.0, 6.0(front), hexagonal): a track they cannot carry in full keeps its original codec; if the container cannot hold that, it becomes FLAC in MKV or a 5.1 downmix in MP4.
- `aac`: every track that is not AAC at or below the cap becomes AAC.

With `--compat`, audio is always AAC. Each track the choice could not apply to is noted in the log and in the `--dry-run` plan. A track with an unrecognised codec is left out of the output, whatever the choice.

</details>

<details>
<summary><strong>Output</strong></summary>

| Flag | Default | Description |
|------|---------|-------------|
| `-o, --output <DIR>` | `./output` | Folder for encoded files (in `folder` mode) and logs (in every mode). In `folder` mode a folder search does not look inside it. |
| `--output-mode <MODE>` | `folder` | `folder` (use `--output`), `beside` (an `output` folder next to each source; a folder search skips a file there that has the same name, extension aside, as a video beside the folder), `replace` (swap the source) |
| `--container <FMT>` | `auto` | `auto` (MP4 for .mp4 and .m4v sources, MKV for the rest), `mkv`, `mp4`. MP4 keeps text subtitles only. |
| `--overwrite <POLICY>` | `ask` | When another file is at the output path: `ask`, `yes`, `skip`. A file that appears there during an encode is left alone |
| `--delete-source` | | Delete each source after a successful encode, except where [Dolby Vision or HDR10+ metadata was lost](#dolby-vision-and-hdr10) |

When the output folder is inside a folder you named as an input, or contains one, a file already in the output folder is never replaced, whatever `--overwrite` says: it may be an original. This includes the default `./output` when you encode `.`, and `beside` mode on a folder, so to encode a file again, move or rename the earlier encode or use an output folder outside your inputs.

</details>

<details>
<summary><strong>Performance</strong></summary>

| Flag | Default | Description |
|------|---------|-------------|
| `--precision` | | Software encoder; see [Precision mode](#precision-mode) |
| `--threads <N>` | `0` | CPU threads for ffmpeg, 0-64 (0: ffmpeg chooses) |
| `--low-priority` | | Run ffmpeg at below-normal priority |

</details>

<details>
<summary><strong>Behaviour</strong></summary>

| Flag | Default | Description |
|------|---------|-------------|
| `--dry-run` | | Print the plan without encoding. With `--repair-tags` or `--deep-repair`, list what would be repaired without writing |
| `--repair-tags` | | Rewrite stale MKV statistics tags in the input files, then exit. |
| `--deep-repair` | | Like `--repair-tags`, reading every packet for exact byte and frame counts |
| `--fallback <POLICY>` | `ask` | When a hardware encoder fails: `ask`, `yes` (retry in software), `no` (stop). Asked once per batch. With a forced hardware encoder (`--encoder`), `no` also fails a file it cannot take, instead of using another encoder: one below the card's minimum size, 10-bit on an 8-bit encoder, an AV1 size it cannot write exactly, or Dolby Vision that needs a different encoder. |
| `--remote <POLICY>` | `auto` | Local copies of sources: `auto` (network drives), `always`, `never` |
| `--local-tmp <DIR>` | | Folder for local copies of network files. Overrides `HISTV_TMP`. |
| `--disk-limit <PCT>` | `off` | Pause when the output drive reaches this usage (50-99). Turns on `--delete-source`. |
| `--disk-resume <PCT>` | start level | Resume when free space reaches this percentage of the drive |
| `--post-command <CMD>` | | Run a shell command when the batch ends, unless it was cancelled |
| `--save-log` | | Write a log file to the `--output` folder (which must exist in `replace` and `beside` modes) |
| `--log-level <LEVEL>` | `normal` | `quiet`, `normal`, `verbose` |

</details>

## Temporary files

Encodes are written to a hidden `.histv-tmp` folder beside their destination and moved into place when finished. After a crash, you can delete that folder by hand once no HISTV is running. It can hold a finished encode that could not be moved into place; the log names it.

A `*.histv-bak-*` file beside a source is the original, set aside during a `replace` swap. If one remains after a crash, rename it back.

## Sonarr and Radarr in replace mode

A changed extension (for example .mkv to .mp4) makes Sonarr and Radarr see the old file as missing, and they may delete the sidecar files they track. See [the guide](Sonarr-Radarr-Integration.md#changed-extensions-and-sidecar-files).

## Precision mode

`--precision` uses the software encoder. With `--rc crf`, constant-quality encodes also get:

- three 10-second test encodes (files of 2 minutes or more), switching to QP if the estimate exceeds the source bitrate
- a peak bitrate cap of `--bitrate` times `--peak-multiplier`
- a lookahead set by system RAM:

| RAM | Method |
|----------|-------------|
| 16 GB or more | 250-frame lookahead, one pass |
| 8-16 GB | 120-frame lookahead, one pass |
| Under 8 GB | Two passes |

The desktop app's Precision checkbox selects CRF itself; on the command line, add `--rc crf`.

## Job files

<details>
<summary><strong>Format and example</strong></summary>

A JSON file holding settings and a `files` array. Every field is optional. A field in the job file overrides the matching command-line flag; `files` are added to the inputs on the command line. Unknown keys are ignored, and so is `postCommand`.

```json
{
  "files": ["/srv/media/movies/", "/srv/media/clips/holiday.mkv"],
  "codec": "auto",
  "bitrate": 4,
  "peakMultiplier": 1.5,
  "rateControl": "qp",
  "qpI": 20,
  "qpP": 22,
  "audioCodec": "auto",
  "audioBitrateCap": 640,
  "output": "/srv/media/encoded/",
  "outputMode": "folder",
  "container": "auto",
  "overwrite": "ask",
  "deleteSource": false,
  "compat": false,
  "preserveAv1": false,
  "fallback": "ask",
  "remote": "auto",
  "precisionMode": false,
  "threads": 0,
  "lowPriority": false,
  "saveLog": true
}
```

Write a job file from your current flags:

```bash
histv-cli --export-job my-batch.json --codec hevc --bitrate 8 /srv/media/
```

</details>

## Network drive handling

<details>
<summary><strong>Details</strong></summary>

Files on a network share (NFS, SMB, sshfs, etc.) are copied to local storage in waves before encoding, so the network does not limit the encoder. Each wave is sized to the free space, encoded, copied back where the output belongs on the share, and cleaned up. Local files are encoded in place.

| `--remote` value | Files on a network drive | Files on local disk |
|------------------|-------------------------|---------------------|
| `auto` (default) | Staged locally in waves | Encoded in place |
| `always` | Staged locally in waves | Staged locally in waves |
| `never` | Encoded in place | Encoded in place |

Detection is automatic. Copies go to `histv-staging` in your system temp directory; `--local-tmp <DIR>` or the `HISTV_TMP` environment variable moves them, the option taking precedence. `--dry-run` shows the staging plan when remote files are present. Local copies go in per-run `.histv-tmp-*` subfolders; a crash or power cut can leave one behind, holding a copy as large as the source. Delete it once no HISTV is running.

</details>

## Signal handling

| Key | Result |
|--------|-------------|
| Ctrl+C | Cancels the current file and continues with the next |
| Ctrl+C twice within 2 seconds | Cancels the batch |

Both remove partial output and temporary copies. Ending the process another way (for example `kill`) can leave them behind.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | No file failed to encode (also `--dry-run`, `--repair-tags`, `--export-job`). Files that could not be probed are left out and do not change the code. |
| 1 | At least one file failed |
| 2 | Batch cancelled, or invalid command line |
| 3 | Nothing encoded: no supported files, every probe failed, or every file skipped |
| 4 | Setup failed: ffmpeg not found, bad job file, output folder not writable |

## Unattended usage

When standard error is not a terminal (piped or redirected):

- `--overwrite ask` skips
- `--fallback ask` retries in software
- No colours or progress bars

```bash
histv-cli --overwrite skip --fallback yes --log-level quiet /path/to/videos/
```

## Disk space monitoring

`--disk-limit` pauses before the next file while the `--output` drive is at or above the limit, and checks again every 30 seconds. It turns on `--delete-source`.

```bash
histv-cli --disk-limit 90 /path/to/videos/
```

`--dry-run` prints a disk space estimate for the batch.