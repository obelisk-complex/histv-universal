# Using HISTV with Sonarr and Radarr

This guide explains how to set up [Honey, I Shrunk The Vids](https://github.com/obelisk-complex/histv-universal) (HISTV) so that each episode or film that Sonarr or Radarr imports is re-encoded if it is larger than your target.

## What it does

A script runs after each import and passes the file to `histv-cli`, which compares the video bitrate with your target:

- **At or below the target**, in any codec: the video stream is copied, with no quality loss. The file is still rewritten: it gets the output container, and audio tracks above 640 kbps are re-encoded.
- **Above the target**: the video is encoded with your GPU (or CPU) and replaces the original. A file already in the target codec and no more than 15% above the target is copied instead.

## What you need before starting

1. **Sonarr** (for TV) and/or **Radarr** (for movies), already set up and working.
   - [Sonarr website](https://sonarr.tv/)
   - [Radarr website](https://radarr.video/)

2. **histv-cli** - the command-line version of HISTV. Download it from the [Releases page](https://github.com/obelisk-complex/histv-universal/releases). The file is `histv-cli-linux`, `histv-cli-macos-arm64`, `histv-cli-macos-x64` or `histv-cli-windows.exe`. Rename it to `histv-cli` (`histv-cli.exe` on Windows) and put it on your PATH.

3. **ffmpeg and ffprobe** - HISTV encodes with these. Most Linux systems can install these with `sudo apt install ffmpeg`. On Windows, download a static build from [gyan.dev](https://www.gyan.dev/ffmpeg/builds/) or [BtbN's GitHub builds](https://github.com/BtbN/FFmpeg-Builds/releases).

The user account that runs Sonarr or Radarr must be able to run all three. Check with `histv-cli --version`, `ffmpeg -version` and `ffprobe -version` as that user.

## How it works

Sonarr and Radarr can run a **Custom Script** (Settings > Connect) after each import. They pass the file's path to the script in environment variables, and the script passes it to `histv-cli`.

For full technical details on custom scripts, see the official documentation:

- [Sonarr Custom Scripts](https://wiki.servarr.com/sonarr/custom-scripts) (Servarr Wiki)
- [Radarr Custom Scripts](https://wiki.servarr.com/radarr/custom-scripts) (Servarr Wiki)

## Step 1: Create the script

One script serves both Sonarr and Radarr.

### Linux and macOS

Save this as `/opt/scripts/histv-on-import.sh` (or another path, and use it in Step 2).

```bash
#!/bin/bash
# HISTV post-import encoder for Sonarr and Radarr.
# This script runs automatically after a file is imported.

# ── Work out which file was just imported ───────────────────

# Sonarr sets "sonarr_eventtype", Radarr sets "radarr_eventtype".
# We check which one exists to figure out who called us.

if [ -n "$sonarr_eventtype" ]; then
    EVENT="$sonarr_eventtype"
    FILE="$sonarr_episodefile_path"
elif [ -n "$radarr_eventtype" ]; then
    EVENT="$radarr_eventtype"
    FILE="$radarr_moviefile_path"
else
    # Not called by Sonarr or Radarr
    exit 0
fi

# Only run on import (the Test button, grab and rename exit here)
if [ "$EVENT" != "Download" ]; then
    exit 0
fi

# Make sure the file actually exists
if [ -z "$FILE" ] || [ ! -f "$FILE" ]; then
    echo "File not found: $FILE" >&2
    exit 1
fi

# ── Run HISTV ───────────────────────────────────────────────

histv-cli \
    --output-mode replace \
    --codec hevc \
    --bitrate 4 \
    --container auto \
    --overwrite yes \
    --fallback yes \
    --log-level quiet \
    "$FILE"
```

Make the script executable:

```bash
chmod +x /opt/scripts/histv-on-import.sh
```

### Windows

Windows needs two files: a launcher that Sonarr and Radarr can run, and the script.

Save this as `C:\Scripts\histv-on-import.bat`:

```batch
@echo off
REM HISTV post-import encoder for Sonarr and Radarr (Windows).
REM This .bat file calls a PowerShell script that does the real work.
powershell.exe -ExecutionPolicy Bypass -File "C:\Scripts\histv-on-import.ps1"
exit /b %ERRORLEVEL%
```

Save this as `C:\Scripts\histv-on-import.ps1`:

```powershell
# HISTV post-import encoder for Sonarr and Radarr.

# ── Work out which file was just imported ───────────────────

$EventType = $null
$FilePath  = $null

if ($env:sonarr_eventtype) {
    $EventType = $env:sonarr_eventtype
    $FilePath  = $env:sonarr_episodefile_path
}
elseif ($env:radarr_eventtype) {
    $EventType = $env:radarr_eventtype
    $FilePath  = $env:radarr_moviefile_path
}
else {
    exit 0
}

# Only run when a file is actually imported
if ($EventType -ne "Download") { exit 0 }

# Make sure the file exists
if (-not $FilePath -or -not (Test-Path -LiteralPath $FilePath)) {
    Write-Error "File not found: $FilePath"
    exit 1
}

# ── Run HISTV ───────────────────────────────────────────────

& histv-cli `
    --output-mode replace `
    --codec hevc `
    --bitrate 4 `
    --container auto `
    --overwrite yes `
    --fallback yes `
    --log-level quiet `
    "$FilePath"

exit $LASTEXITCODE
```

## Step 2: Tell Sonarr/Radarr to use the script

The steps are the same in Sonarr and Radarr:

1. Open Sonarr's web interface (usually `http://your-server:8989`)
2. Go to **Settings** in the left sidebar
3. Click **Connect**
4. Click the **+** button to add a new connection
5. Choose **Custom Script** from the list
6. Fill in the form:
   - **Name:** `HISTV Encode` (or whatever you like)
   - **On Import:** ticked
   - **On Upgrade:** ticked
   - **On Grab:** unticked
   - **On Rename:** unticked
   - **Path:** the full path to your script
     - Linux/macOS: `/opt/scripts/histv-on-import.sh`
     - Windows: `C:\Scripts\histv-on-import.bat`
7. Click **Test**. A green tick appears; the script ignores the test event.
8. Click **Save**

Radarr is usually at `http://your-server:7878`.

## Step 3: Choose your settings

The script uses these settings:

| Setting | Value | Effect |
|---------|-------|---------------|
| `--codec hevc` | HEVC | Encoded files are HEVC. Use `h264` if your player cannot play HEVC. |
| `--bitrate 4` | 4 Mbps | Video above this is encoded. 4 suits 1080p; for 4K try 8 or 10; to save more space try 2 or 3. |
| `--container auto` | Keep | .mkv and .mp4 files keep their extension. Other files become .mkv. |
| `--fallback yes` | Retry | If the GPU encoder fails, retry on the CPU. |

### Examples

Replace the `histv-cli` command in the script with one of these.

**Smaller files for a smart TV** (3 Mbps):
```
histv-cli --output-mode replace --codec hevc --bitrate 3 --container auto --overwrite yes --fallback yes --log-level quiet "$FILE"
```

**Widest device support** (H.264, AAC, MP4). This changes .mkv files to .mp4; read [Changed extensions and sidecar files](#changed-extensions-and-sidecar-files) first:
```
histv-cli --output-mode replace --compat --bitrate 6 --overwrite yes --fallback yes --log-level quiet "$FILE"
```

**4K content** (10 Mbps):
```
histv-cli --output-mode replace --codec hevc --bitrate 10 --container auto --overwrite yes --fallback yes --log-level quiet "$FILE"
```

**Precision mode** (software encoder, slower; `--rc crf` enables its test encodes for constant-quality encodes):
```
histv-cli --output-mode replace --codec hevc --bitrate 5 --precision --rc crf --container auto --overwrite yes --fallback yes --log-level quiet "$FILE"
```

Editing the script does not require changes in Sonarr or Radarr.

## Testing without encoding anything

Add `--dry-run` to the command in your script. HISTV prints the plan and changes nothing.

For example, on Linux:
```bash
histv-cli \
    --output-mode replace \
    --codec hevc \
    --bitrate 4 \
    --container auto \
    --overwrite yes \
    --fallback yes \
    --dry-run \
    "$FILE"
```

Check the Sonarr/Radarr logs (System > Logs) to see the output. Script output from `stdout` appears as Debug-level entries, and `stderr` appears as Info-level. Remove `--dry-run` to start encoding.

## Things to be aware of

### Changed extensions and sidecar files

In Replace mode, a changed extension (for example .mkv to .mp4) makes Sonarr and Radarr see the old file as missing. They may then delete the sidecar files they track: subtitles, .nfo files and thumbnails. HISTV warns when such files are present.

To avoid losing them, do one of these:

- Keep the extension: `--container auto` keeps .mkv and .mp4.
- Turn on the recycle bin in Sonarr or Radarr, so deleted files can be restored.

With "unmonitor deleted movies" on, Radarr may also unmonitor the film.

The extension still changes for other source types (.avi, .m4v, .ts and so on), with `--compat`, and when Dolby Vision is packaged with MP4Box (MP4 output).

### Temporary files

HISTV stages each encode in a hidden `.histv-tmp` folder beside the destination and moves it into place when finished. After a crash, you can delete the folder by hand once no HISTV is running. It can hold a finished encode that could not be moved into place; the log names it.

A `*.histv-bak-*` file is the original, set aside during the swap. If one remains after a crash, rename it back.

### Encoding takes time

Sonarr and Radarr wait for the script before processing the next import. An episode usually takes a few minutes on a GPU and longer on a CPU. A whole season is encoded one episode after another.

### Disk space

The original and the encode exist at the same time until the swap, so keep at least the size of the new file free. `--disk-limit` watches the drive holding the `--output` folder (by default `./output`), not the library, so it does not protect the library drive in Replace mode.

### HDR content

HDR is kept by default. Add `--no-hdr` to convert it to SDR with tone mapping.

### Docker

If Sonarr or Radarr runs in a container, `histv-cli`, `ffmpeg` and `ffprobe` must be available inside it, for example by bind-mounting them. The [LinuxServer.io Sonarr](https://hub.docker.com/r/linuxserver/sonarr) and [Radarr](https://hub.docker.com/r/linuxserver/radarr) pages explain volumes.

## Adding a log file (optional)

To keep a record of each import, redirect the output to a file.

On Linux/macOS, change the last part of the script to:
```bash
histv-cli \
    --output-mode replace \
    --codec hevc \
    --bitrate 4 \
    --container auto \
    --overwrite yes \
    --fallback yes \
    --log-level normal \
    "$FILE" \
    >> /var/log/histv-import.log 2>&1
```

On Windows, change the PowerShell histv-cli call to:
```powershell
& histv-cli `
    --output-mode replace `
    --codec hevc `
    --bitrate 4 `
    --container auto `
    --overwrite yes `
    --fallback yes `
    --log-level normal `
    "$FilePath" *>> "C:\Scripts\histv-import.log"
```

## Further reading

- [CLI documentation](CLI-README.md) and the [man page](man/histv-cli.1) - all flags
- [Sonarr Custom Scripts](https://wiki.servarr.com/sonarr/custom-scripts) - environment variables reference
- [Radarr Custom Scripts](https://wiki.servarr.com/radarr/custom-scripts) - environment variables reference
- [Servarr Wiki](https://wiki.servarr.com/) - the main documentation hub for Sonarr, Radarr, and related tools
- [LinuxServer.io Sonarr container](https://hub.docker.com/r/linuxserver/sonarr) - if you run Sonarr in Docker
- [LinuxServer.io Radarr container](https://hub.docker.com/r/linuxserver/radarr) - if you run Radarr in Docker