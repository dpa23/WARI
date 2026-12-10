//! Pruebas del supervisor con agentes falsos y reloj pausado.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, mpsc};
use wari::orch::*;

/// Un agente falso: cada turno emite `script` y luego espera `release` (o cancelación).
struct Fake {
    script: Vec<TurnEvent>,
    release: Arc<Notify>,
    cancelled: Arc<Notify>,
    paused: Arc<AtomicBool>,
    shut: Arc<AtomicBool>,
    turns: Arc<AtomicUsize>,
    /// Cancelación recibida congelado: se atiende al reanudar.
    pending_cancel: AtomicBool,
    /// Canal de eventos del turno en curso, para inyectar eventos tardíos.
    events: Arc<Mutex<Option<mpsc::UnboundedSender<TurnEvent>>>>,
    slow_shutdown: Option<Arc<Notify>>,
    /// Al morir no cierra el turno (un descendiente fuera del grupo retiene
    /// la salida del agente).
    deaf: bool,
}

impl Driver for Fake {
    fn prompt(
        &self,
        _text: String,
        events: mpsc::UnboundedSender<TurnEvent>,
    ) -> BoxFuture<'static, TurnEnd> {
        self.turns.fetch_add(1, Ordering::SeqCst);
        *self.events.lock().unwrap() = Some(events.clone());
        let script = self.script.clone();
        let (release, cancelled) = (self.release.clone(), self.cancelled.clone());
        Box::pin(async move {
            for e in script {
                let _ = events.send(e);
            }
            tokio::select! {
                _ = release.notified() => TurnEnd::Completed,
                _ = cancelled.notified() => TurnEnd::Cancelled,
            }
        })
    }
    fn pause(&self) -> Result<(), String> {
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn resume(&self) -> Result<(), String> {
        self.paused.store(false, Ordering::SeqCst);
        if self.pending_cancel.swap(false, Ordering::SeqCst) {
            self.cancelled.notify_one();
        }
        Ok(())
    }
    fn cancel(&self) {
        // Un proceso congelado no lee la cancelación hasta que lo reanudan.
        if self.paused.load(Ordering::SeqCst) {
            self.pending_cancel.store(true, Ordering::SeqCst);
        } else {
            self.cancelled.notify_one();
        }
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.shut.store(true, Ordering::SeqCst);
            if let Some(n) = &self.slow_shutdown {
                n.notified().await;
            }
            if !self.deaf {
                self.cancelled.notify_one();
            }
        })
    }
}

#[derive(Clone, Default)]
struct Probe {
    release: Arc<Notify>,
    paused: Arc<AtomicBool>,
    shut: Arc<AtomicBool>,
    turns: Arc<AtomicUsize>,
    events: Arc<Mutex<Option<mpsc::UnboundedSender<TurnEvent>>>>,
}

struct FakeLauncher {
    script: Vec<TurnEvent>,
    probes: Mutex<Vec<Probe>>,
    /// Si está, cada lanzamiento espera un `notify_one` antes de terminar.
    hold: Option<Arc<Notify>>,
    /// Lanzamientos soltados antes de terminar (abortados por el supervisor).
    dropped: Arc<AtomicUsize>,
    /// Si está, el lanzamiento falla con este motivo.
    fail: Option<String>,
    /// Puertas de escritura recibidas, en orden de lanzamiento.
    gates: Mutex<Vec<Gate>>,
    /// Si está, `shutdown` espera un `notify_one` antes de cortar el turno
    /// (un proceso que tarda en morir).
    slow_shutdown: Option<Arc<Notify>>,
    /// Los agentes lanzados mientras esté activo no cierran su turno al morir.
    deaf: AtomicBool,
}

/// Cuenta un lanzamiento soltado a medias.
struct OnDrop(Arc<AtomicUsize>, bool);

impl Drop for OnDrop {
    fn drop(&mut self) {
        if !self.1 {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Launcher for FakeLauncher {
    fn launch(
        &self,
        _id: AgentId,
        _spec: &AgentSpec,
        gate: Gate,
    ) -> BoxFuture<'static, Result<Arc<dyn Driver>, String>> {
        self.gates.lock().unwrap().push(gate);
        let p = Probe::default();
        self.probes.lock().unwrap().push(p.clone());
        let d = Fake {
            script: self.script.clone(),
            release: p.release,
            cancelled: Arc::new(Notify::new()),
            paused: p.paused,
            shut: p.shut,
            turns: p.turns,
            pending_cancel: AtomicBool::new(false),
            events: p.events,
            slow_shutdown: self.slow_shutdown.clone(),
            deaf: self.deaf.load(Ordering::SeqCst),
        };
        let (hold, dropped) = (self.hold.clone(), self.dropped.clone());
        if let Some(e) = self.fail.clone() {
            return Box::pin(async move { Err(e) });
        }
        Box::pin(async move {
            let mut done = OnDrop(dropped, false);
            if let Some(h) = hold {
                h.notified().await;
            }
            done.1 = true;
            Ok(Arc::new(d) as Arc<dyn Driver>)
        })
    }
}

fn spec(name: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        profile: "fake".into(),
        can_edit: true,
        budget: Budget::default(),
    }
}

fn sup(script: Vec<TurnEvent>, max_active: usize) -> (Handle, Arc<FakeLauncher>) {
    sup_with(script, max_active, None)
}

fn sup_with(
    script: Vec<TurnEvent>,
    max_active: usize,
    hold: Option<Arc<Notify>>,
) -> (Handle, Arc<FakeLauncher>) {
    sup_full(script, max_active, hold, None)
}

fn sup_full(
    script: Vec<TurnEvent>,
    max_active: usize,
    hold: Option<Arc<Notify>>,
    root: Option<std::path::PathBuf>,
) -> (Handle, Arc<FakeLauncher>) {
    sup_slow(script, max_active, hold, root, None)
}

/// Como `sup_full`; con `slow_shutdown`, parar a un agente espera esa señal
/// para cortar su turno (un proceso que tarda en morir).
fn sup_slow(
    script: Vec<TurnEvent>,
    max_active: usize,
    hold: Option<Arc<Notify>>,
    root: Option<std::path::PathBuf>,
    slow_shutdown: Option<Arc<Notify>>,
) -> (Handle, Arc<FakeLauncher>) {
    let l = Arc::new(FakeLauncher {
        script,
        probes: Mutex::new(Vec::new()),
        hold,
        dropped: Arc::default(),
        fail: None,
        gates: Mutex::default(),
        slow_shutdown,
        deaf: AtomicBool::new(false),
    });
    let h = Supervisor::spawn(
        SupervisorConfig {
            max_active,
            loops: LoopLimits::default(),
            root,
            snapshots: true,
        },
        l.clone(),
    );
    (h, l)
}

async fn state_of(h: &Handle, id: AgentId) -> AgentState {
    h.status()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == id)
        .unwrap()
        .state
}

