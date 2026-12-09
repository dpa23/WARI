//! Cara norte: el agente ACP que Zed lanza (`wari acp`). Traduce lo que el
//! usuario escribe en comandos para el supervisor y devuelve a Zed lo que
//! hacen los agentes hijos.

pub mod commands;
pub mod echo;
mod pipeline_run;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, Implementation,
    InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest,
    PromptResponse, RequestPermissionRequest, RequestPermissionResponse, SessionId,
    SessionNotification, SessionUpdate, StopReason, TextContent, ToolCallId,
};
use agent_client_protocol::{Agent, Client, ConnectTo};
use tokio::sync::broadcast::error::RecvError;

use crate::acp_south::{PermissionPolicy, SouthLauncher};
use crate::config::{Config, Permissions};
use crate::orch::{
    AgentId, AgentSpec, AgentState, Handle, LoopLimits, OrchError, Supervisor, SupervisorConfig,
    TurnEnd, TurnEvent, Update,
};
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
    /// Perfil del último `@agente`: recibe los mensajes sin `@`.
    last: Option<String>,
    /// Agente cuyo turno sigue el chat: a él va `session/cancel`.
    active: Option<AgentId>,
    /// Hay un turno de chat en curso (`@agente` o pipeline).
    busy: bool,
    /// Zed canceló el turno en curso, quizá antes de que el agente tuviera id.
    cancelled: bool,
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
    state: Arc<Mutex<State>>,
    conn: Arc<OnceLock<ConnectionTo<Client>>>,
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
        let launcher = Arc::new(SouthLauncher {
            registry: config.registry(),
            guard,
            cwd: root.clone(),
            permissions: policy,
        });
        let handle = Supervisor::spawn(
            SupervisorConfig {
                max_active: config.max_active,
                loops: LoopLimits::default(),
                root: Some(root),
            },
            launcher,
        );
        North {
            handle,
            root: project,
            config: Arc::new(config),
            state,
            conn,
        }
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
                async move |_req: NewSessionRequest, responder, _cx| {
                    let mut st = n_new.state.lock().expect("estado");
                    st.next_session += 1;
                    let no = st.next_session;
                    let id = format!("wari-{no}");
                    st.sessions.insert(
                        id.clone(),
                        Sess {
                            no,
                            ..Sess::default()
                        },
                    );
                    responder.respond(NewSessionResponse::new(id))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |n: CancelNotification, _cx| {
                    let active = {
                        let mut st = n_cancel.state.lock().expect("estado");
                        match st.sessions.get_mut(&*n.session_id.0) {
                            Some(s) if s.busy => {
                                s.cancelled = true;
                                s.active
                            }
                            _ => None,
                        }
                    };
                    if let Some(id) = active {
                        let _ = n_cancel.handle.cancel(id).await;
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
                    let cmd = commands::parse(&prompt_text(&req));
                    // Se marca aquí, en el bucle de despacho: un `session/cancel`
                    // posterior ya encuentra el turno.
                    let turn = cmd.is_turn().then(|| n.begin(&key));
                    let cx2 = cx.clone();
                    cx.spawn(async move {
                        let stop = match turn {
                            Some(Err(msg)) => {
                                send_text(&cx2, &req.session_id, msg.to_string());
                                StopReason::EndTurn
                            }
                            Some(Ok(busy)) => {
                                let stop = n.prompt(&cx2, &req.session_id, &key, cmd).await;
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
        let reg = self.config.registry();
        let installed: Vec<_> = reg.installed().iter().map(|p| p.name.clone()).collect();
        let all: Vec<_> = reg.names().map(String::from).collect();
        format!(
            "Instalados: {}\nConocidos: {}",
            join_or(&installed, "ninguno"),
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
        let reg = self.config.registry();
        let (profile, existing, no) = {
            let mut st = self.state.lock().expect("estado");
            let Some(sess) = st.sessions.get_mut(key) else {
                drop(st);
                send_text(cx, sid, "Sesión desconocida.".into());
                return StopReason::EndTurn;
            };
            let profile = agent
                .or_else(|| sess.last.clone())
                .or_else(|| self.config.default_agent.clone())
                .or_else(|| reg.installed().first().map(|p| p.name.clone()));
            let Some(profile) = profile else {
                drop(st);
                send_text(
                    cx,
                    sid,
                    "No hay agentes instalados. Escribe `/wari agents`.".into(),
                );
                return StopReason::EndTurn;
            };
            if reg.get(&profile).is_some() {
                sess.last = Some(profile.clone());
            }
            (profile.clone(), sess.agents.get(&profile).copied(), sess.no)
        };
        if reg.get(&profile).is_none() {
            let known: Vec<_> = reg.names().map(String::from).collect();
            send_text(
                cx,
                sid,
                format!("No conozco a «{profile}». Perfiles: {}", known.join(", ")),
            );
            return StopReason::EndTurn;
        }
        if text.is_empty() {
            send_text(cx, sid, format!("¿Qué le digo a @{profile}?"));
            return StopReason::EndTurn;
        }
        let mut rx = self.handle.subscribe();
        let mut id = None;
        if let Some(old) = existing {
            match self.handle.prompt(old, text.clone()).await {
                Ok(()) => id = Some(old),
                // Parado o caído: se sustituye por uno nuevo.
                Err(OrchError::State(AgentState::Stopped)) => {}
                Err(OrchError::State(AgentState::Failed)) => {
                    let _ = self.handle.stop(old).await;
                }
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
        let id = match id {
            Some(id) => id,
            None => {
                let spec = AgentSpec {
                    name: self.reserve(key, &format!("{profile}.{no}")),
                    profile: profile.clone(),
                    can_edit: true,
                    budget: self.config.budget.budget(),
                };
                match self.handle.submit(spec, text).await {
                    Ok(id) => id,
                    Err(e) => {
                        send_text(cx, sid, format!("No se pudo iniciar @{profile}: {e}"));
                        return StopReason::EndTurn;
                    }
                }
            }
        };
        if let Some(s) = self.state.lock().expect("estado").sessions.get_mut(key) {
            s.agents.insert(profile.clone(), id);
        }
        if !self.activate(key, id) {
            let _ = self.handle.cancel(id).await;
        }
        let out = self.stream(cx, sid, &mut rx, id, &profile).await;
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

    fn cancelled(&self, key: &str) -> bool {
        self.state
            .lock()
            .expect("estado")
            .sessions
            .get(key)
            .is_some_and(|s| s.cancelled)
    }

    /// Reenvía a Zed lo que hace el agente hasta que termina su turno.
    async fn stream(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &SessionId,
        rx: &mut tokio::sync::broadcast::Receiver<Update>,
        id: AgentId,
        name: &str,
    ) -> Outcome {
        let mut started = false;
        let mut saw_running = false;
        let mut text = String::new();
        let out = |stop, ok, text| Outcome { stop, ok, text };
        loop {
            let u = match rx.recv().await {
                Ok(u) => u,
                Err(RecvError::Lagged(n)) => {
                    // Se perdieron eventos; si entre ellos estaba el final del
                    // turno, no volverá a llegar.
                    send_text(cx, sid, format!("\n\n_(se perdieron {n} eventos)_\n\n"));
                    let state = self
                        .handle
                        .status()
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|s| s.id == id))
                        .map(|s| s.state);
                    match state {
                        Some(AgentState::Running | AgentState::Paused | AgentState::Queued) => {
                            continue;
                        }
                        _ => return out(StopReason::EndTurn, false, text),
                    }
                }
                Err(RecvError::Closed) => return out(StopReason::Cancelled, false, text),
            };
            match u {
                Update::Event { id: i, event } if i == id => match event {
                    TurnEvent::Text(t) => {
                        if !started {
                            started = true;
                            send_text(cx, sid, format!("**@{name}** "));
                        }
                        text.push_str(&t);
                        send_text(cx, sid, t);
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
                    AgentState::Paused => send_text(cx, sid, "\n\n_⏸ pausado_\n\n".into()),
                    AgentState::Running if saw_running => {
                        send_text(cx, sid, "\n\n_▶ reanudado_\n\n".into())
                    }
                    AgentState::Running => saw_running = true,
                    // El motivo ya llegó como aviso.
                    AgentState::Failed => return out(StopReason::EndTurn, false, text),
                    AgentState::Stopped => return out(StopReason::Cancelled, false, text),
                    AgentState::Idle if !saw_running => {
                        return out(StopReason::EndTurn, false, text);
                    }
                    _ => {}
                },
                Update::TurnEnded { id: i, end } if i == id => {
                    return match end {
                        TurnEnd::Completed => out(StopReason::EndTurn, true, text),
                        TurnEnd::Cancelled => out(StopReason::Cancelled, false, text),
                        TurnEnd::Failed(_) => out(StopReason::EndTurn, false, text),
                    };
                }
                _ => {}
            }
        }
    }
}

/// Texto del prompt (los bloques que no son texto se ignoran).
fn prompt_text(req: &PromptRequest) -> String {
    req.prompt
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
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

fn join_or(v: &[String], empty: &str) -> String {
    if v.is_empty() {
        empty.to_string()
    } else {
        v.join(", ")
    }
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
