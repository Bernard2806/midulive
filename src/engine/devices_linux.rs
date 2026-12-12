//! Dispositivos y captura nativa en Linux:
//! - Pantallas y ventanas: XDG Desktop Portal (`ashpd`) + PipeWire (`pipewiresrc`) en Wayland,
//!   con fallback X11 (`ximagesrc` + `x11rb`) en sesiones X11.
//! - Audio del sistema: captura de monitor PipeWire (`pipewiresrc` con `stream.capture.sink=true`).
//! - Cámaras: V4L2 (`/dev/video*`) mediante el crate `v4l`.
//! - Micrófonos: `cpal` (PipeWire/PulseAudio/ALSA).

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::{DisplayRef, FrameSlot};
use super::sys::PixelBuffer;
use crate::config::VideoSettings;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_audio as gst_audio;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use v4l::FourCC;
use v4l::buffer::Type as V4lBufType;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture as _;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

pub fn list_shareable() -> ShareableContent {
    let displays = platform::cg::list_displays()
        .into_iter()
        .map(|d| DisplayInfo { id: d.id, uuid: d.uuid, width: d.width, height: d.height })
        .collect();
    let windows = list_x11_windows();
    ShareableContent { displays, windows }
}

pub fn display_names() -> HashMap<u32, String> {
    platform::cg::list_displays().into_iter().map(|d| (d.id, d.name)).collect()
}

pub fn main_display_id() -> u32 {
    let list = platform::cg::list_displays();
    list.iter()
        .find(|d| d.primary)
        .or_else(|| list.first())
        .map_or(1, |d| d.id)
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    let mut out = Vec::new();
    for dev in v4l::context::enum_devices() {
        let path = dev.path().to_string_lossy().to_string();
        let Ok(d) = v4l::Device::with_path(dev.path()) else { continue };
        let Ok(caps) = d.query_caps() else { continue };
        if !caps.capabilities.contains(v4l::capability::Flags::VIDEO_CAPTURE) {
            continue;
        }
        if d.enum_formats().map(|f| f.is_empty()).unwrap_or(true) {
            continue;
        }
        let name = if caps.card.trim().is_empty() { path.clone() } else { caps.card.trim().to_string() };
        out.push(DeviceInfo { id: path, name });
    }
    out
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    devices
        .filter_map(|dev| {
            let desc = dev.description().ok()?;
            let name = desc.name().to_string();
            let id = dev.id().map(|id| id.to_string()).unwrap_or_else(|_| name.clone());
            Some(DeviceInfo { id, name })
        })
        .collect()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    let host = cpal::default_host();
    let dev = host.default_input_device()?;
    let desc = dev.description().ok()?;
    let name = desc.name().to_string();
    let id = dev.id().map(|id| id.to_string()).unwrap_or_else(|_| name.clone());
    Some(DeviceInfo { id, name })
}

pub fn name_from_unique_id(id: &str) -> Option<String> {
    (!id.is_empty()).then(|| id.to_string())
}

pub fn set_hide_notifications(_on: bool) {}

fn list_x11_windows() -> Vec<WindowInfo> {
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let root = conn.setup().roots[screen_num].root;
    let Some(net_client_list) = conn.intern_atom(false, b"_NET_CLIENT_LIST").ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    let Some(net_wm_name) = conn.intern_atom(false, b"_NET_WM_NAME").ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    let Some(utf8) = conn.intern_atom(false, b"UTF8_STRING").ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    let Some(prop) = conn
        .get_property(false, root, net_client_list.atom, AtomEnum::WINDOW, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return Vec::new();
    };
    let Some(ids) = prop.value32() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for wid in ids {
        let title = conn
            .get_property(false, wid, net_wm_name.atom, utf8.atom, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| String::from_utf8(r.value).ok())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                conn.get_property(false, wid, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.value).to_string())
            })
            .unwrap_or_default();
        if title.trim().is_empty() {
            continue;
        }
        let app = conn
            .get_property(false, wid, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.value
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .last()
                    .map(|s| String::from_utf8_lossy(s).to_string())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let (width, height) = conn
            .get_geometry(wid)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|g| (u32::from(g.width), u32::from(g.height)))
            .unwrap_or((0, 0));
        if width < 120 || height < 80 {
            continue;
        }
        out.push(WindowInfo { id: wid, title, app, width, height });
    }
    out
}

