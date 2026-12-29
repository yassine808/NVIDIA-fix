# NVIDIA-Fix

**Fix a corrupted NVIDIA ShadowPlay recording. Get a clean, playable copy — no re-encoding, nothing uploaded.**

[![Download](https://img.shields.io/badge/Download-NVIDIA--Fix.exe-f0b44a?style=for-the-badge&logo=windows&logoColor=1a1204)](https://github.com/yassine808/NVIDIA-fix/releases/latest)

![NVIDIA-Fix home screen](docs/screenshots/home.png)

## What it does

Pick a broken ShadowPlay clip. Press **Recover video**. You get:

- `clip.clean.mp4` — the good part, copied (not re-encoded)
- `clip.clean.audio.m4a` — the sound from the broken part (optional)
- `clip.clean.report.json` — proof of what happened (optional)

![NVIDIA-Fix result screen](docs/screenshots/result.png)

Your original is never changed.

## How to use it

1. Download `NVIDIA-Fix.exe` from [Releases](https://github.com/yassine808/NVIDIA-fix/releases/latest) and run it.
2. Drop your recording on the window (or browse / paste the path). A preview of
   the selected recording appears in the app.
3. Choose what to save with the **Extra files** switch: leave it on to export
   the final video plus the old audio and the JSON report, or turn it off for
   the final video only.
4. Click **Recover video** and wait. The result page previews the recovered
   clean video and lists the saved files.

The app shows how much was lost and how much was recovered, then lists the saved files.

## The honest part

If ShadowPlay overwrote the start of the clip with a copy of later footage, that
start is gone. No tool can bring it back. This app recovers everything that still
exists and tells you exactly what was destroyed. It never fakes the missing part.

## Requirements

Windows 10 or 11 with the WebView2 Runtime (included with Windows 11 and
current Windows 10). ffmpeg is embedded in the release exe — nothing else to
install.

## Build from source

The app runtime is 100% Rust: the recovery engine and the desktop host are
Rust, and the UI is the HTML/CSS/JS in `ui/`, embedded into the executable and
served to the WebView2 window over a custom protocol. There is no Node,
Electron or Python in the app runtime.

```powershell
cargo build --release --bin nvidia-fix --bin nvidia-fix-desktop
cargo test                                        # engine + desktop tests
cargo run --bin nvidia-fix -- fix "clip.mp4"      # CLI
cargo run --bin nvidia-fix-desktop                # desktop window

# Single self-contained exe (embeds ffmpeg/ffprobe from recovery/tools/ff):
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
# -> release\NVIDIA-Fix-1.3.0.exe
```

`scripts\smoke-ui.js` drives the real WebView2 window over the Chrome DevTools
Protocol and is used for UI verification.

## License

[MIT](LICENSE) © 2026 yassine808
