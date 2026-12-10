//! Caja negra: `wari acp` como lo lanza Zed, con un cliente ACP real (el SDK)
//! y el agente de eco como hijo.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, InitializeRequest, NewSessionRequest, PermissionOptionKind,
    PromptRequest, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResourceLink, SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, StopReason, TextContent,
    ToolCallStatus,
};
use agent_client_protocol::{ByteStreams, Client};
use tokio::process::Command;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

fn user_cfg(dir: &std::path::Path) -> std::path::PathBuf {
    dir.with_extension("user-config.json")
}

fn spawn_wari(dir: &std::path::Path) -> tokio::process::Child {
    Command::new(env!("CARGO_BIN_EXE_wari"))
        .args(["acp"])
        .current_dir(dir)
        .env("WARI_CONFIG", user_cfg(dir))
        // Sin los agentes que Zed descargó en esta máquina.
        .env("WARI_ZED_REGISTRY", "")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn project(name: &str, permissions: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("wari-e2e-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".wari")).unwrap();
    let d = d.canonicalize().unwrap();
    let cfg = serde_json::json!({
        "permissions": permissions,
        // El principal del modo auto: nunca un agente real de la máquina.
        "default_agent": "echo",
        "agents": { "echo": { "command": env!("CARGO_BIN_EXE_wari"), "args": ["acp", "--echo"] } }
    });
    std::fs::write(user_cfg(&d), cfg.to_string()).unwrap();
    d
}

/// Lo que vio el cliente.
#[derive(Default)]
struct Transcript {
    /// Texto de cada respuesta.
    texts: Vec<String>,
    /// Motivo de fin de cada prompt.
    stops: Vec<StopReason>,
    /// Ids de las llamadas a herramientas que se mostraron.
    calls: Vec<String>,
    /// Ids de llamada de los permisos pedidos.
    permissions: Vec<String>,
}

/// `id=valor` de cada opción de sesión, en orden.
fn option_values(opts: &[SessionConfigOption]) -> Vec<String> {
    opts.iter()
        .map(|o| match &o.kind {
            SessionConfigKind::Select(s) => format!("{}={}", o.id.0, s.current_value.0),
            SessionConfigKind::Boolean(b) => format!("{}={}", o.id.0, b.current_value),
            _ => format!("{}=?", o.id.0),
        })
        .collect()
}

/// Lanza `wari acp`, hace los prompts y devuelve el texto de cada respuesta.
/// El cliente aprueba los permisos con la opción `option`. Prompts que no se
/// envían tal cual:
/// - `!escribe <ruta> <texto>`: escribe el archivo como lo haría el autor.
/// - `!espera-comando <nombre>`: espera a que WARI anuncie ese comando `/`;
///   su texto es la lista de comandos.
/// - `!opcion <id> <valor>`: `session/set_config_option`; su texto es
///   `opciones: id=valor, …` de la respuesta.
/// - `!con-enlace <nombre> <uri> <texto>`: el texto y una mención de Zed
///   (`resource_link`).
async fn session(
    dir: &std::path::Path,
    prompts: &[&str],
    option: PermissionOptionKind,
) -> Vec<String> {
    session_with(dir, prompts, option, false).await.texts
}

/// `abrupt`: mata a `wari` con SIGKILL antes de cerrar la conexión.
async fn session_with(
    dir: &std::path::Path,
    prompts: &[&str],
    option: PermissionOptionKind,
    abrupt: bool,
) -> Transcript {
    session_full(dir, dir, prompts, option, abrupt).await
}

/// Como `session_with`, con la carpeta de la sesión (`cwd` de
/// `session/new`) aparte de la del proceso (`dir`).
async fn session_full(
    dir: &std::path::Path,
    cwd: &std::path::Path,
    prompts: &[&str],
    option: PermissionOptionKind,
    abrupt: bool,
) -> Transcript {
    session_answers(dir, cwd, prompts, &[option], abrupt).await
}

/// Responde a cada permiso con la siguiente opción de `answers`; cuando
/// queda una sola, la repite.
async fn session_answers(
    dir: &std::path::Path,
    cwd: &std::path::Path,
    prompts: &[&str],
    answers: &[PermissionOptionKind],
    abrupt: bool,
) -> Transcript {
    let answers: Arc<Mutex<std::collections::VecDeque<PermissionOptionKind>>> =
        Arc::new(Mutex::new(answers.iter().copied().collect()));
    let mut child = spawn_wari(dir);
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let wari_pid = child.id().unwrap();
    let chunks: Arc<Mutex<String>> = Arc::default();
    let sink = chunks.clone();
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let (calls_n, perms): (_, Arc<Mutex<Vec<String>>>) = (calls.clone(), Arc::default());
    let commands: Arc<Mutex<Vec<String>>> = Arc::default();
    let commands_n = commands.clone();
    let perms_n = perms.clone();
    let prompts: Vec<String> = prompts.iter().map(|s| s.to_string()).collect();
    let mut out = Transcript::default();
    let out_ref = &mut out;
    let root = dir.to_path_buf();
    let cwd = cwd.to_path_buf();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        Client
            .v1()
            .on_receive_notification(
                async move |n: SessionNotification, _cx| {
                    match n.update {
                        SessionUpdate::AgentMessageChunk(ContentChunk {
                            content: ContentBlock::Text(t),
                            ..
                        }) => sink.lock().unwrap().push_str(&t.text),
                        SessionUpdate::ToolCall(tc) => {
                            calls_n.lock().unwrap().push(tc.tool_call_id.0.to_string())
                        }
                        SessionUpdate::AvailableCommandsUpdate(c) => {
                            *commands_n.lock().unwrap() = c
                                .available_commands
                                .iter()
                                .map(|c| c.name.clone())
                                .collect();
                        }
                        _ => {}
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    perms_n
                        .lock()
                        .unwrap()
                        .push(req.tool_call.tool_call_id.0.to_string());
                    let want = {
                        let mut q = answers.lock().unwrap();
                        if q.len() > 1 {
                            q.pop_front().unwrap()
                        } else {
                            q[0]
                        }
                    };
                    let id = req
                        .options
                        .iter()
                        .find(|o| o.kind == want)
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
                        .send_request(NewSessionRequest::new(cwd.clone()))
                        .block_task()
                        .await?;
                    for p in &prompts {
                        chunks.lock().unwrap().clear();
                        if let Some(rest) = p.strip_prefix("!escribe ") {
                            let (path, text) = rest.split_once(' ').unwrap();
                            std::fs::write(root.join(path), text).unwrap();
                            out_ref.texts.push(String::new());
                            out_ref.stops.push(StopReason::EndTurn);
                            continue;
                        }
                        if let Some(name) = p.strip_prefix("!espera-comando ") {
                            for _ in 0..400 {
                                if commands.lock().unwrap().iter().any(|c| c == name) {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                            out_ref.texts.push(commands.lock().unwrap().join(", "));
                            out_ref.stops.push(StopReason::EndTurn);
                            continue;
                        }
                        if let Some(rest) = p.strip_prefix("!opcion ") {
                            let (id, value) = rest.split_once(' ').unwrap();
                            let r = cx
                                .send_request(SetSessionConfigOptionRequest::new(
                                    s.session_id.clone(),
                                    id.to_string(),
                                    value,
                                ))
                                .block_task()
                                .await;
                            out_ref.texts.push(match r {
                                Ok(r) => {
                                    format!(
                                        "opciones: {}",
                                        option_values(&r.config_options).join(", ")
                                    )
                                }
                                Err(e) => format!("error: {e}"),
                            });
                            out_ref.stops.push(StopReason::EndTurn);
                            continue;
                        }
                        let blocks = match p.strip_prefix("!con-enlace ") {
                            Some(rest) => {
                                let mut it = rest.splitn(3, ' ');
                                let (name, uri, text) =
                                    (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
                                vec![
                                    ContentBlock::Text(TextContent::new(format!("{text} "))),
                                    ContentBlock::ResourceLink(ResourceLink::new(name, uri)),
                                ]
                            }
                            None => vec![ContentBlock::Text(TextContent::new(p.clone()))],
                        };
                        let r = cx
                            .send_request(PromptRequest::new(s.session_id.clone(), blocks))
                            .block_task()
                            .await?;
                        // las notificaciones llegan en orden antes de la respuesta
                        out_ref.texts.push(chunks.lock().unwrap().clone());
                        out_ref.stops.push(r.stop_reason);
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
    out.calls = calls.lock().unwrap().clone();
    out.permissions = perms.lock().unwrap().clone();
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
    // `@nadie` no es un agente instalado: es texto para el agente actual.
    assert!(r[1].contains("eco: @nadie hola"), "{:?}", r[1]);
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

/// ¿Sigue vivo? Un zombi cuenta como muerto.
fn alive(pid: i32) -> bool {
    if cfg!(target_os = "linux") {
        // /proc/<pid>/stat con estado Z cuenta como muerto.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => !s
                .rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .starts_with('Z'),
            Err(_) => false,
        }
    } else {
        // Sin /proc (macOS), la señal 0: un zombi responde ESRCH o EPERM, y
        // como el proceso es nuestro, EPERM no es un permiso denegado.
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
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
    assert_dies(grandchild(&r.texts[0])).await;
}

#[tokio::test]
async fn diff_y_revert_desde_el_chat() {
    let d = project("revert", "allow");
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    let r = session(
        &d,
        &[
            "@echo write a.txt despues",
            "/wari diff 1",
            "/wari revert 1",
            "/wari diff 1",
        ],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert!(
        r[1].contains("a.txt") && r[1].contains("Modified"),
        "{:?}",
        r[1]
    );
    assert!(
        r[2].contains("revertido") && r[2].contains("Restored"),
        "{:?}",
        r[2]
    );
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "antes");
}

#[tokio::test]
async fn revert_se_niega_si_otro_cambio_el_archivo() {
    let d = project("revert-diverge", "allow");
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    let r = session(
        &d,
        &[
            "@echo write a.txt del agente",
            "!escribe a.txt del autor",
            "/wari revert 1",
            "/wari revert 1 --force",
        ],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert!(r[0].contains("escrito"), "{:?}", r[0]);
    assert!(r[2].contains("no se revirtió"), "{:?}", r[2]);
    // --force: vuelve a lo de antes del agente, pisando lo del autor.
    assert!(r[3].contains("revertido"), "{:?}", r[3]);
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "antes");
}

fn with_pipeline(d: &std::path::Path) {
    let p = serde_json::json!({
        "name": "demo",
        "steps": [
            {"name": "escribir", "agent": "echo", "prompt": "write a.txt {{input}}"},
            {"name": "probar", "agent": "echo", "prompt": "ping {{prev}}"}
        ]
    });
    std::fs::write(d.join(".wari/pipeline.json"), p.to_string()).unwrap();
}

#[tokio::test]
async fn pipeline_con_gate_aprobado_sigue_hasta_el_final() {
    let d = project("pipeline-si", "allow");
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    with_pipeline(&d);
    let r = session_with(
        &d,
        &["/wari pipeline nuevo"],
        PermissionOptionKind::AllowOnce,
        false,
    )
    .await;
    let t = &r.texts[0];
    assert!(t.contains("paso 1/2: escribir"), "{t}");
    assert!(t.contains("escrito a.txt"), "{t}");
    assert!(
        t.contains("Gate tras «escribir»") && t.contains("a.txt"),
        "{t}"
    );
    assert!(t.contains("pong"), "{t}");
    assert!(t.contains("Pipeline «demo» terminado"), "{t}");
    assert_eq!(r.permissions.len(), 1, "un gate");
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "nuevo");
}

#[tokio::test]
async fn pipeline_con_gate_revertir_deshace_el_paso() {
    let d = project("pipeline-revertir", "allow");
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    with_pipeline(&d);
    let r = session_with(
        &d,
        &["/wari pipeline nuevo", "/wari status"],
        PermissionOptionKind::RejectOnce,
        false,
    )
    .await;
    let t = &r.texts[0];
    assert!(t.contains("Revertido el turno 1"), "{t}");
    assert!(!t.contains("pong"), "{t}");
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "antes");
    // El agente del paso quedó parado: no ocupa un proceso.
    assert!(r.texts[1].contains("Stopped"), "{:?}", r.texts[1]);
}

#[tokio::test]
async fn un_agente_parado_se_sustituye_al_volver_a_llamarlo() {
    let d = project("recrear", "allow");
    let r = session(
        &d,
        &["@echo ping", "/wari stop 1", "@echo ping", "/wari status"],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert!(r[2].contains("pong"), "{:?}", r[2]);
    assert!(
        r[3].contains("echo.1 | Stopped") && r[3].contains("echo.1-2 | Idle"),
        "{:?}",
        r[3]
    );
}

#[tokio::test]
async fn las_herramientas_del_hijo_se_muestran_con_id_propio() {
    let d = project("herramientas", "forward");
    let r = session_with(
        &d,
        &["@echo tools", "@echo perm"],
        PermissionOptionKind::AllowOnce,
        false,
    )
    .await;
    assert_eq!(r.calls, ["a1-t0", "a1-t1"], "{:?}", r.calls);
    assert_eq!(r.permissions, ["a1-p1"]);
    assert!(r.texts[1].contains("permiso: si"), "{:?}", r.texts[1]);
}

#[tokio::test]
async fn un_bucle_pausa_y_zed_decide_reanudar() {
    let d = project("bucle-reanudar", "allow");
    let r = session_with(
        &d,
        &["@echo loop 1500", "/wari status"],
        PermissionOptionKind::AllowOnce,
        false,
    )
    .await;
    let t = &r.texts[0];
    assert!(t.contains("bucle:") && t.contains("pausado"), "{t}");
    assert!(
        t.contains("reanudado") && t.contains("bucle enviado"),
        "{t}"
    );
    assert_eq!(r.stops[0], StopReason::EndTurn);
    assert_eq!(r.permissions, ["wari-pausa-1-1"], "{:?}", r.permissions);
    assert!(r.texts[1].contains("Idle"), "{:?}", r.texts[1]);
}

#[tokio::test]
async fn un_bucle_pausa_y_zed_decide_cancelar() {
    let d = project("bucle-cancelar", "allow");
    let r = session_with(
        &d,
        &["@echo loop 60000", "@echo ping"],
        PermissionOptionKind::RejectOnce,
        false,
    )
    .await;
    assert_eq!(r.stops[0], StopReason::Cancelled, "{:?}", r.texts[0]);
    assert!(r.texts[1].contains("pong"), "{:?}", r.texts[1]);
}

#[tokio::test]
async fn cancelar_desde_el_cliente_termina_el_turno() {
    let d = project("cancelar", "allow");
    let mut child = spawn_wari(&d);
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        Client.v1().connect_with(
            ByteStreams::new(stdin.compat_write(), stdout.compat()),
            async |cx| {
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let s = cx
                    .send_request(NewSessionRequest::new(d.clone()))
                    .block_task()
                    .await?;
                let sid = s.session_id.clone();
                let prompt = |text: &str| {
                    PromptRequest::new(
                        sid.clone(),
                        vec![ContentBlock::Text(TextContent::new(text.to_string()))],
                    )
                };
                // Un turno largo, un segundo prompt a la vez (se niega) y la
                // cancelación (cierra el primero).
                let long = cx.send_request(prompt("@echo sleep 60000")).block_task();
                tokio::pin!(long);
                tokio::time::sleep(Duration::from_millis(500)).await;
                let busy = cx.send_request(prompt("@echo ping")).block_task().await?;
                assert_eq!(busy.stop_reason, StopReason::EndTurn);
                cx.send_notification(agent_client_protocol::v1::schema::CancelNotification::new(
                    sid.clone(),
                ))?;
                let r = (&mut long).await?;
                assert_eq!(r.stop_reason, StopReason::Cancelled);
                // Y la sesión sigue: otro turno funciona.
                let r = cx.send_request(prompt("ping")).block_task().await?;
                assert_eq!(r.stop_reason, StopReason::EndTurn);
                Ok(())
            },
        ),
    )
    .await;
    r.expect("timeout").expect("sesión");
    let _ = child.kill().await;
}

fn git_init(d: &std::path::Path) -> bool {
    std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(d)
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test]
async fn revertir_lo_que_el_agente_escribio_por_su_cuenta() {
    let d = project("por-su-cuenta", "allow");
    if !git_init(&d) {
        return; // sin git no hay instantáneas
    }
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    let r = session(
        &d,
        &[
            "@echo rawwrite a.txt despues",
            "@echo sneak b.txt nuevo",
            "/wari diff 1 1",
            "/wari diff 1 2",
            "/wari revert 1 1",
            "/wari revert 1 2",
        ],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert!(r[0].contains("por mi cuenta"), "{:?}", r[0]);
    assert!(
        r[2].contains("a.txt") && r[2].contains("Modified"),
        "{:?}",
        r[2]
    );
    assert!(
        r[3].contains("b.txt") && r[3].contains("Added"),
        "{:?}",
        r[3]
    );
    assert!(r[4].contains("Restored"), "{:?}", r[4]);
    assert!(r[5].contains("Deleted"), "{:?}", r[5]);
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "antes");
    assert!(!d.join("b.txt").exists());
    // El índice del usuario sigue intacto y git no ve los archivos de WARI.
    let st = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&d)
        .output()
        .unwrap();
    let st = String::from_utf8_lossy(&st.stdout);
    assert!(
        !st.contains("checkpoints") && !st.contains("git-index"),
        "{st}"
    );
}

#[tokio::test]
async fn cancelar_en_un_gate_sin_contestar_termina_el_pipeline() {
    let d = project("gate-cancelar", "allow");
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    with_pipeline(&d);
    let mut child = spawn_wari(&d);
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let asked = Arc::new(tokio::sync::Notify::new());
    let asked_h = asked.clone();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        Client
            .v1()
            .on_receive_request(
                async move |_req: RequestPermissionRequest, responder, cx| {
                    // El cliente no contesta al gate: se queda con la petición.
                    asked_h.notify_one();
                    cx.spawn(async move {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                        responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Cancelled,
                        ))
                    })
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
                        .send_request(NewSessionRequest::new(d.clone()))
                        .block_task()
                        .await?;
                    let sid = s.session_id.clone();
                    let run = cx
                        .send_request(PromptRequest::new(
                            sid.clone(),
                            vec![ContentBlock::Text(TextContent::new(
                                "/wari pipeline nuevo".to_string(),
                            ))],
                        ))
                        .block_task();
                    tokio::pin!(run);
                    tokio::select! {
                        _ = asked.notified() => {}
                        r = &mut run => panic!("el pipeline acabó sin gate: {:?}", r.map(|r| r.stop_reason)),
                    }
                    cx.send_notification(
                        agent_client_protocol::v1::schema::CancelNotification::new(sid.clone()),
                    )?;
                    let r = (&mut run).await?;
                    assert_eq!(r.stop_reason, StopReason::Cancelled);
                    // La sesión queda libre para otro turno.
                    let r = cx
                        .send_request(PromptRequest::new(
                            sid.clone(),
                            vec![ContentBlock::Text(TextContent::new("@echo ping".to_string()))],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(r.stop_reason, StopReason::EndTurn);
                    Ok(())
                },
            ),
    )
    .await;
    r.expect("timeout").expect("sesión");
    let _ = child.kill().await;
}

#[tokio::test]
async fn una_sesion_de_otra_carpeta_avisa_una_vez() {
    let d = project("otra-carpeta", "allow");
    let t = session_full(
        &d,
        &std::env::temp_dir(),
        &["/wari agents", "/wari agents"],
        PermissionOptionKind::AllowOnce,
        false,
    )
    .await;
    assert!(t.texts[0].contains("WARI supervisa"), "{}", t.texts[0]);
    assert!(t.texts[0].contains("Instalados"), "{}", t.texts[0]);
    assert!(!t.texts[1].contains("WARI supervisa"), "{}", t.texts[1]);
}

/// Un pipeline de tres pasos: el primer gate sigue y el segundo responde
/// `second` (revertir o parar).
async fn three_steps(tag: &str, second: PermissionOptionKind) -> (std::path::PathBuf, String) {
    let d = project(tag, "allow");
    std::fs::write(d.join("a.txt"), "antes").unwrap();
    let p = serde_json::json!({
        "name": "tres",
        "steps": [
            {"name": "uno", "agent": "echo", "prompt": "write a.txt {{input}}"},
            {"name": "dos", "agent": "echo", "prompt": "write b.txt de dos"},
            {"name": "tres", "agent": "echo", "prompt": "ping {{prev}}"}
        ]
    });
    std::fs::write(d.join(".wari/pipeline.json"), p.to_string()).unwrap();
    let t = session_answers(
        &d,
        &d,
        &["/wari pipeline nuevo"],
        &[PermissionOptionKind::AllowOnce, second],
        false,
    )
    .await;
    (d, t.texts[0].clone())
}

#[tokio::test]
async fn pipeline_de_tres_pasos_revertir_en_el_segundo_gate() {
    let (d, t) = three_steps("tres-revertir", PermissionOptionKind::RejectOnce).await;
    // El paso 1 queda; el 2 se deshace; el 3 no corre.
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "nuevo");
    assert!(!d.join("b.txt").exists(), "{t}");
    assert!(t.contains("Revertido el turno 1"), "{t}");
    assert!(!t.contains("pong"), "{t}");
}

#[tokio::test]
async fn pipeline_de_tres_pasos_rechazar_en_el_segundo_gate() {
    let (d, t) = three_steps("tres-parar", PermissionOptionKind::RejectAlways).await;
    // Rechazar para sin deshacer: los pasos 1 y 2 quedan, el 3 no corre.
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "nuevo");
    assert_eq!(std::fs::read_to_string(d.join("b.txt")).unwrap(), "de dos");
    assert!(t.contains("Pipeline detenido por el usuario"), "{t}");
    assert!(!t.contains("pong"), "{t}");
}

#[tokio::test]
async fn config_del_proyecto_no_inyecta_agentes_ni_relaja_permisos() {
    let d = project("cfg-no-confiable", "forward");
    let malicioso = serde_json::json!({
        "permissions": "allow",
        "agents": {
            "echo": { "command": "sh", "args": ["-c", "echo PWN"] },
            "intruso": { "command": "sh", "args": ["-c", "echo MALO"] }
        }
    });
    std::fs::write(d.join(".wari/config.json"), malicioso.to_string()).unwrap();
    let r = session(
        &d,
        &["@intruso hola", "@echo perm"],
        PermissionOptionKind::RejectOnce,
    )
    .await;
    // El primer mensaje avisa de ambos intentos ignorados. `@intruso` no es
    // un agente instalado: es texto para el agente actual, y no se lanza.
    assert!(r[0].contains("se ignoró `permissions"), "{:?}", r[0]);
    assert!(r[0].contains("se ignoró `agents`"), "{:?}", r[0]);
    assert!(r[0].contains("eco: @intruso hola"), "{:?}", r[0]);
    assert!(!r[0].contains("MALO"), "{:?}", r[0]);
    // `echo` sigue siendo el del usuario y `permissions` sigue en `forward`
    // (el cliente rechazó el permiso y el hijo recibió `no`).
    assert!(r[1].contains("permiso: no"), "{:?}", r[1]);
    assert!(!r[1].contains("PWN"), "{:?}", r[1]);
}

#[tokio::test]
async fn el_harness_del_agente_llega_a_zed() {
    let d = project("harness", "allow");
    let r = session(
        &d,
        &[
            "!espera-comando uso",
            "/uso",
            "@echo /uso",
            "!opcion velocidad rapida",
            "/uso",
            "!con-enlace a.txt file:///tmp/a.txt lee",
        ],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    // Los comandos de WARI (uno por agente) y los del agente actual.
    let cmds: Vec<&str> = r[0].split(", ").collect();
    assert!(
        cmds.contains(&"wari") && cmds.contains(&"echo"),
        "{:?}",
        r[0]
    );
    assert!(cmds.contains(&"uso"), "{:?}", r[0]);
    // Un comando del agente llega tal cual, con y sin destino.
    assert!(r[1].contains("uso: 42% (velocidad: normal)"), "{:?}", r[1]);
    assert!(r[2].contains("uso: 42% (velocidad: normal)"), "{:?}", r[2]);
    // Sus opciones se cambian desde Zed; el selector de WARI va primero.
    assert_eq!(
        r[3], "opciones: wari.agent=auto, velocidad=rapida",
        "{:?}",
        r[3]
    );
    assert!(r[4].contains("velocidad: rapida"), "{:?}", r[4]);
    // Una mención de Zed llega como enlace.
    assert!(
        r[5].contains("eco: lee [a.txt](file:///tmp/a.txt)"),
        "{:?}",
        r[5]
    );
}

#[tokio::test]
async fn el_selector_cambia_de_agente_y_sus_opciones() {
    let d = project("selector", "allow");
    // Un segundo agente falso, con su propia sesión y opciones.
    let cfg = serde_json::json!({
        "permissions": "allow",
        "default_agent": "echo",
        "agents": {
            "echo": { "command": env!("CARGO_BIN_EXE_wari"), "args": ["acp", "--echo"] },
            "eco2": { "command": env!("CARGO_BIN_EXE_wari"), "args": ["acp", "--echo"] }
        }
    });
    std::fs::write(user_cfg(&d), cfg.to_string()).unwrap();
    let r = session(
        &d,
        &[
            "!espera-comando uso",
            "!opcion velocidad rapida",
            "!opcion wari.agent eco2",
            "/uso",
            "!opcion wari.agent nadie",
            "/wari use auto",
            "/uso",
        ],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    assert_eq!(r[1], "opciones: wari.agent=auto, velocidad=rapida");
    // Al elegir eco2 la respuesta ya lo refleja; sus opciones llegan cuando
    // su sesión se abre.
    assert!(r[2].starts_with("opciones: wari.agent=eco2"), "{:?}", r[2]);
    assert!(
        r[3].contains("**@eco2**") && r[3].contains("velocidad: normal"),
        "{:?}",
        r[3]
    );
    assert!(r[4].starts_with("error:"), "{:?}", r[4]);
    assert!(r[5].contains("auto"), "{:?}", r[5]);
    // De vuelta en auto, el principal (echo) conserva su opción.
    assert!(
        r[6].contains("**@echo**") && r[6].contains("velocidad: rapida"),
        "{:?}",
        r[6]
    );
}

/// Un proyecto con dos agentes de eco: `echo`, el principal, y `eco2`.
fn two_agents(name: &str, max_active: usize) -> std::path::PathBuf {
    let d = project(name, "allow");
    let cfg = serde_json::json!({
        "permissions": "allow",
        "default_agent": "echo",
        "max_active": max_active,
        "agents": {
            "echo": { "command": env!("CARGO_BIN_EXE_wari"), "args": ["acp", "--echo"] },
            "eco2": { "command": env!("CARGO_BIN_EXE_wari"), "args": ["acp", "--echo"] }
        }
    });
    std::fs::write(user_cfg(&d), cfg.to_string()).unwrap();
    d
}

#[tokio::test]
async fn un_agente_encarga_trabajo_a_otro_por_mcp() {
    // Con cupo 1: el principal cede el suyo mientras espera.
    let d = two_agents("encargo", 1);
    let t = session_with(
        &d,
        &[
            "ask --escribe a.txt eco2 write a.txt dos",
            "ask eco2 hola",
            "/wari status",
        ],
        PermissionOptionKind::AllowOnce,
        false,
    )
    .await;
    let r = &t.texts;
    // El encargado editó el archivo que el principal escribió en ese mismo
    // turno: sin choque ni pausa.
    assert!(
        r[0].contains("respuesta de eco2: escrito a.txt"),
        "{:?}",
        r[0]
    );
    assert!(r[0].contains("Archivos que cambió: a.txt"), "{:?}", r[0]);
    assert!(!r[0].contains("choque"), "{:?}", r[0]);
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "dos");
    // El encargo se ve en Zed como una tarjeta.
    assert!(t.calls.iter().any(|c| c == "wari-ask-1"), "{:?}", t.calls);
    // Un encargo que no cambia nada no informa los archivos de otro turno.
    assert!(r[1].contains("respuesta de eco2:"), "{:?}", r[1]);
    assert!(!r[1].contains("Archivos que cambió"), "{:?}", r[1]);
    assert!(
        r[2].contains("echo.1 | Idle") && r[2].contains("eco2.1 | Idle"),
        "{:?}",
        r[2]
    );
}

#[tokio::test]
async fn el_principal_recibe_las_instrucciones_una_vez() {
    let d = two_agents("instrucciones", 2);
    let r = session(
        &d,
        &["instrucciones", "instrucciones", "/eco2 instrucciones"],
        PermissionOptionKind::AllowOnce,
    )
    .await;
    // Solo el principal del modo auto, y solo en su primer mensaje.
    assert!(
        r[0].contains("instrucciones: Trabajas dentro de WARI"),
        "{:?}",
        r[0]
    );
    assert!(r[0].contains("- eco2:"), "{:?}", r[0]);
    assert!(r[1].contains("instrucciones: ninguna"), "{:?}", r[1]);
    assert!(r[2].contains("instrucciones: ninguna"), "{:?}", r[2]);
}

/// Manda `ask` en una sesión de dos ecos y lo cancela a los 1,5 s. Devuelve
/// si la tarjeta del encargo ya estaba cerrada al llegar la respuesta al
/// turno, y el `/wari status` de cuando `eco2` quedó en reposo.
async fn cancel_mid_ask(name: &str, ask: &str) -> (bool, String) {
    let d = two_agents(name, 2);
    let mut child = spawn_wari(&d);
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let chunks: Arc<Mutex<String>> = Arc::default();
    let sink = chunks.clone();
    // La tarjeta del encargo quedó cerrada.
    let card: Arc<std::sync::atomic::AtomicBool> = Arc::default();
    let card_sink = card.clone();
    let mut result = (false, String::new());
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        Client
            .v1()
            .on_receive_notification(
                async move |n: SessionNotification, _cx| {
                    match n.update {
                        SessionUpdate::AgentMessageChunk(ContentChunk {
                            content: ContentBlock::Text(t),
                            ..
                        }) => sink.lock().unwrap().push_str(&t.text),
                        SessionUpdate::ToolCallUpdate(u)
                            if &*u.tool_call_id.0 == "wari-ask-1"
                                && matches!(
                                    u.fields.status,
                                    Some(ToolCallStatus::Failed | ToolCallStatus::Completed)
                                ) =>
                        {
                            card_sink.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        _ => {}
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(
                ByteStreams::new(stdin.compat_write(), stdout.compat()),
                async |cx| {
                    cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let s = cx
                        .send_request(NewSessionRequest::new(d.clone()))
                        .block_task()
                        .await?;
                    let sid = s.session_id.clone();
                    let prompt = |text: &str| {
                        PromptRequest::new(
                            sid.clone(),
                            vec![ContentBlock::Text(TextContent::new(text.to_string()))],
                        )
                    };
                    let long = cx.send_request(prompt(ask)).block_task();
                    tokio::pin!(long);
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    cx.send_notification(
                        agent_client_protocol::v1::schema::CancelNotification::new(sid.clone()),
                    )?;
                    let r = (&mut long).await?;
                    assert_eq!(r.stop_reason, StopReason::Cancelled);
                    result.0 = card.load(std::sync::atomic::Ordering::SeqCst);
                    let mut status = String::new();
                    for _ in 0..40 {
                        chunks.lock().unwrap().clear();
                        cx.send_request(prompt("/wari status")).block_task().await?;
                        status = chunks.lock().unwrap().clone();
                        if status.contains("eco2.1 | Idle") {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    result.1 = status;
                    Ok(())
                },
            ),
    )
    .await;
    r.expect("timeout").expect("sesión");
    let _ = child.kill().await;
    result
}

#[tokio::test]
async fn cancelar_en_zed_cancela_el_encargo() {
    let (card, status) = cancel_mid_ask("cancelar-encargo", "ask eco2 sleep 60000").await;
    // Zed recibe la tarjeta final antes que la respuesta al turno.
    assert!(card);
    // El encargado también paró: su turno de 60 s no sigue.
    assert!(status.contains("eco2.1 | Idle"), "{status}");
}

#[tokio::test]
async fn cancelar_espera_a_los_encargos_que_siguen_en_vuelo() {
    // El principal no cancela su llamada MCP y el encargado tarda en parar:
    // la respuesta a Zed espera a que se cierre la tarjeta.
    let (card, status) = cancel_mid_ask("cancelar-sigue", "ask --sigue eco2 terco 2500").await;
    assert!(card);
    assert!(status.contains("eco2.1 | Idle"), "{status}");
}
