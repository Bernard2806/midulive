//! Información y ajustes del proceso en Linux: CPU, memoria, hilos, OS e inhibición de reposo.

use std::sync::{Arc, Mutex};

/// Ejecuta `work` en un hilo propio llamado `name` capturando pánicos.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    let clean: String = name.chars().filter(|&c| c != '\0').take(15).collect();
    let slot = Arc::new(Mutex::new(Some(work)));
    let inner = slot.clone();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        let work = inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::from_system(work);
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}; se ejecuta en el hilo actual");
        let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::from_system(work);
        }
    }
}

/// Segundos de CPU (usuario + sistema) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` es una estructura rusage que getrusage rellena.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    // SAFETY: estructura de enteros inicializada a cero y rellenada por el kernel.
    let usage = unsafe { usage.assume_init() };
    let secs = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    secs(usage.ru_utime) + secs(usage.ru_stime)
}

/// Clase de calidad de servicio (QoS) de un hilo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    UserInteractive,
    UserInitiated,
    Utility,
}

/// Ajusta la prioridad del hilo actual en Linux (`setpriority` con `PRIO_PROCESS` sobre el TID).
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let niceness = match qos {
        ThreadQos::UserInteractive => -4,
        ThreadQos::UserInitiated => 0,
        ThreadQos::Utility => 8,
    };
    // SAFETY: syscall `SYS_gettid` no recibe punteros y siempre devuelve un TID válido.
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
    // SAFETY: setpriority sobre el TID del hilo actual.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, niceness) == 0 }
}

/// Memoria física residente (VmRSS) del proceso en bytes, leída de `/proc/self/status`.
pub fn phys_footprint() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

/// Consulta información equivalente a `sysctl` de macOS en Linux.
pub fn sysctl_string(name: &str) -> Option<String> {
    match name {
        "kern.osproductversion" => os_pretty_name(),
        "machdep.cpu.brand_string" => cpu_model_name(),
        "hw.model" => std::fs::read_to_string("/sys/devices/virtual/dmi/id/product_name")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

/// Consulta valores numéricos del sistema equivalentes a `sysctl` en macOS.
pub fn sysctl_u64(name: &str) -> Option<u64> {
    match name {
        "hw.memsize" => {
            let text = std::fs::read_to_string("/proc/meminfo").ok()?;
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                    return Some(kb * 1024);
                }
            }
            None
        }
        "hw.ncpu" | "hw.logicalcpu" => std::thread::available_parallelism().ok().map(|n| n.get() as u64),
        "hw.physicalcpu" => std::thread::available_parallelism().ok().map(|n| n.get() as u64),
        _ => None,
    }
}

fn os_pretty_name() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    for line in text.lines() {
        if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
            return Some(val.trim().trim_matches('"').to_string());
        }
    }
    Some("Linux".into())
}

fn cpu_model_name() -> Option<String> {
    let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("model name")
            && let Some((_, val)) = rest.split_once(':')
        {
            return Some(val.trim().to_string());
        }
    }
    None
}

/// Si sigue en marcha el proceso `pid`.
pub fn is_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    // SAFETY: señal 0 sólo comprueba existencia del proceso.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Inhibidor de suspensión mientras se emite o graba (via `systemd-inhibit` si existe).
pub struct Activity {
    child: Option<std::process::Child>,
}

impl Activity {
    pub fn begin(keep_display: bool, reason: &str) -> Self {
        let what = if keep_display { "idle:sleep" } else { "sleep" };
        let child = std::process::Command::new("systemd-inhibit")
            .args([
                &format!("--what={what}"),
                "--who=Midulive",
                &format!("--why={reason}"),
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
        Self { child }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
