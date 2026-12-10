//! Cara sur: cliente ACP hacia un agente hijo lanzado con `proc`.
//!
//! Una tarea por hijo posee la conexión (`Client` del SDK sobre los pipes del
//! proceso). El [`AcpDriver`] solo guarda un canal de órdenes y el `Process`
//! para las señales, así que es `Send + Sync + 'static` y el supervisor lo
//! maneja sin conocer ACP.

pub mod broker;
pub mod harness;
pub mod registry;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, InitializeRequest, McpCapabilities, McpServer,
    NewSessionRequest, PromptRequest, ReadTextFileRequest, ReadTextFileResponse,
    RequestPermissionRequest, SessionId, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason, SystemPrompt,
    SystemPromptMode, TextContent, WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::{Agent, ByteStreams, Client};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::orch::{AgentId, AgentSpec, BoxFuture, Driver, Gate, Launcher, TurnEnd, TurnEvent};
use crate::proc::Process;
pub use broker::PermissionPolicy;
use harness::{Control, Hub, Seat};
use registry::Registry;

pub(crate) enum Order {
    Prompt {
        text: String,
        events: mpsc::UnboundedSender<TurnEvent>,
        done: oneshot::Sender<TurnEnd>,
    },
    Cancel,
    Control(Control),
}

/// Lo que recibe la sesión de un hijo al abrirse.
#[derive(Debug, Clone, Default)]
pub struct SessionSetup {
    /// Servidores MCP para el agente. Los `http`/`sse` se quitan si no los
    /// admite.
    pub mcp_servers: Vec<McpServer>,
    /// Instrucciones que se añaden a las del agente: como prompt de sistema
    /// si lo admite (`sessionCapabilities.systemPrompt`); si no, delante de
    /// su primer mensaje que no sea un comando `/`.
    pub instructions: Option<String>,
}

/// Decide la [`SessionSetup`] de cada agente al lanzarlo.
pub type SetupHook = Arc<dyn Fn(AgentId, &AgentSpec) -> SessionSetup + Send + Sync>;

/// Agente hijo ACP controlado por el supervisor.
pub struct AcpDriver {
    process: Arc<Process>,
    orders: mpsc::UnboundedSender<Order>,
}

impl Driver for AcpDriver {
    fn prompt(
        &self,
        text: String,
        events: mpsc::UnboundedSender<TurnEvent>,
    ) -> BoxFuture<'static, TurnEnd> {
        // La orden sale ya (ver `Driver::prompt`); el futuro solo espera.
        let (done, rx) = oneshot::channel();
        let sent = self
            .orders
            .send(Order::Prompt { text, events, done })
            .is_ok();
        let process = self.process.clone();
        Box::pin(async move {
            if !sent {
                return TurnEnd::Failed(gone_reason(&process));
            }
            rx.await
                .unwrap_or_else(|_| TurnEnd::Failed(gone_reason(&process)))
        })
    }

    fn pause(&self) -> Result<(), String> {
        self.process.pause().map_err(|e| e.to_string())
    }

    fn resume(&self) -> Result<(), String> {
        self.process.resume().map_err(|e| e.to_string())
    }

    fn cancel(&self) {
        let _ = self.orders.send(Order::Cancel);
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.process.kill().await })
    }
}

