//! Integración con YouTube: inicio de sesión (OAuth de Google con PKCE), clave
//! de emisión y chat del directo.

pub mod api;
pub mod chat;
pub mod emojis;
pub mod pkce;

use crate::config::YouTubeClient;

/// Client ID (y, si Google lo exige, secreto) de un cliente OAuth de tipo
/// «App de escritorio» de Google Cloud con la YouTube Data API v3 activada.
/// En las apps de escritorio el secreto no es confidencial (lo dice Google).
/// Lo normal es pegarlos en Ajustes → Emisión; también se pueden fijar al
/// compilar (en el entorno o en `.env.local`, ver `build.rs`) o al ejecutar con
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

/// Cliente OAuth con el que se inicia sesión.
#[derive(Clone, Debug, PartialEq)]
pub struct Credentials {
    pub id: String,
    pub secret: Option<String>,
}

/// El cliente fijado al compilar o por entorno, si lo hay.
pub fn built_in() -> Option<Credentials> {
    Some(Credentials {
        id: setting("MIDULIVE_YOUTUBE_CLIENT_ID", option_env!("MIDULIVE_YOUTUBE_CLIENT_ID"), CLIENT_ID)?,
        secret: setting("MIDULIVE_YOUTUBE_CLIENT_SECRET", option_env!("MIDULIVE_YOUTUBE_CLIENT_SECRET"), CLIENT_SECRET),
    })
}

/// El cliente integrado o, si no hay, el pegado en Ajustes. El ID y el secreto
/// salen siempre del mismo sitio: Google rechaza los de clientes distintos.
pub fn credentials(saved: &YouTubeClient) -> Option<Credentials> {
    built_in().or_else(|| {
        let value = |v: &str| Some(v.trim().to_string()).filter(|v| !v.is_empty());
        Some(Credentials { id: value(&saved.id)?, secret: value(&saved.secret) })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_client_needs_an_id() {
        let client = |id: &str, secret: &str| YouTubeClient { id: id.into(), secret: secret.into() };
        assert_eq!(credentials(&client("", "s")), None);
        assert_eq!(credentials(&client(" id ", " ")), Some(Credentials { id: "id".into(), secret: None }));
        assert_eq!(credentials(&client("id", "s")), Some(Credentials { id: "id".into(), secret: Some("s".into()) }));
    }
}
