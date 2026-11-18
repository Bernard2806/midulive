//! Integración con Twitch: inicio de sesión, clave de emisión, información del
//! canal (Helix) y chat (IRC).

pub mod api;
pub mod chat;
pub mod commands;
pub mod http;

/// Client ID de la aplicación registrada en <https://dev.twitch.tv/console/apps>
/// (tipo de cliente «Público», categoría «Broadcasting Suite»). No es secreto.
/// También se puede fijar al compilar o al ejecutar con `MIDULIVE_TWITCH_CLIENT_ID`.
const CLIENT_ID: &str = "***REMOVED***";

pub fn client_id() -> Option<String> {
    // Los tests nunca hablan con Twitch.
    if cfg!(test) {
        return None;
    }
    std::env::var("MIDULIVE_TWITCH_CLIENT_ID")
        .ok()
        .or_else(|| option_env!("MIDULIVE_TWITCH_CLIENT_ID").map(str::to_string))
        .or_else(|| Some(CLIENT_ID.to_string()))
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}