// ---------- Captura de pantalla / ventana / audio del sistema ----------

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: DisplayRef, cursor: bool },
    Window(u32),
    SystemAudio,
}

pub struct ScreenCapture {
    stop: Arc<AtomicBool>,
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        _consuming: Option<Arc<AtomicBool>>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let fps = video.fps.max(1);
        let _ = std::thread::Builder::new().name("midulive-screen".into()).spawn(move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            match target {
                ScreenTarget::SystemAudio => {
                    if let Some(audio) = audio {
                        run_system_audio(audio, flag);
                    }
                }
                ScreenTarget::Display { cursor, .. } => {
                    if let Some(slot) = slot {
                        run_screen_capture(false, None, cursor, fps, slot, flag);
                    }
                }
                ScreenTarget::Window(wid) => {
                    if let Some(slot) = slot {
                        run_screen_capture(true, Some(wid), true, fps, slot, flag);
                    }
                }
            }
        });
        Self { stop }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

fn run_screen_capture(
    window: bool,
    window_id: Option<u32>,
    cursor: bool,
    fps: u32,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
) {
    // En tests unitarios con IDs sintéticos no abrimos el diálogo interactivo del portal KDE/Wayland.
    #[cfg(test)]
    {
        let _ = (window, window_id, cursor, fps, slot, stop);
        return;
    }
    #[cfg(not(test))]
    {
        if gst::init().is_err() {
            log::error!("No se pudo inicializar GStreamer para captura de pantalla");
            return;
        }

        if is_wayland() {
            if let Err(e) = run_wayland_portal_capture(window, cursor, fps, &slot, &stop) {
                log::warn!("Captura por XDG Desktop Portal / PipeWire falló ({e}); intentando fallback X11");
                if !stop.load(Ordering::Relaxed) {
                    run_x11_capture(window_id, cursor, fps, &slot, &stop);
                }
            }
        } else {
            run_x11_capture(window_id, cursor, fps, &slot, &stop);
        }
    }
}

#[cfg(not(test))]
fn run_wayland_portal_capture(
    window: bool,
    cursor: bool,
    fps: u32,
    slot: &Arc<FrameSlot>,
    stop: &Arc<AtomicBool>,
) -> anyhow::Result<()> {
    use ashpd::desktop::PersistMode;
    use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
    use std::os::fd::AsRawFd;

    let (fd, node_id, _session) = pollster::block_on(async {
        let proxy = Screencast::new().await?;
        let session = proxy.create_session(Default::default()).await?;
        let source_type = if window { SourceType::Window } else { SourceType::Monitor };
        let cursor_mode = if cursor { CursorMode::Embedded } else { CursorMode::Hidden };
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_sources(source_type | source_type)
                    .set_cursor_mode(cursor_mode)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked),
            )
            .await?
            .response()?;
        let response = proxy.start(&session, None, Default::default()).await?.response()?;
        let stream = response
            .streams()
            .first()
            .ok_or_else(|| anyhow::anyhow!("El portal no devolvió ningún stream de pantalla"))?;
        let node_id = stream.pipe_wire_node_id();
        let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
        Ok::<_, anyhow::Error>((fd, node_id, session))
    })?;

    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("pipewiresrc")
        .property("fd", fd.as_raw_fd())
        .property("path", node_id.to_string())
        .property("do-timestamp", true)
        .build()?;
    let convert = gst::ElementFactory::make("videoconvert").build()?;
    let caps = gst::ElementFactory::make("capsfilter").build()?;
    caps.set_property(
        "caps",
        gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .field("framerate", gst::FractionRange::new(gst::Fraction::new(1, 1), gst::Fraction::new(fps as i32, 1)))
            .build(),
    );
    let appsink = gst_app::AppSink::builder()
        .sync(false)
        .max_buffers(2)
        .drop(true)
        .build();

    pipeline.add_many([&src, &convert, &caps, appsink.upcast_ref()])?;
    gst::Element::link_many([&src, &convert, &caps, appsink.upcast_ref()])?;
    pipeline.set_state(gst::State::Playing)?;

    pump_video_appsink(&appsink, slot, stop);

    let _ = pipeline.set_state(gst::State::Null);
    Ok(())
}

