//! Integración con YouTube: inicio de sesión (OAuth de Google con PKCE), clave
//! de emisión y chat del directo.

pub mod api;
pub mod chat;
pub mod pkce;

/// Client ID (y, si Google lo exige, secreto) de un cliente OAuth de tipo
/// «App de escritorio» de Google Cloud con la YouTube Data API v3 activada.
/// En las apps de escritorio el secreto no es confidencial (lo dice Google).
/// También se pueden fijar al compilar o al ejecutar con
/// `MIDULIVE_YOUTUBE_CLIENT_ID` y `MIDULIVE_YOUTUBE_CLIENT_SECRET`.
const CLIENT_ID: &str = "";
const CLIENT_SECRET: &str = "";

fn setting(var: &str, built: Option<&str>, fallback: &str) -> Option<String> {
    if cfg!(test) {
        return None;
    }
    std::env::var(var)
        .ok()
        .or_else(|| built.map(str::to_string))
        .or_else(|| Some(fallback.to_string()))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn client_id() -> Option<String> {
    setting("MIDULIVE_YOUTUBE_CLIENT_ID", option_env!("MIDULIVE_YOUTUBE_CLIENT_ID"), CLIENT_ID)
}

pub fn client_secret() -> Option<String> {
    setting("MIDULIVE_YOUTUBE_CLIENT_SECRET", option_env!("MIDULIVE_YOUTUBE_CLIENT_SECRET"), CLIENT_SECRET)
}
