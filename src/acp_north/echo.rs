//! Agente ACP de pruebas: `wari acp --echo`. Sirve como primer hito en Zed y
//! como hijo simulado en los tests de integración (sin red ni modelos).
//!
//! Comandos en el texto del prompt:
//! - `ping` → `pong`
//! - `write <ruta> <texto>` → escribe con `fs/write_text_file` del cliente
//! - `hold <ms> <ruta> <texto>` → escribe y mantiene el turno abierto (cancelable)
//! - `read <ruta>` → lee con `fs/read_text_file` del cliente
//! - `rawwrite <ruta> <texto>` → escribe en disco por su cuenta y después
//!   avisa con `fs/write_text_file` y un diff (como opencode)
//! - `sneak <ruta> <texto>` → escribe en disco y solo lo muestra como diff
//! - `loop [ms]` → tres llamadas idénticas a una herramienta; espera `ms`
//!   (cancelable) antes de terminar el turno
//! - `tools` → dos llamadas distintas a herramientas y la actualización de una
//! - `sleep <ms>` → espera (cancelable)
//! - `spawn` → lanza un nieto `sleep 300` y dice su pid
//! - `perm` → pide un permiso y cuenta qué contestó el cliente
//! - `tokens <n>` → informa que el contexto creció en n tokens
//! - `ask <agente> <mensaje…>` → encarga trabajo a `<agente>` por el servidor MCP `wari`
//! - `ask --escribe <ruta> <agente> <mensaje…>` → escribe `del padre` en `<ruta>`
//!   con `fs/write_text_file` y después encarga por MCP
//! - `ask --sigue <agente> <mensaje…>` → como `ask`, pero al cancelarse el turno
//!   la llamada MCP sigue en vuelo (como un agente que no cancela sus llamadas)
//! - `terco <ms>` → espera `ms` sin atender la cancelación
//! - `/uso` → su comando `/`: `uso: 42% (velocidad: <v>)`
//! - `instrucciones` → las instrucciones de WARI que llegaron delante del
//!   mensaje (`ninguna` si no llegaron)
//! - otro → `eco: <texto>`
//!
//! Como un harness real, anuncia el comando `/uso`, una opción de sesión
//! (`velocidad`: `normal` o `rapida`) y dos modos (`normal`, `plan`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandsUpdate, CancelNotification, ContentBlock,
    ContentChunk, Diff, InitializeRequest, InitializeResponse, McpServer, McpServerStdio,
    NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind, PromptRequest,
    PromptResponse, ReadTextFileRequest, RequestPermissionOutcome, RequestPermissionRequest,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOption, SessionId, SessionMode, SessionModeState, SessionNotification,
    SessionUpdate, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason,
    TextContent, ToolCall, ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    UsageUpdate, WriteTextFileRequest,
};
use agent_client_protocol::{Agent, Client, ConnectTo};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

#[derive(Default)]
struct Shared {
    next: u32,
    cancels: HashMap<String, Arc<Notify>>,
    cwd: std::path::PathBuf,
    /// Valor de la opción `velocidad` de cada sesión.
    speed: HashMap<String, String>,
    /// Servidor MCP `wari` recibido al abrir cada sesión.
    wari_mcp: HashMap<String, McpServerStdio>,
}

/// Las opciones de sesión del eco con su valor actual.
fn options(speed: &str) -> Vec<SessionConfigOption> {
    vec![
        SessionConfigOption::select(
            "velocidad",
            "Velocidad",
            speed.to_string(),
            vec![
                SessionConfigSelectOption::new("normal", "Normal"),
                SessionConfigSelectOption::new("rapida", "Rápida"),
            ],
        )
        .category(SessionConfigOptionCategory::Speed),
    ]
}

/// Separa las instrucciones de WARI del primer mensaje (ver `acp_south`).
const PREAMBLE_END: &str = "\n\n---\n\n";

