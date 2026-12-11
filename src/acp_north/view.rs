//! Lo que Zed ve de cada sesión: el selector «Agente» de WARI, las opciones
//! y los comandos `/` del agente actual y los de WARI (uno por agente
//! instalado). El agente actual se lanza al abrir la sesión para conocer su
//! harness.

use agent_client_protocol::v1::schema::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, ConfigOptionUpdate,
    CurrentModeUpdate, SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionId, SessionMode, SessionModeState, SessionUpdate, UnstructuredCommandInput,
};

use super::{North, send_chunk};
use crate::orch::{AgentId, AgentSpec, AgentState};

/// Id de la opción de sesión con la que se elige el agente.
pub(super) const AGENT_OPTION: &str = "wari.agent";
/// Valor de esa opción (y modo) para el modo auto.
pub(super) const AUTO: &str = "auto";

/// Preferencia para el agente principal del modo auto.
const LEAD_ORDER: &[&str] = &["claude", "codex", "opencode", "agy", "cursor"];

/// A quién van los mensajes sin destino de una sesión.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum Current {
    /// El agente principal, que reparte el trabajo.
    #[default]
    Auto,
    Agent(String),
}

impl Current {
    pub(super) fn value(&self) -> &str {
        match self {
            Current::Auto => AUTO,
            Current::Agent(p) => p,
        }
    }
}

/// Descripción breve de un agente conocido.
pub(super) fn describe(profile: &str) -> &'static str {
    match profile {
        "claude" => "Claude Code (Anthropic): programación compleja, refactors, pruebas y revisión",
        "codex" => "Codex (OpenAI): implementación y depuración",
        "opencode" => "OpenCode: implementación con varios proveedores de modelos",
        "agy" => "Antigravity (Google, Gemini): investigación, planes y revisión cruzada",
        "cursor" => "Cursor Agent: edición y refactor",
        _ => "agente ACP",
    }
}

/// El agente principal entre los instalados: `preferred` si está; si no, el
/// primero por orden de preferencia; si no, el primero.
pub(super) fn pick_lead(installed: &[String], preferred: Option<&str>) -> Option<String> {
    if let Some(p) = preferred
        && installed.iter().any(|i| i == p)
    {
        return Some(p.to_string());
    }
    LEAD_ORDER
        .iter()
        .find(|p| installed.iter().any(|i| i == *p))
        .map(|p| p.to_string())
        .or_else(|| installed.first().cloned())
}

/// Opciones de la sesión: primero el selector de WARI (categoría `mode`, que
/// también reflejan los `modes`), después las del agente actual tal cual.
pub(super) fn merge_options(
    selector: SessionConfigOption,
    agent: Vec<SessionConfigOption>,
) -> Vec<SessionConfigOption> {
    let mut v = vec![selector];
    v.extend(agent.into_iter().filter(|o| &*o.id.0 != AGENT_OPTION));
    v
}

/// Comandos de la sesión: los de WARI primero; del agente, los que no
/// choquen con ellos.
pub(super) fn merge_commands(
    wari: Vec<AvailableCommand>,
    agent: Vec<AvailableCommand>,
) -> Vec<AvailableCommand> {
    let mut v = wari;
    for c in agent {
        if !v.iter().any(|w| w.name == c.name) {
            v.push(c);
        }
    }
    v
}

impl North {
    /// Agente principal del modo auto: `default_agent` si está instalado; si
    /// no, el primero instalado de claude, codex, opencode, agy y cursor.
    pub(super) fn lead(&self) -> Option<String> {
        pick_lead(&self.installed, self.config.default_agent.as_deref())
    }

    /// Perfil que atiende los mensajes sin destino.
    pub(super) fn target(&self, current: &Current) -> Option<String> {
        match current {
            Current::Auto => self.lead(),
            Current::Agent(p) => Some(p.clone()),
        }
    }

    pub(super) fn description(&self, profile: &str) -> String {
        self.config
            .agents
            .get(profile)
            .and_then(|a| a.description.clone())
            .unwrap_or_else(|| describe(profile).to_string())
    }

    fn current_of(&self, key: &str) -> Option<Current> {
        let st = self.state.lock().expect("estado");
        st.sessions.get(key).map(|s| s.current.clone())
    }

    /// Instancia del agente actual de la sesión, si ya existe.
    pub(super) fn current_instance(&self, key: &str) -> Option<AgentId> {
        let current = self.current_of(key)?;
        let profile = self.target(&current)?;
        let st = self.state.lock().expect("estado");
        st.sessions.get(key)?.agents.get(&profile).copied()
    }

