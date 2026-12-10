//! La cara sur contra el agente de eco real (`wari acp --echo`) como hijo.

use std::sync::Arc;
use std::time::Duration;

use wari::acp_south::registry::{Profile, Registry};
use wari::acp_south::{PermissionPolicy, SouthLauncher};
use wari::orch::*;

fn tmpdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("wari-south-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn sup(dir: &std::path::Path, policy: PermissionPolicy) -> Handle {
    let mut registry = Registry::default();
    registry.insert(Profile::new(
        "echo",
        env!("CARGO_BIN_EXE_wari"),
        &["acp", "--echo"],
    ));
    let launcher = Arc::new(SouthLauncher {
        registry,
        guard: Some(env!("CARGO_BIN_EXE_wari").into()),
        cwd: dir.to_path_buf(),
        permissions: policy,
        hub: Arc::default(),
        setup: None,
    });
    Supervisor::spawn(
        SupervisorConfig {
            max_active: 2,
            loops: LoopLimits::default(),
            root: Some(dir.to_path_buf()),
            snapshots: true,
        },
        launcher,
    )
}

fn spec(name: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        profile: "echo".into(),
        can_edit: true,
        budget: Budget::default(),
    }
}

async fn until(h: &Handle, id: AgentId, want: AgentState) {
    for _ in 0..1000 {
        let st = h
            .status()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap();
        if st.state == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{id} no llegó a {want:?}");
}

async fn collect_text(rx: &mut tokio::sync::broadcast::Receiver<Update>, id: AgentId) -> String {
    let mut out = String::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timeout")
            .unwrap()
        {
            Update::Event {
                id: i,
                event: TurnEvent::Text(t),
            } if i == id => out.push_str(&t),
            Update::TurnEnded { id: i, .. } if i == id => return out,
            _ => {}
        }
    }
}

#[tokio::test]
async fn un_turno_completo_con_eco() {
    let dir = tmpdir("eco");
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "hola mundo").await.unwrap();
    assert_eq!(collect_text(&mut rx, a).await, "eco: hola mundo");
    until(&h, a, AgentState::Idle).await;
    h.prompt(a, "ping").await.unwrap();
    assert_eq!(collect_text(&mut rx, a).await, "pong");
    h.shutdown().await;
}

#[tokio::test]
async fn la_escritura_pasa_por_checkpoint_y_se_puede_revertir() {
    let dir = tmpdir("write");
    std::fs::write(dir.join("a.txt"), "original").unwrap();
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "write a.txt nuevo").await.unwrap();
    assert_eq!(collect_text(&mut rx, a).await, "escrito a.txt");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "nuevo");
    // El checkpoint guardó el contenido previo.
    until(&h, a, AgentState::Idle).await;
    let (turn, files) = h.diff(a, None).await.unwrap();
    assert_eq!((turn, files.len()), (1, 1));
    assert_eq!(files[0].path, "a.txt");
    h.revert(a, Some(1), false).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "original"
    );
    h.shutdown().await;
}

#[tokio::test]
async fn dos_agentes_no_escriben_el_mismo_archivo() {
    let dir = tmpdir("choque");
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    // a escribe x.txt y mantiene su turno abierto: el archivo sigue siendo suyo.
    let a = h.submit(spec("a"), "hold 20000 x.txt uno").await.unwrap();
    loop {
        if let Update::Event {
            id,
            event: TurnEvent::Text(t),
        } = recv(&mut rx).await
            && id == a
        {
            assert_eq!(t, "escrito x.txt");
            break;
        }
    }
    let b = h.submit(spec("b"), "write x.txt dos").await.unwrap();
    // b choca: aviso y pausa; su escritura no llega a disco.
    let (mut aviso, mut pausado) = (false, false);
    while !(aviso && pausado) {
        match recv(&mut rx).await {
            Update::Notice {
                id,
                kind: NoticeKind::Conflict,
                ..
            } if id == b => aviso = true,
            Update::State {
                id,
                state: AgentState::Paused,
            } if id == b => pausado = true,
            _ => {}
        }
    }
    assert_eq!(std::fs::read_to_string(dir.join("x.txt")).unwrap(), "uno");
    // Reanudado, b recibe la negativa.
    h.resume(b).await.unwrap();
    let t = collect_text(&mut rx, b).await;
    assert!(t.starts_with("no se pudo escribir x.txt"), "{t}");
    assert_eq!(std::fs::read_to_string(dir.join("x.txt")).unwrap(), "uno");
    h.cancel(a).await.unwrap();
    until(&h, a, AgentState::Idle).await;
    h.shutdown().await;
}