async fn until(h: &Handle, id: AgentId, want: AgentState) {
    for _ in 0..500 {
        if state_of(h, id).await == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "{id} no llegó a {want:?}, está en {:?}",
        state_of(h, id).await
    );
}

#[tokio::test]
async fn el_cupo_limita_y_la_cola_es_fifo() {
    let (h, l) = sup(vec![], 2);
    let a = h.submit(spec("a"), "x").await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    let c = h.submit(spec("c"), "x").await.unwrap();
    let d = h.submit(spec("d"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    until(&h, b, AgentState::Running).await;
    assert_eq!(state_of(&h, c).await, AgentState::Queued);
    assert_eq!(state_of(&h, d).await, AgentState::Queued);
    // termina a: entra c (no d)
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, a, AgentState::Idle).await;
    until(&h, c, AgentState::Running).await;
    assert_eq!(state_of(&h, d).await, AgentState::Queued);
    h.shutdown().await;
}

#[tokio::test]
async fn pausar_conserva_el_cupo_y_reanudar_sigue() {
    let (h, l) = sup(vec![], 1);
    let a = h.submit(spec("a"), "x").await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    h.pause(a).await.unwrap();
    assert!(l.probes.lock().unwrap()[0].paused.load(Ordering::SeqCst));
    assert_eq!(state_of(&h, a).await, AgentState::Paused);
    assert_eq!(
        state_of(&h, b).await,
        AgentState::Queued,
        "pausado conserva el cupo"
    );
    assert_eq!(h.pause(a).await, Err(OrchError::State(AgentState::Paused)));
    h.resume(a).await.unwrap();
    assert_eq!(state_of(&h, a).await, AgentState::Running);
    h.shutdown().await;
}

#[tokio::test]
async fn bucle_de_herramientas_pausa_y_avisa() {
    let call = TurnEvent::ToolCall {
        name: "read".into(),
        input: serde_json::json!({"p": "a"}),
    };
    let (h, l) = sup(vec![call.clone(), call.clone(), call], 2);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Paused).await;
    assert!(l.probes.lock().unwrap()[0].paused.load(Ordering::SeqCst));
    let mut visto = false;
    while let Ok(u) = rx.try_recv() {
        if let Update::Notice {
            kind: NoticeKind::Loop,
            ..
        } = u
        {
            visto = true;
        }
    }
    assert!(visto, "debe haber un aviso de bucle");
    h.shutdown().await;
}

#[tokio::test]
async fn choque_de_archivos_pausa_al_segundo() {
    let edit = TurnEvent::Edit {
        path: "src/x.rs".into(),
    };
    let (h, _l) = sup(vec![edit], 2);
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    let b = h.submit(spec("b"), "x").await.unwrap();
    until(&h, b, AgentState::Paused).await;
    assert_eq!(state_of(&h, a).await, AgentState::Running);
    h.shutdown().await;
}

