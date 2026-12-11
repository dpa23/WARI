//! Parser de lo que el usuario escribe en el chat de Zed.
//!
//! - `/wari status`, `/wari pause N`, `/wari resume N`, `/wari stop N`,
//!   `/wari agents`, `/wari use <agente|auto>`, `/wari help`…
//! - `/agente texto` o `@agente texto`, con un agente instalado: manda el
//!   texto a ese agente (lo crea si no existe). `@claude /usage` le pasa
//!   el comando tal cual.
//! - `$` vale como `/` delante de `wari` o de un agente: `$wari status`,
//!   `$claude /usage` (Zed rechaza los `/` que no conoce).
//! - cualquier otro texto, comandos `/` incluidos, va al agente actual de la
//!   sesión (el del selector «Agente»).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Agents,
    Help,
    Pause(u32),
    Resume(u32),
    Stop(u32),
    Diff(u32, Option<u32>),
    Revert {
        agent: u32,
        turn: Option<u32>,
        force: bool,
    },
    /// `/wari pipeline [@nombre] entrada`
    Pipeline {
        name: Option<String>,
        input: String,
    },
    /// `/wari use <agente|auto>`: a quién van los mensajes sin destino
    /// (`None`: auto).
    Use(Option<String>),
    /// Texto para un agente; `agent` vacío significa el actual de la sesión.
    Route {
        agent: Option<String>,
        text: String,
    },
    /// `/wari` mal escrito.
    Invalid(String),
}

impl Command {
    /// Ocupa la sesión mientras un agente trabaja (`@agente` o pipeline); los
    /// demás comandos responden al momento.
    pub fn is_turn(&self) -> bool {
        matches!(self, Command::Route { .. } | Command::Pipeline { .. })
    }
}

