<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/branding/wordmark.svg">
    <img src="assets/branding/wordmark-light.svg" alt="Ondrane — Your media. Your rhythm." width="620">
  </picture>
</p>

<h3 align="center">Fast, native desktop media player for Windows & Linux</h3>

<p align="center">
  Written in <strong>Rust</strong> · GPU-accelerated <strong>Slint</strong> interface · Built-in <strong>pure-Rust media engine</strong>
</p>

<p align="center">
  <a href="https://github.com/Lib-LOCALE/ondrane/actions/workflows/ci.yml"><img src="https://github.com/Lib-LOCALE/ondrane/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/Lib-LOCALE/ondrane/releases/latest"><img src="https://img.shields.io/github/v/release/Lib-LOCALE/ondrane?color=78e3cb&label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/platforms-Windows%2010%2F11%20(x64)%20%7C%20Linux-blue" alt="Platforms">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-78e3cb" alt="License: MIT"></a>
</p>

<p align="center">
  <a href="docs/ondrane-showcase.mp4"><img src="docs/ondrane-showcase.webp" alt="Ondrane playing a film, opening the equalizer, then the library" width="100%"></a>
</p>

<p align="center"><sub>Film shown: <a href="https://durian.blender.org/">Sintel</a>, © copyright Blender Foundation | durian.blender.org, CC BY 3.0.</sub></p>