#[tokio::test]
async fn presupuesto_de_tokens_cancela_el_turno() {
    let (h, _l) = sup(vec![TurnEvent::Tokens(500)], 2);
    let mut s = spec("a");
    s.budget.max_tokens = Some(100);
    let a = h.submit(s, "x").await.unwrap();
    until(&h, a, AgentState::Idle).await;
    let snap = &h.status().await.unwrap()[0];
    assert!(snap.usage.tokens >= 500);
    assert_eq!(
        h.prompt(a, "otra").await,
        Err(OrchError::Budget(Exceeded::Tokens))
    );
    h.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn presupuesto_de_tiempo_activo_cancela_y_no_cuenta_la_pausa() {
    let (h, _l) = sup(vec![], 2);
    let mut s = spec("a");
    s.budget.max_active = Some(Duration::from_secs(10));
    let a = h.submit(s, "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    h.pause(a).await.unwrap();
    tokio::time::sleep(Duration::from_secs(60)).await; // en pausa no cuenta
    assert_eq!(state_of(&h, a).await, AgentState::Paused);
    h.resume(a).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await; // 6 + 5 > 10
    until(&h, a, AgentState::Idle).await;
    h.shutdown().await;
}

#[tokio::test]
async fn parar_mata_al_driver_y_libera_el_cupo() {
    let (h, l) = sup(vec![], 1);
    let a = h.submit(spec("a"), "x").await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    h.stop(a).await.unwrap();
    until(&h, b, AgentState::Running).await;
    for _ in 0..100 {
        if l.probes.lock().unwrap()[0].shut.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(l.probes.lock().unwrap()[0].shut.load(Ordering::SeqCst));
    h.shutdown().await;
    assert!(
        l.probes.lock().unwrap()[1].shut.load(Ordering::SeqCst),
        "shutdown cierra a todos"
    );
}

#[tokio::test]
async fn un_segundo_turno_reutiliza_el_driver() {
    let (h, l) = sup(vec![], 2);
    let a = h.submit(spec("a"), "uno").await.unwrap();
    until(&h, a, AgentState::Running).await;
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, a, AgentState::Idle).await;
    h.prompt(a, "dos").await.unwrap();
    until(&h, a, AgentState::Running).await;
    assert_eq!(l.probes.lock().unwrap().len(), 1, "un solo lanzamiento");
    assert_eq!(l.probes.lock().unwrap()[0].turns.load(Ordering::SeqCst), 2);
    h.shutdown().await;
}

#[tokio::test]
async fn cancelar_mientras_se_lanza_lo_aborta_y_un_turno_nuevo_relanza() {
    let hold = Arc::new(Notify::new());
    let (h, l) = sup_with(vec![], 2, Some(hold.clone()));
    let a = h.submit(spec("a"), "uno").await.unwrap();
    // a se está lanzando con el cupo; cancelar aborta el lanzamiento.
    h.cancel(a).await.unwrap();
    assert_eq!(state_of(&h, a).await, AgentState::Idle);
    for _ in 0..200 {
        if l.dropped.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(l.dropped.load(Ordering::SeqCst), 1, "lanzamiento abortado");
    // Un turno nuevo lanza otra vez (y solo una).
    h.prompt(a, "dos").await.unwrap();
    assert_eq!(l.probes.lock().unwrap().len(), 2);
    hold.notify_one();
    until(&h, a, AgentState::Running).await;
    let turns: Vec<_> = l
        .probes
        .lock()
        .unwrap()
        .iter()
        .map(|p| p.turns.load(Ordering::SeqCst))
        .collect();
    assert_eq!(turns, [0, 1]);
    h.shutdown().await;
}

#[tokio::test]
async fn cancelar_el_lanzamiento_suelta_el_cupo_en_el_acto() {
    let hold = Arc::new(Notify::new());
    let (h, _l) = sup_with(vec![], 1, Some(hold.clone()));
    let a = h.submit(spec("a"), "uno").await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    assert_eq!(state_of(&h, b).await, AgentState::Queued);
    h.cancel(a).await.unwrap();
    hold.notify_one(); // solo queda el lanzamiento de b
    until(&h, b, AgentState::Running).await;
    assert_eq!(state_of(&h, a).await, AgentState::Idle);
    h.shutdown().await;
}

#[tokio::test]
async fn parar_o_cerrar_durante_el_lanzamiento_lo_aborta() {
    let hold = Arc::new(Notify::new());
    let (h, l) = sup_with(vec![], 2, Some(hold));
    let a = h.submit(spec("a"), "x").await.unwrap();
    let _b = h.submit(spec("b"), "x").await.unwrap();
    h.stop(a).await.unwrap();
    for _ in 0..200 {
        if l.dropped.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        l.dropped.load(Ordering::SeqCst),
        1,
        "stop aborta el lanzamiento"
    );
    h.shutdown().await;
    assert_eq!(
        l.dropped.load(Ordering::SeqCst),
        2,
        "shutdown espera a los lanzamientos abortados"
    );
}

#[tokio::test(start_paused = true)]
async fn el_plazo_de_tiempo_no_mira_los_turnos() {
    let (h, _l) = sup(vec![], 2);
    let mut s = spec("a");
    s.budget.max_turns = Some(1);
    s.budget.max_active = Some(Duration::from_secs(10));
    let a = h.submit(s, "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    h.pause(a).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    h.resume(a).await.unwrap();
    // El plazo armado al empezar vence a los 10 s de reloj, con 9 s activos:
    // no debe cancelar por haber gastado su único turno.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(state_of(&h, a).await, AgentState::Running);
    tokio::time::sleep(Duration::from_secs(1)).await;
    until(&h, a, AgentState::Idle).await;
    h.shutdown().await;
}

#[tokio::test]
async fn cancelar_en_pausa_reanuda_y_lo_dice() {
    let (h, l) = sup(vec![], 2);
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    h.pause(a).await.unwrap();
    h.cancel(a).await.unwrap();
    until(&h, a, AgentState::Idle).await;
    assert!(!l.probes.lock().unwrap()[0].paused.load(Ordering::SeqCst));
    let mut estados = Vec::new();
    while let Ok(u) = rx.try_recv() {
        if let Update::State { id, state } = u
            && id == a
        {
            estados.push(state);
        }
    }
    assert_eq!(
        estados,
        [
            AgentState::Queued,
            AgentState::Running,
            AgentState::Paused,
            AgentState::Running,
            AgentState::Idle
        ]
    );
    h.shutdown().await;
}

#[tokio::test]
async fn presupuesto_agotado_en_pausa_cancela_igual() {
    let (h, l) = sup(vec![], 2);
    let mut s = spec("a");
    s.budget.max_tokens = Some(100);
    let a = h.submit(s, "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    h.pause(a).await.unwrap();
    // Llegan tokens que ya estaban en vuelo: se agota el presupuesto estando
    // congelado, y la cancelación debe atenderse igual.
    let events = l.probes.lock().unwrap()[0].events.clone();
    let tx = events.lock().unwrap().clone().unwrap();
    tx.send(TurnEvent::Tokens(500)).unwrap();
    until(&h, a, AgentState::Idle).await;
    assert!(!l.probes.lock().unwrap()[0].paused.load(Ordering::SeqCst));
    h.shutdown().await;
}

#[tokio::test]
async fn los_nombres_no_se_repiten() {
    let (h, _l) = sup(vec![], 2);
    let a = h.submit(spec("x"), "x").await.unwrap();
    let b = h.submit(spec("x"), "x").await.unwrap();
    let names: Vec<_> = h
        .status()
        .await
        .unwrap()
        .into_iter()
        .filter(|s| s.id == a || s.id == b)
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["x", "x-2"]);
    h.shutdown().await;
}

#[tokio::test]
async fn el_aviso_llega_antes_del_estado_final() {
    let l = Arc::new(FakeLauncher {
        script: vec![],
        probes: Mutex::new(Vec::new()),
        hold: None,
        dropped: Arc::default(),
        fail: Some("no hay binario".into()),
        gates: Mutex::default(),
        slow_shutdown: None,
        deaf: AtomicBool::new(false),
    });
    let h = Supervisor::spawn(
        SupervisorConfig {
            max_active: 1,
            loops: LoopLimits::default(),
            root: None,
            snapshots: true,
        },
        l,
    );
    let mut rx = h.subscribe();
    let a = h.submit(spec("a"), "x").await.unwrap();
    let mut aviso = false;
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            Update::Notice {
                id,
                kind: NoticeKind::Error,
                ..
            } if id == a => aviso = true,
            Update::State {
                id,
                state: AgentState::Failed,
            } if id == a => break,
            _ => {}
        }
    }
    assert!(
        aviso,
        "quien sigue el turno deja de escuchar en el estado final"
    );
    h.shutdown().await;
}

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("wari-orch-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

#[tokio::test]
async fn la_puerta_de_escritura_solo_abre_dentro_del_proyecto_y_del_turno() {
    let dir = tmp("puerta");
    std::fs::write(dir.join("a.txt"), "x").unwrap();
    std::fs::create_dir_all(dir.join(".wari")).unwrap();
    let (h, l) = sup_full(vec![], 2, None, Some(dir.clone()));
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    let gate = l.gates.lock().unwrap()[0].clone();
    let g = gate.write(&dir.join("a.txt"), b"nuevo").await.unwrap();
    assert_eq!((g.path, g.turn), (dir.join("a.txt"), 1));
    // Relativa: del proyecto.
    assert_eq!(
        gate.write(std::path::Path::new("b.txt"), b"nuevo")
            .await
            .unwrap()
            .path,
        dir.join("b.txt")
    );
    for fuera in [
        std::path::PathBuf::from("/etc/passwd"),
        dir.join("../fuera.txt"),
        dir.join(".wari/config.json"),
    ] {
        assert!(
            gate.write(&fuera, b"nuevo").await.is_err(),
            "{}",
            fuera.display()
        );
    }
    // Symlink dentro del proyecto que apunta fuera: no.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc", dir.join("etc")).unwrap();
        assert!(gate.write(&dir.join("etc/passwd"), b"nuevo").await.is_err());
    }
    // Sin turno en curso, la puerta está cerrada.
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, a, AgentState::Idle).await;
    assert!(gate.write(&dir.join("a.txt"), b"nuevo").await.is_err());
    h.stop(a).await.unwrap();
    assert!(gate.write(&dir.join("a.txt"), b"nuevo").await.is_err());
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn si_falla_el_checkpoint_no_queda_reclamado() {
    let dir = tmp("reclamo");
    std::fs::create_dir_all(dir.join("x")).unwrap();
    let (h, l) = sup_full(vec![], 2, None, Some(dir.clone()));
    let a = h.submit(spec("a"), "x").await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    until(&h, b, AgentState::Running).await;
    let (ga, gb) = {
        let g = l.gates.lock().unwrap();
        (g[0].clone(), g[1].clone())
    };
    // `x` es una carpeta: el checkpoint falla y a no debe quedarse con ella.
    assert!(ga.write(&dir.join("x"), b"nuevo").await.is_err());
    std::fs::remove_dir(dir.join("x")).unwrap();
    gb.write(&dir.join("x"), b"nuevo").await.unwrap();
    assert_eq!(state_of(&h, b).await, AgentState::Running, "sin choque");
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

/// Supervisor con proyecto y dos agentes corriendo; devuelve sus puertas.
async fn two_running(
    dir: &std::path::Path,
) -> (Handle, Arc<FakeLauncher>, AgentId, AgentId, Gate, Gate) {
    two_running_with(dir, None).await
}

/// Espera a que el agente `i` (por orden de lanzamiento) haya recibido
/// `turns` prompts: el prompt sale tras la instantánea, así que con él el
/// turno ya la tiene.
async fn prompted(l: &FakeLauncher, i: usize, turns: usize) {
    for _ in 0..1000 {
        let ready = {
            let p = l.probes.lock().unwrap();
            p.get(i)
                .is_some_and(|p| p.turns.load(Ordering::SeqCst) == turns)
        };
        if ready {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("el agente {i} no recibió el prompt {turns}");
}

/// Envía un evento al turno en curso del agente `i`.
#[cfg(unix)]
fn inject(l: &FakeLauncher, i: usize, e: TurnEvent) {
    let tx = l.probes.lock().unwrap()[i]
        .events
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    tx.send(e).unwrap();
}

async fn two_running_with(
    dir: &std::path::Path,
    slow_shutdown: Option<Arc<Notify>>,
) -> (Handle, Arc<FakeLauncher>, AgentId, AgentId, Gate, Gate) {
    let (h, l) = sup_slow(vec![], 2, None, Some(dir.to_path_buf()), slow_shutdown);
    let a = h.submit(spec("a"), "x").await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    until(&h, b, AgentState::Running).await;
    prompted(&l, 0, 1).await;
    prompted(&l, 1, 1).await;
    let (ga, gb) = {
        let g = l.gates.lock().unwrap();
        (g[0].clone(), g[1].clone())
    };
    (h, l, a, b, ga, gb)
}

fn git_init(dir: &std::path::Path) -> bool {
    std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test]
async fn lo_que_deja_otro_agente_al_terminar_es_el_previo() {
    let dir = tmp("rebase");
    let f = dir.join("a.txt");
    std::fs::write(&f, "v0").unwrap();
    let (h, l, a, b, ga, _gb) = two_running(&dir).await;
    // a escribe por la puerta y termina.
    let g = ga.write(&f, b"de a").await.unwrap();
    std::fs::write(&f, "de a").unwrap();
    ga.written(&g);
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, a, AgentState::Idle).await;
    // b, que empezó antes, escribe por su cuenta y lo informa después.
    std::fs::write(&f, "de b").unwrap();
    let tx = l.probes.lock().unwrap()[1]
        .events
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    tx.send(TurnEvent::Edit { path: f.clone() }).unwrap();
    for _ in 0..200 {
        if h.diff(b, None).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, b, AgentState::Idle).await;
    // Revertir a b deja lo de a, no lo del inicio del turno de b.
    h.revert(b, None, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "de a");
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn por_la_puerta_el_previo_es_el_disco_salvo_que_el_agente_ya_escribiera() {
    let dir = tmp("puerta-previo");
    if !git_init(&dir) {
        return; // sin git
    }
    let (f1, f2) = (dir.join("uno.txt"), dir.join("dos.txt"));
    std::fs::write(&f1, "v0").unwrap();
    std::fs::write(&f2, "v0").unwrap();
    let (h, l, _a, b, _ga, gb) = two_running(&dir).await;
    // El autor cambia uno.txt en pleno turno; b lo reescribe por la puerta.
    std::fs::write(&f1, "del autor").unwrap();
    let g = gb.write(&f1, b"de b").await.unwrap();
    std::fs::write(&f1, "de b").unwrap();
    gb.written(&g);
    // dos.txt: b lo escribe por su cuenta y después llama a la puerta (opencode).
    std::fs::write(&f2, "de b").unwrap();
    let g = gb.write(&f2, b"de b").await.unwrap();
    gb.written(&g);
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, b, AgentState::Idle).await;
    h.revert(b, None, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(&f1).unwrap(), "del autor");
    assert_eq!(std::fs::read_to_string(&f2).unwrap(), "v0");
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn parar_en_pleno_turno_no_suelta_los_archivos_hasta_que_muere() {
    let dir = tmp("parar-propiedad");
    let f = dir.join("a.txt");
    std::fs::write(&f, "v0").unwrap();
    let slow = Arc::new(Notify::new());
    let (h, l, a, b, ga, gb) = two_running_with(&dir, Some(slow.clone())).await;
    let g = ga.write(&f, b"de a").await.unwrap();
    std::fs::write(&f, "de a").unwrap();
    ga.written(&g);
    h.stop(a).await.unwrap();
    // El proceso de a aún no murió y puede escribir: el archivo sigue siendo suyo.
    assert!(gb.write(&f, b"de b").await.is_err());
    until(&h, b, AgentState::Paused).await;
    // Al morir, su turno se sella y b, reanudado, puede seguir.
    let mut updates = h.subscribe();
    slow.notify_one();
    turn_ended(&mut updates, a).await;
    h.resume(b).await.unwrap();
    let g = gb.write(&f, b"de b").await.unwrap();
    std::fs::write(&f, "de b").unwrap();
    gb.written(&g);
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, b, AgentState::Idle).await;
    h.revert(b, None, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "de a");
    // La señal lenta es de todos los agentes del lanzador: b también la espera.
    slow.notify_one();
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[cfg(unix)]
#[tokio::test]
async fn lo_anotado_antes_de_la_instantanea_cede_ante_ella() {
    let dir = tmp("rebase-gen");
    if !git_init(&dir) {
        return; // sin git
    }
    let signals = tmp("rebase-gen-senales");
    let (go, waiting) = (signals.join("go"), signals.join("esperando"));
    // Un filtro de git que retiene la toma en 0-lento.txt (antes que a.txt)
    // hasta que exista `go`, y avisa de que espera.
    let filter = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; cat",
        waiting.display(),
        go.display()
    );
    let ok = std::process::Command::new("git")
        .args(["config", "filter.lento.clean", &filter])
        .current_dir(&dir)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok);
    std::fs::write(dir.join(".gitattributes"), "0-lento.txt filter=lento\n").unwrap();
    std::fs::write(dir.join("0-lento.txt"), "x").unwrap();
    let f = dir.join("a.txt");
    std::fs::write(&f, "v0").unwrap();
    std::fs::write(&go, "").unwrap();
    let (h, l) = sup_full(vec![], 3, None, Some(dir.clone()));
    let a = h.submit(spec("a"), "x").await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    let c = h.submit(spec("c"), "x").await.unwrap();
    for i in 0..3 {
        prompted(&l, i, 1).await;
    }
    let ga = l.gates.lock().unwrap()[0].clone();
    let g = ga.write(&f, b"de a").await.unwrap();
    std::fs::write(&f, "de a").unwrap();
    ga.written(&g);
    for i in [1, 2] {
        l.probes.lock().unwrap()[i].release.notify_one();
    }
    until(&h, b, AgentState::Idle).await;
    until(&h, c, AgentState::Idle).await;
    // La instantánea de c se queda tomándose; la de b espera detrás.
    std::fs::remove_file(&go).unwrap();
    std::fs::remove_file(&waiting).ok();
    h.prompt(c, "x").await.unwrap();
    for _ in 0..1000 {
        if waiting.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(waiting.exists(), "la instantánea de c no empezó");
    h.prompt(b, "x").await.unwrap();
    until(&h, b, AgentState::Running).await;
    // a termina: lo que deja en a.txt se anota para b y c.
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, a, AgentState::Idle).await;
    // El autor cambia a.txt antes de que se tome la instantánea de b.
    std::fs::write(&f, "del autor").unwrap();
    std::fs::write(&go, "").unwrap();
    prompted(&l, 1, 2).await;
    // b escribe por su cuenta y lo informa.
    std::fs::write(&f, "de b").unwrap();
    inject(&l, 1, TurnEvent::Edit { path: f.clone() });
    for _ in 0..200 {
        if h.diff(b, None)
            .await
            .is_ok_and(|(t, d)| t == 2 && !d.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, b, AgentState::Idle).await;
    // El previo de b es su instantánea (lo del autor), no lo anotado antes.
    h.revert(b, None, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "del autor");
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(signals).ok();
}

#[cfg(unix)]
#[tokio::test]
async fn una_fifo_en_el_proyecto_no_congela_al_supervisor() {
    let dir = tmp("fifo");
    let fifo = dir.join("tubo");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        return; // sin mkfifo
    }
    let (h, l) = sup_full(vec![], 1, None, Some(dir.clone()));
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    prompted(&l, 0, 1).await;
    let ga = l.gates.lock().unwrap()[0].clone();
    // Ni la puerta ni el supervisor se quedan esperando a un escritor.
    let r = tokio::time::timeout(Duration::from_secs(5), ga.write(&fifo, b"")).await;
    assert!(r.expect("la puerta se colgó").is_err());
    // Lo que el agente informa (escrito por su cuenta) tampoco.
    inject(&l, 0, TurnEvent::Edit { path: fifo.clone() });
    let s = tokio::time::timeout(Duration::from_secs(5), h.status()).await;
    assert!(s.expect("el supervisor se colgó").is_ok());
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, a, AgentState::Idle).await;
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

/// Espera el final del turno de `id` (como mucho 5 s).
async fn turn_ended(updates: &mut tokio::sync::broadcast::Receiver<Update>, id: AgentId) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Update::TurnEnded { id: i, .. }) = updates.recv().await
                && i == id
            {
                break;
            }
        }
    })
    .await
    .expect("el turno no terminó");
}

