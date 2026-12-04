//! Comandos del chat («/ban», «/slow»…). Twitch los retiró del IRC en 2023:
//! salvo `/me`, se ejecutan con la API Helix en nombre del emisor.

pub struct CommandInfo {
    pub name: &'static str,
    pub args: &'static str,
    pub help: &'static str,
}

const fn cmd(name: &'static str, args: &'static str, help: &'static str) -> CommandInfo {
    CommandInfo { name, args, help }
}

pub const COMMANDS: &[CommandInfo] = &[
    cmd("me", "<mensaje>", "Envía el mensaje en cursiva y en tu color"),
    cmd("announce", "<mensaje>", "Destaca un anuncio en el chat"),
    cmd("ban", "<usuario> [motivo]", "Banea a un usuario del chat"),
    cmd("unban", "<usuario>", "Quita el baneo a un usuario"),
    cmd("timeout", "<usuario> [segundos] [motivo]", "Expulsa temporalmente (600 s por defecto)"),
    cmd("untimeout", "<usuario>", "Quita la expulsión temporal"),
    cmd("clear", "", "Vacía el chat para todos"),
    cmd("slow", "[segundos]", "Modo lento (30 s por defecto)"),
    cmd("slowoff", "", "Desactiva el modo lento"),
    cmd("followers", "[minutos]", "Sólo seguidores, con antigüedad mínima opcional"),
    cmd("followersoff", "", "Desactiva el modo sólo seguidores"),
    cmd("subscribers", "", "Sólo suscriptores"),
    cmd("subscribersoff", "", "Desactiva el modo sólo suscriptores"),
    cmd("emoteonly", "", "Sólo emotes"),
    cmd("emoteonlyoff", "", "Desactiva el modo sólo emotes"),
    cmd("uniquechat", "", "Impide mensajes repetidos"),
    cmd("uniquechatoff", "", "Permite mensajes repetidos"),
    cmd("shoutout", "<canal>", "Recomienda otro canal"),
    cmd("raid", "<canal>", "Inicia una raid a otro canal"),
    cmd("unraid", "", "Cancela la raid en curso"),
    cmd("mod", "<usuario>", "Hace moderador a un usuario"),
    cmd("unmod", "<usuario>", "Quita el rango de moderador"),
    cmd("vip", "<usuario>", "Hace VIP a un usuario"),
    cmd("unvip", "<usuario>", "Quita el rango de VIP"),
    cmd("marker", "[descripción]", "Marca este momento del directo"),
    cmd("commercial", "[30-180]", "Lanza una pausa publicitaria (30 s por defecto)"),
];

/// Comandos que empiezan por lo escrito tras «/», mientras aún no hay argumentos.
pub fn suggestions(text: &str) -> Vec<&'static CommandInfo> {
    let Some(typed) = text.strip_prefix('/') else { return Vec::new() };
    if typed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let typed = typed.to_lowercase();
    COMMANDS.iter().filter(|c| c.name.starts_with(&typed)).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Me(String),
    Announce(String),
    Ban { user: String, reason: String },
    Unban(String),
    Timeout { user: String, seconds: u32, reason: String },
    Clear,
    /// `None` desactiva el modo.
    Slow(Option<u32>),
    Followers(Option<u32>),
    Subscribers(bool),
    EmoteOnly(bool),
    UniqueChat(bool),
    Shoutout(String),
    Raid(String),
    Unraid,
    Mod(String, bool),
    Vip(String, bool),
    Marker(String),
    Commercial(u32),
}

fn user_arg(arg: Option<&str>, usage: &str) -> Result<String, String> {
    let user = arg.unwrap_or_default().trim_start_matches('@').to_lowercase();
    if user.is_empty() { Err(format!("Uso: {usage}")) } else { Ok(user) }
}

fn number(arg: Option<&str>, default: u32, range: std::ops::RangeInclusive<u32>, what: &str) -> Result<u32, String> {
    let Some(arg) = arg else { return Ok(default) };
    match arg.parse::<u32>() {
        Ok(n) if range.contains(&n) => Ok(n),
        _ => Err(format!("{what}: entre {} y {}", range.start(), range.end())),
    }
}

fn tail_after(args: &str, mut words_to_skip: usize) -> String {
    let mut rest = args.trim_start();
    while words_to_skip > 0 {
        let Some(split) = rest.find(char::is_whitespace) else { return String::new() };
        rest = rest[split..].trim_start();
        words_to_skip -= 1;
    }
    rest.trim_end().to_string()
}