    fn selector(&self, current: &Current) -> SessionConfigOption {
        let mut choices =
            vec![
                SessionConfigSelectOption::new(AUTO, "Auto").description(match self.lead() {
                    Some(l) => format!("{l} reparte el trabajo entre los agentes"),
                    None => "no hay agentes instalados".to_string(),
                }),
            ];
        for p in self.installed.iter() {
            choices.push(
                SessionConfigSelectOption::new(p.clone(), p.clone())
                    .description(self.description(p)),
            );
        }
        SessionConfigOption::select(AGENT_OPTION, "Agente", current.value().to_string(), choices)
            .category(SessionConfigOptionCategory::Mode)
            .description(
                "A quién van los mensajes sin destino. Auto: el agente principal reparte el trabajo.",
            )
    }

    /// Lista completa de opciones de la sesión.
    pub(super) fn options(&self, key: &str) -> Vec<SessionConfigOption> {
        let current = self.current_of(key).unwrap_or_default();
        let agent = self
            .current_instance(key)
            .and_then(|id| self.hub.get(id))
            .map(|h| h.config)
            .unwrap_or_default();
        merge_options(self.selector(&current), agent)
    }

    /// Los mismos agentes como modos, para clientes sin opciones de sesión.
    pub(super) fn modes(&self, current: &Current) -> SessionModeState {
        let mut modes =
            vec![SessionMode::new(AUTO, "Auto").description(
                "El agente principal reparte el trabajo entre los agentes".to_string(),
            )];
        for p in self.installed.iter() {
            modes.push(SessionMode::new(p.clone(), p.clone()).description(self.description(p)));
        }
        SessionModeState::new(current.value().to_string(), modes)
    }

