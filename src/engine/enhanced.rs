//! Twitch Enhanced Broadcasting: Twitch decide qué calidades codificar (según
//! el equipo y los lienzos) y las recibe todas por una única conexión RTMP
//! multipista (Enhanced RTMP v2), en lugar de transcodificarlas en sus
//! servidores. Mismo protocolo que OBS (frontend/utility/GoLiveAPI_* y
//! MultitrackVideoOutput.cpp): un POST a GetClientConfiguration antes de emitir.

use super::flv::MediaPacket;
use crate::config::{Canvas, EncoderKind, H264Profile};
use crate::twitch::http::{self, Body};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const CONFIG_URL: &str = "https://ingest.twitch.tv/api/v3/GetClientConfiguration";

/// Estado de Enhanced Broadcasting en la emisión en curso (para la UI).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnhancedState {
    /// Pidiendo la configuración a Twitch.
    Preparing,
    /// Emitiendo estas calidades (y el aviso de Twitch, si lo hay).
    Active { summary: String, warning: Option<String> },
    /// No se pudo: Twitch recibe la emisión normal. Motivo.
    Fallback(String),
}

/// Una calidad que pide Twitch.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackPlan {
    pub canvas: Canvas,
    pub width: u32,
    pub height: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub kbps: u32,
    pub keyint_sec: u32,
    /// Se codifica uno de cada `divisor` frames del lienzo (p. ej. 30 fps de un lienzo a 60).
    pub divisor: u32,
}

/// Lo que hay que codificar y adónde enviarlo.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub server: String,
    pub key: String,
    pub tracks: Vec<TrackPlan>,
    /// Aviso de Twitch que no impide emitir.
    pub warning: Option<String>,
}

impl Plan {
    pub fn total_kbps(&self) -> u32 {
        self.tracks.iter().map(|t| t.kbps).sum()
    }