/// Motivo de un turno fallido porque el hijo terminó: la cola de su stderr.
fn gone_reason(process: &Process) -> String {
    let tail = process.stderr_tail();
    let tail = tail.trim();
    if tail.is_empty() {
        "el agente terminó".to_string()
    } else {
        format!("el agente terminó: {}", last_lines(tail, 5))
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join(" | ")
}

/// Tiempo máximo para que un hijo complete `initialize` y `session/new`.
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(90);

/// Lanza agentes hijos según el registro de perfiles.
pub struct SouthLauncher {
    pub registry: Registry,
    /// Ejecutable de WARI para envolver a cada hijo en `__guard` (ver
    /// `proc::guard`). `None` lanza el agente directamente.
    pub guard: Option<PathBuf>,
    pub cwd: PathBuf,
    pub permissions: PermissionPolicy,
    /// Harness de cada agente lanzado (comandos, opciones, modos).
    pub hub: Arc<Hub>,
    /// Servidores MCP e instrucciones de cada agente; `None`, ninguno.
    pub setup: Option<SetupHook>,
}

impl Launcher for SouthLauncher {
    fn launch(
        &self,
        id: AgentId,
        spec: &AgentSpec,
        gate: Gate,
    ) -> BoxFuture<'static, Result<Arc<dyn Driver>, String>> {
        let profile = self.registry.get(&spec.profile).cloned();
        let cwd = self.cwd.clone();
        let permissions = self.permissions.clone();
        let guard = self.guard.clone();
        let hub = self.hub.clone();
        let setup = self.setup.as_ref().map(|f| f(id, spec)).unwrap_or_default();
        let profile_name = spec.profile.clone();
        let name = spec.name.clone();
        Box::pin(async move {
            let profile = profile.ok_or_else(|| format!("perfil desconocido: {profile_name}"))?;
            let mut pspec = profile.spec(Some(cwd.clone()));
            if let Some(g) = &guard {
                pspec.args.insert(
                    0,
                    std::mem::replace(&mut pspec.program, g.display().to_string()),
                );
                pspec.args.insert(0, "__guard".to_string());
            }
            let mut process =
                Process::spawn(pspec).map_err(|e| format!("{}: {e}", profile.program))?;
            let stdin = process.take_stdin().ok_or("sin stdin")?;
            let stdout = process.take_stdout().ok_or("sin stdout")?;
            let process = Arc::new(process);
            let (orders, rx) = mpsc::unbounded_channel();
            let (ready_tx, ready_rx) = oneshot::channel();
            let pipes = Pipes { stdin, stdout };
            let ctx = SessionCtx {
                id,
                name,
                cwd,
                gate,
                permissions,
                seat: Arc::new(hub.seat(id)),
                setup,
                orders: orders.clone(),
            };
            tokio::spawn(run_session(ctx, pipes, rx, ready_tx));
            // Si este futuro se suelta (el supervisor abortó el lanzamiento),
            // `process` se suelta con él y su `Drop` mata al grupo.
            let ready = match tokio::time::timeout(LAUNCH_TIMEOUT, ready_rx).await {
                Ok(r) => r,
                Err(_) => {
                    let tail = process.stderr_tail();
                    process.kill().await;
                    return Err(format!(
                        "{} no completó el arranque ACP en {} s{}",
                        profile.program,
                        LAUNCH_TIMEOUT.as_secs(),
                        if tail.trim().is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", last_lines(tail.trim(), 3))
                        }
                    ));
                }
            };
            match ready {
                Ok(Ok(())) => Ok(Arc::new(AcpDriver { process, orders }) as Arc<dyn Driver>),
                Ok(Err(e)) => {
                    let tail = process.stderr_tail();
                    process.kill().await;
                    Err(format!(
                        "{e}{}",
                        if tail.trim().is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", last_lines(tail.trim(), 3))
                        }
                    ))
                }
                Err(_) => {
                    let tail = process.stderr_tail();
                    process.kill().await;
                    Err(format!(
                        "el agente terminó al iniciar: {}",
                        last_lines(tail.trim(), 3)
                    ))
                }
            }
        })
    }
}

/// Canal por el que las notificaciones de sesión llegan al turno en curso.
type TurnSlot = Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<TurnEvent>>>>;

/// Pipes del hijo que hacen de transporte ACP.
struct Pipes {
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
}

/// Lo que la sesión necesita saber del agente y de su supervisor.
struct SessionCtx {
    id: AgentId,
    name: String,
    cwd: PathBuf,
    gate: Gate,
    permissions: PermissionPolicy,
    /// Su entrada en el hub; se borra al terminar la sesión.
    seat: Arc<Seat>,
    setup: SessionSetup,
    /// Para que el hub le haga llegar peticiones de la cara norte.
    orders: mpsc::UnboundedSender<Order>,
}

/// Los servidores MCP que el agente admite (stdio siempre).
fn usable_mcp(servers: Vec<McpServer>, caps: &McpCapabilities) -> Vec<McpServer> {
    servers
        .into_iter()
        .filter(|s| match s {
            McpServer::Stdio(_) => true,
            McpServer::Http(_) => caps.http,
            McpServer::Sse(_) => caps.sse,
            _ => false,
        })
        .collect()
}