/// Avisos de tipo `kind` que quedan en `updates`.
fn notices(updates: &mut tokio::sync::broadcast::Receiver<Update>, kind: NoticeKind) -> usize {
    let mut n = 0;
    while let Ok(u) = updates.try_recv() {
        if matches!(u, Update::Notice { kind: k, .. } if k == kind) {
            n += 1;
        }
    }
    n
}

#[tokio::test]
async fn soltar_la_ultima_asa_cierra_y_mata_a_los_agentes() {
    let (h, l) = sup(vec![], 1);
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    let otra = h.clone();
    drop(h);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Queda una copia: nada se cierra.
    assert!(!l.probes.lock().unwrap()[0].shut.load(Ordering::SeqCst));
    drop(otra);
    let mut shut = false;
    for _ in 0..200 {
        if l.probes.lock().unwrap()[0].shut.load(Ordering::SeqCst) {
            shut = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(shut, "el supervisor no cerró al soltar la última asa");
}

#[tokio::test]
async fn revertir_espera_a_que_el_agente_parado_cierre_su_turno() {
    let dir = tmp("revert-parado");
    let f = dir.join("a.txt");
    std::fs::write(&f, "v0").unwrap();
    let slow = Arc::new(Notify::new());
    let (h, _l, a, _b, ga, _gb) = two_running_with(&dir, Some(slow.clone())).await;
    let g = ga.write(&f, b"de a").await.unwrap();
    std::fs::write(&f, "de a").unwrap();
    ga.written(&g);
    let mut updates = h.subscribe();
    h.stop(a).await.unwrap();
    // Su proceso aún puede escribir y el turno no se selló.
    let e = h.revert(a, None, false).await.unwrap_err();
    assert!(e.contains("terminando"), "{e}");
    slow.notify_one();
    turn_ended(&mut updates, a).await;
    h.revert(a, None, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "v0");
    // La señal lenta es de todos los agentes del lanzador: b también la espera.
    slow.notify_one();
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn un_turno_que_el_driver_no_cierra_no_retiene_los_archivos() {
    let dir = tmp("sordo");
    let f = dir.join("a.txt");
    std::fs::write(&f, "v0").unwrap();
    let (h, l) = sup_full(vec![], 2, None, Some(dir.clone()));
    l.deaf.store(true, Ordering::SeqCst);
    let a = h.submit(spec("a"), "x").await.unwrap();
    prompted(&l, 0, 1).await;
    l.deaf.store(false, Ordering::SeqCst);
    let b = h.submit(spec("b"), "x").await.unwrap();
    prompted(&l, 1, 1).await;
    let (ga, gb) = {
        let g = l.gates.lock().unwrap();
        (g[0].clone(), g[1].clone())
    };
    let g = ga.write(&f, b"de a").await.unwrap();
    std::fs::write(&f, "de a").unwrap();
    ga.written(&g);
    let mut updates = h.subscribe();
    h.stop(a).await.unwrap();
    // Muerto el proceso, el turno se da por acabado aunque el driver no lo cierre.
    turn_ended(&mut updates, a).await;
    gb.write(&f, b"de b").await.unwrap();
    assert_eq!(state_of(&h, b).await, AgentState::Running, "sin choque");
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn revertir_no_pisa_archivos_de_otro_turno_en_curso() {
    let dir = tmp("revert-ajeno");
    let f = dir.join("a.txt");
    std::fs::write(&f, "v0").unwrap();
    let (h, l, a, b, ga, gb) = two_running(&dir).await;
    let g = ga.write(&f, b"de a").await.unwrap();
    std::fs::write(&f, "de a").unwrap();
    ga.written(&g);
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, a, AgentState::Idle).await;
    // b, en pleno turno, toma a.txt: revertir a no lo pisa, ni con --force.
    let g = gb.write(&f, b"de b").await.unwrap();
    std::fs::write(&f, "de b").unwrap();
    gb.written(&g);
    let e = h.revert(a, None, true).await.unwrap_err();
    assert!(e.contains("a.txt (de b)"), "{e}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "de b");
    // Terminado b, sí.
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, b, AgentState::Idle).await;
    h.revert(a, None, true).await.unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "v0");
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn el_presupuesto_agotado_avisa_una_vez() {
    let (h, _l) = sup(
        vec![
            TurnEvent::Tokens(500),
            TurnEvent::Tokens(500),
            TurnEvent::Tokens(500),
        ],
        2,
    );
    let mut updates = h.subscribe();
    let mut s = spec("a");
    s.budget.max_tokens = Some(100);
    let a = h.submit(s, "x").await.unwrap();
    until(&h, a, AgentState::Idle).await;
    assert_eq!(notices(&mut updates, NoticeKind::Budget), 1);
    h.shutdown().await;
}

#[tokio::test]
async fn un_choque_avisa_una_vez_por_archivo_y_turno() {
    let dir = tmp("choque-uno");
    let f = dir.join("a.txt");
    std::fs::write(&f, "v0").unwrap();
    let (h, _l, _a, b, ga, gb) = two_running(&dir).await;
    let mut updates = h.subscribe();
    let g = ga.write(&f, b"de a").await.unwrap();
    ga.written(&g);
    assert!(gb.write(&f, b"de b").await.is_err());
    until(&h, b, AgentState::Paused).await;
    assert!(gb.write(&f, b"de b").await.is_err());
    assert_eq!(notices(&mut updates, NoticeKind::Conflict), 1);
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn arrancar_sin_turno_no_ocupa_cupo() {
    let (h, l) = sup(vec![], 1);
    let a = h.start(spec("a")).await.unwrap();
    assert_eq!(state_of(&h, a).await, AgentState::Idle);
    // El cupo sigue libre: otro agente corre ya.
    let b = h.submit(spec("b"), "x").await.unwrap();
    until(&h, b, AgentState::Running).await;
    // El primer turno de `a` espera al cupo y reutiliza su lanzamiento.
    h.prompt(a, "x").await.unwrap();
    assert_eq!(state_of(&h, a).await, AgentState::Queued);
    let b_probe = l.probes.lock().unwrap().len() - 1;
    l.probes.lock().unwrap()[b_probe].release.notify_one();
    until(&h, a, AgentState::Running).await;
    assert_eq!(l.probes.lock().unwrap().len(), 2, "a se lanzó una sola vez");
    h.shutdown().await;
}

#[tokio::test]
async fn el_primer_turno_aprovecha_el_lanzamiento_en_curso() {
    let hold = Arc::new(Notify::new());
    let (h, l) = sup_with(vec![], 1, Some(hold.clone()));
    let a = h.start(spec("a")).await.unwrap();
    h.prompt(a, "x").await.unwrap();
    // Toma el cupo mientras se lanza; otro agente espera.
    let b = h.submit(spec("b"), "x").await.unwrap();
    assert_eq!(state_of(&h, b).await, AgentState::Queued);
    hold.notify_one();
    until(&h, a, AgentState::Running).await;
    assert_eq!(l.probes.lock().unwrap().len(), 1, "un solo lanzamiento");
    prompted(&l, 0, 1).await;
    assert_eq!(state_of(&h, b).await, AgentState::Queued);
    h.shutdown().await;
}

#[tokio::test]
async fn un_lanzamiento_sin_cupo_no_arranca_su_turno_al_terminar() {
    let hold = Arc::new(Notify::new());
    let (h, l) = sup_with(vec![], 1, Some(hold.clone()));
    let a = h.start(spec("a")).await.unwrap();
    let b = h.submit(spec("b"), "x").await.unwrap();
    // `a` recibe su turno sin cupo (lo tiene `b`) mientras se lanza.
    h.prompt(a, "x").await.unwrap();
    hold.notify_one();
    hold.notify_one();
    until(&h, b, AgentState::Running).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(state_of(&h, a).await, AgentState::Queued);
    assert_eq!(l.probes.lock().unwrap()[0].turns.load(Ordering::SeqCst), 0);
    h.shutdown().await;
}

#[tokio::test]
async fn un_encargo_cede_el_cupo_del_padre_y_pasa_delante() {
    let (h, l) = sup(vec![], 1);
    let p = h.submit(spec("p"), "x").await.unwrap();
    until(&h, p, AgentState::Running).await;
    let c = h.start(spec("c")).await.unwrap();
    let q = h.submit(spec("q"), "x").await.unwrap();
    assert_eq!(state_of(&h, q).await, AgentState::Queued);
    let d = h.delegate(p, c, "ayuda").await.unwrap();
    assert_eq!((d.parent, d.child), (p, c));
    // Con cupo 1, el encargo corre: el padre que espera cede el suyo, y el
    // encargo pasa delante de `q`.
    until(&h, c, AgentState::Running).await;
    assert_eq!(state_of(&h, q).await, AgentState::Queued);
    assert_eq!(state_of(&h, p).await, AgentState::Running);
    // Al terminar el encargo, el padre recupera su cupo antes que la cola.
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, c, AgentState::Idle).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(state_of(&h, q).await, AgentState::Queued);
    // Cerrar un encargo ya cerrado no cambia nada.
    h.undelegate(d);
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, q, AgentState::Running).await;
    h.shutdown().await;
}

#[tokio::test]
async fn el_encargado_edita_los_archivos_de_quien_espera() {
    let edit = TurnEvent::Edit {
        path: "src/x.rs".into(),
    };
    let (h, l) = sup(vec![edit], 2);
    let p = h.submit(spec("p"), "x").await.unwrap();
    until(&h, p, AgentState::Running).await;
    let c = h.start(spec("c")).await.unwrap();
    h.delegate(p, c, "arregla x").await.unwrap();
    until(&h, c, AgentState::Running).await;
    // Sin préstamo, el choque lo pausaría.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(state_of(&h, c).await, AgentState::Running);
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, c, AgentState::Idle).await;
    // El archivo volvió a `p`: otro agente choca con él.
    let q = h.submit(spec("q"), "x").await.unwrap();
    until(&h, q, AgentState::Paused).await;
    h.shutdown().await;
}

#[tokio::test]
async fn los_encargos_en_ciclo_o_demasiado_hondos_se_rechazan() {
    let (h, _l) = sup(vec![], 5);
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    let mut ids = Vec::new();
    for n in ["b", "c", "d", "e"] {
        ids.push(h.start(spec(n)).await.unwrap());
    }
    let (b, c, d, e) = (ids[0], ids[1], ids[2], ids[3]);
    h.delegate(a, b, "1").await.unwrap();
    until(&h, b, AgentState::Running).await;
    // Ocupado: el encargo tendría que esperar.
    assert_eq!(
        h.delegate(a, b, "otra vez").await,
        Err(OrchError::State(AgentState::Running))
    );
    // `a` espera a `b`: que `b` le encargue algo a `a` sería un ciclo.
    assert!(matches!(
        h.delegate(b, a, "vuelta").await,
        Err(OrchError::Delegation(_))
    ));
    assert!(matches!(
        h.delegate(b, b, "a mí").await,
        Err(OrchError::Delegation(_))
    ));
    h.delegate(b, c, "2").await.unwrap();
    until(&h, c, AgentState::Running).await;
    h.delegate(c, d, "3").await.unwrap();
    until(&h, d, AgentState::Running).await;
    // `d` ya está a tres encargos del autor.
    assert!(matches!(
        h.delegate(d, e, "4").await,
        Err(OrchError::Delegation(_))
    ));
    assert_eq!(state_of(&h, e).await, AgentState::Idle);
    h.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn el_reloj_del_padre_no_corre_mientras_espera() {
    let (h, l) = sup(vec![], 2);
    let mut s = spec("p");
    s.budget.max_active = Some(Duration::from_secs(10));
    let p = h.submit(s, "x").await.unwrap();
    until(&h, p, AgentState::Running).await;
    let c = h.start(spec("c")).await.unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    h.delegate(p, c, "tarda").await.unwrap();
    until(&h, c, AgentState::Running).await;
    tokio::time::sleep(Duration::from_secs(60)).await; // esperando no cuenta
    assert_eq!(state_of(&h, p).await, AgentState::Running);
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, c, AgentState::Idle).await;
    tokio::time::sleep(Duration::from_secs(5)).await; // 6 + 5 > 10
    until(&h, p, AgentState::Idle).await;
    h.shutdown().await;
}

#[tokio::test]
async fn esperar_a_un_agente_ocupado_cede_el_cupo() {
    let (h, l) = sup(vec![], 1);
    let p = h.submit(spec("p"), "x").await.unwrap();
    until(&h, p, AgentState::Running).await;
    // `c` espera en la cola: el único cupo es de `p`.
    let c = h.submit(spec("c"), "lo suyo").await.unwrap();
    assert_eq!(state_of(&h, c).await, AgentState::Queued);
    assert_eq!(
        h.delegate(p, c, "ayuda").await,
        Err(OrchError::State(AgentState::Queued))
    );
    // Mientras `p` espera a que `c` quede libre, cede su cupo: `c` arranca.
    let w = h.park(p, c).await.unwrap();
    until(&h, c, AgentState::Running).await;
    // Esperar a quien te espera es un ciclo, con encargo o sin él.
    assert!(matches!(
        h.delegate(c, p, "vuelta").await,
        Err(OrchError::Delegation(_))
    ));
    assert!(matches!(h.park(c, p).await, Err(OrchError::Delegation(_))));
    // Libre ya, `p` deja de esperar y le encarga su turno.
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, c, AgentState::Idle).await;
    h.undelegate(w);
    h.delegate(p, c, "ayuda").await.unwrap();
    until(&h, c, AgentState::Running).await;
    h.shutdown().await;
}