> **Ondrane** is an independent, pure-Rust desktop media player implementing [Juxtopposed](https://www.figma.com/@juxtopposed)'s [*VLC Redesign*](https://www.figma.com/community/file/1691465999134370980/vlc-redesign) (CC BY 4.0) with a GPU-accelerated Slint interface, zero-bloat native OS integrations across Windows and Linux, and pure-Rust engine modules that go well beyond the stock VLC Qt interface.
> It is not affiliated with or endorsed by [VideoLAN](https://www.videolan.org/videolan/) or Juxtopposed.

---

## Why Ondrane vs. stock VLC?

Stock VLC delegates almost everything (UI, dialogs, discovery, skins, preferences, playlist parsing, web interface) to heavyweight C/Qt/Lua layers. Ondrane rewrites the whole player in **memory-safe Rust + Slint**, media engine included: demuxing, decoding and audio output are pure-Rust crates, so **nothing else has to be installed**:

| Capability | Stock VLC (Qt) | Ondrane (Rust + Slint) |
| --- | --- | --- |
| **Media engine** | C libVLC + plugin scan | **Pure-Rust engine**: MP4/MOV, MKV/WebM, MPEG-TS, AVI, Ogg; H.264, HEVC (10-bit), AV1, VP8/VP9, MPEG-2; AAC, AC-3/E-AC-3, Opus, Vorbis, MP3, FLAC. Audio-clocked A/V sync, 10-band equalizer, track languages, SRT/VTT/ASS subtitles, HTTP(S) streams (pure-Rust TLS), HLS playlists (live and on demand, MPEG-TS or fragmented MP4 segments, sound in the same or a separate playlist) and web radios (MP3, AAC, M3U/PLS), H.264 decoding on the graphics card on Windows (Media Foundation, HEVC when the HEVC Video Extensions are installed) |
| **UI stack** | Qt widgets / legacy skin bitmap engine | **Declarative GPU-rendered Slint UI** with 6 built-in themes (**Catppuccin**, **Dracula**, **Nord**, **Gruvbox**, **Tokyo Night**, **Rosé Pine**) + custom JSON skins |
| **Windows dialogs & registry** | Qt file dialogs / heavy wrappers | **Direct Win32 FFI** (`GetOpenFileNameW`, `GetSaveFileNameW`, `SHBrowseForFolderW`, `RegGetValueW`, `SetDllDirectoryW`, `ShellExecuteW`, `SetThreadExecutionState`) — zero PowerShell, zero flashing console windows |
| **Linux integration** | Partial Qt abstraction | **Native Wayland XDG Portals** (FileChooser, Inhibit), StatusNotifier tray & D-Bus inhibit |
| **Seekbar preview & posters** | None out of the box | **SHA-1 keyed sprite-sheet cache & background poster worker** with frame-sequence sync |
| **Music waveform** | Flat progress slider | **Pure-Rust acoustic RMS waveform** (direct RIFF/WAVE PCM/float parsing) + smooth deterministic fallback for streams |
| **Playlists** | C module pipeline | **Pure-Rust parser** with BOM handling, `file://` decoding, and auto-detection for **M3U / M3U8 / PLS / XSPF** |
| **Chromecast** | Avahi / libmicrodns plugins + stream output chain | **Pure-Rust mDNS discovery and Cast v2 client** (TLS, built-in HTTP server for local files; the Chromecast must support the file’s codecs) |
| **Web remote & scrobbling** | Lua HTTP daemon + C module | **Built-in pure-Rust HTTPS remote** (`127.0.0.1` by default, optional LAN access, self-signed TLS, HTTP Basic Auth, responsive mobile UI) & **Last.fm / Libre.fm Audioscrobbler v1.2** |
| **Settings UX** | Overwhelming flat tree | **Clean 3-pillar settings** (App · Media · System), instant search, Basic/Advanced toggle & custom toolbar builder |

---

## Install

Download packages and checksums from [**Releases**](https://github.com/Lib-LOCALE/ondrane/releases).

> [!NOTE]
> The media engine is part of Ondrane itself: **no VLC, FFmpeg or codec pack to install**, on Windows as on Linux.

| Platform | Download | Notes |
| --- | --- | --- |
| **Windows 10 / 11 (x64)** | `Ondrane-Setup-<ver>.exe` or `ondrane-<ver>-windows-x86_64.zip` | Per-user installer (no admin rights required) & portable ZIP. Needs only the [VC++ x64 Runtime](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/). |
| **Linux (Flatpak)** | `ondrane-<ver>-x86_64.flatpak` | Self-contained (`flatpak install` then `flatpak run io.github.lib_locale.ondrane`). See [Flatpak guide](packaging/flatpak/README.md). |
| **Linux (Native archive)** | `ondrane-<ver>-linux-x86_64.tar.gz` | No VLC needed. Audio through PulseAudio/PipeWire or ALSA. Supports native Wayland & X11. |

All release files and automatic in-app updates are signed with **Minisign (Ed25519)** and verified before installation. See [`CODE_SIGNING_POLICY.md`](CODE_SIGNING_POLICY.md) for the public key, verification command (`minisign -Vm <file> -P RWRMSc/Y8XBQYqlVwcvfIBo6eeKXSDkl16qSgqbxlTH32whpF64Chip5`), and Windows SmartScreen status.

---

## Features & Showcase

- **Unified Library & Player** — Switch seamlessly between Home (*Continue Watching*, *Listen Again*, *Frequently Visited Folders*), Videos, Music, Network Streams, Playlists (`.m3u`, `.m3u8`, `.pls`, `.xspf`), and Recent History.
- **Audio & Video Precision** — 10-band equalizer with presets, replay gain, loudness normalization, night mode, compressor, stereo widening, hardware decoding toggle, video color adjustments, crop/zoom/aspect ratio, snapshots with instant preview, HTTP(S) streaming read with range requests (big Matroska files are streamed without a full index), HLS live and on-demand playlists and endless web radio streams.
- **Batch Subtitle Matcher** — Match external `.srt` / `.ass` / `.vtt` subtitle files to whole episode folders in one click.
- **Bilingual UI** — Complete English & French translations bundled directly into the binary.
- **Original Identity & Showcase** — Vector graphics, UI plates and motion assets crafted with **VectorCraft**, **PhotoCraft**, **EffectCraft**, and **SoundCraft** ([brand details](assets/branding/BRIEF.md)).

<details>
<summary>Screenshots & orbit motion assets</summary>

![Ondrane Player](docs/screenshots/player.png)

![Appearance and Settings](docs/screenshots/settings.png)

<p align="center">
  <img src="assets/branding/ondrane-motion.gif" alt="Ondrane orbit and play animation" width="128">
</p>

</details>

---

## Keyboard Shortcuts

| Action | Shortcut | Action | Shortcut |
| --- | --- | --- | --- |
| Open file(s) | `Ctrl+O` | Open folder | `Ctrl+F` |
| Play / Pause | `Space` | Stop | `S` |
| Fullscreen | `F` | Exit fullscreen | `Esc` |
| Previous / Next | `P` / `N` | Seek backward / forward | `Left` / `Right` |
| Volume up / down | `Up` / `Down` | Mute | `M` |
| Preferences | `Ctrl+P` | Toggle Library / Player | `Ctrl+L` |

All shortcuts are rebindable inside **Settings › Controls › Edit Keyboard Shortcuts**.

---

## Architecture (Pure Rust Workspace)

```text
ondrane/
├── ondrane/
│   ├── src/
│   │   ├── engine.rs         # Pure-Rust engine: playback clock, video pipeline, cpal audio, equalizer, subtitles
│   │   ├── pickers.rs        # Win32 common DLL dialogs (Open/Save/Browse) & Linux XDG portals
│   │   ├── library.rs        # Folder browser, history, M3U/PLS/XSPF parsers, pure-Rust WAV RMS waveform
│   │   ├── thumbs.rs         # SHA-1 seekbar sprite sheets & background poster extractor
│   │   ├── mdns.rs           # Pure-Rust mDNS (_googlecast._tcp.local) Chromecast discovery
│   │   ├── remote.rs         # Embedded HTTP remote-control server with mobile UI
│   │   ├── scrobbler.rs      # Pure-Rust Last.fm / Audioscrobbler v1.2 client
│   │   ├── system.rs         # Win32 Registry/ExecutionState, tray icon, update checks, notifications
│   │   ├── settings.rs       # 3-pillar (App / Media / System) JSON config & theme palettes
│   │   └── gui/              # Slint state controller, shortcuts, playback loop, capture devices
│   └── ui/                   # Declarative Slint components & Catppuccin/Dracula/Nord/Gruvbox/Tokyo/Rosé tokens
└── xtask/                    # License collector & NSIS Windows installer builder
```

---

## Build from Source

Requires **Rust 1.92+**, a C/C++ toolchain, and platform UI prerequisites:

### Windows (PowerShell)

```powershell
git clone https://github.com/Lib-LOCALE/ondrane.git
cd ondrane
cargo build --release --locked -p ondrane
.\target\release\ondrane.exe --diag
```

### Linux (Debian / Ubuntu)

```sh
git clone https://github.com/Lib-LOCALE/ondrane.git
cd ondrane
sudo apt install build-essential pkg-config libfontconfig1-dev libxkbcommon-dev libxkbcommon-x11-dev libasound2-dev
cargo build --release --locked -p ondrane
./target/release/ondrane --diag
```

Useful CLI flags:

```sh
ondrane path/to/video.mkv
ondrane --fullscreen --sub subtitles.srt video.mkv
ondrane --diag                          # Check the engine, audio devices, settings & tokens
SLINT_BACKEND=winit-software ondrane    # Software fallback when GPU acceleration is unavailable
```

See [packaging/BUILD.md](packaging/BUILD.md) for Windows NSIS installer generation (`cargo xtask windows-installer`), Linux packaging, and [docs/VALIDATION.md](docs/VALIDATION.md) for CI test coverage and known engine constraints.

---

## Credits & Licences

- **Application code:** [MIT License](LICENSE), preserving original copyright notices including [Nirmal Joseph Ukken](https://github.com/nirmaljosephukken).
- **Design system & pictograms:** [Juxtopposed](https://www.figma.com/@juxtopposed), [*VLC Redesign*](https://www.figma.com/community/file/1691465999134370980/vlc-redesign) ([CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- **UI framework:** [Slint](https://slint.dev) (Royalty-free Desktop, Mobile, and Web Applications License 2.0).
- **Media engine:** [FilmCraft](https://crates.io/crates/filmcraft-codecs) pure-Rust demuxers and decoders (MIT / Apache-2.0) and [cpal](https://github.com/RustAudio/cpal) audio output.
- **Typography & palettes:** Inter (SIL OFL) and upstream theme palettes preserved in [assets/theme-licenses](assets/theme-licenses).

<p align="center"><a href="https://slint.dev"><img src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="160"></a></p>
