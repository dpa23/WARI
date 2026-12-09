//! Cara norte: el agente ACP que Zed lanza (`wari acp`). Traduce lo que el
//! usuario escribe en comandos para el supervisor y devuelve a Zed lo que
//! hacen los agentes hijos.

pub mod commands;
pub mod echo;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, InitializeRequest,
    InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
    RequestPermissionRequest, RequestPermissionResponse, SessionNotification, SessionUpdate,
    StopReason, TextContent,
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

#[derive(Default)]
struct Sess {
    agents: HashMap<String, AgentId>,
    last: Option<String>,
    active: Option<AgentId>,
}

#[derive(Default)]
struct State {
    next_session: u32,
    sessions: HashMap<String, (u32, Sess)>,
    /// Sesión norte que habla con cada agente: a ella van sus permisos.
    routes: HashMap<AgentId, String>,
}

/// El agente de WARI hacia Zed.
#[derive(Clone)]
pub struct North {
    handle: Handle,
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
                PermissionPolicy::Forward(Arc::new(move |id, req| {
                    let (state, conn) = (state.clone(), conn.clone());
                    Box::pin(forward_permission(state, conn, id, req))
                }))
            }
        };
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
                            .agent_capabilities(AgentCapabilities::new()),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest, responder, _cx| {
                    let mut st = n_new.state.lock().expect("estado");
                    st.next_session += 1;
                    let n = st.next_session;
                    let id = format!("wari-{n}");
                    st.sessions.insert(id.clone(), (n, Sess::default()));
                    responder.respond(NewSessionResponse::new(id))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |n: CancelNotification, _cx| {
                    let active = n_cancel
                        .state
                        .lock()
                        .expect("estado")
                        .sessions
                        .get(&*n.session_id.0)
                        .and_then(|(_, s)| s.active);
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
                    let cx2 = cx.clone();
                    cx.spawn(async move {
                        let stop = n.prompt(&cx2, req).await;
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

    async fn prompt(&self, cx: &ConnectionTo<Client>, req: PromptRequest) -> StopReason {
        let sid = req.session_id.clone();
        let key = sid.0.to_string();
        let input: String = req
            .prompt
            .iter()
            .filter_map(|b| {
                if let ContentBlock::Text(t) = b {
                    Some(t.text.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let say = |s: String| send_text(cx, &sid, s);
        match commands::parse(&input) {
            Command::Help => say(commands::HELP.to_string()),
            Command::Invalid(m) => say(m),
            Command::Agents => say(self.agents_text()),
            Command::Status => say(self.status_text().await),
            Command::Pause(n) => say(report(self.handle.pause(AgentId(n)).await, "pausado", n)),
            Command::Resume(n) => say(report(self.handle.resume(AgentId(n)).await, "reanudado", n)),
            Command::Stop(n) => say(report(self.handle.stop(AgentId(n)).await, "terminado", n)),
            Command::Route { agent, text } => return self.route(cx, &sid, &key, agent, text).await,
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
        sid: &agent_client_protocol::v1::schema::SessionId,
        key: &str,
        agent: Option<String>,
        text: String,
    ) -> StopReason {
        let reg = self.config.registry();
        let (name, existing, session_no) = {
            let mut st = self.state.lock().expect("estado");
            let Some((no, sess)) = st.sessions.get_mut(key) else {
                drop(st);
                send_text(cx, sid, "sesión desconocida".into());
                return StopReason::EndTurn;
            };
            let name = agent
                .or_else(|| sess.last.clone())
                .or_else(|| self.config.default_agent.clone())
                .or_else(|| reg.installed().first().map(|p| p.name.clone()));
            let Some(name) = name else {
                drop(st);
                send_text(
                    cx,
                    sid,
                    "No hay agentes instalados. Escribe `/wari agents`.".into(),
                );
                return StopReason::EndTurn;
            };
            sess.last = Some(name.clone());
            (name.clone(), sess.agents.get(&name).copied(), *no)
        };
        if reg.get(&name).is_none() {
            let known: Vec<_> = reg.names().map(String::from).collect();
            send_text(
                cx,
                sid,
                format!("No conozco a «{name}». Perfiles: {}", known.join(", ")),
            );
            return StopReason::EndTurn;
        }
        if text.is_empty() {
            send_text(cx, sid, format!("¿Qué le digo a @{name}?"));
            return StopReason::EndTurn;
        }
        let mut rx = self.handle.subscribe();
        let id = match existing {
            Some(id) => match self.handle.prompt(id, text).await {
                Ok(()) => id,
                Err(e) => {
                    send_text(cx, sid, format!("@{name} no puede recibir otro turno: {e}"));
                    return StopReason::EndTurn;
                }
            },
            None => {
                let spec = AgentSpec {
                    name: format!("{name}.{session_no}"),
                    profile: name.clone(),
                    can_edit: true,
                    budget: self.config.budget.budget(),
                };
                match self.handle.submit(spec, text).await {
                    Ok(id) => id,
                    Err(e) => {
                        send_text(cx, sid, format!("no se pudo iniciar @{name}: {e}"));
                        return StopReason::EndTurn;
                    }
                }
            }
        };
        {
            let mut st = self.state.lock().expect("estado");
            st.routes.insert(id, key.to_string());
            if let Some((_, s)) = st.sessions.get_mut(key) {
                s.agents.insert(name.clone(), id);
                s.active = Some(id);
            }
        }
        let stop = self.stream(cx, sid, &mut rx, id, &name).await;
        if let Some((_, s)) = self.state.lock().expect("estado").sessions.get_mut(key) {
            s.active = None;
        }
        stop
    }

    /// Reenvía a Zed lo que hace el agente hasta que termina su turno.
    async fn stream(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &agent_client_protocol::v1::schema::SessionId,
        rx: &mut tokio::sync::broadcast::Receiver<Update>,
        id: AgentId,
        name: &str,
    ) -> StopReason {
        let mut started = false;
        let mut saw_running = false;
        loop {
            let u = match rx.recv().await {
                Ok(u) => u,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return StopReason::Cancelled,
            };
            match u {
                Update::Event {
                    id: i,
                    event: TurnEvent::Text(t),
                } if i == id => {
                    if !started {
                        started = true;
                        send_text(cx, sid, format!("**@{name}** "));
                    }
                    send_text(cx, sid, t);
                }
                Update::Event {
                    id: i,
                    event: TurnEvent::Thought(t),
                } if i == id => {
                    send_chunk(
                        cx,
                        sid,
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(text_block(t))),
                    );
                }
                Update::Notice { id: i, text, .. } if i == id => {
                    send_text(cx, sid, format!("\n\n⚠ {text}\n\n"))
                }
                Update::State { id: i, state } if i == id => match state {
                    AgentState::Paused => send_text(cx, sid, "\n\n_⏸ pausado_\n\n".into()),
                    AgentState::Running if saw_running => {
                        send_text(cx, sid, "\n\n_▶ reanudado_\n\n".into())
                    }
                    AgentState::Running => saw_running = true,
                    AgentState::Failed | AgentState::Stopped => return StopReason::Cancelled,
                    AgentState::Idle if !saw_running => return StopReason::EndTurn,
                    _ => {}
                },
                Update::TurnEnded { id: i, end } if i == id => {
                    return match end {
                        TurnEnd::Completed => StopReason::EndTurn,
                        TurnEnd::Cancelled => StopReason::Cancelled,
                        TurnEnd::Failed(e) => {
                            send_text(cx, sid, format!("\n\n⚠ {e}\n"));
                            StopReason::EndTurn
                        }
                    };
                }
                _ => {}
            }
        }
    }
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

fn send_chunk(
    cx: &ConnectionTo<Client>,
    sid: &agent_client_protocol::v1::schema::SessionId,
    u: SessionUpdate,
) {
    let _ = cx.send_notification(SessionNotification::new(sid.clone(), u));
}

fn send_text(
    cx: &ConnectionTo<Client>,
    sid: &agent_client_protocol::v1::schema::SessionId,
    s: String,
) {
    send_chunk(
        cx,
        sid,
        SessionUpdate::AgentMessageChunk(ContentChunk::new(text_block(s))),
    );
}

/// Pasa a Zed el permiso que pide un agente hijo, con la sesión de Zed correcta.
async fn forward_permission(
    state: Arc<Mutex<State>>,
    conn: Arc<OnceLock<ConnectionTo<Client>>>,
    id: AgentId,
    mut req: RequestPermissionRequest,
) -> RequestPermissionResponse {
    use agent_client_protocol::v1::schema::RequestPermissionOutcome;
    let cancelled = || RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled);
    let Some(session) = state.lock().expect("estado").routes.get(&id).cloned() else {
        return cancelled();
    };
    let Some(conn) = conn.get() else {
        return cancelled();
    };
    req.session_id = session.into();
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