#[tokio::test]
async fn cancelar_el_turno_en_cola_no_aborta_el_arranque_de_una_sesion() {
    let hold = Arc::new(Notify::new());
    let (h, l) = sup_with(vec![], 1, Some(hold.clone()));
    // Lanzado con `start` (la instancia de una sesión), recibe un turno
    // mientras arranca y se cancela antes de que empiece.
    let a = h.start(spec("a")).await.unwrap();
    h.prompt(a, "x").await.unwrap();
    h.cancel(a).await.unwrap();
    assert_eq!(state_of(&h, a).await, AgentState::Idle);
    // El arranque sigue y el siguiente turno lo aprovecha.
    hold.notify_one();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(l.dropped.load(Ordering::SeqCst), 0, "arranque abortado");
    assert_eq!(state_of(&h, a).await, AgentState::Idle);
    h.prompt(a, "y").await.unwrap();
    until(&h, a, AgentState::Running).await;
    assert_eq!(l.probes.lock().unwrap().len(), 1, "un solo lanzamiento");
    h.shutdown().await;
}

/// Sondea `fut` una sola vez, sin ceder el hilo a otras tareas.
fn poll_once<F: std::future::Future + Unpin>(fut: &mut F) -> std::task::Poll<F::Output> {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    std::pin::Pin::new(fut).poll(&mut cx)
}

