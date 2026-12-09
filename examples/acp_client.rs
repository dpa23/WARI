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
    ContentBlock, ContentChunk, InitializeRequest, NewSessionRequest, PermissionOptionKind,
    PromptRequest, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate, TextContent,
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
