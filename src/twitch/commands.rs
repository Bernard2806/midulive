//! Comandos del chat («/ban», «/slow»…). Twitch los retiró del IRC en 2023:
//! salvo `/me`, se ejecutan con la API Helix en nombre del emisor.

use crate::i18n::{is_english, tr};

pub struct CommandInfo {
    pub name: &'static str,
    pub args: &'static str,
    pub help: &'static str,
}

/// Un comando con sus argumentos y su ayuda en español y en inglés.
struct Entry {
    name: &'static str,
    args: (&'static str, &'static str),
    help: (&'static str, &'static str),
}

const fn cmd(name: &'static str, args: (&'static str, &'static str), help: (&'static str, &'static str)) -> Entry {
    Entry { name, args, help }
}

const ENTRIES: &[Entry] = &[
    cmd("me", ("<mensaje>", "<message>"), ("Envía el mensaje en cursiva y en tu color", "Sends the message in italics and in your color")),
    cmd("announce", ("<mensaje>", "<message>"), ("Destaca un anuncio en el chat", "Highlights an announcement in the chat")),
    cmd("ban", ("<usuario> [motivo]", "<user> [reason]"), ("Banea a un usuario del chat", "Bans a user from the chat")),
    cmd("unban", ("<usuario>", "<user>"), ("Quita el baneo a un usuario", "Unbans a user")),
    cmd(
        "timeout",
        ("<usuario> [segundos] [motivo]", "<user> [seconds] [reason]"),
        ("Expulsa temporalmente (600 s por defecto)", "Times a user out (600 s by default)"),
    ),
    cmd("untimeout", ("<usuario>", "<user>"), ("Quita la expulsión temporal", "Removes a timeout")),
    cmd("clear", ("", ""), ("Vacía el chat para todos", "Clears the chat for everyone")),
    cmd("slow", ("[segundos]", "[seconds]"), ("Modo lento (30 s por defecto)", "Slow mode (30 s by default)")),
    cmd("slowoff", ("", ""), ("Desactiva el modo lento", "Turns off slow mode")),
    cmd(
        "followers",
        ("[minutos]", "[minutes]"),
        ("Sólo seguidores, con antigüedad mínima opcional", "Followers only, with an optional minimum follow time"),
    ),
    cmd("followersoff", ("", ""), ("Desactiva el modo sólo seguidores", "Turns off followers-only mode")),
    cmd("subscribers", ("", ""), ("Sólo suscriptores", "Subscribers only")),
    cmd("subscribersoff", ("", ""), ("Desactiva el modo sólo suscriptores", "Turns off subscribers-only mode")),
    cmd("emoteonly", ("", ""), ("Sólo emotes", "Emotes only")),
    cmd("emoteonlyoff", ("", ""), ("Desactiva el modo sólo emotes", "Turns off emote-only mode")),
    cmd("uniquechat", ("", ""), ("Impide mensajes repetidos", "Blocks repeated messages")),
    cmd("uniquechatoff", ("", ""), ("Permite mensajes repetidos", "Allows repeated messages")),
    cmd("shoutout", ("<canal>", "<channel>"), ("Recomienda otro canal", "Gives a shoutout to another channel")),
    cmd("raid", ("<canal>", "<channel>"), ("Inicia una raid a otro canal", "Starts a raid to another channel")),
    cmd("unraid", ("", ""), ("Cancela la raid en curso", "Cancels the current raid")),
    cmd("mod", ("<usuario>", "<user>"), ("Hace moderador a un usuario", "Makes a user a moderator")),
    cmd("unmod", ("<usuario>", "<user>"), ("Quita el rango de moderador", "Removes moderator status")),
    cmd("vip", ("<usuario>", "<user>"), ("Hace VIP a un usuario", "Makes a user a VIP")),
    cmd("unvip", ("<usuario>", "<user>"), ("Quita el rango de VIP", "Removes VIP status")),
    cmd("marker", ("[descripción]", "[description]"), ("Marca este momento del directo", "Marks this moment of the stream")),
    cmd(
        "commercial",
        ("[30-180]", "[30-180]"),
        ("Lanza una pausa publicitaria (30 s por defecto)", "Runs a commercial break (30 s by default)"),
    ),
];

const COUNT: usize = ENTRIES.len();