#[tokio::test]
async fn un_encargo_cuya_respuesta_nadie_espera_se_deshace() {
    let (h, l) = sup(vec![], 1);
    let p = h.submit(spec("p"), "x").await.unwrap();
    until(&h, p, AgentState::Running).await;
    let c = h.start(spec("c")).await.unwrap();
    // Quien encarga se suelta antes de que el supervisor responda: un solo
    // sondeo manda la orden (el supervisor aún no corre).
    {
        let fut = h.delegate(p, c, "uno");
        tokio::pin!(fut);
        assert!(poll_once(&mut fut).is_pending());
    }
    // El supervisor deshace el encargo y cancela su turno.
    tokio::time::sleep(Duration::from_millis(30)).await;
    until(&h, c, AgentState::Idle).await;
    // Ahora se suelta después de la respuesta, sin haberla leído.
    {
        let fut = h.delegate(p, c, "dos");
        tokio::pin!(fut);
        assert!(poll_once(&mut fut).is_pending());
        until(&h, c, AgentState::Running).await;
    }
    until(&h, c, AgentState::Idle).await;
    // `p` ya no espera: vuelve a ocupar su cupo y `q` no corre.
    let q = h.submit(spec("q"), "x").await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(state_of(&h, q).await, AgentState::Queued);
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, q, AgentState::Running).await;
    h.shutdown().await;
}

