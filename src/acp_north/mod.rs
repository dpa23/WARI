//! Cara norte: el agente ACP que Zed lanza (`wari acp`). Traduce lo que el
//! usuario escribe en comandos para el supervisor y devuelve a Zed lo que
//! hacen los agentes hijos.

pub mod commands;
pub mod echo;
mod pipeline_run;
mod skills;
mod talk;
mod view;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, EmbeddedResourceResource,
    EnvVariable, Implementation, InitializeRequest, InitializeResponse, McpServer, McpServerStdio,
    NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind, PromptRequest,
    PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SessionConfigOptionValue, SessionId, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, StopReason, TextContent, ToolCall, ToolCallId, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::{Agent, Client, ConnectTo};
use tokio::sync::broadcast::error::RecvError;

use crate::acp_south::harness::Hub;
use crate::acp_south::registry::Registry;
use crate::acp_south::{PermissionPolicy, SessionSetup, SouthLauncher};
use crate::config::{Config, Permissions};
use crate::mcp::server::Server;
use crate::orch::{
    AgentId, AgentState, BoxFuture, Handle, LoopLimits, OrchError, Snapshot, Supervisor,
    SupervisorConfig, TurnEnd, TurnEvent, Update,
};
use talk::{Caller, Sink, Talk};
use view::{AGENT_OPTION, Current};

/// Cuánto debe durar una pausa para preguntar en Zed (si el turno acaba
/// enseguida, no hay nada que decidir).
const PAUSE_ASK_AFTER: std::time::Duration = std::time::Duration::from_millis(400);
/// Cuánto espera un turno cancelado a que caigan sus encargos en vuelo.
const ASK_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);
use commands::Command;

/// Cómo terminó el turno que se siguió en el chat.
struct Outcome {
    stop: StopReason,
    /// El turno se completó (no falló, no se canceló, no se negó).
    ok: bool,
    /// Texto del agente en ese turno.
    text: String,
}

#[derive(Default)]
struct Sess {
    /// Número de la sesión: entra en el nombre de sus agentes.
    no: u32,
    /// Agente de cada perfil en esta sesión (el que atiende `@perfil`).
    agents: HashMap<String, AgentId>,
    /// A quién van los mensajes sin destino (el selector «Agente»).
    current: Current,
    /// Servidores MCP que Zed dio a la sesión: los reciben sus agentes.
    mcp: Vec<McpServer>,
    /// Agente cuyo turno sigue el chat: a él va `session/cancel`.
    active: Option<AgentId>,
    /// Encargos en vuelo (`ask`), por ticket, con su encargado:
    /// `session/cancel` los cancela también.
    asks: HashMap<u64, AgentId>,
    /// Hay un turno de chat en curso (`@agente` o pipeline).
    busy: bool,
    /// Zed canceló el turno en curso, quizá antes de que el agente tuviera id.
    cancelled: bool,
    /// Despierta lo que el turno espera de Zed (un gate) al cancelar.
    cancel: Arc<tokio::sync::Notify>,
    /// Aviso pendiente para el primer mensaje (la sesión es de otra carpeta).
    warn: Option<String>,
}

#[derive(Default)]
struct State {
    next_session: u32,
    sessions: HashMap<String, Sess>,
    /// Sesión de Zed de cada agente, por nombre: a ella van sus permisos. Se
    /// registra antes de lanzarlo, así que su primer permiso ya tiene destino.
    routes: HashMap<String, String>,
    /// Nombres de agente usados en esta ejecución (propiedad y checkpoints
    /// van por nombre: no se reutilizan).
    names: HashSet<String>,
}

/// Turno de chat en curso en una sesión; al soltarse la deja libre.
struct Busy {
    state: Arc<Mutex<State>>,
    key: String,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = st.sessions.get_mut(&self.key) {
            s.busy = false;
            s.cancelled = false;
            s.active = None;
        }
    }
}

/// El agente de WARI hacia Zed.
#[derive(Clone)]
pub struct North {
    handle: Handle,
    root: PathBuf,
    config: Arc<Config>,
    /// Perfiles, calculados una vez (el lanzador usa los mismos).
    registry: Arc<Registry>,
    /// Los perfiles instalados, por nombre.
    installed: Arc<Vec<String>>,
    /// Harness de cada agente lanzado.
    hub: Arc<Hub>,
    /// Serializa la creación de instancias (ver `ensure`).
    ensuring: Arc<tokio::sync::Mutex<()>>,
    state: Arc<Mutex<State>>,
    conn: Arc<OnceLock<ConnectionTo<Client>>>,
    /// Servidor MCP que reciben los hijos (`ask`, `agents`).
    mcp: Arc<OnceLock<Arc<Server<Talk>>>>,
    /// Skills encontradas al arrancar (`/skill:<nombre>`).
    skills: Arc<Vec<skills::Skill>>,
}