fn run_x11_capture(window_id: Option<u32>, cursor: bool, fps: u32, slot: &Arc<FrameSlot>, stop: &Arc<AtomicBool>) {
    let Ok(src) = gst::ElementFactory::make("ximagesrc").build() else {
        log::warn!("Plugin GStreamer `ximagesrc` no disponible");
        return;
    };
    src.set_property("use-damage", false);
    src.set_property("show-pointer", cursor);
    if let Some(wid) = window_id {
        src.set_property("xid", u64::from(wid));
    }
    let Ok(convert) = gst::ElementFactory::make("videoconvert").build() else { return };
    let Ok(caps) = gst::ElementFactory::make("capsfilter").build() else { return };
    caps.set_property(
        "caps",
        gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .field("framerate", gst::Fraction::new(fps as i32, 1))
            .build(),
    );
    let appsink = gst_app::AppSink::builder().sync(false).max_buffers(2).drop(true).build();
    let pipeline = gst::Pipeline::new();
    if pipeline.add_many([&src, &convert, &caps, appsink.upcast_ref()]).is_err()
        || gst::Element::link_many([&src, &convert, &caps, appsink.upcast_ref()]).is_err()
        || pipeline.set_state(gst::State::Playing).is_err()
    {
        log::warn!("No se pudo arrancar la captura X11");
        return;
    }
    pump_video_appsink(&appsink, slot, stop);
    let _ = pipeline.set_state(gst::State::Null);
}

fn pump_video_appsink(appsink: &gst_app::AppSink, slot: &Arc<FrameSlot>, stop: &Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_mseconds(100)) else {
            continue;
        };
        let (Some(caps), Some(buffer)) = (sample.caps(), sample.buffer()) else {
            continue;
        };
        let Ok(info) = gst_video::VideoInfo::from_caps(caps) else {
            continue;
        };
        let Ok(frame) = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info) else {
            continue;
        };
        let w = frame.width() as usize;
        let h = frame.height() as usize;
        if w == 0 || h == 0 {
            continue;
        }
        let Ok(data) = frame.plane_data(0) else { continue };
        let stride = frame.plane_stride()[0] as usize;
        let row_bytes = w * 4;
        let mut bgra = vec![0u8; row_bytes * h];
        for y in 0..h {
            let s0 = y * stride;
            let d0 = y * row_bytes;
            if s0 + row_bytes <= data.len() {
                bgra[d0..d0 + row_bytes].copy_from_slice(&data[s0..s0 + row_bytes]);
            }
        }
        if let Some(pb) = PixelBuffer::from_bgra(w, h, bgra) {
            slot.publish(pb);
        }
    }
}

