# Honey, I Shrunk The Vids

[![Quillx](https://raw.githubusercontent.com/qainsights/quillx/main/badges/quillx-4.svg)](https://github.com/qainsights/quillx) Architecture, integration decisions, and review are mine. Claude generated the implementation under close direction. Output reviewed line by line (but that doesn't mean I caught everything).

A cross-platform batch video encoder that shrinks your video files to a target quality level. No need to babysit the queue or tweak settings per file - just pick a target bitrate, add your files, and hit start.

Available as a desktop app and a headless CLI for servers (see [CLI-README.md](CLI-README.md)) The CLI can be used with Sonarr/Radarr via Custom Script; please see the [Sonarr-Radarr Guide](Sonarr-Radarr-Integration.md) for details. Both GUI and CLI use the same encoding engine for compatibility and maintainability. Portable binaries are on the GitHub [Releases page](https://github.com/obelisk-complex/histv-universal/releases).

---

## Get the app

Each file is the desktop app with ffmpeg included, so there is nothing else to install.

| Platform | File |
|---|---|
| Windows | [`histv-windows-full.zip`](https://github.com/obelisk-complex/histv-universal/releases/latest/download/histv-windows-full.zip) |
| Linux | [`histv-linux-full.AppImage`](https://github.com/obelisk-complex/histv-universal/releases/latest/download/histv-linux-full.AppImage) |
| Linux, sandboxed | [`histv-linux.flatpak`](https://github.com/obelisk-complex/histv-universal/releases/latest/download/histv-linux.flatpak) |
| macOS, Apple Silicon | [`histv-macos-arm64-full.dmg`](https://github.com/obelisk-complex/histv-universal/releases/latest/download/histv-macos-arm64-full.dmg) |
| macOS, Intel | [`histv-macos-x64-full.dmg`](https://github.com/obelisk-complex/histv-universal/releases/latest/download/histv-macos-x64-full.dmg) |

Unzip on Windows, `chmod +x` the AppImage, or open the DMG and drag the app to Applications. The ffmpeg builds need macOS 11 or later, or Linux with glibc 2.35 or later. Command-line builds and builds without ffmpeg are listed under [Download](#download).

---

### Screenshots
<details>

![](/screenshots/gui-1.png)

![](/screenshots/gui-2.png)

![](/screenshots/gui-3.png)

![](/screenshots/gui-4.png)

![](/screenshots/gui-5.png)

![](/screenshots/gui-6.png)

![](/screenshots/cli-1.png)

![](/screenshots/cli-2.png)

![](/screenshots/cli-3.png)

</details>

## Features

<details>
<summary><strong>Full feature list</strong></summary>

- **Queue management** - drag-and-drop, clipboard paste (Ctrl+V), file/folder picker. Click, Shift+click, Ctrl+click, Ctrl+A, Delete. Right-click context menu (also Shift+F10 for keyboard users). Drag to reorder.
- **GIF/APNG/WebP support** - animated GIFs, APNGs, and WebPs are converted to proper video files automatically.
- **Per-file codec resolution** - the app decides the codec, container, and audio handling for each file individually based on its source properties. H.264 stays H.264, HEVC stays HEVC, and everything else converts to HEVC. No manual codec selection needed.
- **AV1 support** - first-class AV1 encoding via libsvtav1 and hardware AV1 encoders (AMF, NVENC, QSV, VideoToolbox, VAAPI). Enable Preserve AV1 to keep AV1 sources as AV1 instead of converting to HEVC.
- **Compatibility Mode** - one checkbox to force H.264/MP4/AAC output for maximum device compatibility.
- **Smart decisions** - the app figures out what to do with each file before you start. Files that are already small enough get copied untouched. Files that are too big get shrunk. The queue shows the plan in real time as you change settings.
- **GPU encoding** - tests your GPU at startup and picks the fastest working encoder for each codec family (HEVC, H.264, AV1). Falls back to software automatically if the GPU encoder fails mid-file.
- **QP / CRF quality modes** - two ways to control quality when files are below your target bitrate. QP gives predictable sizes; CRF gives better-looking results with less predictable sizes.
- **Precision mode** - one checkbox for the best possible quality. Uses software encoding with smart analysis that adapts to your system's RAM. Tests a few short clips first to make sure it won't make the file bigger. Slower, but produces the smallest file that still looks great.
- **VBR peak ceiling** - controls how much the bitrate can spike on action-heavy scenes (1.5x to 3x). Higher values look better on complex content.
- **Audio handling** - each audio track is handled separately. Tracks already below 640kbps are copied as-is. Tracks above the cap are re-encoded to the same codec at the cap. Codecs with no ffmpeg encoder (DTS, TrueHD) fall back to EAC3. Compatibility Mode forces AAC.
- **HDR support** - HDR videos are detected automatically and encoded in 10-bit, and 10-bit SDR videos stay 10-bit; only Compatibility Mode writes 8-bit from them. Dolby Vision and HDR10+ dynamic metadata are preserved automatically when tools are available (the app downloads MP4Box if needed for DV packaging). When preservation isn't possible, the app falls back gracefully to HDR10 and tells you why. Untick the HDR checkbox to convert HDR to SDR with industry-standard tonemapping so colours look right on a normal screen.
- **Pre-flight checks** - before encoding starts, the app scans your queue and warns you if any files won't get their best-possible encode (e.g. DV files without MP4Box). Offers to download missing tools, encode anyway, or cancel.
- **Subtitles** - all subtitle tracks are kept.
- **Output options** - save to a folder, next to the source file, or replace the source. Container is preserved per-file (MKV stays MKV, MP4 stays MP4, MOV stays MOV; other formats default to MKV).
- **Queue columns** - source file size, estimated compressed size, resolution, HDR type badge (DV8, HDR10+, HDR10, HLG, SDR), source and target bitrates, and resizable column headers.
- **Size safety net** - if the encoded file ends up meaningfully bigger than the original (accounting for container overhead based on frame rate and audio streams), the app throws it away and copies the original into the new container instead. Files already below the target threshold are copied without re-encoding.
- **MKV tag repair** - detects and corrects stale stream statistics tags left behind by ffmpeg and third-party muxing tools, so bitrate decisions use the real numbers. Outputs are corrected after each encode. Adding a file reads the real numbers without writing into it; your own files are changed only when you run a repair, with optional deep repair for severely corrupted metadata.
- **Performance controls** - limit CPU threads and/or run encoding at low priority so your PC stays usable.
- **ETA** - shows estimated time remaining in the progress bar and the window title, so you can see it from the taskbar.
- **Batch controls** - start, pause, cancel current file, cancel everything. Progress bars per file and overall. Files added mid-batch are picked up automatically.
- **Dry run** - shows what the app would do without actually encoding anything.
- **Network drive support** - detects files on network shares and stages them locally in waves before encoding, so slow networks don't bottleneck the encoder. Wave planning groups files to fit available staging space, stages an entire wave at once, encodes, cleans up, and repeats.
- **Disk space monitoring** - pauses encoding if your drive gets too full, resumes when space frees up.
- **Post-batch actions** - shut down, sleep, log out, or run a custom command when the batch finishes.
- **Log console** - colour-coded log with filters, optional file export.
- **Notifications** - system notification when the batch finishes.
- **Auto-clear** - optionally clears finished items from the queue.
- **Flatpak support** - available as a Flatpak bundle for Linux with host filesystem access so ffmpeg subprocesses can reach your files directly.
- **Themes** - six built-in themes (dark, light, and four community-inspired palettes). Create your own with just 6 colour values - the app derives everything else automatically. See [THEMES.md](THEMES.md).
- **ffmpeg downloader** - offers to download ffmpeg for you if it's not installed. It fetches only HISTV's own ffmpeg build and checks it against a pinned SHA-256 before using it. A downloaded copy is used ahead of an ffmpeg in a system folder such as `/usr/bin`.
- **Remembers settings** - everything is saved to config.json in the same folder as the .exe, and restored on next launch.
- **CLI version** - same engine as a command-line tool for servers and scripts. Shows a persistent queue table during encoding matching the GUI's columns. See [CLI-README.md](CLI-README.md).

</details>

## Download

Grab the latest build from the GitHub **[Releases page](https://github.com/obelisk-complex/histv-universal/releases)**.

Each platform has a standard build (you provide ffmpeg) and a **-full** build (ffmpeg included). The full builds are larger but work out of the box with no extra setup. Their ffmpeg needs macOS 11 or later, or a Linux with glibc 2.35 or later.

**Standard builds** - ffmpeg not included:

| Platform | GUI | CLI |
|----------|-----|-----|
| **Windows** | `histv-windows.exe` | `histv-cli-windows.exe` |
| **Linux** | `.AppImage` | `histv-cli-linux` |
| **macOS (Apple Silicon)** | `.dmg` (arm64) | `histv-cli-macos-arm64` |
| **macOS (Intel)** | `.dmg` (x64) | `histv-cli-macos-x64` |

**Full builds** - ffmpeg included, no extra dependencies:

| Platform | GUI | CLI |
|----------|-----|-----|
| **Windows** | `histv-windows-full.zip` | `histv-cli-windows-full.zip` |
| **Linux** | `histv-linux-full.AppImage` | `histv-cli-linux-full.tar.gz` |
| **macOS (Apple Silicon)** | `histv-macos-arm64-full.dmg` | `histv-cli-macos-arm64-full.tar.gz` |
| **macOS (Intel)** | `histv-macos-x64-full.dmg` | `histv-cli-macos-x64-full.tar.gz` |

**Flatpak** - sandboxed Linux build with ffmpeg included:

| Platform | GUI |
|----------|-----|
| **Linux** | `histv-linux.flatpak` |

The Flatpak bundles ffmpeg and has host filesystem access for encoding. The CLI is not included in the Flatpak.

All binaries are portable - no installation needed. On Linux, mark the AppImage executable (`chmod +x`). On macOS, open the DMG and drag to Applications. On Windows, extract the zip to a folder.

<details>
<summary><strong>Linux display troubleshooting</strong></summary>

HISTV sets three environment variables before GTK initialises to work around WebKitGTK rendering issues on Wayland. These are only set if you haven't already set them yourself:

| Variable | Default | What it does |
|----------|---------|-------------|
| `WEBKIT_DISABLE_DMABUF_RENDERER` | `1` | Disables DMA-buf buffer sharing. Fixes `EGL_BAD_PARAMETER` and GBM buffer failures on AMD RDNA3+, some Intel iGPUs, and NVIDIA with Wayland. |
| `WEBKIT_DISABLE_COMPOSITING_MODE` | `1` | Disables GPU compositing entirely. Catches EGL display creation failures that the DMA-buf fix alone doesn't cover. |
| `__NV_DISABLE_EXPLICIT_SYNC` | `1` | Disables NVIDIA explicit sync. Fixes blank/flickering windows on NVIDIA 545+ drivers with Wayland. |

If your system handles Wayland rendering correctly and you want GPU compositing back, override any of these before launching:

```bash
WEBKIT_DISABLE_COMPOSITING_MODE=0 WEBKIT_DISABLE_DMABUF_RENDERER=0 ./histv
```

The Flatpak respects these overrides via `flatpak run --env=VARIABLE=VALUE com.histv.encoder` or by setting them in your shell before `flatpak run`.

</details>

If you use a standard build, ffmpeg is required. The GUI offers to download it on first launch. The CLI expects it on your PATH (`apt install ffmpeg`, `brew install ffmpeg`, `choco install ffmpeg`, etc.).

| OS | Architecture | GPU encoders |
|----|-------------|-------------|
| Windows | x86_64 | AMF, NVENC, QSV |
| Linux | x86_64 | VAAPI, NVENC, QSV |
| macOS | x86_64 / ARM64 | VideoToolbox |

Hardware encoder detection covers HEVC, H.264, and AV1 codec families on all platforms. Each encoder is verified with a test encode at startup.

<details>
<summary><strong>Building from source</strong></summary>

Requires Rust (stable) and the Tauri v2 CLI. See the [Tauri prerequisites guide](https://v2.tauri.app/start/prerequisites/) for platform-specific dependencies.

```bash
# GUI
cargo install tauri-cli --version "^2"
cargo tauri build

# CLI (no GUI/Tauri/WebKit dependencies)
cargo build --manifest-path src-tauri/Cargo.toml --release --bin histv-cli --no-default-features --features cli
```

**Cargo features:**

| Feature | Default | What it gates |
|---------|---------|---------------|
| `custom-protocol` | GUI | Tauri custom-protocol handler (required for release GUI builds) |
| `downloader` | GUI | In-app ffmpeg downloader (pulls in `reqwest` + `futures-util`); GUI only, the CLI expects ffmpeg on your PATH |
| `dovi` | GUI, CLI | Dolby Vision RPU preservation and HDR10+ pipelines |
| `cli` | CLI | Builds the headless `histv-cli` binary without any Tauri/GTK/WebKit dependencies |

</details>

## How it works

You set a target bitrate and the app decides what to do with each file:

| Situation | What happens |
|-----------|-------------|
| Already small enough, same codec family | **Copied as-is** - no re-encoding |
| Already small enough, different codec | **Re-encoded for quality** using QP or CRF into the target codec |
| Too big | **Shrunk** to hit the target bitrate using VBR encoding |
| Zero bitrate / unreadable header | **Re-encoded for quality** using QP or CRF |
| GIF, APNG, or animated WebP | **Always re-encoded** into a proper video |

The target codec is determined per-file: H.264 sources stay H.264, HEVC sources stay HEVC, and everything else (MPEG-2, VP9, etc.) converts to HEVC. With Preserve AV1 enabled, AV1 sources stay AV1. With Compatibility Mode, everything becomes H.264/MP4.

Files within 15% above the threshold that are already in the target codec are also copied rather than re-encoded, to avoid wasting time on marginal gains.

If an encode makes the file meaningfully bigger than it was (accounting for container overhead), the app throws away the encode and copies the original into the new container instead. Small size increases from container format differences are tolerated.

### Dolby Vision and HDR10+

When "Preserve HDR" is ticked, the app automatically detects Dolby Vision and HDR10+ content and preserves the dynamic metadata through re-encoding. No extra settings needed: the app picks the best path for each file:

| Source | Tools needed | Result |
|--------|-------------|--------|
| Dolby Vision (any profile) | MP4Box | Full DV preservation. A re-encode is written as MP4; a copy keeps its container. |
| HDR10+ | None | Full dynamic metadata preservation. |
| DV without tools | None | Falls back to HDR10 base layer. |
| HDR10 / HLG | None | Preserved as-is (existing behaviour). |

All bitstream processing uses streaming I/O so memory usage stays bounded regardless of file size. If a DV/HDR10+ pipeline step fails, the app falls back to the next best option and logs why.

A Dolby Vision profile 5 (or 10.0) picture can only be copied: in every output mode, a re-encode writes nothing and the file shows as "Not converted". A re-encode that cannot keep the Dolby Vision of a file whose base layer is not labelled as HDR or standard range never removes the original. In "Replace source" mode nothing is replaced and the file shows as "Not converted". In the other modes the output is written with a warning, the file shows as "Metadata lost" and delete source keeps the original. A profile 5 stream copy into MP4 is treated the same way, because its MP4 sample entry is not kept. A file that cannot be read through to look for HDR10+ is not removed either.

Dynamic metadata that cannot be kept is otherwise left out. A step fails if its output changes the timing or lacks an audio or subtitle track; Dolby Vision is currently kept only for files with a single AAC track (or no sound) and no subtitles.

The app asks before a batch replaces source files, listing them; "Don't ask again" stops the question. A notice at start-up says that converting discards data; "Don't show again" stops it.

Converting a file discards some of its data, and the app does not ask about each kind. Replace and delete source remove the original even though the new file may not keep tags, chapters, captions, cover art, attachments, data tracks, subtitle styling, transparency, 3D layout, audio channels and sample rate, colour detail, bit depth, HDR, HDR10+, and Dolby Vision where an HDR10, HLG or standard-range picture remains without it. Convert one test file and check it before converting the rest.

Before Replace or delete source removes an original, the app decodes the original and the new file and compares them. The original is kept, and the file shows as "Original kept", if the original has read errors, ends before its declared length or has a sound track that is empty or scrambled; the output does not decode, is shorter, lacks a video or audio track, a text subtitle track or a subtitle line (picture subtitles cannot go into MP4), shows a subtitle line at the wrong time, is labelled with the wrong colours or HDR, loses a forced subtitle flag, plays sound at the wrong speed, is an MPEG transport or program stream (such as a TV recording or a `.vob`) whose AAC sound changes sample rate partway, has a picture that runs longer or shorter or has a longer or shorter gap than the original's, has fewer pictures than the original's (a copy only where the original's clock jumps), shows a picture at another time where the original's frame rate varies, changes the picture's size or shape, loses interlacing or its field order, or does not follow the original where its colours, HDR curve or picture shape change partway; the output is not rotated or mirrored as the original is; or a check could not run or was cancelled. The output is saved as `name.unverified.ext`, or under its normal name in the output folder if that name is free. Files named `.unverified` are never queued, and an original with one beside its output shows "Not re-encoded" until you delete or rename it. The check adds the time of one decode to each of these files. MKV output keeps attached files, such as fonts and cover images.

Some stream copies come out wrong in a way the app can tell before it starts: MP4 output from H.264 with B-frames in AVI, VOB or MPG, or from an AVI with packed B-frames, plays frames out of order; MKV output from a trimmed or edited MP4 or MOV shows the footage that was cut, and so does MP4 output where the cut is in the middle or at the end. When Replace or delete source would remove such an original, Start lists the files and asks whether to keep the originals, copy and remove them, or fix them by transcoding with your quality settings. "Always do this" saves the answer, and "Files that do not copy cleanly" in Advanced settings changes it. Only Start asks. A file added while a batch runs gets the answer given at that Start, or the saved one. With neither, one that does not copy cleanly stays in the queue, unconverted, and the next Start asks about it. An added file with an unknown video codec also stays in the queue, as do all added files when Delete source is ticked during the batch, and the next Start asks.

MP4 cannot hold two subtitle lines at once, so lines that overlap are merged so each stays up for its full time. Compatibility mode writes subtitles into the MP4 as plain timed text: ASS/SSA styling, positioning and attached fonts are not carried. It also writes 8-bit 4:2:0 video, and standard range from HDR. None of this keeps the original.

Rotated and mirrored sources keep their orientation. A VAAPI encode of one decodes in software. If the output would not be turned as the source is (for example a stream copy into MKV with ffmpeg 4.4), the file fails and the original is kept.

### Precision mode

One checkbox for the best quality the app can produce. It uses the software encoder and, for H.264, looks further ahead where your system has the RAM:

| Your RAM | How far ahead the H.264 encoder looks |
|----------|-------------|
| 16GB or more | 250 frames |
| 8-16GB | 120 frames |
| Under 8GB | x264's default |

The H.265 and AV1 encoders use their default lookahead. Each file is encoded in one pass.

Before starting the full encode, it tests a few short clips to make sure the result won't end up bigger than the original. If it would, the app switches to a safer mode automatically.

### Who HISTV is for

People with a pile of video files at different sizes and formats who want to shrink the big ones without fiddling with every file individually. Set the target, add the files, walk away.

### How HISTV compares to other tools
<details>

**vs. HandBrake** - HandBrake is built for tweaking every file individually. HISTV is built for doing a whole folder at once without thinking about it. It figures out per-file whether to shrink, copy, or re-encode. If you want fine control over every setting on every file, HandBrake is the better tool.

**vs. Tdarr** - Tdarr runs as a server with plugins, Docker, and a web dashboard. HISTV is an app you open, use, and close.

**vs. writing your own ffmpeg script** - HISTV handles the parts that are annoying to script: figuring out what each file needs, picking the right encoder, falling back when hardware fails, prompting for overwrites, pausing/resuming, and cleaning up after itself.

</details>

<details>
<summary><strong>Project structure</strong></summary>

```
├── src/                        # Frontend (HTML + CSS + JS)
│   ├── index.html
│   ├── js/app.js
│   └── css/app.css
├── src-tauri/
│   ├── Cargo.toml
│   ├── tauri.conf.json
│   ├── build.rs
│   └── src/
│       ├── main.rs             # GUI entry point
│       ├── cli_main.rs         # CLI entry point
│       ├── lib.rs              # Tauri commands, app setup, shared state
│       ├── encoder.rs          # Encoder detection, flag mapping, batch loop
│       ├── ffmpeg.rs           # Binary resolution, download, spawning
│       ├── probe.rs            # Media probing via ffprobe (DV/HDR10+ detection)
│       ├── queue.rs            # Queue data structures, file collection
│       ├── dovi_pipeline.rs    # Dolby Vision RPU extract/inject pipeline
│       ├── dovi_tools.rs       # MP4Box discovery, download, capabilities
│       ├── hdr10plus_pipeline.rs  # HDR10+ metadata extract/inject pipeline
│       ├── hevc_utils.rs       # Streaming HEVC NAL reader/writer
│       ├── mkv_tags.rs         # MKV stream statistics tag repair (EBML)
│       ├── webp_decode.rs      # Animated WebP RIFF parser + decode pipeline
│       ├── events.rs           # EventSink + BatchControl traits
│       ├── config.rs           # GUI persistent settings
│       ├── themes.rs           # Theme loading + built-in themes
│       ├── tauri_sink.rs       # GUI EventSink (Tauri emit)
│       ├── tauri_batch_control.rs  # GUI BatchControl (Mutex + emit)
│       ├── cli.rs              # CLI arg parsing (clap) + job files
│       ├── cli_sink.rs         # CLI EventSink (stderr + indicatif)
│       ├── batch_control.rs    # CLI BatchControl (atomics + TTY prompts)
│       ├── remote.rs           # Network mount detection + caching
│       ├── staging.rs          # Wave-based local staging for remote files
│       └── disk_monitor.rs     # Disk-space estimation + runtime monitoring
├── .github/workflows/          # CI: per-platform builds
├── THEMES.md                   # Theme creation guide
├── CLI-README.md               # CLI documentation
├── Sonarr-Radarr-Integration.md
└── README.md
```

</details>

### Licence

[GPL-3.0-or-later](LICENSE)

### Third-party software

The **-full** builds bundle [FFmpeg](https://ffmpeg.org) n8.1.4. [MP4Box](https://gpac.io) (GPAC) is not bundled; the app offers to download it when Dolby Vision packaging needs it. The bundled ffmpeg and ffprobe are HISTV's own static builds, compiled from upstream source, patched as in [`tools/ffmpeg/patches`](tools/ffmpeg/patches), with `--enable-gpl --enable-version3` and linked against GPL libraries (x264, x265), so they are distributed under the [GNU General Public Licence v3+](https://www.gnu.org/licenses/gpl-3.0.html). They also contain SVT-AV1, dav1d, zimg, Opus, libogg, libvorbis and LAME (LGPL v2+), plus libva, libdrm, zlib and libvpl on Linux; every component and its licence is listed in [THIRD-PARTY-LICENCES](THIRD-PARTY-LICENCES). MP4Box is licensed under the [GNU Lesser General Public Licence v2.1+](https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html).

The corresponding source is those patches plus the upstream source at the versions pinned in [`build-ffmpeg.yml`](https://github.com/obelisk-complex/histv-universal/blob/ffmpeg-n8.1.4-histv.1/.github/workflows/build-ffmpeg.yml), which is also the build recipe. Each archive ships a `BUILDINFO.txt` with every source pin and the exact configure line, and the archives are published as the `ffmpeg-*` [releases](https://github.com/obelisk-complex/histv-universal/releases). We will also provide the source on request for three years from the date of each release - file an issue on this repo.

Dolby Vision processing uses the [dolby_vision](https://crates.io/crates/dolby_vision) crate by quietvoid (MIT). HDR10+ processing uses the [hdr10plus](https://crates.io/crates/hdr10plus) crate by quietvoid (MIT).

This software is based in part on the work of the Independent JPEG Group. See [THIRD-PARTY-LICENCES](THIRD-PARTY-LICENCES) for full details.
