//! Emojis propios de YouTube (`:face-blue-smiling:`). La API sólo da su nombre:
//! las imágenes salen de una lista fija. Los de los miembros de cada canal no
//! están en ella y se quedan como texto.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

/// Nombre (sin los dos puntos) → imagen en yt3.ggpht.com.
static EMOJIS: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    include_str!("../../resources/youtube-emojis.tsv").lines().filter_map(|line| line.split_once('\t')).collect()
});

/// Los emojis de `text`, en orden: qué parte ocupan (en bytes) y la URL de su imagen.
pub fn find(text: &str) -> Vec<(Range<usize>, String)> {
    let mut found = Vec::new();
    let mut open: Option<usize> = None;
    for (at, _) in text.match_indices(':') {
        if let Some(start) = open
            && let Some(image) = EMOJIS.get(&text[start + 1..at])
        {
            found.push((start..at + 1, format!("https://yt3.ggpht.com/{image}=w96-h96-c-k-nd")));
            open = None;
        } else {
            open = Some(at);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_emojis_by_name() {
        let text = "ñ: hola :hand-pink-waving::face-blue-smiling: a las 10:30 :no-existe:face-blue-smiling:";
        let names: Vec<_> = find(text).into_iter().map(|(range, _)| &text[range]).collect();
        assert_eq!(names, [":hand-pink-waving:", ":face-blue-smiling:", ":face-blue-smiling:"]);
        assert!(EMOJIS.len() > 70 && find("sin emojis").is_empty());
    }
}
