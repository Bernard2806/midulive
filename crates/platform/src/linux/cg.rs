//! Enumeración de pantallas en Linux (X11 RandR + fallback DRM sysfs).

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;

#[derive(Clone, Debug)]
pub struct DisplayDesc {
    pub id: u32,
    pub name: String,
    pub uuid: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Lista los monitores conectados con resolución y nombre/UUID estable.
pub fn list_displays() -> Vec<DisplayDesc> {
    let mut out = list_displays_x11();
    if out.is_empty() {
        out = list_displays_drm();
    }
    if out.is_empty() {
        out.push(DisplayDesc {
            id: 1,
            name: "Display 1".into(),
            uuid: "linux-display-1".into(),
            width: 1920,
            height: 1080,
            primary: true,
        });
    }
    out
}

fn list_displays_x11() -> Vec<DisplayDesc> {
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let Ok(cookie) = conn.randr_get_monitors(root, true) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, m) in reply.monitors.iter().enumerate() {
        let name = conn
            .get_atom_name(m.name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.name).to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Monitor {}", idx + 1));
        let id = m.outputs.first().copied().unwrap_or((idx + 1) as u32);
        let uuid = format!("x11-{name}-{}x{}", m.width, m.height);
        out.push(DisplayDesc {
            id,
            name,
            uuid,
            width: u32::from(m.width),
            height: u32::from(m.height),
            primary: m.primary,
        });
    }
    out
}

fn list_displays_drm() -> Vec<DisplayDesc> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    let mut idx = 1u32;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("card") || !name.contains('-') {
            continue;
        }
        let path = entry.path();
        let status = std::fs::read_to_string(path.join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }
        let modes = std::fs::read_to_string(path.join("modes")).unwrap_or_default();
        let (width, height) = modes
            .lines()
            .next()
            .and_then(|l| l.split_once('x'))
            .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            .unwrap_or((1920, 1080));
        out.push(DisplayDesc {
            id: idx,
            name: name.clone(),
            uuid: format!("drm-{name}"),
            width,
            height,
            primary: idx == 1,
        });
        idx += 1;
    }
    out
}

/// IDs de los monitores activos.
pub fn active_displays() -> Vec<u32> {
    list_displays().into_iter().map(|d| d.id).collect()
}

/// UUID estable de un monitor por su ID.
pub fn display_uuid(id: u32) -> String {
    list_displays()
        .into_iter()
        .find(|d| d.id == id)
        .map(|d| d.uuid)
        .unwrap_or_default()
}
