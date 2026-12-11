//! Cliente ACP mínimo para probar `wari acp` (o cualquier agente ACP) sin Zed.
//!
//! ```sh
//! cargo run --example acp_client -- [--allow|--deny] <comando> [args…] -- "prompt 1" "prompt 2"
//! cargo run --example acp_client -- target/debug/wari acp -- "@opencode di hola"
//! ```
//! Imprime el texto del agente en stdout y los permisos en stderr.

use std::io::Write;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AvailableCommand, AvailableCommandInput, ContentBlock, ContentChunk, InitializeRequest,
    NewSessionRequest, PermissionOptionKind, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOptions, SessionNotification, SessionUpdate, TextContent,
};
use agent_client_protocol::{ByteStreams, Client};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let allow = match args.first().map(String::as_str) {
        Some("--allow") => {
            args.remove(0);
            true
        }
        Some("--deny") => {
            args.remove(0);
            false
        }
        _ => true,
    };
    let sep = args
        .iter()
        .position(|a| a == "--")
        .ok_or("falta -- antes de los prompts")?;
    let prompts = args.split_off(sep + 1);
    args.pop();
    let (program, rest) = args.split_first().ok_or("falta el comando")?;
    let mut child = tokio::process::Command::new(program)
        .args(rest)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let cwd = std::env::current_dir()?;
    Client
        .v1()
        .on_receive_notification(
            async move |n: SessionNotification, _cx| {
                match n.update {
                    SessionUpdate::AgentMessageChunk(ContentChunk {
                        content: ContentBlock::Text(t),
                        ..
                    }) => {
                        print!("{}", t.text);
                        let _ = std::io::stdout().flush();
                    }
                    SessionUpdate::ToolCall(tc) => eprintln!("\n[herramienta] {}", tc.title),
                    SessionUpdate::AvailableCommandsUpdate(u) => {
                        print_commands(&u.available_commands);
                    }
                    SessionUpdate::ConfigOptionUpdate(u) => print_options(&u.config_options),
                    _ => {}
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: RequestPermissionRequest, responder, _cx| {
                let want = if allow {
                    PermissionOptionKind::AllowOnce
                } else {
                    PermissionOptionKind::RejectOnce
                };
                let pick = req
                    .options
                    .iter()
                    .find(|o| o.kind == want)
                    .map(|o| o.option_id.clone());
                eprintln!("\n[permiso] {:?} → {pick:?}", req.tool_call.fields.title);
                responder.respond(RequestPermissionResponse::new(match pick {
                    Some(id) => {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id))
                    }
                    None => RequestPermissionOutcome::Cancelled,
                }))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            ByteStreams::new(stdin.compat_write(), stdout.compat()),
            async |cx| {
                let init = cx
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                eprintln!("[initialize] {:?}", init.agent_info);
                let s = cx
                    .send_request(NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;
                if let Some(opts) = &s.config_options {
                    print_options(opts);
                }
                for p in &prompts {
                    eprintln!("\n> {p}");
                    let r = cx
                        .send_request(PromptRequest::new(
                            s.session_id.clone(),
                            vec![ContentBlock::Text(TextContent::new(p.clone()))],
                        ))
                        .block_task()
                        .await?;
                    println!("\n[fin: {:?}]", r.stop_reason);
                }
                Ok(())
            },
        )
        .await?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait()).await;
    Ok(())
}

fn print_commands(cmds: &[AvailableCommand]) {
    for c in cmds {
        match &c.input {
            Some(AvailableCommandInput::Unstructured(u)) if !u.hint.is_empty() => {
                eprintln!("COMANDOS: {} | {} | {}", c.name, c.description, u.hint);
            }
            _ => eprintln!("COMANDOS: {} | {}", c.name, c.description),
        }
    }
}

fn print_options(opts: &[SessionConfigOption]) {
    for o in opts {
        let cat = match &o.category {
            Some(SessionConfigOptionCategory::Mode) => "mode",
            Some(SessionConfigOptionCategory::Model) => "model",
            Some(SessionConfigOptionCategory::ModelConfig) => "model_config",
            Some(SessionConfigOptionCategory::Speed) => "speed",
            Some(SessionConfigOptionCategory::ThoughtLevel) => "thought_level",
            Some(SessionConfigOptionCategory::Other(s)) => s.as_str(),
            Some(_) => "?",
            None => "-",
        };
        let values = match &o.kind {
            SessionConfigKind::Select(s) => {
                let mut out = Vec::new();
                let mut push = |v: &str| {
                    if v == s.current_value.0.as_ref() {
                        out.push(format!("{v}*"));
                    } else {
                        out.push(v.to_string());
                    }
                };
                match &s.options {
                    SessionConfigSelectOptions::Ungrouped(list) => {
                        for i in list {
                            push(&i.value.0);
                        }
                    }
                    SessionConfigSelectOptions::Grouped(groups) => {
                        for g in groups {
                            for i in &g.options {
                                push(&i.value.0);
                            }
                        }
                    }
                    _ => push(&s.current_value.0),
                }
                out.join(", ")
            }
            SessionConfigKind::Boolean(b) => b.current_value.to_string(),
            _ => "?".to_string(),
        };
        eprintln!("OPCION: {} | {} | {cat} | {values}", o.id.0, o.name);
    }
}