impl North {
    /// Crea el supervisor (con la cara sur) para el proyecto `root`.
    /// `guard`: el ejecutable de `wari` para envolver a los hijos (ver
    /// `proc::guard`); `None` los lanza sin guardián.
    pub fn new(root: PathBuf, config: Config, guard: Option<PathBuf>) -> North {
        let state: Arc<Mutex<State>> = Arc::default();
        let conn: Arc<OnceLock<ConnectionTo<Client>>> = Arc::default();
        let policy = match config.permissions {
            Permissions::Allow => PermissionPolicy::AllowOnce,
            Permissions::Deny => PermissionPolicy::Deny,
            Permissions::Forward => {
                let (state, conn) = (state.clone(), conn.clone());
                PermissionPolicy::Forward(Arc::new(move |id, name, req| {
                    let (state, conn) = (state.clone(), conn.clone());
                    Box::pin(forward_permission(state, conn, id, name, req))
                }))
            }
        };
        let project = root.clone();
        let root_for_skills = root.clone();
        let registry = Arc::new(config.registry());
        let installed = Arc::new(
            registry
                .installed()
                .iter()
                .map(|p| p.name.clone())
                // `auto` es una opción del selector y `wari`, sus comandos.
                .filter(|n| {
                    let reserved = n == view::AUTO || n == "wari";
                    if reserved {
                        eprintln!("wari: el perfil «{n}» usa un nombre reservado; se ignora");
                    }
                    !reserved
                })
                .collect::<Vec<_>>(),
        );
        let hub: Arc<Hub> = Arc::default();
        let setup_state = state.clone();
        let mcp: Arc<OnceLock<Arc<Server<Talk>>>> = Arc::default();
        let setup_mcp = mcp.clone();
        // `wari mcp` (el puente) es este mismo ejecutable.
        let exe = std::env::current_exe().ok();
        let lead = view::pick_lead(&installed, config.default_agent.as_deref());
        let lead_text = lead.as_deref().and_then(|l| {
            let agents: Vec<(String, String)> = installed
                .iter()
                .map(|p| {
                    let d = config
                        .agents
                        .get(p)
                        .and_then(|a| a.description.clone())
                        .unwrap_or_else(|| view::describe(p).to_string());
                    (p.clone(), d)
                })
                .collect();
            talk::lead_instructions(l, &agents)
        });
        let launcher = Arc::new(SouthLauncher {
            registry: (*registry).clone(),
            guard,
            cwd: root.clone(),
            permissions: policy,
            hub: hub.clone(),
            setup: Some(Arc::new(move |id, spec| {
                let st = setup_state.lock().unwrap_or_else(|e| e.into_inner());
                let key = st.routes.get(&spec.name).cloned();
                let sess = key.as_ref().and_then(|k| st.sessions.get(k));
                // Los servidores MCP de la sesión de Zed que lanzó al agente.
                let mut mcp_servers = sess.map(|s| s.mcp.clone()).unwrap_or_default();
                // El principal del modo auto sabe que puede repartir.
                let instructions = match sess {
                    Some(s)
                        if matches!(s.current, Current::Auto)
                            && lead.as_deref() == Some(spec.profile.as_str()) =>
                    {
                        lead_text.clone()
                    }
                    _ => None,
                };
                drop(st);
                // Y el de WARI, con un token que dice quién llama.
                if let (Some(server), Some(exe), Some(key)) = (setup_mcp.get(), &exe, key) {
                    // Un servidor de Zed con el mismo nombre taparía al de WARI.
                    mcp_servers.retain(|s| mcp_name(s) != Some("wari"));
                    // El del lanzamiento anterior de este agente ya no sirve.
                    server.revoke(|c| c.id == id);
                    let token = server.register(Caller {
                        id,
                        profile: spec.profile.clone(),
                        key,
                    });
                    mcp_servers.push(McpServer::Stdio(
                        McpServerStdio::new("wari", exe.clone())
                            .args(vec!["mcp".to_string()])
                            .env(vec![
                                EnvVariable::new(crate::mcp::ADDR_ENV, server.addr().to_string()),
                                EnvVariable::new(crate::mcp::TOKEN_ENV, token),
                            ]),
                    ));
                }
                SessionSetup {
                    mcp_servers,
                    instructions,
                }
            })),
        });
        let handle = Supervisor::spawn(
            SupervisorConfig {
                max_active: config.max_active,
                loops: LoopLimits::default(),
                root: Some(root),
                snapshots: config.snapshots,
            },
            launcher,
        );
        let north = North {
            handle,
            root: project,
            config: Arc::new(config),
            registry,
            installed,
            hub,
            ensuring: Arc::default(),
            state,
            conn,
            mcp,
            skills: Arc::new(skills::scan(&skills::dirs(
                std::env::var_os("HOME").map(PathBuf::from).as_deref(),
                &root_for_skills,
            ))),
        };
        match Server::bind(Arc::new(Talk(north.clone()))) {
            Ok(server) => {
                let _ = north.mcp.set(server);
            }
            Err(e) => eprintln!("wari: los agentes no podrán hablarse (servidor MCP): {e}"),
        }
        north
    }

    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Sirve ACP sobre `transport` hasta que el cliente cierra; luego mata a
    /// todos los agentes hijos.
    pub async fn serve(
        &self,
        transport: impl ConnectTo<Agent>,
    ) -> agent_client_protocol::Result<()> {
        let (n_init, n_new, n_cancel, n_prompt) =
            (self.clone(), self.clone(), self.clone(), self.clone());
        let (n_cfg, n_mode) = (self.clone(), self.clone());
        // Lo que cambia en el harness de un agente llega a las sesiones de
        // Zed que lo tienen como actual.
        let watcher = {
            let n = self.clone();
            let mut rx = self.hub.subscribe();
            tokio::spawn(async move {
                loop {
                    let keys = match rx.recv().await {
                        Ok(id) => n.sessions_showing(id),
                        Err(RecvError::Lagged(_)) => {
                            let st = n.state.lock().expect("estado");
                            st.sessions.keys().cloned().collect()
                        }
                        Err(RecvError::Closed) => break,
                    };
                    for k in keys {
                        n.push_view(&k);
                    }
                }
            })
        };
        let r = Agent
            .v1()
            .name("wari")
            .on_receive_request(
                async move |req: InitializeRequest, responder, cx: ConnectionTo<Client>| {
                    let _ = n_init.conn.set(cx);
                    responder.respond(
                        InitializeResponse::new(req.protocol_version.min(ProtocolVersion::V1))
                            .agent_capabilities(AgentCapabilities::new())
                            .agent_info(Implementation::new("wari", env!("CARGO_PKG_VERSION"))),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                    // Un proceso supervisa una carpeta: la de su lanzamiento,
                    // que Zed hace en la raíz del proyecto.
                    let mut notes = Vec::new();
                    if !inside(&req.cwd, &n_new.root) {
                        notes.push(format!(
                            "⚠ Esta sesión es de `{}`, pero WARI supervisa `{}` (la carpeta en la que se lanzó): los agentes trabajan allí.",
                            req.cwd.display(),
                            n_new.root.display()
                        ));
                    }
                    for w in &n_new.config.warnings {
                        notes.push(format!("⚠ {w}"));
                    }
                    let warn = (!notes.is_empty()).then(|| format!("{}\n\n", notes.join("\n")));
                    let id = {
                        let mut st = n_new.state.lock().expect("estado");
                        st.next_session += 1;
                        let no = st.next_session;
                        let id = format!("wari-{no}");
                        st.sessions.insert(
                            id.clone(),
                            Sess {
                                no,
                                warn,
                                mcp: req.mcp_servers.clone(),
                                ..Sess::default()
                            },
                        );
                        id
                    };
                    let r = responder.respond(
                        NewSessionResponse::new(id.clone())
                            .config_options(n_new.options(&id))
                            .modes(n_new.modes(&Current::Auto)),
                    );
                    // Después de la respuesta: Zed ya conoce la sesión.
                    let n = n_new.clone();
                    let _ = cx.spawn(async move {
                        n.show(&id).await;
                        Ok(())
                    });
                    r
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: SetSessionConfigOptionRequest, responder, cx: ConnectionTo<Client>| {
                    let n = n_cfg.clone();
                    let key = req.session_id.0.to_string();
                    if &*req.config_id.0 == AGENT_OPTION {
                        let value = match &req.value {
                            SessionConfigOptionValue::ValueId { value } => value.0.to_string(),
                            _ => {
                                return responder.respond_with_error(
                                    agent_client_protocol::Error::invalid_params()
                                        .data("«Agente» es una lista"),
                                );
                            }
                        };
                        return match n.switch(&key, &value) {
                            Ok(()) => {
                                let r = responder
                                    .respond(SetSessionConfigOptionResponse::new(n.options(&key)));
                                let _ = cx.spawn(async move {
                                    n.show(&key).await;
                                    Ok(())
                                });
                                r
                            }
                            Err(e) => responder.respond_with_error(
                                agent_client_protocol::Error::invalid_params().data(e),
                            ),
                        };
                    }
                    // Una opción del agente actual: se le pasa tal cual.
                    let Some(id) = n.current_instance(&key) else {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params()
                                .data("el agente aún no está listo"),
                        );
                    };
                    cx.spawn(async move {
                        match n.hub.set_config(id, req.config_id, req.value).await {
                            Ok(_) => responder
                                .respond(SetSessionConfigOptionResponse::new(n.options(&key))),
                            Err(e) => responder.respond_with_error(
                                agent_client_protocol::Error::internal_error().data(e),
                            ),
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: SetSessionModeRequest, responder, cx: ConnectionTo<Client>| {
                    // Los modos de WARI son los agentes (clientes sin opciones).
                    let n = n_mode.clone();
                    let key = req.session_id.0.to_string();
                    match n.switch(&key, &req.mode_id.0) {
                        Ok(()) => {
                            let r = responder.respond(SetSessionModeResponse::new());
                            let _ = cx.spawn(async move {
                                n.show(&key).await;
                                Ok(())
                            });
                            r
                        }
                        Err(e) => responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params().data(e),
                        ),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |n: CancelNotification, _cx| {
                    let (active, asks) = {
                        let mut st = n_cancel.state.lock().expect("estado");
                        match st.sessions.get_mut(&*n.session_id.0) {
                            Some(s) if s.busy => {
                                s.cancelled = true;
                                s.cancel.notify_waiters();
                                (s.active, s.asks.values().copied().collect::<Vec<_>>())
                            }
                            _ => (None, Vec::new()),
                        }
                    };
                    // Sin esperar: el bucle de despacho no se detiene si el
                    // supervisor está ocupado, y el orden se conserva. Los
                    // encargados en vuelo caen con el árbol.
                    for id in active.into_iter().chain(asks) {
                        n_cancel.handle.cancel_now(id);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    let _ = n_prompt.conn.set(cx.clone());
                    let n = n_prompt.clone();
                    let key = req.session_id.0.to_string();
                    let cmd = commands::parse(&prompt_text(&req), |name| {
                        n.installed.iter().any(|p| p == name)
                    });
                    // Se marca aquí, en el bucle de despacho: un `session/cancel`
                    // posterior ya encuentra el turno.
                    let turn = cmd.is_turn().then(|| n.begin(&key));
                    let warn = n
                        .state
                        .lock()
                        .expect("estado")
                        .sessions
                        .get_mut(&key)
                        .and_then(|s| s.warn.take());
                    let cx2 = cx.clone();
                    cx.spawn(async move {
                        if let Some(w) = warn {
                            send_text(&cx2, &req.session_id, w);
                        }
                        let stop = match turn {
                            Some(Err(msg)) => {
                                send_text(&cx2, &req.session_id, msg.to_string());
                                StopReason::EndTurn
                            }
                            Some(Ok(busy)) => {
                                let stop = n.prompt(&cx2, &req.session_id, &key, cmd).await;
                                n.drain_asks(&key).await;
                                drop(busy);
                                stop
                            }
                            None => n.prompt(&cx2, &req.session_id, &key, cmd).await,
                        };
                        responder.respond(PromptResponse::new(stop))
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(transport)
            .await;
        watcher.abort();
        self.handle.shutdown().await;
        r
    }

    /// Ocupa la sesión para un turno de chat.
    fn begin(&self, key: &str) -> Result<Busy, &'static str> {
        let mut st = self.state.lock().expect("estado");
        let s = st.sessions.get_mut(key).ok_or("Sesión desconocida.")?;
        if s.busy {
            return Err(
                "Ya hay un turno en curso en esta sesión: espera a que termine o cancélalo.",
            );
        }
        s.busy = true;
        s.cancelled = false;
        Ok(Busy {
            state: self.state.clone(),
            key: key.to_string(),
        })
    }

    async fn prompt(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &SessionId,
        key: &str,
        cmd: Command,
    ) -> StopReason {
        let say = |s: String| send_text(cx, sid, s);
        match cmd {
            Command::Help => say(commands::HELP.to_string()),
            Command::Invalid(m) => say(m),
            Command::Agents => say(self.agents_text()),
            Command::Use(value) => {
                let value = value.unwrap_or_else(|| view::AUTO.to_string());
                match self.switch(key, &value) {
                    Ok(()) => {
                        say(format!("Los mensajes sin destino van ahora a: {value}."));
                        self.show(key).await;
                    }
                    Err(e) => say(e),
                }
            }
            Command::Status => say(self.status_text().await),
            Command::Pause(n) => say(report(self.handle.pause(AgentId(n)).await, "pausado", n)),
            Command::Resume(n) => say(report(self.handle.resume(AgentId(n)).await, "reanudado", n)),
            Command::Stop(n) => say(report(self.handle.stop(AgentId(n)).await, "terminado", n)),
            Command::Diff(n, turn) => say(match self.handle.diff(AgentId(n), turn).await {
                Ok((t, files)) if files.is_empty() => {
                    format!("Agente #{n}, turno {t}: sin cambios.")
                }
                Ok((t, files)) => {
                    let mut out = format!("Agente #{n}, turno {t}:\n");
                    for f in files {
                        out += &format!(
                            "- `{}` {:?} ({} → {} bytes)\n",
                            f.path,
                            f.kind,
                            size(f.prev_size),
                            size(f.current_size)
                        );
                    }
                    out
                }
                Err(e) => format!("Agente #{n}: {e}"),
            }),
            Command::Revert { agent, turn, force } => say(
                match self.handle.revert(AgentId(agent), turn, force).await {
                    Ok((t, files)) => {
                        let mut out = format!("Agente #{agent}, turno {t} revertido:\n");
                        for f in files {
                            out += &format!("- `{}` {:?}\n", f.path, f.action);
                        }
                        out
                    }
                    Err(e) => format!("Agente #{agent}: no se revirtió: {e}"),
                },
            ),
            Command::Pipeline { name, input } => {
                return self.run_pipeline(cx, sid, key, name, input).await;
            }
            Command::Route { agent, text } => return self.route(cx, sid, key, agent, text).await,
        }
        StopReason::EndTurn
    }

    fn agents_text(&self) -> String {
        let all: Vec<_> = self.registry.names().map(String::from).collect();
        let mut out = String::new();
        for p in self.installed.iter() {
            out += &format!("- **{p}**: {}\n", self.description(p));
        }
        format!(
            "Instalados:\n{}\nPrincipal del modo auto: {}\nConocidos: {}",
            if out.is_empty() {
                "ninguno\n".to_string()
            } else {
                out
            },
            self.lead().unwrap_or_else(|| "ninguno".into()),
            all.join(", ")
        )
    }

    async fn status_text(&self) -> String {
        let snaps = match self.handle.status().await {
            Ok(s) => s,
            Err(e) => return e.to_string(),
        };
        if snaps.is_empty() {
            return "Sin agentes todavía. Escribe `@opencode hola`.".into();
        }
        let mut out = String::from(
            "| # | agente | estado | turnos | tokens | activo |\n|---|---|---|---|---|---|\n",
        );
        for s in snaps {
            let b = s.budget;
            out += &format!(
                "| {} | {} | {:?}{} | {}{} | {}{} | {}s{} |\n",
                s.id.0,
                s.name,
                s.state,
                s.note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default(),
                s.usage.turns,
                b.max_turns.map(|m| format!("/{m}")).unwrap_or_default(),
                s.usage.tokens,
                b.max_tokens.map(|m| format!("/{m}")).unwrap_or_default(),
                s.usage.active.as_secs(),
                b.max_active
                    .map(|m| format!("/{}s", m.as_secs()))
                    .unwrap_or_default(),
            );
        }
        out
    }

    async fn route(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &SessionId,
        key: &str,
        agent: Option<String>,
        text: String,
    ) -> StopReason {
        let current = {
            let st = self.state.lock().expect("estado");
            st.sessions.get(key).map(|s| s.current.clone())
        };
        let Some(current) = current else {
            send_text(cx, sid, "Sesión desconocida.".into());
            return StopReason::EndTurn;
        };
        let Some(profile) = agent.or_else(|| self.target(&current)) else {
            send_text(
                cx,
                sid,
                "No hay agentes instalados. Escribe `/wari agents`.".into(),
            );
            return StopReason::EndTurn;
        };
        if text.is_empty() {
            send_text(cx, sid, format!("¿Qué le digo a @{profile}?"));
            return StopReason::EndTurn;
        }
        let text = match skills::expand(&text, &self.skills) {
            Some(Ok(p)) => p,
            Some(Err(e)) => {
                send_text(cx, sid, e);
                return StopReason::EndTurn;
            }
            None => text,
        };
        if self.cancelled(key) {
            // Cancelado antes de lanzar nada.
            return StopReason::Cancelled;
        }
        let mut found = None;
        // Si la instancia murió entre `ensure` y el turno, se sustituye una vez.
        for _ in 0..2 {
            let candidate = match self.ensure(key, &profile).await {
                Ok(i) => i,
                Err(e) => {
                    send_text(cx, sid, e);
                    return StopReason::EndTurn;
                }
            };
            // Después de `ensure`: el reposo inicial de una instancia nueva no
            // es el final de este turno.
            let rx = self.handle.subscribe();
            match self.handle.prompt(candidate, text.clone()).await {
                Ok(()) => {
                    found = Some((candidate, rx));
                    break;
                }
                Err(OrchError::State(AgentState::Stopped | AgentState::Failed)) => continue,
                Err(e) => {
                    send_text(
                        cx,
                        sid,
                        format!("@{profile} no puede recibir otro turno: {e}"),
                    );
                    return StopReason::EndTurn;
                }
            }
        }
        let Some((id, mut rx)) = found else {
            send_text(
                cx,
                sid,
                format!("@{profile} no arranca: mira `/wari status`."),
            );
            return StopReason::EndTurn;
        };
        if !self.activate(key, id) {
            let _ = self.handle.cancel(id).await;
        }
        let out = self
            .stream(cx, sid, &mut rx, id, &profile, &Sink::Chat)
            .await;
        self.deactivate(key);
        if self.cancelled(key) {
            StopReason::Cancelled
        } else {
            out.stop
        }
    }

    /// Reserva un nombre de agente libre (`opencode.1`, `opencode.1-2`, …) y
    /// envía a la sesión `key` los permisos que pida.
    fn reserve(&self, key: &str, base: &str) -> String {
        let base = agent_name(base);
        let base = base.as_str();
        let mut st = self.state.lock().expect("estado");
        let mut name = base.to_string();
        let mut k = 2;
        while st.names.contains(&name) {
            name = format!("{base}-{k}");
            k += 1;
        }
        st.names.insert(name.clone());
        st.routes.insert(name.clone(), key.to_string());
        name
    }

    /// El chat de la sesión sigue a `id`. `false` si Zed ya canceló el turno.
    fn activate(&self, key: &str, id: AgentId) -> bool {
        let mut st = self.state.lock().expect("estado");
        match st.sessions.get_mut(key) {
            Some(s) => {
                s.active = Some(id);
                !s.cancelled
            }
            None => false,
        }
    }

    fn deactivate(&self, key: &str) {
        if let Some(s) = self.state.lock().expect("estado").sessions.get_mut(key) {
            s.active = None;
        }
    }

    /// Aviso de cancelación de la sesión, ya armado: si Zed cancela después
    /// de esta llamada, el futuro termina. `None` si la sesión ya está
    /// cancelada (o no existe).
    fn on_cancel(
        &self,
        key: &str,
    ) -> Option<std::pin::Pin<Box<tokio::sync::futures::OwnedNotified>>> {
        let notify = {
            let st = self.state.lock().expect("estado");
            let s = st.sessions.get(key)?;
            if s.cancelled {
                return None;
            }
            s.cancel.clone()
        };
        let mut fut = Box::pin(notify.notified_owned());
        fut.as_mut().enable();
        // Una cancelación entre la comprobación y `enable` no se pierde.
        if self.cancelled(key) {
            return None;
        }
        Some(fut)
    }

    fn cancelled(&self, key: &str) -> bool {
        self.state
            .lock()
            .expect("estado")
            .sessions
            .get(key)
            .is_some_and(|s| s.cancelled)
    }

    /// Espera, como mucho `ASK_DRAIN`, a que acaben los encargos en vuelo de
    /// la sesión: Zed debe recibir sus tarjetas antes de la respuesta al
    /// turno. Solo quedan tras una cancelación, y caen con ella.
    async fn drain_asks(&self, key: &str) {
        let deadline = tokio::time::Instant::now() + ASK_DRAIN;
        while tokio::time::Instant::now() < deadline {
            let empty = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sessions
                .get(key)
                .is_none_or(|s| s.asks.is_empty());
            if empty {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Reenvía a Zed lo que hace el agente hasta que termina su turno. Si el
    /// agente queda pausado (bucle, choque, `/wari pause`), pregunta en Zed si
    /// reanudarlo o cancelar el turno: mientras el turno sigue abierto el chat
    /// no admite otro mensaje.
    async fn stream(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &SessionId,
        rx: &mut tokio::sync::broadcast::Receiver<Update>,
        id: AgentId,
        name: &str,
        sink: &Sink,
    ) -> Outcome {
        let mut started = false;
        let mut last_card = tokio::time::Instant::now();
        let mut saw_running = false;
        // Se mostró una pausa que aún no terminó.
        let mut paused = false;
        let mut text = String::new();
        let mut ask_at: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        let mut dialog: Option<(String, BoxFuture<'static, Option<bool>>)> = None;
        let mut asked = 0u32;
        let out = |stop, ok, text| Outcome { stop, ok, text };
        let outcome = loop {
            let u = tokio::select! {
                r = rx.recv() => match r {
                    Ok(u) => u,
                    Err(RecvError::Lagged(n)) => {
                        // Se perdieron eventos; si entre ellos estaba el final del
                        // turno, no volverá a llegar.
                        send_text(cx, sid, format!("\n\n_(se perdieron {n} eventos)_\n\n"));
                        let snap = self.snapshot_of(id).await;
                        match snap.as_ref().map(|s| s.state) {
                            // Entre lo perdido pudo estar la pausa: hay que preguntar igual.
                            Some(AgentState::Paused) => {
                                saw_running = true;
                                if !std::mem::replace(&mut paused, true) {
                                    send_text(cx, sid, "\n\n_⏸ pausado_\n\n".into());
                                }
                                if dialog.is_none() && ask_at.is_none() {
                                    ask_at = Some(Box::pin(tokio::time::sleep(PAUSE_ASK_AFTER)));
                                }
                                continue;
                            }
                            // Entre lo perdido pudo estar la reanudación: la pregunta sobra.
                            Some(AgentState::Running) => {
                                saw_running = true;
                                ask_at = None;
                                settle_dialog(cx, sid, &mut dialog, ToolCallStatus::Completed);
                                if std::mem::take(&mut paused) {
                                    send_text(cx, sid, "\n\n_▶ reanudado_\n\n".into());
                                }
                                continue;
                            }
                            Some(AgentState::Queued) => continue,
                            Some(AgentState::Stopped) => break out(StopReason::Cancelled, false, text),
                            // El turno que se seguía terminó entre lo perdido: su
                            // final dice cómo.
                            Some(AgentState::Idle) if saw_running => {
                                break match snap.and_then(|s| s.last_end) {
                                    Some(TurnEnd::Completed) => out(StopReason::EndTurn, true, text),
                                    Some(TurnEnd::Cancelled) => out(StopReason::Cancelled, false, text),
                                    _ => out(StopReason::EndTurn, false, text),
                                };
                            }
                            _ => break out(StopReason::EndTurn, false, text),
                        }
                    }
                    Err(RecvError::Closed) => break out(StopReason::Cancelled, false, text),
                },
                () = maybe(&mut ask_at) => {
                    ask_at = None;
                    if dialog.is_none() && self.state_of(id).await == Some(AgentState::Paused) {
                        asked += 1;
                        dialog = Some(pause_dialog(cx, sid, id, name, asked));
                    }
                    continue;
                }
                choice = maybe_dialog(&mut dialog) => {
                    dialog = None;
                    match choice {
                        Some(true) => {
                            let _ = self.handle.resume(id).await;
                        }
                        Some(false) => {
                            let _ = self.handle.cancel(id).await;
                        }
                        // Sin respuesta (Zed canceló el turno o no admite la
                        // pregunta): nadie podría reanudarlo, el turno se
                        // quedaría colgado.
                        None => {
                            send_text(
                                cx,
                                sid,
                                "\n\n_(sin respuesta a la pausa: se cancela el turno)_\n\n".into(),
                            );
                            let _ = self.handle.cancel(id).await;
                        }
                    }
                    continue;
                }
            };
            match u {
                Update::Event { id: i, event } if i == id => match event {
                    TurnEvent::Text(t) => {
                        text.push_str(&t);
                        match sink {
                            Sink::Chat => {
                                if !started {
                                    started = true;
                                    send_text(cx, sid, format!("**@{name}** "));
                                }
                                send_text(cx, sid, t);
                            }
                            Sink::Card { call, ask } => {
                                if last_card.elapsed() >= talk::CARD_EVERY {
                                    last_card = tokio::time::Instant::now();
                                    talk::card_progress(cx, sid, call, ask, &text);
                                }
                            }
                        }
                    }
                    TurnEvent::Thought(t) => send_chunk(
                        cx,
                        sid,
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(text_block(t))),
                    ),
                    TurnEvent::Display(v) => {
                        if let Ok(u) = serde_json::from_value::<SessionUpdate>(v) {
                            send_chunk(cx, sid, retag(u, id));
                        }
                    }
                    _ => {}
                },
                Update::Notice { id: i, text, .. } if i == id => {
                    send_text(cx, sid, format!("\n\n⚠ {text}\n\n"))
                }
                Update::State { id: i, state } if i == id => match state {
                    AgentState::Paused => {
                        paused = true;
                        send_text(cx, sid, "\n\n_⏸ pausado_\n\n".into());
                        ask_at = Some(Box::pin(tokio::time::sleep(PAUSE_ASK_AFTER)));
                    }
                    AgentState::Running => {
                        // Reanudado por cualquier vía: la pregunta pendiente sobra.
                        saw_running = true;
                        ask_at = None;
                        settle_dialog(cx, sid, &mut dialog, ToolCallStatus::Completed);
                        if std::mem::take(&mut paused) {
                            send_text(cx, sid, "\n\n_▶ reanudado_\n\n".into());
                        }
                    }
                    // El motivo ya llegó como aviso.
                    AgentState::Failed => break out(StopReason::EndTurn, false, text),
                    AgentState::Stopped => break out(StopReason::Cancelled, false, text),
                    AgentState::Idle if !saw_running => {
                        break out(StopReason::EndTurn, false, text);
                    }
                    _ => {}
                },
                Update::TurnEnded { id: i, end } if i == id => {
                    break match end {
                        TurnEnd::Completed => out(StopReason::EndTurn, true, text),
                        TurnEnd::Cancelled => out(StopReason::Cancelled, false, text),
                        TurnEnd::Failed(_) => out(StopReason::EndTurn, false, text),
                    };
                }
                _ => {}
            }
        };
        // Un diálogo que ya no hace falta queda resuelto en el chat.
        settle_dialog(cx, sid, &mut dialog, ToolCallStatus::Failed);
        outcome
    }

    async fn state_of(&self, id: AgentId) -> Option<AgentState> {
        self.snapshot_of(id).await.map(|s| s.state)
    }

    async fn snapshot_of(&self, id: AgentId) -> Option<Snapshot> {
        self.handle
            .status()
            .await
            .ok()?
            .into_iter()
            .find(|s| s.id == id)
    }
}

/// Espera a `f` si existe; si no, nunca.
async fn maybe(f: &mut Option<std::pin::Pin<Box<tokio::time::Sleep>>>) {
    match f {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

async fn maybe_dialog(d: &mut Option<(String, BoxFuture<'static, Option<bool>>)>) -> Option<bool> {
    match d {
        Some((_, f)) => f.await,
        None => std::future::pending().await,
    }
}

/// Pregunta en Zed qué hacer con un agente pausado: `Some(true)` reanudar,
/// `Some(false)` cancelar el turno, `None` sin respuesta (cancelada o con
/// error). Devuelve también el id de la llamada que lo muestra.
fn pause_dialog(
    cx: &ConnectionTo<Client>,
    sid: &SessionId,
    id: AgentId,
    name: &str,
    n: u32,
) -> (String, BoxFuture<'static, Option<bool>>) {
    let call = format!("wari-pausa-{}-{n}", id.0);
    let title = format!("@{name} está pausado: ¿reanudarlo?");
    send_chunk(
        cx,
        sid,
        SessionUpdate::ToolCall(
            ToolCall::new(call.clone(), title.clone())
                .kind(ToolKind::Think)
                .status(ToolCallStatus::Pending),
        ),
    );
    let req = RequestPermissionRequest::new(
        sid.clone(),
        ToolCallUpdate::new(call.clone(), ToolCallUpdateFields::new().title(title)),
        vec![
            PermissionOption::new("reanudar", "Reanudar", PermissionOptionKind::AllowOnce),
            PermissionOption::new(
                "cancelar",
                "Cancelar el turno",
                PermissionOptionKind::RejectOnce,
            ),
        ],
    );
    let (cx, sid, call2) = (cx.clone(), sid.clone(), call.clone());
    let fut = Box::pin(async move {
        let choice = match cx.send_request(req).block_task().await.map(|r| r.outcome) {
            Ok(RequestPermissionOutcome::Selected(s)) => Some(&*s.option_id.0 == "reanudar"),
            _ => None,
        };
        let status = if choice == Some(true) {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::Failed
        };
        send_chunk(
            &cx,
            &sid,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call2,
                ToolCallUpdateFields::new().status(status),
            )),
        );
        choice
    });
    (call, fut)
}

/// Marca como resuelto un diálogo de pausa pendiente y lo descarta: una
/// respuesta tardía ya no hace nada.
fn settle_dialog(
    cx: &ConnectionTo<Client>,
    sid: &SessionId,
    dialog: &mut Option<(String, BoxFuture<'static, Option<bool>>)>,
    status: ToolCallStatus,
) {
    if let Some((call, _)) = dialog.take() {
        send_chunk(
            cx,
            sid,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call,
                ToolCallUpdateFields::new().status(status),
            )),
        );
    }
}

/// Texto del prompt. Las menciones de Zed (`@archivo`) llegan como enlaces
/// o recursos: pasan como enlace (o con su texto) para que el agente los lea;
/// imágenes y audio se omiten.
fn prompt_text(req: &PromptRequest) -> String {
    // (es texto del autor, su forma en el mensaje)
    let mut parts: Vec<(bool, String)> = req
        .prompt
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some((true, t.text.clone())),
            ContentBlock::ResourceLink(l) => Some((false, format!("[{}]({})", l.name, l.uri))),
            ContentBlock::Resource(r) => match &r.resource {
                EmbeddedResourceResource::TextResourceContents(t) => {
                    let f = fence(&t.text);
                    Some((false, format!("\n[{}]\n{f}\n{}\n{f}\n", t.uri, t.text)))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    // Zed manda las menciones en el orden del mensaje. Si el autor adjuntó
    // algo antes de un comando (`/agy …`, `@agy …`), el comando va delante
    // para que se reconozca, y los adjuntos detrás.
    if let Some(i) = parts.iter().position(|(text, _)| *text) {
        let t = parts[i].1.trim_start();
        if i > 0 && (t.starts_with('/') || t.starts_with('@')) {
            let cmd = parts.remove(i);
            parts.insert(0, (true, cmd.1.trim_start().to_string()));
        }
    }
    let mut out = String::new();
    for (_, p) in parts {
        if !out.is_empty()
            && !out.ends_with(char::is_whitespace)
            && !p.starts_with(char::is_whitespace)
        {
            out.push(' ');
        }
        out.push_str(&p);
    }
    out
}

fn mcp_name(s: &McpServer) -> Option<&str> {
    match s {
        McpServer::Stdio(s) => Some(&s.name),
        McpServer::Http(s) => Some(&s.name),
        McpServer::Sse(s) => Some(&s.name),
        _ => None,
    }
}

/// Valla de bloque de código para `text`: más larga que cualquier racha de
/// comillas invertidas que contenga, para que no lo cierre antes de tiempo.
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

/// Id de llamada a herramienta único en la sesión de Zed: dos hijos pueden
/// usar los mismos.
fn tag(id: AgentId, call: &ToolCallId) -> ToolCallId {
    ToolCallId::from(format!("a{}-{}", id.0, call.0))
}

fn retag(u: SessionUpdate, id: AgentId) -> SessionUpdate {
    match u {
        SessionUpdate::ToolCall(mut tc) => {
            tc.tool_call_id = tag(id, &tc.tool_call_id);
            SessionUpdate::ToolCall(tc)
        }
        SessionUpdate::ToolCallUpdate(mut t) => {
            t.tool_call_id = tag(id, &t.tool_call_id);
            SessionUpdate::ToolCallUpdate(t)
        }
        other => other,
    }
}

fn size(s: Option<u64>) -> String {
    s.map_or_else(|| "—".to_string(), |b| b.to_string())
}

fn report(r: Result<(), OrchError>, ok: &str, n: u32) -> String {
    match r {
        Ok(()) => format!("Agente #{n} {ok}."),
        Err(e) => format!("Agente #{n}: {e}"),
    }
}

fn text_block(s: String) -> ContentBlock {
    ContentBlock::Text(TextContent::new(s))
}

fn send_chunk(cx: &ConnectionTo<Client>, sid: &SessionId, u: SessionUpdate) {
    let _ = cx.send_notification(SessionNotification::new(sid.clone(), u));
}

fn send_text(cx: &ConnectionTo<Client>, sid: &SessionId, s: String) {
    send_chunk(
        cx,
        sid,
        SessionUpdate::AgentMessageChunk(ContentChunk::new(text_block(s))),
    );
}

/// Pasa a Zed el permiso que pide un agente hijo, en la sesión de Zed que lo
/// lanzó.
async fn forward_permission(
    state: Arc<Mutex<State>>,
    conn: Arc<OnceLock<ConnectionTo<Client>>>,
    id: AgentId,
    name: String,
    mut req: RequestPermissionRequest,
) -> RequestPermissionResponse {
    use agent_client_protocol::v1::schema::RequestPermissionOutcome;
    let cancelled = || RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled);
    let Some(session) = state.lock().expect("estado").routes.get(&name).cloned() else {
        return cancelled();
    };
    let Some(conn) = conn.get() else {
        return cancelled();
    };
    req.session_id = session.into();
    req.tool_call.tool_call_id = tag(id, &req.tool_call.tool_call_id);
    match conn.send_request(req).block_task().await {
        Ok(r) => r,
        Err(_) => cancelled(),
    }
}

/// Nombre de agente válido para propiedad y checkpoints: ASCII
/// `[A-Za-z0-9._-]` (lo demás pasa a `_`) y como mucho 80 bytes, con sitio
/// para un sufijo de desempate.
fn agent_name(base: &str) -> String {
    base.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect()
}

/// ¿Está `path` dentro de `root` (o es `root`)? Compara rutas canónicas si
/// existen.
fn inside(path: &std::path::Path, root: &std::path::Path) -> bool {
    let canon = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    canon(path).starts_with(canon(root))
}

/// `wari acp` por stdio en el directorio actual.
pub async fn run_stdio() -> agent_client_protocol::Result<()> {
    let root = std::env::current_dir()
        .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
    let config = Config::load(&root)
        .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
    let guard = if cfg!(unix) {
        std::env::current_exe().ok()
    } else {
        None
    };
    let north = North::new(root, config, guard);
    let handle = north.handle().clone();
    let serve = north.serve(agent_client_protocol::Stdio::new());
    tokio::pin!(serve);
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let io =
            |e: std::io::Error| agent_client_protocol::Error::internal_error().data(e.to_string());
        let mut term = signal(SignalKind::terminate()).map_err(io)?;
        let mut hup = signal(SignalKind::hangup()).map_err(io)?;
        tokio::select! {
            r = &mut serve => r,
            _ = term.recv() => { handle.shutdown().await; Ok(()) }
            _ = hup.recv() => { handle.shutdown().await; Ok(()) }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = handle;
        serve.await
    }
}

#[cfg(test)]
mod tests {
    use super::{ContentBlock, PromptRequest, SessionId, TextContent, fence, prompt_text};
    use agent_client_protocol::v1::schema::ResourceLink;

    fn prompt(blocks: Vec<ContentBlock>) -> String {
        prompt_text(&PromptRequest::new(SessionId::from("s"), blocks))
    }

    #[test]
    fn un_adjunto_antes_del_comando_va_detras() {
        let link = || ContentBlock::ResourceLink(ResourceLink::new("a.rs", "file:///p/a.rs"));
        let text = |t: &str| ContentBlock::Text(TextContent::new(t.to_string()));
        assert_eq!(
            prompt(vec![link(), text(" /agy explica")]),
            "/agy explica [a.rs](file:///p/a.rs)"
        );
        assert_eq!(
            prompt(vec![link(), text("@agy mira")]),
            "@agy mira [a.rs](file:///p/a.rs)"
        );
        // Sin comando, el orden del mensaje se respeta; los bloques no se pegan.
        assert_eq!(
            prompt(vec![link(), text("explica"), link()]),
            "[a.rs](file:///p/a.rs) explica [a.rs](file:///p/a.rs)"
        );
        assert_eq!(
            prompt(vec![text("mira "), link()]),
            "mira [a.rs](file:///p/a.rs)"
        );
    }

    #[test]
    fn la_valla_de_un_adjunto_es_mas_larga_que_sus_comillas() {
        assert_eq!(fence("sin comillas"), "```");
        assert_eq!(fence("`a` y ``b``"), "```");
        assert_eq!(fence("```rust\nfn x() {}\n```"), "````");
        assert_eq!(fence("`````"), "``````");
    }

    use super::agent_name;

    #[test]
    fn los_nombres_de_agente_valen_para_los_checkpoints() {
        assert_eq!(agent_name("revisor-código.1"), "revisor-c_digo.1");
        assert_eq!(agent_name("mi/agente.2"), "mi_agente.2");
        let largo = agent_name(&format!("{}.1", "x".repeat(200)));
        assert_eq!(largo.len(), 80);
    }
}
