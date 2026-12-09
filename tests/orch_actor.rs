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
}

impl Driver for Fake {
    fn prompt(
        &self,
        _text: String,
        events: mpsc::UnboundedSender<TurnEvent>,
    ) -> BoxFuture<'_, TurnEnd> {
        Box::pin(async move {
            self.turns.fetch_add(1, Ordering::SeqCst);
            for e in &self.script {
                let _ = events.send(e.clone());
            }
            tokio::select! {
                _ = self.release.notified() => TurnEnd::Completed,
                _ = self.cancelled.notified() => TurnEnd::Cancelled,
            }
        })
    }
    fn pause(&self) -> Result<(), String> {
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn resume(&self) -> Result<(), String> {
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn cancel(&self) {
        self.cancelled.notify_one();
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.shut.store(true, Ordering::SeqCst);
            self.cancelled.notify_one();
        })
    }
}

#[derive(Clone, Default)]
struct Probe {
    release: Arc<Notify>,
    paused: Arc<AtomicBool>,
    shut: Arc<AtomicBool>,
    turns: Arc<AtomicUsize>,
}

struct FakeLauncher {
    script: Vec<TurnEvent>,
    probes: Mutex<Vec<Probe>>,
}

impl Launcher for FakeLauncher {
    fn launch(
        &self,
        _id: AgentId,
        _spec: &AgentSpec,
        _gate: Gate,
    ) -> BoxFuture<'static, Result<Arc<dyn Driver>, String>> {
        let p = Probe::default();
        self.probes.lock().unwrap().push(p.clone());
        let d = Fake {
            script: self.script.clone(),
            release: p.release,
            cancelled: Arc::new(Notify::new()),
            paused: p.paused,
            shut: p.shut,
            turns: p.turns,
        };
        Box::pin(async move { Ok(Arc::new(d) as Arc<dyn Driver>) })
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
    let l = Arc::new(FakeLauncher {
        script,
        probes: Mutex::new(Vec::new()),
    });
    let h = Supervisor::spawn(
        SupervisorConfig {
            max_active,
            loops: LoopLimits::default(),
            root: None,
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
