<p align="center">
  <img src="docs/icon.png" width="128" height="128" alt="Logo de CachyCast">
</p>

<h1 align="center">CachyCast</h1>

<p align="center">
  <b>Estudio nativo de streaming y grabación en Rust para Linux (CachyOS / Arch).</b><br>
  Composición GPU en Vulkan, codificación por hardware NVENC/VAAPI y captura nativa por PipeWire y Wayland.
</p>

<p align="center">
  <a href="README.md">English</a>
  &nbsp;·&nbsp;
  <b>Español</b>
  &nbsp;·&nbsp;
  <a href="https://github.com/Bernard2806/cachycast/releases/latest"><b>Descargar AppImage</b></a>
  &nbsp;·&nbsp;
  <a href="docs/DEVELOPMENT.md">Desarrollo</a>
</p>

> **Atribución y Licencia:** Basado en [Midulive](https://github.com/midudev/midulive) por **midudev** (*Based on Midulive by midudev*).
> CachyCast es un fork independiente y no oficial portado a Linux bajo licencia [GNU GPL v3](LICENSE) junto con los términos adicionales de atribución y marca de [NOTICE.md](NOTICE.md). **No** es oficial ni está respaldado por Midulive ni por midudev.

---

## Compatibilidad con Linux

Actualmente trabajamos y probamos la compatibilidad **únicamente en CachyOS (distribución basada en Arch Linux)**.
Es posible que funcione en otras distribuciones basadas en Arch o rolling release que dispongan de Vulkan, PipeWire y GStreamer, pero por ahora **solo ha sido verificado en este entorno**.

### Entorno y Hardware Probado

| Componente | Configuración probada |
| --- | --- |
| **Distribución** | CachyOS (base Arch Linux) |
| **Kernel** | `7.3.8-1-cachyos` (`x86_64`) |
| **Procesador (CPU)** | Intel Core i3-10105F @ 3.70 GHz |
| **Gráfica (GPU)** | NVIDIA GeForce RTX 2060 (Vulkan + NVENC) |
| **Memoria RAM** | 16 GB (15 GiB utilizables) |
| **Escritorio / Sesión** | KDE Plasma (Wayland + XDG Desktop Portal) |
| **Stack Multimedia** | PipeWire `1.6.12`, GStreamer `1.28.9` |

---

## Características

- **Multistream** a YouTube, Twitch, Kick, Instagram, TikTok, X, Facebook o cualquier servidor RTMP/RTMPS con reconexión automática y bitrate adaptable.
- **Lienzo horizontal (16:9) y vertical (9:16) simultáneos** con disposición independiente para YouTube Shorts, TikTok e Instagram.
- **Compositor GPU nativo en Vulkan (`wgpu`)** con máscaras redondeadas, bordes, sombras, transiciones y overlays rasterizados con `cosmic-text` y `tiny-skia`.
- **Codificación por hardware y software con GStreamer**: NVIDIA NVENC (`nvh264enc` / `nvh265enc`), VAAPI y fallback automático a `x264enc` / `x265enc`, más audio AAC-LC (`fdkaacenc` / `avenc_aac` / `faac`).
- **Captura nativa en Linux**:
  - **Pantallas y ventanas en Wayland** mediante XDG Desktop Portal (`ashpd`) + PipeWire (`pipewiresrc`), con fallback X11 (`ximagesrc`).
  - **Audio de escritorio / sistema** mediante captura de monitor PipeWire.
  - **Cámaras** vía V4L2 (`/dev/video*`) y **micrófonos** vía `cpal` (PipeWire/PulseAudio/ALSA).
  - **Vídeos locales, imágenes (PNG/JPEG/WebP/SVG), texto, cuentas atrás, chat en pantalla y alertas de Twitch**.
- **Integración con Twitch y YouTube**: panel de chat unificado, cambio de título/categoría y Twitch Enhanced Broadcasting (multipista).
- **Grabación directa a MP4 / FLV** sin lanzar procesos externos de `ffmpeg`.
- **Interfaz en español e inglés**.

---

## Instalación (AppImage)

1. Descarga el último `CachyCast-*-x86_64.AppImage` desde [Releases](https://github.com/Bernard2806/cachycast/releases/latest).
2. Dale permisos de ejecución y ábrelo:

```sh
chmod +x CachyCast-*-x86_64.AppImage
./CachyCast-*-x86_64.AppImage
```

### Paquetes recomendados en CachyOS / Arch Linux

El `.AppImage` usa deliberadamente los drivers gráficos, PipeWire y plugins de GStreamer del sistema para evitar conflictos de ABI y mantener aceleración completa por hardware (Vulkan + NVENC/VAAPI):

```sh
sudo pacman -S --needed \
  pipewire pipewire-alsa pipewire-pulse gst-plugin-pipewire \
  gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugins-ugly gst-libav \
  vulkan-icd-loader fuse3 xdg-desktop-portal
```

---

## Compilar desde el código fuente

```sh
git clone https://github.com/Bernard2806/cachycast.git cachycast && cd cachycast
cargo run --release
```

### Generar el `.AppImage` localmente

```sh
./scripts/package-appimage.sh
```

Genera `dist/CachyCast-<versión>-x86_64.AppImage` junto con su archivo `.sha256`.

### Diagnóstico / Autoprueba sin interfaz

```sh
./dist/CachyCast-*-x86_64.AppImage --selftest --list
./dist/CachyCast-*-x86_64.AppImage --selftest --secs 5
```

> Iniciar sesión con Twitch o YouTube requiere tus propias credenciales OAuth en `.env.local` (o variables de entorno): consulta [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md#platform-credentials).

---

## Créditos y Licencia

- **Basado en [Midulive](https://github.com/midudev/midulive) de Miguel Ángel Durán (midudev)** (*Based on Midulive by midudev*), autor de la arquitectura original, la interfaz GPUI, los muxers RTMP/FLV/MP4 y las integraciones de Twitch y YouTube.
- Gracias a [OBS Studio](https://obsproject.com) por abrir el camino del streaming libre.

CachyCast es software libre bajo la [GNU GPL v3](LICENSE), sujeto a los [términos adicionales](NOTICE.md) de la sección 7 de la GPL-3.0 (atribución y marcas registradas; ver [TRADEMARKS.md](TRADEMARKS.md)). Las licencias de terceros se detallan en [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
