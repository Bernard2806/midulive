//! Estado de la GPU para la barra de estado: uso, dispositivo Metal, límites
//! que impone macOS (temperatura, bajo consumo) y qué parte del pipeline se
//! está haciendo de verdad en la GPU o, sin avisar, en la CPU.

use crate::config::EncoderKind;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
use std::ffi::{c_char, c_void};
use std::time::{Duration, Instant};

/// Estado del compositor Metal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Renderer {
    /// Todavía no se ha compuesto nada.
    #[default]
    Pending,
    /// Compone en la GPU con este dispositivo.
    Metal { name: String, registry_id: u64 },
    /// No se pudo crear el dispositivo Metal o compilar los shaders.
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Thermal {
    #[default]
    Nominal,
    Fair,
    Serious,
    Critical,
}

/// Codificador activo de un lienzo y si VideoToolbox confirma que usa el chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderStatus {
    pub canvas: crate::config::Canvas,
    pub kind: EncoderKind,
    /// `None`: VideoToolbox no lo informa.
    pub hardware: Option<bool>,
    /// Para quién es, si no es el codificador del lienzo (p. ej. «Twitch 1280×720»).
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuStats {
    pub renderer: Renderer,
    /// Uso de la GPU en todo el sistema (%), como el Monitor de Actividad.
    pub utilization: Option<f32>,
    /// Media de los últimos segundos: los avisos no saltan por un pico suelto.
    pub utilization_avg: Option<f32>,
    pub thermal: Thermal,
    pub low_power_mode: bool,
}

/// Lee el uso de GPU una vez por segundo como mucho.
#[derive(Default)]
pub(crate) struct GpuSampler {
    last: Option<Instant>,
    utilization: Option<f32>,
    avg: Option<f32>,
    thermal: Thermal,
    low_power_mode: bool,
}

impl GpuSampler {
    pub fn sample(&mut self, renderer: &Renderer) -> GpuStats {
        let now = Instant::now();
        if !self.last.is_some_and(|t| now.duration_since(t) < Duration::from_millis(900)) {
            self.last = Some(now);
            let registry_id = match renderer {
                Renderer::Metal { registry_id, .. } => Some(*registry_id),
                _ => None,
            };
            self.utilization = device_utilization(registry_id);
            self.avg = match (self.avg, self.utilization) {
                (Some(avg), Some(u)) => Some(avg + (u - avg) * 0.35),
                (_, u) => u,
            };
            let info = NSProcessInfo::processInfo();
            self.thermal = match info.thermalState() {
                NSProcessInfoThermalState::Fair => Thermal::Fair,
                NSProcessInfoThermalState::Serious => Thermal::Serious,
                NSProcessInfoThermalState::Critical => Thermal::Critical,
                _ => Thermal::Nominal,
            };
            self.low_power_mode = info.isLowPowerModeEnabled();
        }
        GpuStats {
            renderer: renderer.clone(),
            utilization: self.utilization,
            utilization_avg: self.avg,
            thermal: self.thermal,
            low_power_mode: self.low_power_mode,
        }
    }
}

// ---------- IOKit ----------

type IoObject = u32;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(main_port: u32, matching: *mut c_void, existing: *mut IoObject) -> i32;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: &CFString,
        allocator: *const c_void,
        options: u32,
    ) -> *mut CFType;
    fn IORegistryEntryGetRegistryEntryID(entry: IoObject, id: *mut u64) -> i32;
    fn IOObjectRelease(object: IoObject) -> i32;
}

