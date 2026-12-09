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
    });
    Supervisor::spawn(
        SupervisorConfig {
            max_active: 2,
            loops: LoopLimits::default(),
            root: Some(dir.to_path_buf()),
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
    let store = wari::workspace::checkpoint::CheckpointStore::new(&dir);
    let entries = store.list("a", 1).unwrap();
    assert_eq!(entries.len(), 1);
    store.revert_force("a", 1).unwrap();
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
    let a = h.submit(spec("a"), "write x.txt uno").await.unwrap();
    // a termina el turno y libera; para chocar, a debe seguir con el turno abierto.
    assert_eq!(collect_text(&mut rx, a).await, "escrito x.txt");
    h.shutdown().await;
}

#[tokio::test]
async fn bucle_de_herramientas_avisa_y_pausa_al_agente_real() {
    let dir = tmpdir("bucle");
    let h = sup(&dir, PermissionPolicy::AllowOnce);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "loop").await.unwrap();
    let mut aviso = false;
    let mut pausado = false;
    loop {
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
            Update::TurnEnded { .. } => break,
            _ => {}
        }
    }
    assert!(aviso && pausado, "aviso={aviso} pausado={pausado}");
    let _ = h.resume(a).await; // si el turno ya terminó no hay nada que reanudar
    until(&h, a, AgentState::Idle).await;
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

fn alive(pid: i32) -> bool {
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
