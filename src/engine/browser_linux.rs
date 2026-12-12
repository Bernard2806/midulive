//! Fuente de navegador en Linux.
//!
//! Usa un proceso headless (`chromium` / `google-chrome` / `brave`) si está
//! disponible para capturar instantáneas periódicas sin interferir con el bucle
//! principal Wayland/X11 de GPUI.

use super::capture::FrameSlot;
use super::sys::PixelBuffer;
use crate::config::BrowserSource;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct BrowserCapture {
    stop: Arc<AtomicBool>,
}

impl BrowserCapture {
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let source = source.clone();
        let _ = std::thread::Builder::new().name("midulive-browser".into()).spawn(move || {
            run_browser(source, slot, active, flag);
        });
        Self { stop }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn find_headless_browser() -> Option<&'static str> {
    for bin in ["chromium", "google-chrome", "google-chrome-stable", "brave", "microsoft-edge"] {
        if std::process::Command::new("which")
            .arg(bin)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(bin);
        }
    }
    None
}

fn run_browser(source: BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    let Some(url) = source.resolved_url() else { return };
    let Some(browser) = find_headless_browser() else {
        log::warn!("Fuente de navegador: no se encontró Chromium/Chrome instalado en Linux para {url}");
        return;
    };
    let w = source.width.clamp(64, 3840);
    let h = source.height.clamp(64, 2160);
    let tmp = std::env::temp_dir().join(format!("midulive-web-{}-{}.png", std::process::id(), super::sys::now_ns()));
    let period = Duration::from_secs_f64((1.0 / source.fps.clamp(1, 5) as f64).max(1.0));

    while !stop.load(Ordering::Relaxed) {
        if !active.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        let status = std::process::Command::new(browser)
            .args([
                "--headless=new",
                "--disable-gpu",
                "--hide-scrollbars",
                "--default-background-color=00000000",
                &format!("--window-size={w},{h}"),
                &format!("--screenshot={}", tmp.display()),
                &url,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success())
            && let Ok(img) = image::open(&tmp)
        {
            let rgba = img.to_rgba8();
            let (iw, ih) = rgba.dimensions();
            let mut bgra = vec![0u8; (iw * ih * 4) as usize];
            for (s, d) in rgba.as_raw().chunks_exact(4).zip(bgra.chunks_exact_mut(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
            if let Some(pb) = PixelBuffer::from_bgra(iw as usize, ih as usize, bgra) {
                slot.publish(pb);
            }
        }
        let steps = (period.as_millis() / 50).max(1);
        for _ in 0..steps {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = std::fs::remove_file(&tmp);
}
