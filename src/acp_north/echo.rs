//! Agente ACP de pruebas: `wari acp --echo`. Sirve como primer hito en Zed y
//! como hijo simulado en los tests de integración (sin red ni modelos).
//!
//! Comandos en el texto del prompt:
//! - `ping` → `pong`
//! - `write <ruta> <texto>` → escribe con `fs/write_text_file` del cliente
//! - `hold <ms> <ruta> <texto>` → escribe y mantiene el turno abierto (cancelable)
//! - `read <ruta>` → lee con `fs/read_text_file` del cliente
//! - `loop` → tres llamadas idénticas a una herramienta
//! - `sleep <ms>` → espera (cancelable)
//! - `spawn` → lanza un nieto `sleep 300` y dice su pid
//! - `perm` → pide un permiso y cuenta qué contestó el cliente
//! - `tokens <n>` → informa que el contexto creció en n tokens
//! - otro → `eco: <texto>`

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, InitializeRequest,
    InitializeResponse, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, PromptRequest, PromptResponse, ReadTextFileRequest,
    RequestPermissionOutcome, RequestPermissionRequest, SessionId, SessionNotification,
    SessionUpdate, StopReason, TextContent, ToolCall, ToolCallUpdate, ToolCallUpdateFields,
    UsageUpdate, WriteTextFileRequest,
};
use agent_client_protocol::{Agent, Client, ConnectTo};
use tokio::sync::Notify;

#[derive(Default)]
struct Shared {
    next: u32,
    cancels: HashMap<String, Arc<Notify>>,
    cwd: std::path::PathBuf,
}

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

/// Sirve el agente de eco sobre el transporte dado (stdio en producción).
pub async fn serve(transport: impl ConnectTo<Agent>) -> agent_client_protocol::Result<()> {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (s_new, s_prompt, s_cancel) = (shared.clone(), shared.clone(), shared.clone());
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
            async move |req: NewSessionRequest, responder, _cx| {
                let mut s = s_new.lock().expect("estado");
                s.next += 1;
                s.cwd = req.cwd;
                let id = format!("echo-{}", s.next);
                s.cancels.insert(id.clone(), Arc::new(Notify::new()));
                responder.respond(NewSessionResponse::new(id))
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
    let (cancel, cwd) = {
        let s = shared.lock().expect("estado");
        (
            s.cancels.get(&*sid.0).cloned().unwrap_or_default(),
            s.cwd.clone(),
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
    let mut words = input.trim().splitn(3, ' ');
    match (words.next().unwrap_or(""), words.next(), words.next()) {
        ("ping", ..) => text(cx, &sid, "pong"),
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
        ("loop", ..) => {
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
            text(cx, &sid, "bucle enviado");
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
        _ => text(cx, &sid, format!("eco: {}", input.trim())),
    }
    StopReason::EndTurn
}