#[tokio::test]
async fn cancelar_mientras_se_toma_la_instantanea_cierra_el_turno() {
    let dir = tmp("cancela-instantanea");
    if !git_init(&dir) {
        return; // sin git
    }
    std::fs::write(dir.join("a.txt"), "v0").unwrap();
    let (h, l) = sup_full(vec![], 1, None, Some(dir.clone()));
    let mut updates = h.subscribe();
    let a = h.submit(spec("a"), "x").await.unwrap();
    // En cuanto arranca el turno, antes de que git acabe la instantánea:
    // el prompt sale después.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Update::State {
                id,
                state: AgentState::Running,
            }) = updates.recv().await
                && id == a
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    h.cancel_now(a);
    turn_ended(&mut updates, a).await;
    until(&h, a, AgentState::Idle).await;
    assert_eq!(
        l.probes.lock().unwrap()[0].turns.load(Ordering::SeqCst),
        0,
        "el prompt salió"
    );
    // El cupo quedó libre.
    let b = h.submit(spec("b"), "x").await.unwrap();
    until(&h, b, AgentState::Running).await;
    h.shutdown().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn quien_no_esta_en_su_turno_no_puede_encargar() {
    let (h, _l) = sup(vec![], 2);
    let p = h.start(spec("p")).await.unwrap();
    let c = h.start(spec("c")).await.unwrap();
    // El error habla de `p`, en reposo; no es el estado de `c`.
    assert!(matches!(
        h.delegate(p, c, "x").await,
        Err(OrchError::Delegation(_))
    ));
    assert!(matches!(h.park(p, c).await, Err(OrchError::Delegation(_))));
    h.shutdown().await;
}