/// La tabla de comandos en un idioma (se arma al compilar).
const fn table(english: bool) -> [CommandInfo; COUNT] {
    const EMPTY: CommandInfo = CommandInfo { name: "", args: "", help: "" };
    let mut out = [EMPTY; COUNT];
    let mut i = 0;
    while i < COUNT {
        let e = &ENTRIES[i];
        out[i] = CommandInfo {
            name: e.name,
            args: if english { e.args.1 } else { e.args.0 },
            help: if english { e.help.1 } else { e.help.0 },
        };
        i += 1;
    }
    out
}

static SPANISH: [CommandInfo; COUNT] = table(false);
static ENGLISH: [CommandInfo; COUNT] = table(true);

/// Los comandos, con sus argumentos y su ayuda en el idioma actual
/// (`COMMANDS.iter()`, `COMMANDS.len()`… como si fuera la tabla).
pub struct Commands;

pub static COMMANDS: Commands = Commands;

impl std::ops::Deref for Commands {
    type Target = [CommandInfo];

    fn deref(&self) -> &[CommandInfo] {
        if is_english() { &ENGLISH } else { &SPANISH }
    }
}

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
    if user.is_empty() { Err(trf!("Uso: {usage}", "Usage: {usage}")) } else { Ok(user) }
}

fn number(arg: Option<&str>, default: u32, range: std::ops::RangeInclusive<u32>, what: &str) -> Result<u32, String> {
    let Some(arg) = arg else { return Ok(default) };
    match arg.parse::<u32>() {
        Ok(n) if range.contains(&n) => Ok(n),
        _ => Err(trf!("{what}: entre {} y {}", "{what}: between {} and {}", range.start(), range.end())),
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
        "me" => return Err(tr("Uso: /me <mensaje>", "Usage: /me <message>").into()),
        "announce" if !args.is_empty() => Command::Announce(args.to_string()),
        "announce" => return Err(tr("Uso: /announce <mensaje>", "Usage: /announce <message>").into()),
        "ban" => Command::Ban { user: user_arg(words.next(), tr("/ban <usuario> [motivo]", "/ban <user> [reason]"))?, reason: tail_after(1) },
        "unban" => Command::Unban(user_arg(words.next(), tr("/unban <usuario>", "/unban <user>"))?),
        "timeout" => {
            let user = user_arg(words.next(), tr("/timeout <usuario> [segundos] [motivo]", "/timeout <user> [seconds] [reason]"))?;
            let second = words.next();
            match second.map(|s| s.parse::<u32>()) {
                Some(Ok(_)) => Command::Timeout {
                    user,
                    seconds: number(second, 600, 1..=1_209_600, tr("Segundos", "Seconds"))?,
                    reason: tail_after(2),
                },
                _ => Command::Timeout { user, seconds: 600, reason: tail_after(1) },
            }
        }
        "untimeout" => Command::Unban(user_arg(words.next(), tr("/untimeout <usuario>", "/untimeout <user>"))?),
        "clear" => Command::Clear,
        "slow" => Command::Slow(Some(number(words.next(), 30, 3..=120, tr("Segundos", "Seconds"))?)),
        "slowoff" => Command::Slow(None),
        "followers" => Command::Followers(Some(number(words.next(), 0, 0..=129_600, tr("Minutos", "Minutes"))?)),
        "followersoff" => Command::Followers(None),
        "subscribers" => Command::Subscribers(true),
        "subscribersoff" => Command::Subscribers(false),
        "emoteonly" => Command::EmoteOnly(true),
        "emoteonlyoff" => Command::EmoteOnly(false),
        "uniquechat" => Command::UniqueChat(true),
        "uniquechatoff" => Command::UniqueChat(false),
        "shoutout" => Command::Shoutout(user_arg(words.next(), tr("/shoutout <canal>", "/shoutout <channel>"))?),
        "raid" => Command::Raid(user_arg(words.next(), tr("/raid <canal>", "/raid <channel>"))?),
        "unraid" => Command::Unraid,
        "mod" => Command::Mod(user_arg(words.next(), tr("/mod <usuario>", "/mod <user>"))?, true),
        "unmod" => Command::Mod(user_arg(words.next(), tr("/unmod <usuario>", "/unmod <user>"))?, false),
        "vip" => Command::Vip(user_arg(words.next(), tr("/vip <usuario>", "/vip <user>"))?, true),
        "unvip" => Command::Vip(user_arg(words.next(), tr("/unvip <usuario>", "/unvip <user>"))?, false),
        "marker" => Command::Marker(args.chars().take(140).collect()),
        "commercial" => Command::Commercial(number(words.next(), 30, 30..=180, tr("Duración", "Duration"))?),
        other => return Err(trf!("Comando desconocido: /{other}", "Unknown command: /{other}")),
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