#[tokio::test]
async fn la_lectura_no_sale_del_proyecto() {
    let dir = tmpdir("leer");
    std::fs::write(dir.join("a.txt"), "hola").unwrap();
    let fuera = std::env::temp_dir().join(format!("wari-south-fuera-{}", std::process::id()));
    std::fs::write(&fuera, "secreto").unwrap();
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    let a = h
        .submit(spec("a"), &format!("read {}", dir.join("a.txt").display()))
        .await
        .unwrap();
    assert_eq!(collect_text(&mut rx, a).await, "leído: hola");
    until(&h, a, AgentState::Idle).await;
    h.prompt(a, &format!("read {}", fuera.display()))
        .await
        .unwrap();
    let t = collect_text(&mut rx, a).await;
    assert!(t.starts_with("no se pudo leer"), "{t}");
    std::fs::remove_file(fuera).ok();
    h.shutdown().await;
}

async fn recv(rx: &mut tokio::sync::broadcast::Receiver<Update>) -> Update {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("timeout")
        .unwrap()
}

#[tokio::test]
async fn bucle_de_herramientas_avisa_y_pausa_al_agente_real() {
    let dir = tmpdir("bucle");
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "loop 1500").await.unwrap();
    let mut aviso = false;
    let mut pausado = false;
    // El SIGSTOP puede llegar antes o después de que el eco termine su turno:
    // si llega antes, el turno no acaba hasta reanudar.
    while !(aviso && pausado) {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timeout")
            .unwrap()
        {
            Update::Notice {
                kind: NoticeKind::Loop,
                ..
            } => aviso = true,
            Update::State {
                state: AgentState::Paused,
                ..
            } => pausado = true,
            _ => {}
        }
    }
    let _ = h.resume(a).await; // si el turno ya terminó no hay nada que reanudar
    until(&h, a, AgentState::Idle).await;
    // Y el agente sigue sano: otro turno funciona (no quedó congelado). Una
    // suscripción nueva: la anterior aún guarda eventos del turno del bucle.
    let mut rx2 = h.subscribe();
    h.prompt(a, "ping").await.unwrap();
    assert_eq!(collect_text(&mut rx2, a).await, "pong");
    h.shutdown().await;
}

#[tokio::test]
async fn cancelar_un_turno_largo() {
    let dir = tmpdir("cancel");
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let a = h.submit(spec("a"), "sleep 60000").await.unwrap();
    until(&h, a, AgentState::Running).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.cancel(a).await.unwrap();
    until(&h, a, AgentState::Idle).await;
    h.shutdown().await;
}

#[tokio::test]
async fn shutdown_no_deja_huerfanos() {
    let dir = tmpdir("huerfanos");
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "spawn").await.unwrap();
    let t = collect_text(&mut rx, a).await;
    let pid: i32 = t
        .trim_start_matches("nieto ")
        .trim()
        .parse()
        .expect("pid del nieto");
    assert!(alive(pid), "el nieto debe estar vivo antes");
    h.shutdown().await;
    for _ in 0..200 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("el nieto {pid} sigue vivo tras shutdown");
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

#[tokio::test]
async fn permisos_segun_politica() {
    let dir = tmpdir("perm");
    let h = sup(&dir, PermissionPolicy::Deny);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "perm").await.unwrap();
    assert_eq!(collect_text(&mut rx, a).await, "permiso: no");
    h.shutdown().await;
}

#[tokio::test]
async fn escribir_en_una_carpeta_nueva_la_crea() {
    let dir = tmpdir("carpeta");
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    let a = h
        .submit(spec("a"), "write src/nuevo/mod.rs hola")
        .await
        .unwrap();
    assert_eq!(collect_text(&mut rx, a).await, "escrito src/nuevo/mod.rs");
    assert_eq!(
        std::fs::read_to_string(dir.join("src/nuevo/mod.rs")).unwrap(),
        "hola"
    );
    until(&h, a, AgentState::Idle).await;
    // Revertir borra el archivo creado.
    h.revert(a, Some(1), false).await.unwrap();
    assert!(!dir.join("src/nuevo/mod.rs").exists());
    h.shutdown().await;
}