#[tokio::test]
async fn si_quien_encargo_acaba_su_turno_el_encargo_se_cancela() {
    let (h, l) = sup(vec![], 2);
    let p = h.submit(spec("p"), "x").await.unwrap();
    until(&h, p, AgentState::Running).await;
    let c = h.start(spec("c")).await.unwrap();
    let d = h.delegate(p, c, "largo").await.unwrap();
    assert_eq!(d.turn, 1);
    until(&h, c, AgentState::Running).await;
    prompted(&l, 1, 1).await;
    // `p` acaba sin esperar la respuesta: nadie la espera ya.
    l.probes.lock().unwrap()[0].release.notify_one();
    until(&h, p, AgentState::Idle).await;
    until(&h, c, AgentState::Idle).await;
    // El siguiente encargo es su segundo turno.
    h.prompt(p, "y").await.unwrap();
    until(&h, p, AgentState::Running).await;
    prompted(&l, 0, 2).await;
    assert_eq!(h.delegate(p, c, "otro").await.unwrap().turn, 2);
    h.shutdown().await;
}

#[tokio::test]
async fn lo_prestado_en_cadena_vuelve_al_primero_aunque_el_del_medio_acabe_antes() {
    let edit = TurnEvent::Edit {
        path: "src/x.rs".into(),
    };
    let (h, l) = sup(vec![edit], 2);
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    let b = h.start(spec("b")).await.unwrap();
    let c = h.start(spec("c")).await.unwrap();
    h.delegate(a, b, "1").await.unwrap();
    until(&h, b, AgentState::Running).await;
    prompted(&l, 1, 1).await;
    h.delegate(b, c, "2").await.unwrap();
    until(&h, c, AgentState::Running).await;
    prompted(&l, 2, 1).await;
    // x.rs pasó de `a` a `b` y de `b` a `c`, sin choques.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(state_of(&h, c).await, AgentState::Running);
    // `b` acaba antes que `c`: el turno de `c` se cancela y x.rs vuelve a `a`.
    l.probes.lock().unwrap()[1].release.notify_one();
    until(&h, b, AgentState::Idle).await;
    until(&h, c, AgentState::Idle).await;
    let q = h.submit(spec("q"), "x").await.unwrap();
    until(&h, q, AgentState::Paused).await;
    h.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn parar_al_encargado_devuelve_ya_lo_prestado() {
    let x = || TurnEvent::Edit {
        path: "src/x.rs".into(),
    };
    let slow = Arc::new(Notify::new());
    let (h, l) = sup_slow(vec![], 2, None, None, Some(slow.clone()));
    let a = h.submit(spec("a"), "x").await.unwrap();
    until(&h, a, AgentState::Running).await;
    prompted(&l, 0, 1).await;
    inject(&l, 0, x());
    let b = h.start(spec("b")).await.unwrap();
    h.delegate(a, b, "1").await.unwrap();
    until(&h, b, AgentState::Running).await;
    prompted(&l, 1, 1).await;
    inject(&l, 1, x());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(state_of(&h, b).await, AgentState::Running);
    // `b` tarda en morir, pero lo que tomó prestado vuelve ya a `a`, que
    // sigue su turno: no choca con su propio archivo.
    h.stop(b).await.unwrap();
    inject(&l, 0, x());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(state_of(&h, a).await, AgentState::Running);
    slow.notify_one();
    slow.notify_one();
    h.shutdown().await;
}