/// Lleva al harness lo que el agente anuncia fuera de los turnos.
fn note_harness(seat: &Seat, u: &SessionUpdate) {
    match u {
        SessionUpdate::AvailableCommandsUpdate(c) => {
            seat.update(|h| h.commands = c.available_commands.clone());
        }
        SessionUpdate::ConfigOptionUpdate(c) => {
            seat.update(|h| h.config = c.config_options.clone());
        }
        SessionUpdate::CurrentModeUpdate(m) => seat.update(|h| {
            if let Some(modes) = h.modes.as_mut() {
                modes.current_mode_id = m.current_mode_id.clone();
            }
        }),
        _ => {}
    }
}

/// Atiende una petición de la cara norte sin detener la sesión.
fn control(cx: &ConnectionTo<Agent>, sid: &SessionId, seat: &Arc<Seat>, c: Control) {
    let (cx2, sid, seat) = (cx.clone(), sid.clone(), seat.clone());
    let _ = cx.spawn(async move {
        match c {
            Control::SetConfig {
                id: opt,
                value,
                reply,
            } => {
                let r = cx2
                    .send_request(SetSessionConfigOptionRequest::new(sid, opt, value))
                    .block_task()
                    .await
                    .map(|resp| {
                        seat.update(|h| h.config = resp.config_options.clone());
                        resp.config_options
                    })
                    .map_err(|e| e.to_string());
                let _ = reply.send(r);
            }
            Control::SetMode { mode, reply } => {
                let r = cx2
                    .send_request(SetSessionModeRequest::new(sid, mode.clone()))
                    .block_task()
                    .await;
                if r.is_ok() {
                    seat.update(|h| {
                        if let Some(m) = h.modes.as_mut() {
                            m.current_mode_id = mode;
                        }
                    });
                }
                let _ = reply.send(r.map(|_| ()).map_err(|e| e.to_string()));
            }
        }
        Ok(())
    });
}