/// `Ok(None)`: no es un comando, se envía como mensaje normal.
pub fn parse(text: &str) -> Result<Option<Command>, String> {
    let Some(rest) = text.trim().strip_prefix('/') else { return Ok(None) };
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let args = args.trim();
    let mut words = args.split_whitespace();
    let tail_after = |n: usize| tail_after(args, n);
    let command = match name.to_lowercase().as_str() {
        "me" if !args.is_empty() => Command::Me(args.to_string()),
        "me" => return Err("Uso: /me <mensaje>".into()),
        "announce" if !args.is_empty() => Command::Announce(args.to_string()),
        "announce" => return Err("Uso: /announce <mensaje>".into()),
        "ban" => Command::Ban { user: user_arg(words.next(), "/ban <usuario> [motivo]")?, reason: tail_after(1) },
        "unban" => Command::Unban(user_arg(words.next(), "/unban <usuario>")?),
        "timeout" => {
            let user = user_arg(words.next(), "/timeout <usuario> [segundos] [motivo]")?;
            let second = words.next();
            match second.map(|s| s.parse::<u32>()) {
                Some(Ok(_)) => Command::Timeout {
                    user,
                    seconds: number(second, 600, 1..=1_209_600, "Segundos")?,
                    reason: tail_after(2),
                },
                _ => Command::Timeout { user, seconds: 600, reason: tail_after(1) },
            }
        }
        "untimeout" => Command::Unban(user_arg(words.next(), "/untimeout <usuario>")?),
        "clear" => Command::Clear,
        "slow" => Command::Slow(Some(number(words.next(), 30, 3..=120, "Segundos")?)),
        "slowoff" => Command::Slow(None),
        "followers" => Command::Followers(Some(number(words.next(), 0, 0..=129_600, "Minutos")?)),
        "followersoff" => Command::Followers(None),
        "subscribers" => Command::Subscribers(true),
        "subscribersoff" => Command::Subscribers(false),
        "emoteonly" => Command::EmoteOnly(true),
        "emoteonlyoff" => Command::EmoteOnly(false),
        "uniquechat" => Command::UniqueChat(true),
        "uniquechatoff" => Command::UniqueChat(false),
        "shoutout" => Command::Shoutout(user_arg(words.next(), "/shoutout <canal>")?),
        "raid" => Command::Raid(user_arg(words.next(), "/raid <canal>")?),
        "unraid" => Command::Unraid,
        "mod" => Command::Mod(user_arg(words.next(), "/mod <usuario>")?, true),
        "unmod" => Command::Mod(user_arg(words.next(), "/unmod <usuario>")?, false),
        "vip" => Command::Vip(user_arg(words.next(), "/vip <usuario>")?, true),
        "unvip" => Command::Vip(user_arg(words.next(), "/unvip <usuario>")?, false),
        "marker" => Command::Marker(args.chars().take(140).collect()),
        "commercial" => Command::Commercial(number(words.next(), 30, 30..=180, "Duración")?),
        other => return Err(format!("Comando desconocido: /{other}")),
    };
    Ok(Some(command))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_by_prefix() {
        let names: Vec<_> = suggestions("/un").iter().map(|c| c.name).collect();
        assert_eq!(names, ["unban", "untimeout", "uniquechat", "uniquechatoff", "unraid", "unmod", "unvip"]);
        assert_eq!(suggestions("/").len(), COMMANDS.len());
        assert!(suggestions("/ban troll").is_empty());
        assert!(suggestions("hola").is_empty());
    }

    #[test]
    fn parses_commands() {
        assert_eq!(parse("hola").unwrap(), None);
        assert_eq!(parse("/me saluda").unwrap(), Some(Command::Me("saluda".into())));
        assert_eq!(
            parse("/ban @Troll spam de enlaces").unwrap(),
            Some(Command::Ban { user: "troll".into(), reason: "spam de enlaces".into() })
        );
        assert_eq!(
            parse("/timeout troll 60 calma").unwrap(),
            Some(Command::Timeout { user: "troll".into(), seconds: 60, reason: "calma".into() })
        );
        assert_eq!(
            parse("/timeout   troll    60   calma total").unwrap(),
            Some(Command::Timeout { user: "troll".into(), seconds: 60, reason: "calma total".into() })
        );
        assert_eq!(
            parse("/timeout troll calma").unwrap(),
            Some(Command::Timeout { user: "troll".into(), seconds: 600, reason: "calma".into() })
        );
        assert_eq!(parse("/slow").unwrap(), Some(Command::Slow(Some(30))));
        assert_eq!(parse("/slowoff").unwrap(), Some(Command::Slow(None)));
        assert_eq!(parse("/followers 10").unwrap(), Some(Command::Followers(Some(10))));
        assert_eq!(parse("/commercial 90").unwrap(), Some(Command::Commercial(90)));
        assert!(parse("/commercial 500").is_err());
        assert!(parse("/ban").is_err());
        assert!(parse("/noexiste").is_err());
    }
}