/// «Device Utilization %» de las estadísticas del acelerador (IOAccelerator).
/// Con varias GPU se queda con la del compositor; si no la encuentra, la más usada.
fn device_utilization(registry_id: Option<u64>) -> Option<f32> {
    let key = CFString::from_static_str("PerformanceStatistics");
    let util_key = CFString::from_static_str("Device Utilization %");
    let mut matched = None;
    let mut highest: Option<f32> = None;
    // SAFETY: llamadas IOKit con objetos que se liberan al terminar; las
    // propiedades se devuelven con +1 y pasan a CFRetained.
    unsafe {
        let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iter: IoObject = 0;
        // Consume `matching`.
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return None;
        }
        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }
            let raw = IORegistryEntryCreateCFProperty(entry, &key, std::ptr::null(), 0);
            let util = std::ptr::NonNull::new(raw)
                .map(|p| CFRetained::from_raw(p))
                .and_then(|v| v.downcast::<CFDictionary>().ok())
                .and_then(|d| {
                    let d: CFRetained<CFDictionary<CFString, CFType>> = CFRetained::cast_unchecked(d);
                    d.get(&util_key)?.downcast::<CFNumber>().ok()?.as_i64()
                })
                .map(|u| u.clamp(0, 100) as f32);
            if let Some(util) = util {
                let mut id = 0u64;
                if registry_id.is_some()
                    && IORegistryEntryGetRegistryEntryID(entry, &mut id) == 0
                    && Some(id) == registry_id
                {
                    matched = Some(util);
                }
                highest = Some(highest.map_or(util, |h| h.max(util)));
            }
            IOObjectRelease(entry);
        }
        IOObjectRelease(iter);
    }
    matched.or(highest)
}

// ---------- Diagnóstico ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Bad,
}

/// Arreglo que el panel puede aplicar con un botón.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    UseHardwareEncoder,
    OpenBatterySettings,
    OpenVideoSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub title: String,
    /// Por qué pasa.
    pub why: String,
    /// Qué hacer.
    pub fix: String,
    pub action: Option<Fix>,
}

/// Uso de GPU (media de unos segundos) a partir del que se avisa.
pub const BUSY_PERCENT: f32 = 90.;

/// Qué no va como debería, de más a menos grave. `configured` es el
/// codificador elegido en Ajustes (para avisar antes de emitir).
pub fn diagnose(
    gpu: &GpuStats,
    encoders: &[EncoderStatus],
    configured: EncoderKind,
    frames_lagged: u64,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if gpu.renderer == Renderer::Failed {
        out.push(Finding {
            level: Level::Bad,
            title: "La composición no tiene GPU".into(),
            why: "No se pudo crear el dispositivo Metal del compositor: la escena no se compone y el preview, la emisión y la grabación se quedan sin imagen.".into(),
            fix: "Reinicia Midulive y, si sigue igual, el Mac. En una máquina virtual, activa la aceleración gráfica (Metal).".into(),
            action: None,
        });
    }
    for e in encoders.iter().filter(|e| e.kind != EncoderKind::H264Software && e.hardware == Some(false)) {
        out.push(Finding {
            level: Level::Bad,
            title: format!("El codificador del lienzo {} va por CPU", e.canvas.label().to_lowercase()),
            why: format!(
                "Se pidió {} pero VideoToolbox informa de que no usa el codificador del chip: la CPU hace el trabajo.",
                e.kind.label()
            ),
            fix: "Detén y vuelve a iniciar la emisión. Si se repite, cierra otras apps que codifiquen vídeo (videollamadas, otra app de streaming o grabación): el chip admite pocas sesiones a la vez.".into(),
            action: None,
        });
    }
    let software_live = encoders.iter().any(|e| e.kind == EncoderKind::H264Software);
    if software_live || (encoders.is_empty() && configured == EncoderKind::H264Software) {
        out.push(Finding {
            level: Level::Warn,
            title: "Codificación por software".into(),
            why: format!(
                "{} codifica en la CPU: más carga y más calor que el codificador por hardware, que deja la CPU libre.",
                EncoderKind::H264Software.label()
            ),
            fix: if software_live {
                "Cambia a H.264 por hardware; se aplicará en la próxima emisión.".into()
            } else {
                "Cambia a H.264 por hardware antes de emitir.".into()
            },
            action: (configured == EncoderKind::H264Software).then_some(Fix::UseHardwareEncoder),
        });
    }
    if gpu.thermal >= Thermal::Serious {
        let critical = gpu.thermal == Thermal::Critical;
        out.push(Finding {
            level: if critical { Level::Bad } else { Level::Warn },
            title: "El Mac se está calentando".into(),
            why: format!(
                "Estado térmico {}: macOS baja la frecuencia de la GPU y la CPU para enfriarse y pueden perderse frames.",
                if critical { "crítico" } else { "alto" }
            ),
            fix: "Deja espacio para la ventilación, cierra apps pesadas o baja los fps o la resolución.".into(),
            action: Some(Fix::OpenVideoSettings),
        });
    }
    if gpu.low_power_mode {
        out.push(Finding {
            level: Level::Warn,
            title: "Modo de bajo consumo activado".into(),
            why: "macOS limita el rendimiento de la GPU y la CPU para ahorrar batería.".into(),
            fix: "Desactívalo en Ajustes del Sistema → Batería (o conecta el cargador si sólo se activa con batería).".into(),
            action: Some(Fix::OpenBatterySettings),
        });
    }
    if let Some(avg) = gpu.utilization_avg.filter(|u| *u >= BUSY_PERCENT) {
        let lagged = if frames_lagged > 0 {
            format!(" Ya se han perdido {frames_lagged} frames por retraso de renderizado.")
        } else {
            String::new()
        };
        out.push(Finding {
            level: Level::Warn,
            title: format!("GPU casi al límite ({avg:.0} %)"),
            why: format!(
                "La GPU de todo el sistema está ocupada: la composición puede no llegar a tiempo a cada frame.{lagged}"
            ),
            fix: "Cierra apps que usen la GPU (juegos, vídeo en el navegador), quita fuentes de navegador o vídeo que no se vean, o baja los fps o la resolución.".into(),
            action: Some(Fix::OpenVideoSettings),
        });
    }
    out.sort_by(|a, b| b.level.cmp(&a.level));
    out
}

