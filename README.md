<p align="center">
  <img src="docs/icon.png" width="128" height="128" alt="CachyCast icon">
</p>

<h1 align="center">CachyCast</h1>

<p align="center">
  <b>Native Rust live streaming and recording studio for Linux (CachyOS / Arch).</b><br>
  Vulkan GPU compositing, hardware NVENC/VAAPI encoding, PipeWire & Wayland portal capture.
</p>

<p align="center">
  <b>English</b>
  &nbsp;·&nbsp;
  <a href="README.es.md">Español</a>
  &nbsp;·&nbsp;
  <a href="https://github.com/Bernard2806/cachycast/releases/latest"><b>Download AppImage</b></a>
  &nbsp;·&nbsp;
  <a href="docs/DEVELOPMENT.md">Development</a>
</p>

> **Origin & License Notice:** Based on [Midulive](https://github.com/midudev/midulive) by **midudev**.
> CachyCast is an independent, unofficial Linux port and fork distributed under the [GNU GPL v3](LICENSE) with the additional attribution and trademark terms in [NOTICE.md](NOTICE.md). It is **not** official and **not** endorsed by Midulive or midudev.

---

## Linux Compatibility

CachyCast is currently developed and tested **exclusively on CachyOS (Arch Linux–based)**.
It may also run on other Arch-based or rolling Linux distributions with Vulkan, PipeWire, and GStreamer installed, but other distros have **not** been tested yet.

### Tested Environment & Hardware

| Component | Tested Configuration |
| --- | --- |
| **Distribution** | CachyOS (Arch Linux base) |
| **Kernel** | `7.3.8-1-cachyos` (`x86_64`) |
| **CPU** | Intel Core i3-10105F @ 3.70 GHz |
| **GPU** | NVIDIA GeForce RTX 2060 (Vulkan + NVENC) |
| **RAM** | 16 GB (15 GiB usable) |
| **Desktop / Session** | KDE Plasma (Wayland + XDG Desktop Portal) |
| **Audio / Video Stack** | PipeWire `1.6.12`, GStreamer `1.28.9` |

---

## Features

- **Multistream** to YouTube, Twitch, Kick, Instagram, TikTok, X, Facebook, or any custom RTMP/RTMPS server with automatic reconnection and adaptive bitrate.
- **Horizontal (16:9) & Vertical (9:16) canvases simultaneously** with independent layouts for YouTube Shorts, TikTok, and Instagram.
- **Native Vulkan (`wgpu`) GPU compositor** with rounded masks, borders, drop shadows, scene transitions, and `cosmic-text` / `tiny-skia` overlays.
- **Hardware & software encoding via GStreamer**: NVIDIA NVENC (`nvh264enc` / `nvh265enc`), VAAPI, and automatic fallback to `x264enc` / `x265enc`, plus AAC-LC (`fdkaacenc` / `avenc_aac` / `faac`).
- **Native Linux capture**:
  - **Wayland Screen & Window capture** via XDG Desktop Portal (`ashpd`) + PipeWire (`pipewiresrc`), with X11 fallback (`ximagesrc`).
  - **System desktop audio** via PipeWire sink capture.
  - **Webcams** via V4L2 (`/dev/video*`) and **microphones** via `cpal` (PipeWire/PulseAudio/ALSA).
  - **Video files, images (PNG/JPEG/WebP/SVG), text, countdowns, chat overlays, and Twitch alerts**.
- **Built-in Twitch & YouTube integration**: unified chat panel, stream title/category editing, and Twitch Enhanced Broadcasting (multitrack).
- **Direct MP4 / FLV recording** without external `ffmpeg` subprocesses.
- **Bilingual UI** in English and Spanish.

---

## Install (AppImage)

1. Download the latest `CachyCast-*-x86_64.AppImage` from [Releases](https://github.com/Bernard2806/cachycast/releases/latest).
2. Make it executable and run it:

```sh
chmod +x CachyCast-*-x86_64.AppImage
./CachyCast-*-x86_64.AppImage
```

### Required System Packages on CachyOS / Arch Linux

The AppImage intentionally uses your host's graphics drivers, PipeWire, and GStreamer plugins to avoid ABI conflicts and keep full hardware acceleration (Vulkan + NVENC/VAAPI):

```sh
sudo pacman -S --needed \
  pipewire pipewire-alsa pipewire-pulse gst-plugin-pipewire \
  gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugins-ugly gst-libav \
  vulkan-icd-loader fuse3 xdg-desktop-portal
```

---

## Build from Source

```sh
git clone https://github.com/Bernard2806/cachycast.git cachycast && cd cachycast
cargo run --release
```

### Build the AppImage locally

```sh
./scripts/package-appimage.sh
```

This outputs `dist/CachyCast-<version>-x86_64.AppImage` and its `.sha256` checksum.

### Diagnostics / Self-test (headless)

```sh
./dist/CachyCast-*-x86_64.AppImage --selftest --list
./dist/CachyCast-*-x86_64.AppImage --selftest --secs 5
```

> Twitch and YouTube sign-in require your own OAuth credentials in `.env.local` (or environment variables): see [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md#platform-credentials).

---

## Credits & License

- **Based on [Midulive](https://github.com/midudev/midulive) by Miguel Ángel Durán (midudev)** — original macOS architecture, UI, RTMP/FLV/MP4 engine, and Twitch/YouTube integrations.
- Thanks to [OBS Studio](https://obsproject.com) for paving the way for open-source live streaming.

CachyCast is free software licensed under the [GNU GPL v3](LICENSE), subject to the [additional terms](NOTICE.md) under GPL-3.0 section 7 (attribution and trademark restrictions; see [TRADEMARKS.md](TRADEMARKS.md)). Third-party notices are listed in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
