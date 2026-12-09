//! Caja negra: `wari acp` como lo lanza Zed, con un cliente ACP real (el SDK)
//! y el agente de eco como hijo.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, InitializeRequest, NewSessionRequest, PermissionOptionKind,
    PromptRequest, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate, TextContent,
};
use agent_client_protocol::{ByteStreams, Client};
use tokio::process::Command;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

fn project(name: &str, permissions: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("wari-e2e-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".wari")).unwrap();
    let cfg = serde_json::json!({
        "permissions": permissions,
        "agents": { "echo": { "command": env!("CARGO_BIN_EXE_wari"), "args": ["acp", "--echo"] } }
    });
    std::fs::write(d.join(".wari/config.json"), cfg.to_string()).unwrap();
    d.canonicalize().unwrap()
}

/// Lanza `wari acp`, hace los prompts y devuelve el texto de cada respuesta.
/// El cliente aprueba los permisos con la opción `option`.
async fn session(
    dir: &std::path::Path,
    prompts: &[&str],
    option: PermissionOptionKind,
) -> Vec<String> {
    session_with(dir, prompts, option, false).await
}

/// `abrupt`: mata a `wari` con SIGKILL antes de cerrar la conexión.
async fn session_with(
    dir: &std::path::Path,
    prompts: &[&str],
    option: PermissionOptionKind,
    abrupt: bool,
) -> Vec<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wari"))
        .args(["acp"])
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let wari_pid = child.id().unwrap();
    let chunks: Arc<Mutex<String>> = Arc::default();
    let sink = chunks.clone();
    let prompts: Vec<String> = prompts.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    let out_ref = &mut out;
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        Client
            .v1()
            .on_receive_notification(
                async move |n: SessionNotification, _cx| {
                    if let SessionUpdate::AgentMessageChunk(ContentChunk {
                        content: ContentBlock::Text(t),
                        ..
                    }) = n.update
                    {
                        sink.lock().unwrap().push_str(&t.text);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let id = req
                        .options
                        .iter()
                        .find(|o| o.kind == option)
                        .map(|o| o.option_id.clone());
                    responder.respond(RequestPermissionResponse::new(match id {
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
                    cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let s = cx
                        .send_request(NewSessionRequest::new(std::env::temp_dir()))
                        .block_task()
                        .await?;
                    for p in &prompts {
                        chunks.lock().unwrap().clear();
                        cx.send_request(PromptRequest::new(
                            s.session_id.clone(),
                            vec![ContentBlock::Text(TextContent::new(p.clone()))],
                        ))
                        .block_task()
                        .await?;
                        // las notificaciones llegan en orden antes de la respuesta
                        out_ref.push(chunks.lock().unwrap().clone());
                    }
                    if abrupt {
                        nix::sys::signal::kill(
                            nix::unistd::Pid::from_raw(wari_pid as i32),
                            nix::sys::signal::Signal::SIGKILL,
                        )
                        .unwrap();
                    }
                    Ok(())
                },
            ),
    )
    .await;
    let r = r.expect("timeout");
    if !abrupt {
        r.expect("sesión");
        // Cerrar la conexión (EOF) debe bastar para que wari salga solo.
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("wari no salió tras EOF")
            .unwrap();
    }
    let _ = child.kill().await;
    out
}

#[tokio::test]
async fn habla_con_un_agente_por_arroba_y_sigue_con_el_ultimo() {
    let d = project("arroba", "allow");
    let r = session(
        &d,
        &["@echo ping", "hola de nuevo", "/wari status"],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert!(
        r[0].contains("@echo") && r[0].contains("pong"),
        "{:?}",
        r[0]
    );
    assert!(r[1].contains("eco: hola de nuevo"), "{:?}", r[1]);
    assert!(
        r[2].contains("echo.1") && r[2].contains("Idle"),
        "{:?}",
        r[2]
    );
}

#[tokio::test]
async fn comandos_de_control_y_errores_amables() {
    let d = project("cmd", "allow");
    let r = session(
        &d,
        &["/wari help", "@nadie hola", "/wari pause 9", "/wari baila"],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert!(r[0].contains("/wari status"));
    assert!(r[1].contains("No conozco a «nadie»"), "{:?}", r[1]);
    assert!(r[2].contains("desconocido"), "{:?}", r[2]);
    assert!(r[3].contains("no existe"), "{:?}", r[3]);
}

#[tokio::test]
async fn el_permiso_del_hijo_llega_al_cliente() {
    let d = project("perm", "forward");
    let r = session(&d, &["@echo perm"], PermissionOptionKind::AllowOnce).await;
    assert!(r[0].contains("permiso: si"), "{:?}", r[0]);
    let r = session(&d, &["@echo perm"], PermissionOptionKind::RejectOnce).await;
    assert!(r[0].contains("permiso: no"), "{:?}", r[0]);
}

#[tokio::test]
async fn el_hijo_escribe_con_checkpoint_en_el_proyecto() {
    let d = project("write", "allow");
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    let r = session(
        &d,
        &["@echo write a.txt despues"],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert!(r[0].contains("escrito a.txt"), "{:?}", r[0]);
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "despues");
    assert!(d.join(".wari/checkpoints").exists());
}

fn alive(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => !s
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => false,
    }
}

async fn assert_dies(pid: i32) {
    for _ in 0..400 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("el nieto {pid} sigue vivo");
}

fn grandchild(text: &str) -> i32 {
    text.rsplit("nieto ")
        .next()
        .unwrap()
        .trim()
        .parse()
        .expect("pid")
}

#[tokio::test]
async fn cerrar_el_cliente_no_deja_huerfanos() {
    let d = project("huerfanos", "allow");
    let r = session(&d, &["@echo spawn"], PermissionOptionKind::AllowOnce).await;
    assert_dies(grandchild(&r[0])).await;
}

#[tokio::test]
async fn matar_a_wari_de_golpe_no_deja_huerfanos() {
    let d = project("sigkill", "allow");
    let r = session_with(&d, &["@echo spawn"], PermissionOptionKind::AllowOnce, true).await;
    assert_dies(grandchild(&r[0])).await;
}