async fn run_session(
    ctx: SessionCtx,
    pipes: Pipes,
    mut orders: mpsc::UnboundedReceiver<Order>,
    ready: oneshot::Sender<Result<(), String>>,
) {
    let SessionCtx {
        id,
        name,
        cwd,
        gate,
        permissions,
        seat,
        setup,
        orders: orders_tx,
    } = ctx;
    let Pipes { stdin, stdout } = pipes;
    let slot: TurnSlot = Arc::default();
    let meter = Arc::new(broker::TokenMeter::default());
    let (slot_n, meter_n, seat_n) = (slot.clone(), meter.clone(), seat.clone());
    let write_gate = gate.clone();
    let root = cwd.clone();
    let read_root = cwd.clone();
    let mut ready = Some(ready);

    let result = Client
        .v1()
        .name("wari-south")
        .on_receive_notification(
            async move |n: SessionNotification, _cx| {
                note_harness(&seat_n, &n.update);
                if let Some(tx) = slot_n.lock().expect("slot").as_ref() {
                    for ev in broker::events_from_update(&n.update, &meter_n) {
                        let _ = tx.send(ev);
                    }
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: RequestPermissionRequest, responder, cx| {
                // Fuera del bucle de despacho: la respuesta puede tardar (Zed
                // espera al usuario) y mientras tanto el hijo sigue hablando.
                let (permissions, name) = (permissions.clone(), name.clone());
                cx.spawn(async move { responder.respond(permissions.decide(id, &name, &req).await) })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: ReadTextFileRequest, responder, cx| {
                let root = read_root.clone();
                cx.spawn(async move {
                    let r = tokio::task::spawn_blocking(move || broker::read_text_file(&root, &req))
                        .await
                        .unwrap_or_else(|e| Err(broker::internal(e.to_string())));
                    match r {
                        Ok(content) => responder.respond(ReadTextFileResponse::new(content)),
                        Err(e) => responder.respond_with_error(e),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: WriteTextFileRequest, responder, cx| {
                let (gate, root) = (write_gate.clone(), root.clone());
                cx.spawn(async move {
                    match broker::write_text_file(&gate, &root, &req).await {
                        Ok(()) => responder.respond(WriteTextFileResponse::new()),
                        Err(e) => responder.respond_with_error(e),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            ByteStreams::new(stdin.compat_write(), stdout.compat()),
            async |cx| {
                let init = cx
                    .send_request(
                        InitializeRequest::new(ProtocolVersion::V1)
                            .client_capabilities(broker::client_capabilities()),
                    )
                    .block_task()
                    .await?;
                let caps = init.agent_capabilities;
                let SessionSetup {
                    mcp_servers,
                    instructions,
                } = setup;
                let mut req = NewSessionRequest::new(cwd.clone())
                    .mcp_servers(usable_mcp(mcp_servers, &caps.mcp_capabilities));
                // Sin prompt de sistema, las instrucciones van delante del
                // primer mensaje normal.
                let mut preamble = None;
                if let Some(text) = instructions {
                    if caps.session_capabilities.system_prompt.is_some() {
                        req = req.system_prompt(
                            SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(text))])
                                .mode(SystemPromptMode::Append),
                        );
                    } else {
                        preamble = Some(text);
                    }
                }
                seat.update(|h| h.caps = Some(caps));
                let session = cx.send_request(req).block_task().await?;
                seat.update(|h| {
                    h.modes = session.modes.clone();
                    h.config = session.config_options.clone().unwrap_or_default();
                });
                seat.attach(orders_tx.clone());
                if let Some(r) = ready.take() {
                    let _ = r.send(Ok(()));
                }
                let session_id = session.session_id;
                while let Some(order) = orders.recv().await {
                    match order {
                        Order::Cancel => {
                            let _ = cx.send_notification(CancelNotification::new(session_id.clone()));
                        }
                        Order::Control(c) => control(&cx, &session_id, &seat, c),
                        Order::Prompt { text, events, done } => {
                            let text = match preamble.take() {
                                // Un comando `/` llega tal cual: el preámbulo espera.
                                Some(p) if text.trim_start().starts_with('/') => {
                                    preamble = Some(p);
                                    text
                                }
                                Some(p) => format!("{p}\n\n---\n\n{text}"),
                                None => text,
                            };
                            let turn_events = events.clone();
                            meter.begin_turn();
                            *slot.lock().expect("slot") = Some(events);
                            let req = PromptRequest::new(
                                session_id.clone(),
                                vec![ContentBlock::Text(TextContent::new(text))],
                            );
                            let pending = cx.send_request(req).block_task();
                            tokio::pin!(pending);
                            let end = loop {
                                tokio::select! {
                                    r = &mut pending => break match r {
                                        Ok(resp) => {
                                            // Total del turno, si el agente lo da.
                                            if let Some(n) = resp.usage.as_ref().and_then(|u| meter.on_turn_total(u.total_tokens)) {
                                                let _ = turn_events.send(TurnEvent::Tokens(n));
                                            }
                                            match resp.stop_reason {
                                                StopReason::Cancelled => TurnEnd::Cancelled,
                                                _ => TurnEnd::Completed,
                                            }
                                        }
                                        Err(e) => TurnEnd::Failed(e.to_string()),
                                    },
                                    o = orders.recv() => match o {
                                        Some(Order::Cancel) => {
                                            let _ = cx.send_notification(CancelNotification::new(session_id.clone()));
                                        }
                                        Some(Order::Control(c)) => control(&cx, &session_id, &seat, c),
                                        // El supervisor no manda otro prompt a mitad de turno.
                                        Some(Order::Prompt { .. }) => {}
                                        // Se soltó el driver (tras `shutdown`): aunque un
                                        // descendiente retenga la salida, el turno acabó.
                                        None => break TurnEnd::Cancelled,
                                    },
                                }
                            };
                            *slot.lock().expect("slot") = None;
                            let _ = done.send(end);
                        }
                    }
                }
                Ok(())
            },
        )
        .await;
    // Ya, aunque algún `control` en vuelo aún tenga el `Seat`.
    seat.close();
    if let (Err(e), Some(r)) = (result, ready.take()) {
        let _ = r.send(Err(format!("ACP: {e}")));
    }
}
