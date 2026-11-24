//! Información y ajustes del proceso: CPU, memoria, `sysctl`, entorno y
//! actividades de energía.

use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
use std::ffi::CString;

/// Segundos de CPU (usuario + sistema) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` es una estructura rusage que getrusage rellena.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    // SAFETY: estructura de enteros: inicializada a cero y rellenada por el sistema.
    let usage = unsafe { usage.assume_init() };
    let secs = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    secs(usage.ru_utime) + secs(usage.ru_stime)
}

/// Clase de calidad de servicio (QoS) de un hilo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    /// Plazos de cada frame o bloque de audio: núcleos de rendimiento y
    /// temporizadores sin holgura (un `sleep` despierta a su hora).
    UserInteractive,
    /// Trabajo que alguien espera (decodificar vídeo, enviar a la red).
    UserInitiated,
    /// Trabajo de fondo sin plazo estricto.
    Utility,
}

/// Fija la QoS del hilo actual. Devuelve `false` si el sistema la rechaza.
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let class = match qos {
        ThreadQos::UserInteractive => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        ThreadQos::UserInitiated => libc::qos_class_t::QOS_CLASS_USER_INITIATED,
        ThreadQos::Utility => libc::qos_class_t::QOS_CLASS_UTILITY,
    };
    // SAFETY: sólo cambia la QoS del hilo que llama; no recibe punteros.
    unsafe { libc::pthread_set_qos_class_self_np(class, 0) == 0 }
}

/// Memoria física del proceso («Memoria» del Monitor de Actividad), en bytes.
pub fn phys_footprint() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: `info` tiene el tamaño de rusage_info_v2, el formato pedido.
    let rc = unsafe {
        libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast::<libc::rusage_info_t>())
    };
    // SAFETY: estructura de enteros: inicializada a cero y rellenada por el sistema.
    (rc == 0).then(|| unsafe { info.assume_init() }.ri_phys_footprint)
}

fn sysctl_raw(name: &str, buf: Option<&mut [u8]>) -> Option<usize> {
    let name = CString::new(name).ok()?;
    let (ptr, mut size) = match buf {
        Some(buf) => (buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()),
        None => (std::ptr::null_mut(), 0),
    };
    // SAFETY: nombre terminado en nulo; `ptr` es nulo (consulta de tamaño) o
    // apunta a `size` bytes escribibles.
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), ptr, &mut size, std::ptr::null_mut(), 0) };
    (rc == 0).then_some(size)
}

/// Valor de texto de `sysctl` (`machdep.cpu.brand_string`…).
pub fn sysctl_string(name: &str) -> Option<String> {
    let size = sysctl_raw(name, None)?;
    let mut buf = vec![0u8; size];
    let size = sysctl_raw(name, Some(&mut buf))?;
    buf.truncate(buf.iter().position(|&b| b == 0).unwrap_or(size.min(buf.len())));
    String::from_utf8(buf).ok()
}

/// Valor numérico de `sysctl` (de 4 u 8 bytes).
pub fn sysctl_u64(name: &str) -> Option<u64> {
    let mut value = [0u8; 8];
    match sysctl_raw(name, Some(&mut value))? {
        8 => Some(u64::from_ne_bytes(value)),
        4 => Some(u32::from_ne_bytes(value[..4].try_into().ok()?) as u64),
        _ => None,
    }
}

/// Actividad de `NSProcessInfo`: dura lo que el valor.
pub struct Activity(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Activity {
    pub fn begin(options: NSActivityOptions, reason: &NSString) -> Self {
        Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, reason))
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        // SAFETY: es el token que devolvió beginActivityWithOptions:reason:, y se termina una vez.
        unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
    }
}