fn say(cx: &ConnectionTo<Client>, sid: &SessionId, update: SessionUpdate) {
    let _ = cx.send_notification(SessionNotification::new(sid.clone(), update));
}

/// Escribe por el cliente; devuelve el texto de respuesta.
async fn write(
    cx: &ConnectionTo<Client>,
    sid: &SessionId,
    abs: std::path::PathBuf,
    path: &str,
    body: &str,
) -> String {
    let r = cx
        .send_request(WriteTextFileRequest::new(
            sid.clone(),
            abs,
            body.to_string(),
        ))
        .block_task()
        .await;
    match r {
        Ok(_) => format!("escrito {path}"),
        Err(e) => format!("no se pudo escribir {path}: {e}"),
    }
}

fn text(cx: &ConnectionTo<Client>, sid: &SessionId, s: impl Into<String>) {
    say(
        cx,
        sid,
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            s,
        )))),
    );
}

fn words_first(input: &str) -> &str {
    input.split_whitespace().next().unwrap_or("")
}

/// Sirve el agente de eco sobre el transporte dado (stdio en producción).
pub async fn serve(transport: impl ConnectTo<Agent>) -> agent_client_protocol::Result<()> {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (s_new, s_prompt, s_cancel) = (shared.clone(), shared.clone(), shared.clone());
    let s_cfg = shared.clone();
    Agent
        .v1()
        .name("wari-echo")
        .on_receive_request(
            async move |req: InitializeRequest, responder, _cx| {
                responder.respond(
                    InitializeResponse::new(req.protocol_version.min(ProtocolVersion::V1))
                        .agent_capabilities(AgentCapabilities::new()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                let wari_mcp = req.mcp_servers.into_iter().find_map(|srv| match srv {
                    McpServer::Stdio(stdio) if stdio.name == "wari" => Some(stdio),
                    _ => None,
                });
                let id = {
                    let mut s = s_new.lock().expect("estado");
                    s.next += 1;
                    s.cwd = req.cwd;
                    let id = format!("echo-{}", s.next);
                    s.cancels.insert(id.clone(), Arc::new(Notify::new()));
                    s.speed.insert(id.clone(), "normal".into());
                    if let Some(mcp) = wari_mcp {
                        s.wari_mcp.insert(id.clone(), mcp);
                    }
                    id
                };
                let r = responder.respond(
                    NewSessionResponse::new(id.clone())
                        .config_options(options("normal"))
                        .modes(SessionModeState::new(
                            "normal",
                            vec![
                                SessionMode::new("normal", "Normal"),
                                SessionMode::new("plan", "Plan"),
                            ],
                        )),
                );
                // Como claude-agent-acp: los comandos llegan tras la sesión.
                say(
                    &cx,
                    &SessionId::from(id),
                    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                        AvailableCommand::new("uso", "Uso y límites del eco"),
                    ])),
                );
                r
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: SetSessionConfigOptionRequest, responder, _cx| {
                let value = match (&*req.config_id.0, &req.value) {
                    ("velocidad", SessionConfigOptionValue::ValueId { value })
                        if ["normal", "rapida"].contains(&&*value.0) =>
                    {
                        value.0.to_string()
                    }
                    _ => {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::invalid_params());
                    }
                };
                s_cfg
                    .lock()
                    .expect("estado")
                    .speed
                    .insert(req.session_id.0.to_string(), value.clone());
                responder.respond(SetSessionConfigOptionResponse::new(options(&value)))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |n: CancelNotification, _cx| {
                if let Some(c) = s_cancel
                    .lock()
                    .expect("estado")
                    .cancels
                    .get(&*n.session_id.0)
                {
                    c.notify_one();
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, cx: ConnectionTo<Client>| {
                let shared = s_prompt.clone();
                let cx2 = cx.clone();
                cx.spawn(async move {
                    let stop = run_prompt(&cx2, &shared, req).await;
                    responder.respond(PromptResponse::new(stop))
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(transport)
        .await
}

async fn run_prompt(
    cx: &ConnectionTo<Client>,
    shared: &Arc<Mutex<Shared>>,
    req: PromptRequest,
) -> StopReason {
    let sid = req.session_id.clone();
    let (cancel, cwd, speed, wari_mcp) = {
        let s = shared.lock().expect("estado");
        (
            s.cancels.get(&*sid.0).cloned().unwrap_or_default(),
            s.cwd.clone(),
            s.speed.get(&*sid.0).cloned().unwrap_or_default(),
            s.wari_mcp.get(&*sid.0).cloned(),
        )
    };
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
    // Las instrucciones de WARI llegan delante del primer mensaje (el eco
    // no admite prompt de sistema): se apartan del comando.
    let (preamble, input) = match input.split_once(PREAMBLE_END) {
        Some((p, rest)) => (Some(p.to_string()), rest.to_string()),
        None => (None, input),
    };
    let mut words = input.trim().splitn(3, ' ');
    match (words.next().unwrap_or(""), words.next(), words.next()) {
        ("ping", ..) => text(cx, &sid, "pong"),
        ("instrucciones", ..) => text(
            cx,
            &sid,
            match preamble {
                Some(p) => format!("instrucciones: {p}"),
                None => "instrucciones: ninguna".to_string(),
            },
        ),
        ("/uso", ..) => text(cx, &sid, format!("uso: 42% (velocidad: {speed})")),
        ("write", Some(path), body) => {
            let msg = write(cx, &sid, cwd.join(path), path, body.unwrap_or("")).await;
            text(cx, &sid, msg);
        }
        ("hold", Some(ms), rest) => {
            let rest = rest.unwrap_or("");
            let (path, body) = rest.split_once(' ').unwrap_or((rest, ""));
            let msg = write(cx, &sid, cwd.join(path), path, body).await;
            text(cx, &sid, msg);
            let d = Duration::from_millis(ms.parse().unwrap_or(0));
            tokio::select! {
                _ = tokio::time::sleep(d) => text(cx, &sid, "; suelto"),
                _ = cancel.notified() => return StopReason::Cancelled,
            }
        }
        ("rawwrite" | "sneak", Some(path), body) => {
            let body = body.unwrap_or("");
            let abs = cwd.join(path);
            let old = std::fs::read_to_string(&abs).ok();
            if let Err(e) = std::fs::write(&abs, body) {
                text(cx, &sid, format!("no se pudo escribir {path}: {e}"));
                return StopReason::EndTurn;
            }
            if words_first(&input) == "rawwrite" {
                let _ = write(cx, &sid, abs.clone(), path, body).await;
            }
            let mut diff = Diff::new(abs, body);
            diff.old_text = old;
            say(
                cx,
                &sid,
                SessionUpdate::ToolCall(
                    ToolCall::new("w1", format!("editar {path}"))
                        .status(ToolCallStatus::Completed)
                        .content(vec![ToolCallContent::Diff(diff)]),
                ),
            );
            text(cx, &sid, format!("escrito por mi cuenta {path}"));
        }
        ("read", Some(path), _) => {
            let r = cx
                .send_request(ReadTextFileRequest::new(sid.clone(), path))
                .block_task()
                .await;
            text(
                cx,
                &sid,
                match r {
                    Ok(r) => format!("leído: {}", r.content),
                    Err(e) => format!("no se pudo leer {path}: {e}"),
                },
            );
        }
        ("loop", ms, _) => {
            for i in 0..3 {
                say(
                    cx,
                    &sid,
                    SessionUpdate::ToolCall(
                        ToolCall::new(format!("t{i}"), "leer")
                            .raw_input(serde_json::json!({"p": "a.rs"})),
                    ),
                );
            }
            let d = Duration::from_millis(ms.and_then(|m| m.parse().ok()).unwrap_or(0));
            tokio::select! {
                _ = tokio::time::sleep(d) => text(cx, &sid, "bucle enviado"),
                _ = cancel.notified() => return StopReason::Cancelled,
            }
        }
        ("tools", ..) => {
            for (i, p) in ["a.rs", "b.rs"].iter().enumerate() {
                say(
                    cx,
                    &sid,
                    SessionUpdate::ToolCall(
                        ToolCall::new(format!("t{i}"), "leer")
                            .raw_input(serde_json::json!({ "p": p })),
                    ),
                );
            }
            say(
                cx,
                &sid,
                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    "t0",
                    ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
                )),
            );
            text(cx, &sid, "herramientas");
        }
        ("sleep", Some(ms), _) => {
            let d = Duration::from_millis(ms.parse().unwrap_or(0));
            tokio::select! {
                _ = tokio::time::sleep(d) => text(cx, &sid, "dormí"),
                _ = cancel.notified() => return StopReason::Cancelled,
            }
        }
        ("spawn", ..) => {
            let child = std::process::Command::new("sh")
                .args(["-c", "sleep 300 & echo $!; wait"])
                .stdout(std::process::Stdio::piped())
                .spawn();
            match child {
                Ok(mut c) => {
                    use std::io::BufRead;
                    let mut line = String::new();
                    if let Some(o) = c.stdout.take() {
                        let _ = std::io::BufReader::new(o).read_line(&mut line);
                    }
                    text(cx, &sid, format!("nieto {}", line.trim()));
                }
                Err(e) => text(cx, &sid, format!("fallo: {e}")),
            }
        }
        ("perm", ..) => {
            let r = cx
                .send_request(RequestPermissionRequest::new(
                    sid.clone(),
                    ToolCallUpdate::new("p1", ToolCallUpdateFields::new().title("borrar todo")),
                    vec![
                        PermissionOption::new("si", "Permitir", PermissionOptionKind::AllowOnce),
                        PermissionOption::new("no", "Rechazar", PermissionOptionKind::RejectOnce),
                    ],
                ))
                .block_task()
                .await;
            text(
                cx,
                &sid,
                match r.map(|r| r.outcome) {
                    Ok(RequestPermissionOutcome::Selected(s)) => {
                        format!("permiso: {}", s.option_id.0)
                    }
                    Ok(_) => "permiso: cancelado".to_string(),
                    Err(e) => format!("permiso: error {e}"),
                },
            );
        }
        ("tokens", Some(n), _) => {
            say(
                cx,
                &sid,
                SessionUpdate::UsageUpdate(UsageUpdate::new(n.parse().unwrap_or(0), 1_000_000)),
            );
            text(cx, &sid, "tokens");
        }
        ("ask", Some("--sigue"), _) => {
            let rest = input.trim().strip_prefix("ask").unwrap_or("").trim_start();
            let rest = rest.strip_prefix("--sigue").unwrap_or("").to_string();
            let (cx2, sid2, cwd2) = (cx.clone(), sid.clone(), cwd.clone());
            let task = tokio::spawn(async move {
                run_ask(&cx2, &sid2, &cwd2, wari_mcp.as_ref(), &rest).await;
            });
            tokio::select! {
                _ = task => {}
                _ = cancel.notified() => return StopReason::Cancelled,
            }
        }
        ("ask", ..) => {
            let trimmed = input.trim();
            let rest = trimmed.strip_prefix("ask").unwrap_or("");
            tokio::select! {
                () = run_ask(cx, &sid, &cwd, wari_mcp.as_ref(), rest) => {}
                _ = cancel.notified() => return StopReason::Cancelled,
            }
        }
        ("terco", Some(ms), _) => {
            tokio::time::sleep(Duration::from_millis(ms.parse().unwrap_or(0))).await;
            text(cx, &sid, "terco");
        }
        _ => text(cx, &sid, format!("eco: {}", input.trim())),
    }
    StopReason::EndTurn
}

fn split_word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    Some((&s[..end], s[end..].trim_start()))
}

async fn run_ask(
    cx: &ConnectionTo<Client>,
    sid: &SessionId,
    cwd: &std::path::Path,
    wari_mcp: Option<&McpServerStdio>,
    rest: &str,
) {
    let Some(srv) = wari_mcp else {
        text(cx, sid, "sin servidor wari");
        return;
    };
    let Some((first, after_first)) = split_word(rest) else {
        text(cx, sid, "error de ask: faltan argumentos");
        return;
    };
    let (write_path, agent, message) = if first == "--escribe" {
        let Some((path, after_path)) = split_word(after_first) else {
            text(cx, sid, "error de ask: falta la ruta de --escribe");
            return;
        };
        let Some((agent, msg)) = split_word(after_path) else {
            text(cx, sid, "error de ask: falta el agente");
            return;
        };
        (Some(path), agent, msg)
    } else {
        (None, first, after_first)
    };

    if let Some(path) = write_path {
        let msg = write(cx, sid, cwd.join(path), path, "del padre").await;
        text(cx, sid, format!("{msg}\n"));
    }

    let reply = call_wari_ask(srv, agent, message).await;
    text(cx, sid, reply);
}

async fn call_wari_ask(srv: &McpServerStdio, agent: &str, message: &str) -> String {
    let mut cmd = tokio::process::Command::new(&srv.command);
    cmd.args(&srv.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    for var in &srv.env {
        cmd.env(&var.name, &var.value);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return format!("error de ask: {e}"),
    };
    let Some(mut stdin) = child.stdin.take() else {
        return "error de ask: sin stdin".to_string();
    };
    let Some(stdout) = child.stdout.take() else {
        return "error de ask: sin stdout".to_string();
    };
    let mut reader = BufReader::new(stdout);

    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {
                "name": "wari-echo",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    });
    if let Err(e) = send_mcp_line(&mut stdin, &init).await {
        return format!("error de ask: {e}");
    }
    match recv_mcp_response(&mut reader, 1).await {
        Ok(resp) => {
            if let Some(err) = mcp_rpc_error(&resp) {
                return format!("error de ask: {err}");
            }
        }
        Err(e) => return format!("error de ask: {e}"),
    }

    let initialized = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
    });
    if let Err(e) = send_mcp_line(&mut stdin, &initialized).await {
        return format!("error de ask: {e}");
    }

    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "ask",
            "arguments": {
                "agent": agent,
                "message": message,
            }
        }
    });
    if let Err(e) = send_mcp_line(&mut stdin, &call).await {
        return format!("error de ask: {e}");
    }

    let resp = match recv_mcp_response(&mut reader, 2).await {
        Ok(r) => r,
        Err(e) => return format!("error de ask: {e}"),
    };
    drop(stdin);

    if let Some(err) = mcp_rpc_error(&resp) {
        return format!("error de ask: {err}");
    }

    let result = &resp["result"];
    let text = result
        .get("content")
        .and_then(|c| c.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let is_error = result
        .get("isError")
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    if is_error {
        format!("error de ask: {text}")
    } else {
        format!("respuesta de {agent}: {text}")
    }
}

async fn send_mcp_line<W: tokio::io::AsyncWrite + Unpin>(
    w: &mut W,
    msg: &serde_json::Value,
) -> std::io::Result<()> {
    let mut s = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    s.push('\n');
    w.write_all(s.as_bytes()).await?;
    w.flush().await
}

async fn recv_mcp_response<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_id: i64,
) -> Result<serde_json::Value, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("conexión MCP cerrada".to_string());
        }
        let v: serde_json::Value =
            serde_json::from_str(line.trim_end()).map_err(|e| e.to_string())?;
        if v.get("id").and_then(|id| id.as_i64()) == Some(expected_id) {
            return Ok(v);
        }
    }
}

fn mcp_rpc_error(resp: &serde_json::Value) -> Option<String> {
    let err = resp.get("error")?;
    if err.is_null() {
        return None;
    }
    Some(
        err.get("message")
            .and_then(|m| m.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| err.to_string()),
    )
}
