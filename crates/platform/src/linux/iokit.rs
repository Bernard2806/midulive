//! Estadísticas de GPU, temperatura y perfil de energía en Linux.

use std::path::Path;

/// Uso de GPU en porcentaje (0..=100).
/// Lee `/sys/class/drm/card*/device/gpu_busy_percent` (AMD/Intel) y, si no
/// está disponible (NVIDIA), consulta `nvidia-smi`.
pub fn accelerator_utilization(_registry_id: Option<u64>) -> Option<f32> {
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        let mut best: Option<f32> = None;
        for entry in entries.flatten() {
            let p = entry.path().join("device/gpu_busy_percent");
            if let Ok(text) = std::fs::read_to_string(p)
                && let Ok(val) = text.trim().parse::<f32>()
            {
                let val = val.clamp(0.0, 100.0);
                best = Some(best.map_or(val, |cur| cur.max(val)));
            }
        }
        if best.is_some() {
            return best;
        }
    }
    nvidia_utilization()
}

fn nvidia_utilization() -> Option<f32> {
    if !Path::new("/proc/driver/nvidia/version").exists() {
        return None;
    }
    let out = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines()
        .filter_map(|l| l.trim().parse::<f32>().ok())
        .map(|v| v.clamp(0.0, 100.0))
        .reduce(f32::max)
}

/// Temperatura máxima de las zonas térmicas en °C (si está disponible).
pub fn max_thermal_celsius() -> Option<f32> {
    let mut best: Option<f32> = None;
    if let Ok(entries) = std::fs::read_dir("/sys/class/thermal") {
        for entry in entries.flatten() {
            let p = entry.path().join("temp");
            if let Ok(text) = std::fs::read_to_string(p)
                && let Ok(milli_c) = text.trim().parse::<i64>()
            {
                let c = milli_c as f32 / 1000.0;
                if (10.0..130.0).contains(&c) {
                    best = Some(best.map_or(c, |cur| cur.max(c)));
                }
            }
        }
    }
    best
}

/// Si el perfil de energía del sistema está en `low-power` / `power-saver`.
pub fn low_power_mode() -> bool {
    if let Ok(profile) = std::fs::read_to_string("/sys/firmware/acpi/platform_profile") {
        let p = profile.trim();
        return p == "low-power" || p == "quiet";
    }
    false
}
