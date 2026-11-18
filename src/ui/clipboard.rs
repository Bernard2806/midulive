//! Portapapeles interno de escenas y fuentes.
//!
//! Vive dentro de la app (como en OBS): copiar una fuente no pisa el texto
//! que el usuario tenga en el portapapeles del sistema.

use crate::config::{Scene, Source, new_id};

#[derive(Clone, Debug)]
pub enum Clip {
    Scene(Scene),
    Source(Source),
}

impl Clip {
    pub fn label(&self) -> String {
        match self {
            Clip::Scene(scene) => format!("Escena «{}»", scene.name),
            Clip::Source(source) => format!("Fuente «{}»", source.name),
        }
    }
}

/// Desplazamiento de cada pegado sobre una posición ya ocupada, para que la copia se vea.
const PASTE_OFFSET: f32 = 24.;

/// `name` si está libre; si no, «name (copia)», «name (copia 2)»…
pub fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let base = strip_copy_suffix(name);
    (1..)
        .map(|n| if n == 1 { format!("{base} (copia)") } else { format!("{base} (copia {n})") })
        .find(|candidate| !taken(candidate))
        .expect("siempre hay un nombre libre")
}

fn strip_copy_suffix(name: &str) -> &str {
    let Some(rest) = name.strip_suffix(')') else { return name };
    let Some(open) = rest.rfind(" (copia") else { return name };
    let tail = &rest[open + " (copia".len()..];
    if tail.is_empty() || (tail.starts_with(' ') && tail[1..].parse::<u32>().is_ok()) { &name[..open] } else { name }
}

/// Copia de `source` lista para `scene`: id nuevo, nombre libre y, si su
/// posición ya está ocupada, desplazada para que no quede tapando a otra.
pub fn source_for(scene: &Scene, source: &Source) -> Source {
    let mut copy = source.clone();
    copy.id = new_id();
    copy.name = unique_name(&source.name, |n| scene.sources.iter().any(|s| s.name == n));
    for _ in 0..64 {
        if !scene.sources.iter().any(|s| s.x == copy.x && s.y == copy.y) {
            break;
        }
        copy.x += PASTE_OFFSET;
        copy.y += PASTE_OFFSET;
    }
    // En el lienzo vertical, igual.
    if let Some(mut vertical) = copy.vertical {
        for _ in 0..64 {
            let taken = scene.sources.iter().filter_map(|s| s.vertical).any(|l| l.x == vertical.x && l.y == vertical.y);
            if !taken {
                break;
            }
            vertical.x += PASTE_OFFSET;
            vertical.y += PASTE_OFFSET;
        }
        copy.vertical = Some(vertical);
    }
    copy
}

/// Copia de `scene` con ids nuevos y un nombre que no choque con `scenes`.
pub fn scene_for(scenes: &[Scene], scene: &Scene) -> Scene {
    let mut copy = scene.clone();
    copy.id = new_id();
    copy.name = unique_name(&scene.name, |n| scenes.iter().any(|s| s.name == n));
    for source in &mut copy.sources {
        source.id = new_id();
    }
    copy
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SourceKind;

    #[core::prelude::v1::test]
    fn names() {
        let taken = ["Cámara", "Cámara (copia)", "Fondo (copia 2)"];
        let is_taken = |n: &str| taken.contains(&n);
        assert_eq!(unique_name("Texto", is_taken), "Texto");
        assert_eq!(unique_name("Cámara", is_taken), "Cámara (copia 2)");
        assert_eq!(unique_name("Cámara (copia)", is_taken), "Cámara (copia 2)");
        assert_eq!(unique_name("Fondo (copia 2)", is_taken), "Fondo (copia)");
        assert_eq!(strip_copy_suffix("Plan (copiar)"), "Plan (copiar)");
    }

    #[core::prelude::v1::test]
    fn pasted_source_is_offset_and_renamed() {
        let mut scene = Scene::new("Escena");
        let source = Source::new("Color", SourceKind::Color { rgb: 0 }, (1920, 1080));
        scene.sources.push(source.clone());
        let copy = source_for(&scene, &source);
        assert_ne!(copy.id, source.id);
        assert_eq!(copy.name, "Color (copia)");
        assert_eq!((copy.x, copy.y), (24., 24.));
        // En una escena vacía queda tal cual.
        let copy = source_for(&Scene::new("Otra"), &source);
        assert_eq!((copy.name.as_str(), copy.x, copy.y), ("Color", 0., 0.));
    }

    #[core::prelude::v1::test]
    fn pasted_scene_gets_fresh_ids() {
        let mut scene = Scene::new("Directo");
        scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0 }, (1920, 1080)));
        let copy = scene_for(std::slice::from_ref(&scene), &scene);
        assert_ne!(copy.id, scene.id);
        assert_ne!(copy.sources[0].id, scene.sources[0].id);
        assert_eq!(copy.name, "Directo (copia)");
    }
}
