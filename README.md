# ClipDat

A lightweight, always-on clip recorder for Windows. It keeps the last few seconds of your game in memory and saves them as an MP4 when you press a hotkey or say a phrase. It also comes with a small app for browsing, trimming and sharing your clips.

The recording is done by your GPU's hardware encoder (NVENC on NVIDIA), so it costs very little while you play.

## Features

**Recording**
- Replay buffer from 5 to 600 seconds (30 by default), saved with **Alt+F10** or from the tray icon.
- H.264, HEVC or AV1 at up to 240 fps. You can set the bitrate and downscale the output.
- A **games list**: whichever listed game is running gets recorded on its own, and the one in focus wins when several are open. When none are running, it records your monitor instead. Each game can have its own quality settings.
- A menu in the app to override this with a specific window or the whole monitor, without restarting the recorder.
- Desktop audio and microphone, optionally also stored as **separate tracks** so you can edit them later.
- **Voice clipping**: say a phrase such as "clip that" to save a clip. Each phrase can have its own clip length. The speech recognition runs on your PC.
- Optional automatic cleanup of old clips by total size or age. Favorites are never deleted.

**Clip library**
- Clips grouped by day, with search, a game filter, favorites and a preview when you hover over a thumbnail.
- Play clips in the app with sound, or open them in your usual video player.
- **Trim** without re-encoding, by dragging handles or typing start and end times.
- **Smaller copy for Discord**: re-encodes the clip, or the trimmed part, to fit under 10 MB or 50 MB and copies it, ready to paste.
- **Mute game or mic** in a clip that has separate tracks. The muted track is removed from the file, so a shared clip doesn't contain it. The original audio is saved next to your clips, so you can put it back.
- Rename (F2), copy the file to paste anywhere (Ctrl+C), or delete to the Recycle Bin (Del).

## Requirements

- Windows 10 or 11.
- A GPU with a hardware video encoder for the codec you choose. NVIDIA is preferred, and other vendors' Media Foundation encoders are used when present.
- For voice clipping: the Windows desktop speech recognizer for your language (English is included with Windows).

## Install

Run `ClipDat-<version>.msi`. It installs for your Windows account only, without needing admin rights, and adds a Start menu shortcut. Starting ClipDat with Windows is an option in Settings.

Clips are saved to `Videos\ClipDat` by default; you can change this in Settings. Settings and the recorder log live in `%APPDATA%\ClipDat`.

## How it fits together

ClipDat is two programs:

| Program | What it does |
| --- | --- |
| `clipdat-recorder.exe` | Runs in the tray. Captures the screen with Windows Graphics Capture and encodes it, records audio, and keeps the replay buffer. It also handles the hotkey, voice clipping and cleanup. |
| `clipdat.exe` | The clip library and settings app. It talks to the recorder over the named pipe `\\.\pipe\clipdat`. |

The recorder keeps running when the app is closed.

### Crates

| Crate | Purpose |
| --- | --- |
| `crates/protocol` | Config, IPC messages and validation, shared by both programs. |
| `crates/recorder` | The recorder: capture, encoding, audio, replay buffer, MP4 muxing, hotkey, voice, tray. |
| `crates/media` | MP4 reading and writing, lossless trim and track editing, Discord export, frame decoding and playback. |
| `crates/clips` | The library and settings app, built with [GPUI](https://www.gpui.rs/) and gpui-component. |

## Building

You need Rust (the version is pinned in `rust-toolchain.toml`; rustup installs it automatically) on Windows.

```powershell
cargo build --release --workspace
```

The programs end up in `target\release`. To also build the installer (needs the .NET SDK, which is used for the WiX tool listed in `dotnet-tools.json`):

```powershell
.\installer\build.ps1
```

This writes `target\ClipDat-<version>.msi`.

Checks:

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets
cargo test --workspace
```

## License

[MIT](LICENSE)