fn run_system_audio(audio: Arc<AudioInput>, stop: Arc<AtomicBool>) {
    if gst::init().is_err() {
        return;
    }
    let pipeline = gst::Pipeline::new();
    let src = match gst::ElementFactory::make("pipewiresrc").build() {
        Ok(el) => {
            if let Ok(props) = "props,stream.capture.sink=true".parse::<gst::Structure>() {
                el.set_property("stream-properties", props);
            }
            el
        }
        Err(_) => {
            log::warn!("Audio del sistema: falta el plugin GStreamer `pipewiresrc`");
            return;
        }
    };
    let Ok(conv) = gst::ElementFactory::make("audioconvert").build() else { return };
    let Ok(resample) = gst::ElementFactory::make("audioresample").build() else { return };
    let Ok(caps) = gst::ElementFactory::make("capsfilter").build() else { return };
    let out_info = gst_audio::AudioInfo::builder(gst_audio::AudioFormat::F32le, SAMPLE_RATE, 2)
        .layout(gst_audio::AudioLayout::Interleaved)
        .build();
    let Ok(out_info) = out_info else { return };
    let Ok(audio_caps) = out_info.to_caps() else { return };
    caps.set_property("caps", &audio_caps);

    let appsink = gst_app::AppSink::builder().sync(false).max_buffers(8).drop(true).build();
    if pipeline.add_many([&src, &conv, &resample, &caps, appsink.upcast_ref()]).is_err()
        || gst::Element::link_many([&src, &conv, &resample, &caps, appsink.upcast_ref()]).is_err()
        || pipeline.set_state(gst::State::Playing).is_err()
    {
        log::warn!("No se pudo iniciar la captura de audio del sistema via PipeWire");
        return;
    }
    let mut pcm = Vec::<f32>::new();
    while !stop.load(Ordering::Relaxed) {
        let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_mseconds(100)) else {
            continue;
        };
        let Some(buf) = sample.buffer() else { continue };
        let Ok(map) = buf.map_readable() else { continue };
        let bytes = map.as_slice();
        pcm.clear();
        pcm.extend(bytes.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])));
        if !pcm.is_empty() {
            audio.push_interleaved(&pcm, 2, None);
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
}

// ---------- Cámara (V4L2) y Micrófono (cpal) ----------

pub struct AvCapture {
    stop: Arc<AtomicBool>,
    camera: bool,
}

impl AvCapture {
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let path = device_id.to_string();
        let _ = std::thread::Builder::new().name("midulive-cam".into()).spawn(move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            run_v4l2_camera(&path, slot, canvas, active, flag);
        });
        Self { stop, camera: true }
    }

    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let wanted = device_id.map(str::to_string);
        let _ = std::thread::Builder::new().name("midulive-mic".into()).spawn(move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInteractive);
            run_cpal_mic(wanted.as_deref(), input, flag);
        });
        Self { stop, camera: false }
    }

    pub fn needs_restart(&self, _follow_default: bool) -> bool {
        false
    }

    pub fn is_camera(&self) -> bool {
        self.camera
    }
}