/// `is_agent` dice si un nombre es un agente instalado: solo esos se
/// enrutan con `/nombre` o `@nombre`.
pub fn parse(input: &str, is_agent: impl Fn(&str) -> bool) -> Command {
    let s = input.trim();
    // `$` hace de `/` para WARI y los agentes: Zed rechaza los `/` que no
    // conoce y no intercepta `$`. Solo con un nombre conocido, para no
    // tocar textos como «$5».
    if let Some(r) = s.strip_prefix('$') {
        let name = r
            .split(char::is_whitespace)
            .next()
            .unwrap_or("")
            .trim_end_matches([':', ',']);
        let name = name.split(':').next().unwrap_or(name);
        if name == "wari" || (!name.is_empty() && is_agent(name)) {
            return parse(&format!("/{r}"), is_agent);
        }
    }
    if let Some(rest) = strip_word(s, "/wari") {
        let rest = rest.trim();
        if let Some(args) = strip_word(rest, "pipeline") {
            let args = args.trim();
            return match args.strip_prefix('@') {
                Some(named) => {
                    let (n, input) = named.split_once(char::is_whitespace).unwrap_or((named, ""));
                    Command::Pipeline {
                        name: Some(n.to_string()),
                        input: input.trim().to_string(),
                    }
                }
                None => Command::Pipeline {
                    name: None,
                    input: args.to_string(),
                },
            };
        }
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
            "use" | "usa" => match it.next() {
                None | Some("auto") => Command::Use(None),
                Some(a) => Command::Use(Some(a.trim_start_matches('@').to_string())),
            },
            "help" | "ayuda" => Command::Help,
            "pause" | "pausa" => num(&mut it).map_or_else(Command::Invalid, Command::Pause),
            "resume" | "reanuda" => num(&mut it).map_or_else(Command::Invalid, Command::Resume),
            "stop" | "para" => num(&mut it).map_or_else(Command::Invalid, Command::Stop),
            "diff" | "cambios" => match num(&mut it) {
                Ok(n) => match opt_num(it.next()) {
                    Ok(t) => Command::Diff(n, t),
                    Err(e) => Command::Invalid(e),
                },
                Err(e) => Command::Invalid(e),
            },
            "revert" | "revierte" => match num(&mut it) {
                Ok(n) => {
                    let rest: Vec<&str> = it.collect();
                    let force = rest.contains(&"--force");
                    match opt_num(rest.iter().copied().find(|w| *w != "--force")) {
                        Ok(turn) => Command::Revert {
                            agent: n,
                            turn,
                            force,
                        },
                        Err(e) => Command::Invalid(e),
                    }
                }
                Err(e) => Command::Invalid(e),
            },
            other => Command::Invalid(format!("/wari {other}: no existe; prueba /wari help")),
        };
    }
    if let Some(rest) = s.strip_prefix('@').or_else(|| s.strip_prefix('/')) {
        let (name, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let name = name.trim_end_matches([':', ',']);
        // `/agente:comando args`: el comando de otro agente, con su `/`.
        if let Some((a, cmd)) = name.split_once(':')
            && !cmd.is_empty()
            && is_agent(a)
        {
            return Command::Route {
                agent: Some(a.to_string()),
                text: format!("/{cmd} {}", text.trim()).trim_end().to_string(),
            };
        }
        if !name.is_empty() && is_agent(name) {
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

fn opt_num(w: Option<&str>) -> Result<Option<u32>, String> {
    w.map(|w| {
        w.parse()
            .map_err(|_| format!("«{w}» no es un número de turno"))
    })
    .transpose()
}

fn strip_word<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(word)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
}

pub const HELP: &str = "WARI orquesta agentes ACP.\n\
• Sin destino, el mensaje va al agente del selector «Agente». En Auto (por omisión), el agente principal reparte el trabajo entre los demás.\n\
• `/agente texto` o `@agente texto`: habla con ese agente (claude, agy, opencode…). `/claude /usage` le pasa su comando.\n\
• `/usage`, `/model`… sin agente: van al agente actual; Zed los autocompleta.\n\
• `/wari use <agente|auto>`: cambia el agente actual (también desde el selector).\n\
• `/wari status`: estado, consumo y presupuesto de cada agente.\n\
• `/wari pause N` · `/wari resume N` · `/wari stop N`: controla al agente N.\n\
• `/wari diff N [turno]`: archivos que el agente N cambió (último turno por omisión).\n\
• `/wari revert N [turno] [--force]`: deshace lo que escribió; sin `--force` se niega si otro cambió esos archivos.\n\
• `/wari pipeline [@nombre] texto`: corre `.wari/pipeline.json` (o `.wari/pipelines/<nombre>.json`) con gates.\n\
• `/wari agents`: perfiles instalados.";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Command {
        super::parse(input, |n| ["claude", "agy", "opencode"].contains(&n))
    }

    fn route(a: Option<&str>, t: &str) -> Command {
        Command::Route {
            agent: a.map(String::from),
            text: t.into(),
        }
    }

    #[test]
    fn dolar_vale_como_barra() {
        assert_eq!(parse("$wari status"), Command::Status);
        assert_eq!(parse("$claude /usage"), route(Some("claude"), "/usage"));
        assert_eq!(parse("$claude: hola"), route(Some("claude"), "hola"));
        assert_eq!(
            parse("/opencode:review src"),
            route(Some("opencode"), "/review src")
        );
        assert_eq!(parse("$claude:usage"), route(Some("claude"), "/usage"));
        assert_eq!(
            parse("/engineering:debug x"),
            route(None, "/engineering:debug x")
        );
        assert_eq!(parse("$5 dólares"), route(None, "$5 dólares"));
        assert_eq!(parse("$codex hola"), route(None, "$codex hola"));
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
        assert_eq!(parse("/wari diff 2"), Command::Diff(2, None));
        assert_eq!(parse("/wari diff 2 3"), Command::Diff(2, Some(3)));
        assert_eq!(
            parse("/wari revert 1"),
            Command::Revert {
                agent: 1,
                turn: None,
                force: false
            }
        );
        assert_eq!(
            parse("/wari revert 1 4 --force"),
            Command::Revert {
                agent: 1,
                turn: Some(4),
                force: true
            }
        );
        assert_eq!(
            parse("/wari revert 1 --force"),
            Command::Revert {
                agent: 1,
                turn: None,
                force: true
            }
        );
        assert!(matches!(parse("/wari revert 1 x"), Command::Invalid(_)));
        assert_eq!(
            parse("/wari pipeline haz un login"),
            Command::Pipeline {
                name: None,
                input: "haz un login".into()
            }
        );
        assert_eq!(
            parse("/wari pipeline @feature haz X"),
            Command::Pipeline {
                name: Some("feature".into()),
                input: "haz X".into()
            }
        );
        assert_eq!(
            parse("/wari pipeline"),
            Command::Pipeline {
                name: None,
                input: String::new()
            }
        );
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

    #[test]
    fn comandos_de_cada_agente() {
        // Con agente: su comando llega tal cual.
        assert_eq!(parse("@claude /usage"), route(Some("claude"), "/usage"));
        assert_eq!(parse("/claude /usage"), route(Some("claude"), "/usage"));
        assert_eq!(parse("/agy revisa src"), route(Some("agy"), "revisa src"));
        // Sin agente: al actual.
        assert_eq!(parse("/usage"), route(None, "/usage"));
        assert_eq!(parse("/model sonnet"), route(None, "/model sonnet"));
        // Un `@` que no es un agente instalado es texto (una ruta, un correo…).
        assert_eq!(
            parse("@src/main.rs explica"),
            route(None, "@src/main.rs explica")
        );
        assert_eq!(parse("@codex hola"), route(None, "@codex hola"));
        assert_eq!(parse("/wari use agy"), Command::Use(Some("agy".into())));
        assert_eq!(parse("/wari use auto"), Command::Use(None));
        assert_eq!(parse("/wari use"), Command::Use(None));
    }
}