    /// Comandos `/` de la sesión.
    pub(super) fn commands(&self, key: &str) -> Vec<AvailableCommand> {
        let mut wari = vec![
            AvailableCommand::new(
                "wari",
                "WARI: estado de los agentes, cambiar de agente, diff, revert y pipelines",
            )
            .input(AvailableCommandInput::Unstructured(
                UnstructuredCommandInput::new(
                    "status | agents | use <agente|auto> | diff N | revert N | pipeline texto",
                ),
            )),
        ];
        for p in self.installed.iter() {
            wari.push(
                AvailableCommand::new(
                    p.as_str(),
                    format!("Habla con {p}: {}", self.description(p)),
                )
                .input(AvailableCommandInput::Unstructured(
                    UnstructuredCommandInput::new(format!("mensaje o /comando de {p}")),
                )),
            );
        }
        let agent = self
            .current_instance(key)
            .and_then(|id| self.hub.get(id))
            .map(|h| h.commands)
            .unwrap_or_default();
        // Los de los demás agentes ya lanzados en la sesión, como
        // `agente:comando` (`/opencode:review`).
        let current = self.current_of(key).and_then(|c| self.target(&c));
        let others: Vec<(String, AgentId)> = {
            let st = self.state.lock().expect("estado");
            st.sessions
                .get(key)
                .map(|s| {
                    let mut v: Vec<_> = s
                        .agents
                        .iter()
                        .filter(|(p, _)| Some(*p) != current.as_ref())
                        .map(|(p, id)| (p.clone(), *id))
                        .collect();
                    v.sort();
                    v
                })
                .unwrap_or_default()
        };
        let mut out = merge_commands(wari, agent);
        // Skills que el agente actual no trae: se inyectan en su turno.
        for sk in self.skills.iter() {
            if out.iter().any(|c| c.name == sk.name) {
                continue;
            }
            out.push(
                AvailableCommand::new(format!("skill:{}", sk.name), sk.description.clone()).input(
                    AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
                        "tarea para esta skill",
                    )),
                ),
            );
        }
        for (p, id) in others {
            for c in self.hub.get(id).map(|h| h.commands).unwrap_or_default() {
                let mut n = AvailableCommand::new(
                    format!("{p}:{}", c.name),
                    format!("[{p}] {}", c.description),
                );
                n.input = c.input;
                out.push(n);
            }
        }
        out
    }

    /// Envía a Zed opciones, comandos y modo de la sesión.
    pub(super) fn push_view(&self, key: &str) {
        let Some(cx) = self.conn.get() else {
            return;
        };
        let Some(current) = self.current_of(key) else {
            return;
        };
        let sid = SessionId::from(key.to_string());
        send_chunk(
            cx,
            &sid,
            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(self.options(key))),
        );
        send_chunk(
            cx,
            &sid,
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
                self.commands(key),
            )),
        );
        send_chunk(
            cx,
            &sid,
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(current.value().to_string())),
        );
    }

    /// Sesiones cuyo agente actual es `id`.
    pub(super) fn sessions_showing(&self, id: AgentId) -> Vec<String> {
        let keys: Vec<String> = {
            let st = self.state.lock().expect("estado");
            st.sessions.keys().cloned().collect()
        };
        // Cualquier agente de la sesión cambia el menú `/`, no solo el actual.
        let st = self.state.lock().expect("estado");
        keys.into_iter()
            .filter(|k| {
                st.sessions
                    .get(k)
                    .is_some_and(|s| s.agents.values().any(|a| *a == id))
            })
            .collect()
    }

    /// Cambia el agente actual de la sesión (`auto` o un perfil instalado).
    pub(super) fn switch(&self, key: &str, value: &str) -> Result<(), String> {
        let current = if value == AUTO {
            Current::Auto
        } else if self.installed.iter().any(|p| p == value) {
            Current::Agent(value.to_string())
        } else {
            return Err(format!(
                "«{value}» no es un agente instalado; elige auto o uno de: {}",
                self.installed.join(", ")
            ));
        };
        let mut st = self.state.lock().expect("estado");
        let s = st.sessions.get_mut(key).ok_or("Sesión desconocida.")?;
        s.current = current;
        Ok(())
    }

    /// Enseña en Zed el harness del agente actual: lo lanza si no existe.
    pub(super) async fn show(&self, key: &str) {
        self.push_view(key);
        // Zed registra la sesión al procesar la respuesta de `session/new` y
        // descarta lo que llega antes: se repite para que vea los comandos.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        self.push_view(key);
        let Some(profile) = self.current_of(key).and_then(|c| self.target(&c)) else {
            return;
        };
        if let Ok(id) = self.ensure(key, &profile).await
            && self.hub.get(id).is_some_and(|h| h.ready)
        {
            self.push_view(key);
        }
    }

    /// La instancia de `profile` en la sesión: la existente si sigue viva; si
    /// no, una nueva lanzada sin turno.
    pub(super) async fn ensure(&self, key: &str, profile: &str) -> Result<AgentId, String> {
        // Dos llamadas a la vez (al abrir la sesión y con el primer mensaje)
        // no lanzan dos instancias.
        let _one = self.ensuring.lock().await;
        let (existing, no) = {
            let st = self.state.lock().expect("estado");
            let s = st.sessions.get(key).ok_or("Sesión desconocida.")?;
            (s.agents.get(profile).copied(), s.no)
        };
        if let Some(id) = existing {
            match self.state_of(id).await {
                Some(AgentState::Stopped) | None => {}
                Some(AgentState::Failed) => {
                    let _ = self.handle.stop(id).await;
                }
                Some(_) => return Ok(id),
            }
        }
        if self.registry.get(profile).is_none() {
            return Err(format!(
                "No conozco a «{profile}». Perfiles: {}",
                self.registry.names().collect::<Vec<_>>().join(", ")
            ));
        }
        let spec = AgentSpec {
            name: self.reserve(key, &format!("{profile}.{no}")),
            profile: profile.to_string(),
            can_edit: true,
            budget: self.config.budget.budget(),
        };
        let id = self
            .handle
            .start(spec)
            .await
            .map_err(|e| format!("No se pudo iniciar @{profile}: {e}"))?;
        if let Some(s) = self.state.lock().expect("estado").sessions.get_mut(key) {
            s.agents.insert(profile.to_string(), id);
        }
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn el_principal_sale_de_la_configuracion_o_de_la_preferencia() {
        let inst = v(&["agy", "claude", "opencode"]);
        assert_eq!(pick_lead(&inst, Some("agy")).as_deref(), Some("agy"));
        assert_eq!(pick_lead(&inst, None).as_deref(), Some("claude"));
        // Uno configurado que no está instalado no cuenta.
        assert_eq!(pick_lead(&inst, Some("codex")).as_deref(), Some("claude"));
        assert_eq!(pick_lead(&v(&["mio"]), None).as_deref(), Some("mio"));
        assert_eq!(pick_lead(&[], None), None);
    }

    #[test]
    fn los_comandos_de_wari_tienen_prioridad() {
        let wari = vec![AvailableCommand::new("agy", "de WARI")];
        let agent = vec![
            AvailableCommand::new("usage", "uso"),
            AvailableCommand::new("agy", "del agente"),
        ];
        let m = merge_commands(wari, agent);
        let names: Vec<_> = m.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["agy", "usage"]);
        assert_eq!(m[0].description, "de WARI");
    }

    #[test]
    fn el_selector_va_primero_y_no_se_duplica() {
        let sel = SessionConfigOption::select(
            AGENT_OPTION,
            "Agente",
            AUTO,
            vec![SessionConfigSelectOption::new(AUTO, "Auto")],
        );
        let agent = vec![
            SessionConfigOption::select(
                "model",
                "Model",
                "opus",
                vec![SessionConfigSelectOption::new("opus", "Opus")],
            ),
            SessionConfigOption::select(
                AGENT_OPTION,
                "falso",
                "x",
                Vec::<SessionConfigSelectOption>::new(),
            ),
        ];
        let m = merge_options(sel, agent);
        let ids: Vec<_> = m.iter().map(|o| o.id.0.to_string()).collect();
        assert_eq!(ids, [AGENT_OPTION, "model"]);
        assert_eq!(m[0].name, "Agente");
    }
}