impl Drop for AvCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run_v4l2_camera(
    device_path: &str,
    slot: Arc<FrameSlot>,
    canvas: (u32, u32),
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let dev = if device_path.is_empty() {
        v4l::Device::new(0)
    } else {
        v4l::Device::with_path(device_path)
    };
    let Ok(dev) = dev else {
        log::warn!("No se pudo abrir la cámara V4L2: {device_path}");
        return;
    };
    let mut fmt = match dev.format() {
        Ok(f) => f,
        Err(e) => {
            log::warn!("V4L2 format error ({device_path}): {e}");
            return;
        }
    };
    let target_h = canvas.0.clamp(480, 1080);
    let target_w = target_h * 16 / 9;
    fmt.width = target_w;
    fmt.height = target_h;
    // Preferir MJPG o YUYV por compatibilidad universal con webcams USB Linux.
    for fcc in [*b"MJPG", *b"YUYV"] {
        fmt.fourcc = FourCC::new(&fcc);
        if let Ok(applied) = dev.set_format(&fmt) {
            fmt = applied;
            break;
        }
    }
    let Ok(mut stream) = v4l::prelude::MmapStream::with_buffers(&dev, V4lBufType::VideoCapture, 4) else {
        log::warn!("No se pudo iniciar MmapStream V4L2 en {device_path}");
        return;
    };

    while !stop.load(Ordering::Relaxed) {
        if !active.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let Ok((buf, _meta)) = stream.next() else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        if !slot.camera_due(super::sys::now_ns()) {
            continue;
        }
        let pb = match &fmt.fourcc.repr {
            b"MJPG" => image::load_from_memory_with_format(buf, image::ImageFormat::Jpeg).ok().and_then(|img| {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                let mut bgra = vec![0u8; (w * h * 4) as usize];
                for (s, d) in rgba.as_raw().chunks_exact(4).zip(bgra.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
                PixelBuffer::from_bgra(w as usize, h as usize, bgra)
            }),
            b"YUYV" => yuyv_to_bgra(buf, fmt.width as usize, fmt.height as usize),
            _ => None,
        };
        if let Some(pb) = pb {
            slot.publish(pb);
        }
    }
}

fn yuyv_to_bgra(src: &[u8], w: usize, h: usize) -> Option<PixelBuffer> {
    if src.len() < w * h * 2 {
        return None;
    }
    let mut bgra = vec![0u8; w * h * 4];
    let clamp = |v: i32| v.clamp(0, 255) as u8;
    for i in 0..(w * h / 2) {
        let y0 = i32::from(src[i * 4]) - 16;
        let u = i32::from(src[i * 4 + 1]) - 128;
        let y1 = i32::from(src[i * 4 + 2]) - 16;
        let v = i32::from(src[i * 4 + 3]) - 128;

        for (k, y) in [y0, y1].into_iter().enumerate() {
            let c = 298 * y;
            let r = clamp((c + 409 * v + 128) >> 8);
            let g = clamp((c - 100 * u - 208 * v + 128) >> 8);
            let b = clamp((c + 516 * u + 128) >> 8);
            let di = (i * 2 + k) * 4;
            bgra[di] = b;
            bgra[di + 1] = g;
            bgra[di + 2] = r;
            bgra[di + 3] = 255;
        }
    }
    PixelBuffer::from_bgra(w, h, bgra)
}

fn run_cpal_mic(wanted_id: Option<&str>, input: Arc<AudioInput>, stop: Arc<AtomicBool>) {
    let host = cpal::default_host();
    let device = wanted_id
        .and_then(|id| {
            host.input_devices().ok()?.find(|d| {
                d.id().map(|did| did.to_string() == id).unwrap_or(false)
                    || d.description().map(|desc| desc.name() == id).unwrap_or(false)
            })
        })
        .or_else(|| host.default_input_device());
    let Some(device) = device else {
        log::warn!("No se encontró ningún micrófono en Linux");
        return;
    };
    let Ok(config) = device.default_input_config() else {
        log::warn!("No se pudo leer la configuración del micrófono");
        return;
    };
    let channels = usize::from(config.channels());
    let rate = config.sample_rate();
    let input_cb = input.clone();
    let err_fn = |err| log::warn!("Error en captura de micrófono: {err}");

    let push_f32 = move |input: &AudioInput, data: &[f32]| {
        if channels == 0 || data.is_empty() {
            return;
        }
        if rate == SAMPLE_RATE {
            input.push_interleaved(data, channels, None);
        } else {
            let frames = data.len() / channels;
            input.push_resampled(frames, rate, None, |i| {
                let l = data[i * channels];
                let r = if channels > 1 { data[i * channels + 1] } else { l };
                [l, r]
            });
        }
    };

    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            config.into(),
            move |data: &[f32], _| push_f32(&input_cb, data),
            err_fn,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            config.into(),
            move |data: &[i16], _| {
                if rate == SAMPLE_RATE {
                    input_cb.push_i16_interleaved(data, channels, None);
                } else {
                    let f: Vec<f32> = data.iter().map(|&s| f32::from(s) / 32768.0).collect();
                    push_f32(&input_cb, &f);
                }
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_input_stream(
            config.into(),
            move |data: &[u16], _| {
                let f: Vec<f32> = data.iter().map(|&s| (f32::from(s) - 32768.0) / 32768.0).collect();
                push_f32(&input_cb, &f);
            },
            err_fn,
            None,
        ),
        _ => {
            log::warn!("Formato de audio de micrófono no soportado");
            return;
        }
    };
    let Ok(stream) = stream else {
        log::warn!("No se pudo abrir el stream del micrófono");
        return;
    };
    if stream.play().is_err() {
        return;
    }
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
    }
}