/// Nivel global (el del aviso más grave).
pub fn level(findings: &[Finding]) -> Level {
    findings.iter().map(|f| f.level).max().unwrap_or(Level::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Canvas;

    fn metal() -> GpuStats {
        GpuStats {
            renderer: Renderer::Metal { name: "Apple M3".into(), registry_id: 1 },
            utilization: Some(30.),
            utilization_avg: Some(30.),
            ..GpuStats::default()
        }
    }

    #[test]
    fn todo_en_gpu_es_verde() {
        let enc = [EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::H264Hardware, hardware: Some(true), detail: None }];
        assert!(diagnose(&metal(), &enc, EncoderKind::H264Hardware, 0).is_empty());
        assert_eq!(level(&[]), Level::Ok);
    }

    #[test]
    fn codificador_que_cae_a_cpu_es_rojo() {
        let enc = [EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::HevcHardware, hardware: Some(false), detail: None }];
        let f = diagnose(&metal(), &enc, EncoderKind::HevcHardware, 0);
        assert_eq!(level(&f), Level::Bad);
        assert!(f[0].title.contains("CPU"));
    }

    #[test]
    fn software_avisa_antes_y_durante_la_emision() {
        let f = diagnose(&metal(), &[], EncoderKind::H264Software, 0);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].action, Some(Fix::UseHardwareEncoder));
        let enc = [EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::H264Software, hardware: Some(false), detail: None }];
        let f = diagnose(&metal(), &enc, EncoderKind::H264Software, 0);
        assert_eq!(f.len(), 1, "el software elegido no es una caída a CPU");
        assert_eq!(level(&f), Level::Warn);
    }

    #[test]
    fn sin_metal_y_gpu_saturada() {
        let mut gpu = metal();
        gpu.renderer = Renderer::Failed;
        gpu.utilization_avg = Some(97.);
        gpu.low_power_mode = true;
        let f = diagnose(&gpu, &[], EncoderKind::H264Hardware, 12);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0].level, Level::Bad, "lo más grave primero");
        assert!(f.iter().any(|f| f.why.contains("12 frames")));
    }

    #[test]
    fn lee_el_uso_de_gpu() {
        // En cualquier Mac con GPU hay un IOAccelerator con estadísticas.
        let u = device_utilization(None).expect("uso de GPU");
        assert!((0.0..=100.0).contains(&u));
    }
}