    pub fn summary(&self) -> String {
        self.tracks
            .iter()
            .map(|t| format!("{}p {}", t.width.min(t.height), if t.kind.is_hevc() { "HEVC" } else { "H.264" }))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Lienzo que se ofrece a Twitch: tamaño y fps.
#[derive(Clone, Copy, Debug)]
pub struct CanvasInfo {
    pub canvas: Canvas,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// Pide la configuración a Twitch (bloquea: llamar fuera del hilo de la UI).
pub fn request(key: &str, canvases: &[CanvasInfo]) -> Result<Plan> {
    let body = post_body(key, canvases);
    let response = http::request("POST", CONFIG_URL, &[], Body::Json(&body))
        .context("No se pudo pedir la configuración a Twitch")?;
    if !response.ok() {
        bail!("Twitch respondió {}: {}", response.status, response.error_message());
    }
    let config: Config = response.json()?;
    plan(config, key, canvases)
}

fn post_body(key: &str, canvases: &[CanvasInfo]) -> serde_json::Value {
    let cpu = sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "Apple Silicon".into());
    let total = sysctl_u64("hw.memsize").unwrap_or(0);
    let free = sysctl_u64("vm.page_free_count").unwrap_or(0) * sysctl_u64("hw.pagesize").unwrap_or(16384);
    let info = objc2_foundation::NSProcessInfo::processInfo();
    let version = info.operatingSystemVersion();
    let release = match version.majorVersion {
        14 => "Sonoma",
        15 => "Sequoia",
        26 => "Tahoe",
        _ => "unknown",
    };
    json!({
        "service": "IVS",
        "schema_version": "2025-01-25",
        "authentication": key,
        "client": {
            "name": "midulive",
            "version": env!("CARGO_PKG_VERSION"),
            "supported_codecs": ["h264", "h265"],
        },
        "capabilities": {
            "cpu": {
                "physical_cores": sysctl_u64("hw.physicalcpu").unwrap_or(1),
                "logical_cores": sysctl_u64("hw.logicalcpu").unwrap_or(1),
                "speed": null,
                "name": cpu,
            },
            "memory": { "total": total, "free": free },
            "gaming_features": null,
            "system": {
                "version": info.operatingSystemVersionString().to_string(),
                "name": "macOS",
                "build": 0,
                "release": release,
                "revision": "",
                "bits": 64,
                "arm": cfg!(target_arch = "aarch64"),
                "armEmulation": false,
            },
            // Apple Silicon: la GPU es la del SoC (como OBS).
            "gpu": [{
                "model": cpu,
                "vendor_id": 0x106b,
                "device_id": 0,
                "dedicated_video_memory": 0,
                "shared_system_memory": 0,
                "driver_version": null,
            }],
        },
        "preferences": {
            "maximum_aggregate_bitrate": null,
            "maximum_video_tracks": null,
            "vod_track_audio": false,
            "composition_gpu_index": 0,
            "audio_samples_per_sec": 48000,
            "audio_channels": 2,
            "audio_max_buffering_ms": 1000,
            "audio_fixed_buffering": false,
            "canvases": canvases.iter().map(|c| json!({
                "width": c.width,
                "height": c.height,
                "canvas_width": c.width,
                "canvas_height": c.height,
                "framerate": { "numerator": c.fps, "denominator": 1 },
            })).collect::<Vec<_>>(),
        },
    })
}

// ---------- Respuesta ----------

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Config {
    meta: Meta,
    status: Option<Status>,
    ingest_endpoints: Vec<Endpoint>,
    encoder_configurations: Vec<EncoderConfiguration>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Meta {
    config_id: String,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Status {
    result: String,
    html_en_us: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Endpoint {
    protocol: String,
    url_template: String,
    authentication: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct EncoderConfiguration {
    #[serde(rename = "type")]
    kind: String,
    width: u32,
    height: u32,
    framerate: Option<Framerate>,
    canvas_index: usize,
    settings: Settings,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Framerate {
    numerator: u32,
    denominator: u32,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Settings {
    bitrate: u32,
    keyint_sec: u32,
    profile: String,
}

/// Texto plano de los mensajes HTML de Twitch.
fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plan(config: Config, user_key: &str, canvases: &[CanvasInfo]) -> Result<Plan> {
    let message = config.status.as_ref().and_then(|s| s.html_en_us.as_deref()).map(strip_html);
    let result = config.status.as_ref().map(|s| s.result.as_str()).unwrap_or("success");
    match result {
        "error" => bail!("{}", message.unwrap_or_else(|| "Twitch no permite Enhanced Broadcasting ahora".into())),
        "warning" if config.encoder_configurations.is_empty() => {
            bail!("{}", message.unwrap_or_else(|| "Twitch no ha devuelto calidades".into()))
        }
        _ => {}
    }
    if config.encoder_configurations.is_empty() {
        bail!("Twitch no ha devuelto calidades que codificar");
    }
    // RTMPS si lo ofrece (Midulive cifra igual que con la ingesta normal).
    let endpoint = ["RTMPS", "RTMP"]
        .iter()
        .find_map(|p| config.ingest_endpoints.iter().find(|e| e.protocol.eq_ignore_ascii_case(p)))
        .context("Twitch no ha devuelto servidor de ingesta")?;
    let server = endpoint.url_template.split("/{stream_key}").next().unwrap_or_default().trim_end_matches('/');
    super::rtmp::parse_url(server)?;
    let key = endpoint.authentication.as_deref().filter(|a| !a.is_empty()).unwrap_or(user_key);
    let key = with_config_id(key, user_key, &config.meta.config_id);

    let mut tracks = Vec::with_capacity(config.encoder_configurations.len());
    for e in &config.encoder_configurations {
        let Some(canvas) = canvases.get(e.canvas_index) else {
            bail!("Twitch pidió un lienzo que no existe ({})", e.canvas_index);
        };
        let kind = encoder_kind(&e.kind).with_context(|| format!("Codificador no soportado: {}", e.kind))?;
        let fps = e
            .framerate
            .as_ref()
            .filter(|f| f.numerator > 0 && f.denominator > 0)
            .map_or(canvas.fps, |f| f.numerator / f.denominator);
        if fps == 0 || canvas.fps % fps != 0 {
            bail!("Twitch pidió {fps} fps con el lienzo a {} fps", canvas.fps);
        }
        if e.width == 0 || e.height == 0 || e.settings.bitrate == 0 {
            bail!("Configuración de calidad incompleta");
        }
        tracks.push(TrackPlan {
            canvas: canvas.canvas,
            width: e.width,
            height: e.height,
            kind,
            profile: match e.settings.profile.as_str() {
                "baseline" => H264Profile::Baseline,
                "main" => H264Profile::Main,
                _ => H264Profile::High,
            },
            kbps: e.settings.bitrate,
            keyint_sec: e.settings.keyint_sec.clamp(1, 10),
            divisor: canvas.fps / fps,
        });
    }
    if tracks.len() > u8::MAX as usize {
        bail!("Demasiadas calidades");
    }
    let warning = (result == "warning").then_some(message).flatten();
    Ok(Plan { server: server.to_string(), key, tracks, warning })
}

/// Tipo de codificador de OBS → el de VideoToolbox equivalente. Sólo los de
/// VideoToolbox (o el códec a secas): un x264 no se puede cumplir por hardware.
fn encoder_kind(obs_type: &str) -> Option<EncoderKind> {
    let t = obs_type.to_ascii_lowercase();
    let codec = match t.strip_prefix("com.apple.videotoolbox.videoencoder.") {
        Some(rest) => rest.rsplit('.').next().unwrap_or_default(),
        None => t.as_str(),
    };
    match codec {
        "hevc" | "h265" => Some(EncoderKind::HevcHardware),
        "avc" | "h264" => Some(EncoderKind::H264Hardware),
        _ => None,
    }
}

/// La clave con su consulta original (p. ej. `bandwidthtest`) y `clientConfigId`.
fn with_config_id(key: &str, user_key: &str, config_id: &str) -> String {
    let (base, own_query) = key.split_once('?').unwrap_or((key, ""));
    let mut params: Vec<&str> = own_query.split('&').filter(|p| !p.is_empty()).collect();
    if let Some((_, user_query)) = user_key.split_once('?') {
        for p in user_query.split('&').filter(|p| !p.is_empty()) {
            if !params.contains(&p) {
                params.push(p);
            }
        }
    }
    let id_param = format!("clientConfigId={config_id}");
    if !config_id.is_empty() {
        params.push(&id_param);
    }
    if params.is_empty() { base.to_string() } else { format!("{base}?{}", params.join("&")) }
}

fn sysctl_string(name: &str) -> Option<String> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut size = 0usize;
    // SAFETY: primero se consulta el tamaño y luego se rellena un búfer de ese tamaño.
    unsafe {
        if libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        if libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        buf.truncate(buf.iter().position(|&b| b == 0).unwrap_or(size));
        String::from_utf8(buf).ok()
    }
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut value = [0u8; 8];
    let mut size = value.len();
    // SAFETY: búfer de 8 bytes; los valores de 4 bytes ocupan los primeros.
    let rc = unsafe {
        libc::sysctlbyname(name.as_ptr(), value.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0)
    };
    match (rc, size) {
        (0, 8) => Some(u64::from_ne_bytes(value)),
        (0, 4) => Some(u32::from_ne_bytes(value[..4].try_into().ok()?) as u64),
        _ => None,
    }
}

// ---------- Intercalado ----------

/// Cuánto se espera a una pista atrasada antes de enviar sin ella.
const MAX_WAIT: Duration = Duration::from_millis(250);

/// Ordena por tiempo los paquetes de varias pistas, que cada codificador
/// entrega en su propio hilo (OBS también los intercala antes de enviarlos).
/// Cada pista llega ya en orden: basta con esperar a tener un paquete de
/// todas y sacar el más antiguo.
pub struct Interleaver {
    queues: Vec<VecDeque<(Instant, MediaPacket)>>,
}

impl Interleaver {
    pub fn new(tracks: usize) -> Self {
        Self { queues: (0..tracks.max(1)).map(|_| VecDeque::new()).collect() }
    }

    /// Añade un paquete y devuelve los que ya pueden salir, en orden.
    pub fn push(&mut self, pkt: MediaPacket, now: Instant) -> Vec<MediaPacket> {
        let track = (pkt.track as usize).min(self.queues.len() - 1);
        self.queues[track].push_back((now, pkt));
        let mut ready = Vec::new();
        loop {
            let all = self.queues.iter().all(|q| !q.is_empty());
            let stale = self.queues.iter().filter_map(|q| q.front()).any(|(t, _)| now.duration_since(*t) >= MAX_WAIT);
            if !all && !stale {
                break;
            }
            let Some(next) = self
                .queues
                .iter()
                .enumerate()
                .filter_map(|(i, q)| q.front().map(|(_, p)| (p.ts_ms, i)))
                .min()
                .map(|(_, i)| i)
            else {
                break;
            };
            ready.push(self.queues[next].pop_front().expect("cola con paquete").1);
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::flv::PacketKind;

    fn canvases() -> Vec<CanvasInfo> {
        vec![
            CanvasInfo { canvas: Canvas::Main, width: 1920, height: 1080, fps: 60 },
            CanvasInfo { canvas: Canvas::Vertical, width: 1080, height: 1920, fps: 60 },
        ]
    }

    /// Respuesta real de Twitch (Dual Format) con la clave cambiada.
    const DUAL: &str = r#"{
        "meta": {"schema_version": "2025-01-25", "service": "IVS", "config_id": "abc-123"},
        "ingest_endpoints": [
            {"protocol": "RTMP", "url_template": "rtmp://ingest.global-contribute.live-video.net/app/{stream_key}", "authentication": "live_server"},
            {"protocol": "RTMPS", "url_template": "rtmps://ingest.global-contribute.live-video.net/app/{stream_key}", "authentication": "live_server"}
        ],
        "encoder_configurations": [
            {"type": "com.apple.videotoolbox.videoencoder.ave.avc", "width": 1920, "height": 1080, "canvas_index": 0,
             "framerate": {"numerator": 60, "denominator": 1},
             "settings": {"bitrate": 7500, "bframes": false, "keyint_sec": 2, "profile": "main", "rate_control": "CBR"}},
            {"type": "com.apple.videotoolbox.videoencoder.ave.hevc", "width": 1080, "height": 1920, "canvas_index": 1,
             "framerate": {"numerator": 30, "denominator": 1},
             "settings": {"bitrate": 5000, "bframes": false, "keyint_sec": 2, "profile": "main", "rate_control": "CBR"}}
        ],
        "audio_configurations": {"live": [{"codec": "aac", "track_id": 0, "channels": 2, "settings": {"bitrate": 160}}], "vod": []}
    }"#;

    #[test]
    fn interpreta_la_respuesta_de_twitch() {
        let config: Config = serde_json::from_str(DUAL).unwrap();
        let plan = plan(config, "live_user?bandwidthtest=true", &canvases()).unwrap();
        assert_eq!(plan.server, "rtmps://ingest.global-contribute.live-video.net/app");
        assert_eq!(plan.key, "live_server?bandwidthtest=true&clientConfigId=abc-123");
        assert_eq!(plan.tracks.len(), 2);
        assert_eq!(plan.tracks[0].kind, EncoderKind::H264Hardware);
        assert_eq!((plan.tracks[0].canvas, plan.tracks[0].divisor), (Canvas::Main, 1));
        assert_eq!(plan.tracks[1].kind, EncoderKind::HevcHardware);
        assert_eq!((plan.tracks[1].canvas, plan.tracks[1].divisor), (Canvas::Vertical, 2));
        assert_eq!(plan.total_kbps(), 12_500);
        assert_eq!(plan.summary(), "1080p H.264 · 1080p HEVC");
    }

    #[test]
    fn errores_de_twitch() {
        let config: Config = serde_json::from_str(
            r#"{"status": {"result": "error", "html_en_us": "<p>Your <b>GPU</b> is not supported.</p>"}}"#,
        )
        .unwrap();
        let err = plan(config, "k", &canvases()).unwrap_err();
        assert_eq!(err.to_string(), "Your GPU is not supported.");
        let config: Config = serde_json::from_str(r#"{"status": {"result": "warning"}}"#).unwrap();
        assert!(plan(config, "k", &canvases()).is_err());
        let mut config: Config = serde_json::from_str(DUAL).unwrap();
        config.encoder_configurations[0].kind = "obs_x264".into();
        assert!(plan(config, "k", &canvases()).is_err(), "sólo codificadores por hardware de VideoToolbox");
    }

    #[test]
    fn clave_sin_consulta() {
        assert_eq!(with_config_id("live_x", "live_x", "id"), "live_x?clientConfigId=id");
        assert_eq!(with_config_id("live_x", "live_x", ""), "live_x");
    }

    #[test]
    fn el_cuerpo_lleva_los_lienzos() {
        let body = post_body("k", &canvases());
        assert_eq!(body["client"]["name"], "midulive");
        assert_eq!(body["preferences"]["canvases"][1]["height"], 1920);
        assert!(body["capabilities"]["memory"]["total"].as_u64().unwrap() > 0);
    }

    fn video(track: u8, ts_ms: u32) -> MediaPacket {
        MediaPacket { kind: PacketKind::Video, ts_ms, data: vec![track].into(), keyframe: false, header: false, track }
    }

    #[test]
    fn intercala_por_tiempo() {
        let mut il = Interleaver::new(2);
        let t0 = Instant::now();
        // La pista 1 va por delante: espera a la 0.
        assert!(il.push(video(1, 0), t0).is_empty());
        assert!(il.push(video(1, 33), t0).is_empty());
        let pairs = |v: Vec<MediaPacket>| v.iter().map(|p| (p.track, p.ts_ms)).collect::<Vec<_>>();
        // Sin el siguiente de la 0 no se sabe si llegará algo anterior a (1, 0).
        assert_eq!(pairs(il.push(video(0, 0), t0)), [(0, 0)]);
        assert_eq!(pairs(il.push(video(0, 33), t0)), [(1, 0), (0, 33)]);
        // Si la pista 0 se para, la 1 no se queda bloqueada para siempre.
        assert_eq!(pairs(il.push(video(1, 66), t0 + MAX_WAIT)), [(1, 33)]);
    }
}
