# Honey, I Shrunk The Vids

[![Quillx](https://raw.githubusercontent.com/qainsights/quillx/main/badges/quillx-4.svg)](https://github.com/qainsights/quillx) Architecture, integration decisions, and review are mine. Claude generated the implementation under close direction. Output reviewed line by line (but that doesn't mean I caught everything).

> **Branch status.** This is `3.0.0-dev`, the long-lived integration branch for HISTV 3.0. `main` stays on the stable 2.x line. 3.0 is promoted to `main` only as an official release, after extensive testing on Linux and at least some testing on Windows and macOS. Stable builds are on the [Releases page](https://github.com/obelisk-complex/histv-universal/releases); this branch is built from source (see "Building from source" under Download). The Doublet and Classic style switch has been checked in headless Chromium only; checks on the real WebKitGTK and WebView2 engines are part of the pre-3.0 testing.

A cross-platform batch video encoder that shrinks video files to a target bitrate. Set the bitrate, add files and press Start; settings for each file are chosen for you.

It comes as a desktop app and as a command-line tool for servers ([CLI-README.md](CLI-README.md), man page [`man/histv-cli.1`](man/histv-cli.1)), with the same encoding engine. The CLI works with Sonarr and Radarr as a Custom Script ([guide](Sonarr-Radarr-Integration.md)). Portable binaries are on the [Releases page](https://github.com/obelisk-complex/histv-universal/releases).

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

## What is new in 3.0.0-dev

Changes on this branch that the 2.x line on `main` does not have.

- **Choose your look: Doublet or Classic.** Doublet is the new interface. Classic brings back the colours, glass effects and proportions from before the Doublet refresh, for anyone who prefers them. It runs on the current layout code, so the new wording and the rail and splitter fixes apply in both. Pick one with Style, next to Theme: it applies at once, without a restart, and is remembered. Switching style does not change your theme, and labels and messages use the same words in both. Classic drops the first part of some headings (such as "Advanced /"), and Doublet adds a symbol before warning, error and result lines in the log. If the other style's stylesheets fail to load, the current style stays and the log says so.
- **Classic Dark and Classic Light themes.** Two extra built-in themes hold the colours Default Dark and Default Light had before Doublet. They work under either style.
- **Dolby Vision profile 5 files that would come out wrong now say so.** With neither MP4Box nor an ffmpeg that can write Dolby Vision, profile 5 is written as plain HDR10, which probably gives wrong colours. The pre-flight check, the CLI dry run and the encode log name the way out: install MP4Box, or use HISTV's own ffmpeg.
- **More GPUs can encode.** Vulkan encoders (HEVC and H.264, on Linux and Windows) and Direct3D 12 encoders (Windows) are used when the vendor encoders (VAAPI, NVENC, QSV, AMF) are not available. Each is checked with a test encode at start-up. On Linux machines with two or more graphics cards, every card is checked and the fastest is used.
- **The CLI uses your GPU too.** Auto mode now picks the same hardware encoder as the GUI, per file and per codec family. It used to stay on software.
- **Dolby Vision needs fewer extra tools.** ffmpeg writes the Dolby Vision data itself for profile 5 and 8 sources, so audio of any codec, subtitles and MKV output all survive, and MP4Box is only needed for profile 7, when a hardware encoder is kept, or when your ffmpeg cannot write Dolby Vision itself (HISTV's own build can). Profile 5 stays profile 5 on that route. A profile 7 source is now written as profile 8.1, because the output has no enhancement layer. See [Dolby Vision and HDR10+](#dolby-vision-and-hdr10).
- **HDR10+ is found and kept.** HDR10+ is detected wherever in the file it starts, libx265 writes the dynamic metadata itself, and hardware HEVC encoders get it injected afterwards. Where it cannot be kept with the encoder auto mode picks, the pre-flight check and the CLI dry run say so before you start, and the log always says why.
- **Temporary files stay out of media libraries.** Encodes are staged in a hidden `.histv-tmp` folder beside the destination. After a crash, delete it by hand once no HISTV is running; it can hold a finished encode that could not be moved into place.
- **Replace mode and Sonarr/Radarr.** A changed extension (for example .mkv to .mp4) makes them see the old file as missing, and they may delete the sidecar files they track. HISTV warns when such files are present. [Details](Sonarr-Radarr-Integration.md#changed-extensions-and-sidecar-files).
- **Files in a nested output folder are never replaced.** When the output folder is inside a folder you added, or contains one, a file already there is kept, even with overwrite on, and the log says which. In the GUI, originals listed in the queue are not overwritten whatever their row's status.
- **Replace source asks first.** The app confirms before a batch replaces your originals. Tick "Don't ask again" to stop the question.
- **Dolby Vision files that only need copying keep their container.** MKV stays MKV. If the copy would lose the file's Dolby Vision record, the file is left as it is.
- **Originals are never removed when Dolby Vision or HDR10+ is lost.** If a file's dynamic metadata cannot be kept, or a step that keeps it fails, replace mode leaves the file as it is and shows it as "Not converted", and `--delete-source` keeps the source. See [Dolby Vision and HDR10+](#dolby-vision-and-hdr10).
- **Every source frame is kept.** Video re-encodes no longer duplicate or drop frames, so Dolby Vision and HDR10+ metadata stays lined up with its pictures.
- **Ubuntu's ffmpeg 6.1 works with `hevc_vaapi`,** and HEVC from VAAPI now has the right frame size instead of coming out padded or a few rows short.
- **Animated GIF, APNG and WebP work with a forced hardware encoder.** APNG files now report their duration, which they previously failed to.
- **ffmpeg is HISTV's own build.** The `-full` builds and the Flatpak bundle ffmpeg n8.1.3 (release `ffmpeg-n8.1.3-histv.2`), and the in-app downloader fetches it first and checks its SHA-256.
- **The encoder summary matches what will happen.** It follows each file's codec family, so H.264 sources show H.264 and a mixed queue lists every encoder in use.
- **Start-up log lines reach the log panel,** including the encoder detection results, which the panel used to miss.
- **The CLI no longer panics on non-ASCII file names** in the dry-run table and the live display.

## Features

<details>
<summary><strong>Full feature list</strong></summary>

- **Queue management** - drag-and-drop, clipboard paste (Ctrl+V), file/folder picker. Click, Shift+click, Ctrl+click, Ctrl+A, Delete. Right-click context menu (also Shift+F10 for keyboard users). Drag to reorder.
- **GIF/APNG/WebP support** - animated GIFs, APNGs, and WebPs are converted to proper video files automatically.
- **Settings per file** - codec, container and audio are chosen from each source. A re-encoded H.264 file stays H.264, HEVC stays HEVC, and other codecs become HEVC.
- **AV1 support** - first-class AV1 encoding via libsvtav1 and hardware AV1 encoders where your ffmpeg offers them (AMF, NVENC, QSV, D3D12 and VAAPI are tried, and VideoToolbox on macOS). Enable Preserve AV1 to keep AV1 sources as AV1 instead of converting to HEVC.
- **Compatibility Mode** - one checkbox to force H.264/MP4/AAC output for maximum device compatibility.
- **Plan before you start** - the queue shows what happens to each file and updates as you change settings. Video at or below the target is copied; video above it is encoded.
- **GPU encoding** - tests your GPU at startup and uses the first working hardware encoder for each codec family (HEVC, H.264, AV1), vendor encoders first. On Linux with two or more graphics cards, a short speed test picks the fastest card for each encoder; you can choose a card yourself in the settings, or with `--device` in the CLI. If the GPU encoder fails as a file starts, the app offers to retry it in software (the CLI retries without asking when not run in a terminal).
- **QP / CRF quality modes** - two ways to control quality when files are below your target bitrate. QP gives predictable sizes; CRF gives better-looking results with less predictable sizes.
- **Precision mode** - one checkbox for software encoding with CRF, a method chosen by system RAM, and test encodes to catch output that would grow. Slower.
- **VBR peak ceiling** - controls how much the bitrate can spike on action-heavy scenes (1.5x to 4x). Higher values look better on complex content.
- **Audio handling** - each audio track is handled separately. Tracks already below 640kbps are copied as-is. Tracks above the cap are re-encoded to the same codec at the cap. Codecs with no ffmpeg encoder (DTS, TrueHD), and codecs MP4 cannot hold, become EAC3. Compatibility Mode forces AAC.
- **10-bit stays 10-bit** - sources with more than 8 bits are written as 10-bit, also when HDR is converted to SDR; only Compatibility Mode writes 8-bit from them. 10-bit H.264 uses libx264, because hardware H.264 encoders write 8-bit. If an output has fewer bits than the original (12-bit and 16-bit sources are written as 10-bit), the original is not replaced or deleted.
- **Whole picture** - before an original is replaced or deleted, the output has to decode at the source's size. Sizes a graphics card's AV1 encoder would pad are encoded with libsvtav1.
- **HDR support** - HDR videos are detected automatically and encoded in 10-bit. Dolby Vision and HDR10+ dynamic metadata are preserved automatically when the encoder and ffmpeg allow it (the app offers to download MP4Box when DV packaging needs it). When preservation isn't possible, the app falls back gracefully to HDR10 and tells you why. Untick the HDR checkbox to convert HDR to SDR with industry-standard tonemapping so colours look right on a normal screen.
- **Pre-flight checks** - before encoding starts, the app scans your queue and warns you if any files won't get their best-possible encode (e.g. DV profile 7 files without MP4Box, or HDR10+ files whose encoder can't keep the metadata). Offers to download missing tools, encode anyway, or cancel.
- **Subtitles** - MKV output keeps every subtitle track. MP4 output keeps text subtitles; picture subtitles (PGS, DVD, DVB) are left out.
- **Output options** - save to a folder, next to the source file, or replace the source. MKV and MP4 sources keep their container; M4V becomes MP4 and other formats become MKV.
- **Queue columns** - source file size, estimated compressed size, resolution, HDR type badge (DV8, HDR10+, HDR10, HLG, SDR), source and target bitrates, and resizable column headers.
- **Size check** - an encode larger than its source by more than the expected container overhead is discarded, and the source is remuxed into the new container. Compatibility Mode keeps it when the source is not H.264.
- **MKV tag repair** - detects and corrects stale stream statistics tags left behind by ffmpeg and third-party muxing tools, so bitrate decisions use the real numbers. Bitrates are always worked out from the file size, so your source files are never modified unless you choose Repair MKV tags. Encoded outputs are repaired automatically, with optional manual deep repair for severely corrupted metadata.
- **Performance controls** - limit CPU threads and/or run encoding at low priority so your PC stays usable.
- **ETA** - shows estimated time remaining in the progress bar and the window title, so you can see it from the taskbar.
- **Batch controls** - start, pause, cancel current file, cancel everything. Progress bars per file and overall. Files added mid-batch are picked up automatically.
- **Dry run** (CLI) - `--dry-run` prints the plan without encoding.
- **Network drive support** - detects files on network shares and stages them locally in waves before encoding, so slow networks don't bottleneck the encoder. Wave planning groups files to fit available staging space, stages an entire wave at once, encodes, cleans up, and repeats.
- **Disk space monitoring** - pauses encoding if your drive gets too full, resumes when space frees up.
- **Post-batch actions** - shut down, sleep, log out, or run a custom command when the batch finishes.
- **Log console** - colour-coded log with filters, optional file export.
- **Notifications** - system notification when the batch finishes.
- **Auto-clear** - optionally clears finished items from the queue.
- **Flatpak support** - available as a Flatpak bundle for Linux with host filesystem access so ffmpeg subprocesses can reach your files directly.
- **Themes** - fourteen built-in themes: four Doublet pairings (Doublet, Doublet Dusk, Doublet Ember, Doublet Filigree), Default Dark, Default Light, Classic Dark, Classic Light, and six more palettes (Jessica Dark, Solarised Dark, Nord, Vempire, Creditor, Monokai). Create your own with just 6 colour values - the app derives everything else automatically. See [THEMES.md](THEMES.md).
- **ffmpeg downloader** - offers to download ffmpeg for you if it's not installed. It fetches only HISTV's own ffmpeg build and checks it against a pinned SHA-256 before using it. A downloaded copy is used ahead of an ffmpeg in a system folder such as `/usr/bin`.
- **Saved settings** - kept in `config.json` in the platform's app data folder and restored on next launch.
- **CLI version** - same engine as a command-line tool for servers and scripts. Shows a persistent queue table during encoding matching the GUI's columns. See [CLI-README.md](CLI-README.md).

</details>

## Download

Builds are on the **[Releases page](https://github.com/obelisk-complex/histv-universal/releases)**.

Each platform has a standard build (you provide ffmpeg) and a larger **-full** build (ffmpeg included).

**Standard builds** - ffmpeg not included:

| Platform | GUI | CLI |
|----------|-----|-----|
| **Windows** | `histv-windows.exe` | `histv-cli-windows.exe` |
| **Linux** | `.AppImage` | `histv-cli-linux` |
| **macOS (Apple Silicon)** | `.dmg` (arm64) | `histv-cli-macos-arm64` |
| **macOS (Intel)** | `.dmg` (x64) | `histv-cli-macos-x64` |

**Full builds** - ffmpeg included:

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
| Windows | x86_64 | AMF, NVENC, QSV, D3D12, Vulkan |
| Linux | x86_64 | VAAPI, NVENC, QSV, Vulkan |
| macOS | x86_64 / ARM64 | VideoToolbox |

Hardware encoder detection covers HEVC, H.264, and AV1 codec families, and keeps an encoder only if your ffmpeg lists it and a test encode succeeds. Vulkan is used for HEVC and H.264 only. Encoders are tried in the order shown, and each is verified with a test encode at startup.

HISTV looks for ffmpeg beside the app first, then in the folder its own downloader uses, then in common install folders (Homebrew, Chocolatey, snap and similar) and on your PATH. A system folder such as `/usr/bin` beside a packaged HISTV does not count as "beside the app", so a downloaded ffmpeg wins over the system one.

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
| `downloader` | GUI | In-app ffmpeg downloader (pulls in `reqwest`); GUI-only; the CLI expects ffmpeg on your PATH |
| `dovi` | GUI, CLI | Dolby Vision RPU preservation and HDR10+ pipelines |
| `cli` | CLI | Builds the headless `histv-cli` binary without any Tauri/GTK/WebKit dependencies |

</details>

## How it works

You set a target bitrate and the app decides what to do with each file:

| Source | Result |
|-----------|-------------|
| At or below the target bitrate, any codec | Video **copied** |
| Up to 15% above the target, already in the target codec | Video **copied** |
| Above that | **Encoded** to the target bitrate (VBR) |
| Unknown bitrate | **Encoded** at constant quality (QP or CRF) |
| GIF, APNG or animated WebP | **Encoded** at constant quality, or to the target bitrate if above it |

The target codec follows the source: H.264 stays H.264, HEVC stays HEVC, and other codecs (MPEG-2, VP9, etc.) become HEVC. With Preserve AV1, AV1 stays AV1. With Compatibility Mode, everything becomes H.264 in MP4, and a source that is not H.264 is always re-encoded. Converting HDR to SDR also re-encodes.

An encode larger than its source by more than the expected container overhead is discarded, and the source is remuxed into the new container.

### Dolby Vision and HDR10+

When "Preserve HDR" is ticked, the app detects Dolby Vision and HDR10+ content and keeps the dynamic metadata through re-encoding. No extra settings needed: the app picks the route for each file from the encoder that will run, your ffmpeg and the tools it finds.

| Source | Encoder | Tools needed | Result |
|--------|---------|--------------|--------|
| Dolby Vision profile 5 or 8 | libx265 (software HEVC) | An ffmpeg with native Dolby Vision coding (HISTV's own build has it) | ffmpeg writes the Dolby Vision data itself. Audio, subtitles and the MKV container are kept. Profile 5 stays profile 5. HDR10+ is kept too if the source has both. A profile 8.1 source with no mastering display metadata takes the MP4Box route below instead when it is re-encoded, as libx265 refuses it, so its output is MP4. |
| Dolby Vision profile 8 or 10, AV1 output | libsvtav1 | Native Dolby Vision coding in ffmpeg | Same as above, in AV1, except that HDR10+ is not kept (HISTV keeps HDR10+ in HEVC output only). |
| Dolby Vision profile 5, 7 or 8 | A hardware HEVC encoder | MP4Box | The hardware encoder is kept and a re-encoded file is written as MP4. Profile 5 and 7 are written as profile 8.1. HDR10+ is not kept. Without MP4Box, profile 5 and 8 switch to libx265 as above. |
| Dolby Vision profile 7, or profile 5 or 8 with an ffmpeg that lacks native coding | Any | MP4Box | A re-encoded file is written as MP4. Profile 5 and 7 are written as profile 8.1. Without MP4Box, profile 7 and 8 fall back to their base layer (HDR10 for the usual 7.6 and 8.1). Profile 5 has no HDR10 base layer, so its fallback does not look right (see below). |
| HDR10+ | libx265 | An ffmpeg whose libx265 can write HDR10+ (HISTV's own build can) | libx265 writes the dynamic metadata when it is HDR10+ profile A or B. Other HDR10+ metadata leaves static HDR10, and the log says why. |
| HDR10+ | A hardware HEVC encoder | None | The metadata is injected after encoding, and B-frames are turned off for that encode. |
| HDR10+ | `hevc_vaapi` with ffmpeg older than 7 | None | Static HDR10 only: that ffmpeg's demuxer mis-orders the stream's parameter sets. |
| HDR10+ | H.264 or AV1 output | None | Static HDR10 only: HDR10+ is kept in HEVC output only. |
| HDR10 / HLG | Any | None | Preserved as-is. |

A Dolby Vision file that only needs copying goes in the container you chose, without MP4Box. The app checks that the copy still has its Dolby Vision record. If your ffmpeg cannot write the record into that container (ffmpeg 4.4 writes none into MKV), the file is left as it is and shown as "Not converted".

On Linux, a VAAPI encoder is replaced by libx265 for Dolby Vision because AMD 10-bit VAAPI HEVC produced visible artefacts. Setting `HISTV_ALLOW_VAAPI_DV=1` keeps VAAPI for testing the MP4Box route.

When HDR10+ cannot be kept, the log says "Static HDR10 only" with the reason, and the pre-flight check (GUI) and dry run (CLI) warn before encoding starts. If a hardware encode fails and the software fallback runs, the route is decided again for libx265.

Known limitation: a Dolby Vision profile 5 file converted with neither MP4Box nor an ffmpeg that can write Dolby Vision is encoded as plain HDR10. Profile 5 has no HDR10 base layer, so the result probably does not play back with correct colours. The pre-flight check, the CLI dry run and the encode log now say so for these files. Install MP4Box or use HISTV's own ffmpeg build to avoid it.

The bitstream is read from disk in a stream, so memory use grows with the number of frames (a few hundred bytes of metadata each), not with file size. If a DV/HDR10+ pipeline step fails, the app falls back to the next best option and logs why.

#### When metadata is lost, the original stays

A re-encode that does not keep all of a file's Dolby Vision or HDR10+ metadata never removes the original. This covers a failed or incomplete step, a missing tool, an encoder or codec that cannot carry the metadata, and conversion to SDR. HDR10+ can start part-way through a file, so before encoding the app reads each file through to look for it. A file that cannot be read through is treated as if it may carry HDR10+, and is not removed. A Dolby Vision or HDR10+ step also fails if the packaged output changes the picture or sound timing or lacks an audio or subtitle track, or if the picture count does not match the HDR10+ metadata. A variable frame rate source cannot be kept by HDR10+ injection or MP4Box packaging for this reason. A stream copy keeps the metadata and is not affected.

Before Replace or delete source removes an original, the app decodes all of it and compares it with the output. The original is kept, and the file shows as "Original kept", if the original has read errors or ends before its declared length, or if the output is shorter, lacks a video, audio or subtitle track or an attached file, loses a forced subtitle flag, has fewer audio channels (E-AC-3 and AC-3 stop at 5.1), loses a data track such as camera telemetry, or drops or cuts short a line of subtitles converted to MP4. It is also kept if the output lacks one of the original's tags (such as the title or a comment), a track's name or language, or a chapter or its title. MP4 cannot hold most custom tags alongside standard tags or cover art, so a yt-dlp MKV converted to MP4 is kept, for example, because of the web address recorded in it; MKV output holds these tags. MP4 output also keeps originals with a regional language code such as `en-US`, or with several languages on one track. MP4 holds no picture subtitles or fonts, so originals with them are kept. MP4 output outside Compatibility mode also keeps originals with ASS/SSA subtitles, whose styling and positioning it cannot hold. The output is saved as `name.unverified.ext`, or under its normal name in the output folder if that name is free. Files named `.unverified` are never queued, and an original with one beside its output shows "Not re-encoded" until you delete or rename it. The check adds the time of one decode to each of these files.

Compatibility mode writes subtitles into the MP4 as plain timed text: ASS/SSA styling, positioning and attached fonts are not carried, and lines that overlap are merged so each stays up for its full time. Originals are still replaced or deleted.

Rotated and mirrored sources keep their orientation. A VAAPI encode of one decodes in software. If the output would not be turned as the source is (for example a stream copy into MKV with ffmpeg 4.4), the file fails and the original is kept.

| Output mode | Result | Row status |
|-------------|--------|------------|
| Replace source | Nothing is replaced and no output is left. The file counts as failed. | Not converted |
| Save to folder, Next to each source | The output is written with a warning. Delete source does not remove the original. | Metadata lost |

To get a copy without the metadata, convert the file with "Save to folder" or "Next to each source".

### Precision mode

The checkbox selects software encoding with CRF. The method depends on system RAM:

| Your RAM | What it does |
|----------|-------------|
| 16 GB or more | 250-frame lookahead, one pass |
| 8-16 GB | 120-frame lookahead, one pass |
| Under 8 GB | Two passes |

For files of 2 minutes or more, three 10-second test encodes run first. If the estimate exceeds the source bitrate, the app switches to QP.

### Who HISTV is for

People with many video files of mixed sizes and formats who want to shrink the large ones without setting up each file.

### How HISTV compares to other tools
<details>

**vs. HandBrake** - HISTV processes a whole folder and decides for each file whether to copy or encode. HandBrake is the better tool for control over every setting of every file.

**vs. Tdarr** - Tdarr runs as a server with plugins, Docker, and a web dashboard. HISTV is an app you open, use, and close.

**vs. your own ffmpeg script** - HISTV handles per-file decisions, encoder choice, hardware fallback, overwrite prompts, pause and resume (GUI) and clean-up.

</details>

<details>
<summary><strong>Project structure</strong></summary>

```
├── src/                        # Frontend (HTML + CSS + JS)
│   ├── index.html
│   ├── js/
│   │   ├── app.js
│   │   ├── ui-style.js         # Doublet / Classic style: first paint and live switch
│   │   ├── lib.js              # Pure helpers shared with app.js
│   │   ├── lib.test.js         # Unit tests for lib.js
│   │   └── app.test.js         # Start, delete-source and dialog tests for app.js
│   └── css/
│       ├── app.css             # Doublet style
│       ├── app-classic.css     # Classic style
│       ├── doublet-tokens.css  # Vendored Doublet design tokens
│       └── doublet-components.css  # Vendored Doublet components
├── src-tauri/
│   ├── Cargo.toml
│   ├── tauri.conf.json
│   ├── build.rs
│   ├── capabilities/           # Tauri permissions
│   ├── icons/
│   ├── themes/                 # Built-in theme JSON files (10)
│   ├── tests/                  # Integration tests and fixtures
│   └── src/
│       ├── main.rs             # GUI entry point
│       ├── cli_main.rs         # CLI entry point
│       ├── lib.rs              # Tauri commands, app setup, shared state
│       ├── encoder.rs          # Encoder detection, routing, flag mapping, batch loop
│       ├── ffmpeg.rs           # Binary resolution, download, spawning
│       ├── probe.rs            # Media probing via ffprobe (DV/HDR10+ detection)
│       ├── queue.rs            # Queue data structures, file collection
│       ├── dovi_pipeline.rs    # Dolby Vision RPU extract/inject pipeline
│       ├── dovi_tools.rs       # MP4Box discovery, download, capabilities
│       ├── hdr10plus_pipeline.rs  # HDR10+ metadata extract/inject pipeline
│       ├── hevc_utils.rs       # Streaming HEVC NAL reader/writer
│       ├── mkv_tags.rs         # MKV stream statistics tag repair (EBML)
│       ├── webp_decode.rs      # Animated WebP RIFF parser + decode pipeline
│       ├── events.rs           # EventSink + BatchControl traits, start-up log buffer
│       ├── config.rs           # GUI persistent settings
│       ├── themes.rs           # Theme loading + built-in themes
│       ├── tauri_sink.rs       # GUI EventSink (Tauri emit)
│       ├── tauri_batch_control.rs  # GUI BatchControl (Mutex + emit)
│       ├── cli.rs              # CLI arg parsing (clap) + job files
│       ├── cli_sink.rs         # CLI EventSink (stderr, live queue table)
│       ├── cli_term.rs         # Terminal width, escape codes, progress bar
│       ├── batch_control.rs    # CLI BatchControl (atomics + TTY prompts)
│       ├── remote.rs           # Network mount detection + caching
│       ├── staging.rs          # Wave-based local staging for remote files
│       ├── disk_monitor.rs     # Disk-space estimation + runtime monitoring
│       └── test_helpers.rs     # Mock sinks and factories for tests
├── tools/
│   ├── ffmpeg/                 # Build, pin and verify HISTV's ffmpeg
│   │   ├── fetch.sh            # Fetch a pinned source
│   │   ├── package.sh          # Package a verified ffmpeg/ffprobe pair
│   │   ├── verify.sh           # Conformance check for a built pair
│   │   ├── check-pins.sh       # Keep the ffmpeg tag and sha256 pins in step
│   │   ├── run-job-in-docker.sh  # Run a build-ffmpeg.yml job locally
│   │   └── e2e/                # Hand-run end-to-end harness (see its README)
│   ├── ui-harness/             # Headless Chromium checks for the style switch (see its README)
│   ├── dv-compare/             # Did the Dolby Vision data and the picture survive a transcode? (see its README)
│   └── generate-cargo-sources.py  # cargo-sources.json for the Flatpak
├── .github/workflows/
│   ├── ci.yml                  # Tests, macOS/Windows compile checks, ffmpeg pin check, dependency audit
│   ├── build-ffmpeg.yml        # Builds and publishes the ffmpeg archives
│   ├── build-platform.yml      # Per-platform app build (reusable)
│   ├── build-flatpak.yml       # Flatpak build
│   ├── build-preview.yml       # Preview build of a branch
│   └── release.yml             # Release build on publish
├── com.histv.encoder.yml       # Flatpak manifest
├── com.histv.encoder.desktop
├── com.histv.encoder.metainfo.xml
├── cargo-sources.json          # Vendored crate sources for the Flatpak
├── rust-toolchain.toml
├── docs/                       # Plans and specs
├── man/                        # histv-cli.1
├── screenshots/
├── THEMES.md                   # Theme creation guide
├── CLI-README.md               # CLI documentation
├── Sonarr-Radarr-Integration.md
├── THIRD-PARTY-LICENCES
├── LICENSE
└── README.md
```

</details>

### Licence

[GPL-3.0-or-later](LICENSE)

### Third-party software

The **-full** builds bundle [FFmpeg](https://ffmpeg.org) n8.1.3. [MP4Box](https://gpac.io) (GPAC) is not bundled; the app offers to download it when Dolby Vision packaging needs it. The bundled ffmpeg and ffprobe are HISTV's own static builds, compiled from unmodified upstream source with `--enable-gpl --enable-version3` and linked against GPL libraries (x264, x265), so they are distributed under the [GNU General Public Licence v3+](https://www.gnu.org/licenses/gpl-3.0.html). They also contain SVT-AV1, dav1d, zimg, Opus, libogg, libvorbis and LAME (LGPL v2+), plus libva, libdrm, zlib and libvpl on Linux; every component and its licence is listed in [THIRD-PARTY-LICENCES](THIRD-PARTY-LICENCES). MP4Box is licensed under the [GNU Lesser General Public Licence v2.1+](https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html).

The corresponding source is the upstream source at the versions pinned in [`build-ffmpeg.yml`](.github/workflows/build-ffmpeg.yml), which is also the build recipe. Each archive ships a `BUILDINFO.txt` with every source pin and the exact configure line, and the archives are published as the `ffmpeg-*` [releases](https://github.com/obelisk-complex/histv-universal/releases). We will also provide the source on request for three years from the date of each release - file an issue on this repo.

Dolby Vision processing uses the [dolby_vision](https://crates.io/crates/dolby_vision) crate by quietvoid (MIT). HDR10+ processing uses the [hdr10plus](https://crates.io/crates/hdr10plus) crate by quietvoid (MIT).

This software is based in part on the work of the Independent JPEG Group. See [THIRD-PARTY-LICENCES](THIRD-PARTY-LICENCES) for full details.

<details>
<summary><strong>Technical changelog</strong></summary>

Everything on `3.0.0-dev` that is not in `main`, from the commits since the branch point (`git log main..3.0.0-dev`).

#### Miscellanea

**Encoder routing** (`src-tauri/src/encoder.rs`)
- Vulkan and Direct3D 12 encoders added to the per-platform priority tables; `pick_encoder` takes the first hardware encoder in table order, and the GUI, the batch engine and the CLI share it (6d95b71). `hw_device_args` builds the device arguments for detection and real encodes alike; the lowest DRI render node is used, and an Intel node for QSV (6d95b71, 1a93ebd).
- `dovi_route`, `dovi_route_for_encoder`, `hdr10plus_route` and `hdr10plus_loss` make the Dolby Vision and HDR10+ decisions as pure functions, decided for the encoder that will run (6d95b71, 7055a8c, 1a93ebd). `fallback_sw_args` decides again for the software fallback (aedc0ad). `hevc_vaapi` on ffmpeg older than 7 returns `Err` from `hdr10plus_route` (a3d0520).
- Native Dolby Vision encodes of an HEVC source give ffmpeg the input option `-bsf:v:0 hevc_mp4toannexb,extract_extradata=remove=1` (`DOVI_INPUT_BSF`, `dovi_input_bsf`). ffmpeg's hevc decoder reads an RPU only when it is the last NAL unit of its packet (`libavcodec/hevc/hevcdec.c:3753` at n8.1.3); in files that store the next keyframe's parameter sets after an RPU, the frame before each keyframe was given a neighbouring frame's RPU (104 of 6314 frames in a 4K profile 5 test file). Stream copies are untouched (6f1790d).
- `FfmpegCaps` is filled by a capability probe: `dovi_x265`, `dovi_svtav1`, `x265_hdr10plus`, `hevc_metadata_size`, `no_fps_mode`, `ffmpeg_major`. Hardware test encodes, the capability probe and the first-frame HDR10+ probe time out (`output_with_timeout`).
- Video encodes use `-fps_mode passthrough`, or `-vsync passthrough` before ffmpeg 5.1 (8ab98f7). `hevc_vaapi` frame size is fixed with `hevc_metadata` where it exists and by padding and cropping where it does not (98bb595, 4737543). AV1 constant quality on VAAPI and D3D12 uses `-global_quality` (1a93ebd). Profile 7 converts to 8.1 (b028a45).
- `hevc_parser` `=0.6.10` is a direct dependency behind the `dovi` feature, used by `hevc_utils.rs` to match dynamic metadata to frames in display order.

**ffmpeg handling** (`src-tauri/src/ffmpeg.rs`)
- `histv_release` pins the tag `ffmpeg-n8.1.3-histv.2` and one SHA-256 per platform; `download_urls` names only the HISTV archive (4dc8bd0, 23e5c98, 17fdb38). A drop guard removes the partial archive on every failure path (2f30303), and a checksum mismatch is logged as one (5e73dad).
- `resolve_binary` skips the executable's own directory when it is a system directory (`SYSTEM_EXE_DIRS`), through `sibling_binary` (4eba290, 81cb0a8).

**Frontend and probing**
- `LogBuffer` in `events.rs` queues log lines until the `attach_log_listener` command runs; `listenTauriEvents` resolves after every listener is registered (1283d14, ab63e57, e8003ca).
- `resolveEncoderFamilies` and `resolveFamilyForCodec` in `app.js` mirror `lib.js`, and `lib.test.js` compares the two copies (422292f, 0e7ebec, c93d96e).
- `probe.rs` reads HDR10+ from the first frame's side data of PQ HEVC sources and from the first 32 MiB of PQ HEVC, AV1 and VP9 files, `scan_for_hdr10plus` reads each unflagged file through before encoding, and `probe.rs` takes APNG duration from the packet span (6d95b71, 104958b). `webp_decode.rs` builds device arguments through `hw_device_args`.
- `truncate_filename` in `cli_main.rs` counts characters, not bytes (44cff31).

**Interface style** (`src/js/ui-style.js`, `src/css/app-classic.css`, `tools/ui-harness/`)
- `ui-style.js` writes `<link id="ui-style-css">` with `document.write` while `<head>` parses, from `localStorage['histv-ui-style']`, so the saved style is in the first painted frame; `app.js` applies the `uiStyle` config value once it loads. A live switch loads the new stylesheets in extra links with `media="not all"`, then swaps them, the `data-ui-style` marker and the theme derivation (`deriveDoubletTokens` or `deriveClassicTokens`) in one step; a failed load keeps the old style (a5ecc05, 9f8f202). `uiStyle` is a `config.rs` field that reads anything but `"classic"` as `"doublet"` (d37341d); `app-classic.css` is the pre-Doublet stylesheet (4689cb8); Classic Dark and Classic Light are built-in themes (a7ebf61).
- `tools/ui-harness/` drives the front end in headless Chromium (Playwright) against a mocked Tauri bridge (f94a01c), never a display. `run.sh matrix` renders style x theme x state (d919111); `parity` compares element boxes and, on mapped theme pairs, colours of Classic against the pre-Doublet commit `e4d0ee2` (b8449ba, fe2fd7c); `toggle` compares live switches with fresh loads (763e3f9); `paint` checks the persisted style in the first painted frame and `selftest` runs the negative controls that must fail (23054a4); `switch` watches every frame of a switch with slow or failing stylesheets (61fc0fe). Run by hand; no workflow calls it.
- Dolby Vision profile 5 warning: the reasons live in `encoder::dovi_loss`, shared by the pre-flight, the CLI dry run and the encode log (dc3c729).

**Build, CI and tests**
- `build-ffmpeg.yml` builds ffmpeg n8.1.3 from pinned sources (git commits and tarball SHA-256s) with Vulkan, D3D12, AMF, libvpl and x265 HDR10+, and publishes archives with `BUILDINFO.txt`, build attestations and `histv-ffmpeg-sources.tar` (0c9b880, 6298d53). `tools/ffmpeg/` holds the helper scripts; `verify.sh` gates the build, `check-pins.sh` keeps the tag and checksums in step across `ffmpeg.rs`, `build-platform.yml` and the Flatpak manifest (c5f57c9).
- Release bundles and the Flatpak ship the HISTV ffmpeg (2ff9762). `ci.yml` skips the Linux test job on pull requests, runs the pin check as its own job and audits dependencies weekly; jobs have timeouts (5e73dad, 3d90b5a).
- `tools/ffmpeg/e2e/` runs the real argument builder through `histv-cli` against synthetic sources. Last results for `ffmpeg-n8.1.3-histv.2`: 295 PASS, 0 FAIL, 10 XFAIL, 0 XPASS, 12 SKIP (f36a06a, fcc96b8; details in `tools/ffmpeg/e2e/README.md`).
- `tools/dv-compare/` compares a Dolby Vision input with its output: container and stream fields, configuration box, one RPU per frame, every RPU parsed with `dolby_vision` 3.3.2 and paired in display order, extension blocks per level, packet md5 for stream copies, full decode, PSNR/SSIM; exit 0 passed, 1 differences, 2 nothing compared, 3 tool error (29b98f7, fc109b7). `run.sh selftest` damages a synthetic clip 14 ways and each must be caught by name (ed240e4); two more controls re-encode a clip that stores parameter sets after an RPU, with and without the input filter below (95d4ad2). Run by hand; no workflow calls it.
- Dependencies updated after `cargo audit` (9ad2d0e); `cargo-sources.json` regenerated for the Flatpak (b1ba3f5).

</details>
