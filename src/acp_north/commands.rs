//! Parser de lo que el usuario escribe en el chat de Zed.
//!
//! - `/wari status`, `/wari pause N`, `/wari resume N`, `/wari stop N`,
//!   `/wari agents`, `/wari help`
//! - `@agente texto`: manda el texto a ese agente (lo crea si no existe)
//! - cualquier otro texto va al último agente de la sesión.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Agents,
    Help,
    Pause(u32),
    Resume(u32),
    Stop(u32),
    /// Texto para un agente; `agent` vacío significa el último de la sesión.
    Route {
        agent: Option<String>,
        text: String,
    },
    /// `/wari` mal escrito.
    Invalid(String),
}

pub fn parse(input: &str) -> Command {
    let s = input.trim();
    if let Some(rest) = strip_word(s, "/wari") {
        let mut it = rest.split_whitespace();
        let verb = it.next().unwrap_or("help");
        let num = |it: &mut std::str::SplitWhitespace<'_>| -> Result<u32, String> {
            let raw = it
                .next()
                .ok_or_else(|| format!("/wari {verb} necesita el número del agente"))?;
            raw.trim_start_matches('#')
                .parse()
                .map_err(|_| format!("«{raw}» no es un número de agente"))
        };
        return match verb {
            "status" | "estado" => Command::Status,
            "agents" | "agentes" => Command::Agents,
            "help" | "ayuda" => Command::Help,
            "pause" | "pausa" => num(&mut it).map_or_else(Command::Invalid, Command::Pause),
            "resume" | "reanuda" => num(&mut it).map_or_else(Command::Invalid, Command::Resume),
            "stop" | "para" => num(&mut it).map_or_else(Command::Invalid, Command::Stop),
            other => Command::Invalid(format!("/wari {other}: no existe; prueba /wari help")),
        };
    }
    if let Some(rest) = s.strip_prefix('@') {
        let (name, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let name = name.trim_end_matches([':', ',']);
        if !name.is_empty() {
            return Command::Route {
                agent: Some(name.to_string()),
                text: text.trim().to_string(),
            };
        }
    }
    Command::Route {
        agent: None,
        text: s.to_string(),
    }
}

fn strip_word<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(word)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
}

pub const HELP: &str = "WARI orquesta agentes ACP.\n\
• `@agente texto`: habla con un agente (opencode, agy, claude, codex); sin `@` va al último.\n\
• `/wari status`: estado, consumo y presupuesto de cada agente.\n\
• `/wari pause N` · `/wari resume N` · `/wari stop N`: controla al agente N.\n\
• `/wari agents`: perfiles instalados.";

#[cfg(test)]
mod tests {
    use super::*;

    fn route(a: Option<&str>, t: &str) -> Command {
        Command::Route {
            agent: a.map(String::from),
            text: t.into(),
        }
    }

    #[test]
    fn controles() {
        assert_eq!(parse("/wari status"), Command::Status);
        assert_eq!(parse("  /wari pause 2 "), Command::Pause(2));
        assert_eq!(parse("/wari resume #3"), Command::Resume(3));
        assert_eq!(parse("/wari stop 1"), Command::Stop(1));
        assert_eq!(parse("/wari"), Command::Help);
        assert!(matches!(parse("/wari pause"), Command::Invalid(_)));
        assert!(matches!(parse("/wari pause x"), Command::Invalid(_)));
        assert!(matches!(parse("/wari baila"), Command::Invalid(_)));
    }

    #[test]
    fn enrutado() {
        assert_eq!(
            parse("@claude explica src/proc"),
            route(Some("claude"), "explica src/proc")
        );
        assert_eq!(parse("@agy: hola"), route(Some("agy"), "hola"));
        assert_eq!(parse("@opencode"), route(Some("opencode"), ""));
        assert_eq!(parse("hola"), route(None, "hola"));
        assert_eq!(parse("/warix"), route(None, "/warix"));
        assert_eq!(parse("@ suelto"), route(None, "@ suelto"));
    }
}
