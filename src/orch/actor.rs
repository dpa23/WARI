//! El actor supervisor. Una sola tarea posee `State`; todo lo demás habla con
//! ella por `mpsc` (+ `oneshot` para respuestas) y escucha por `broadcast`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;

use super::budget::{Budget, Usage};
use super::loop_detect::{LoopDetector, LoopKind, LoopLimits};
use super::{
    AgentId, AgentSpec, AgentState, Driver, Launcher, NoticeKind, OrchError, Snapshot, TurnEnd,
    TurnEvent, Update,
};
use crate::workspace::checkpoint::{Base, CheckpointStore, DiffEntry, RevertedFile};
use crate::workspace::open_regular;
use crate::workspace::owner::OwnerTable;
use crate::workspace::snapshot::{Prev, Snapshots};

#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Agentes con turno corriendo (o pausado) a la vez.
    pub max_active: usize,
    pub loops: LoopLimits,
    /// Raíz del proyecto: activa propiedad por ruta relativa y checkpoints.
    pub root: Option<std::path::PathBuf>,
    /// Instantánea git del proyecto al empezar cada turno (si la raíz está
    /// en un repositorio): da el contenido previo aunque el agente escriba
    /// por su cuenta.
    pub snapshots: bool,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            max_active: 2,
            loops: LoopLimits::default(),
            root: None,
            snapshots: true,
        }
    }
}

type Reply<T> = oneshot::Sender<Result<T, OrchError>>;

enum Cmd {
    Submit {
        spec: AgentSpec,
        prompt: String,
        reply: Reply<AgentId>,
    },
    Start {
        spec: AgentSpec,
        reply: Reply<AgentId>,
    },
    Prompt {
        id: AgentId,
        text: String,
        reply: Reply<()>,
    },
    Delegate {
        parent: AgentId,
        child: AgentId,
        text: String,
        reply: Reply<Delegation>,
    },
    Park {
        parent: AgentId,
        child: AgentId,
        reply: Reply<Delegation>,
    },
    Undelegate {
        ticket: u64,
    },
    Pause {
        id: AgentId,
        reply: Reply<()>,
    },
    Resume {
        id: AgentId,
        reply: Reply<()>,
    },
    Cancel {
        id: AgentId,
        reply: Reply<()>,
    },
    Stop {
        id: AgentId,
        reply: Reply<()>,
    },
    Status {
        reply: oneshot::Sender<Vec<Snapshot>>,
    },
    Written {
        id: AgentId,
        path: std::path::PathBuf,
        turn: u32,
    },
    /// La instantánea del turno está lista: ya se puede enviar el prompt.
    TurnTree {
        id: AgentId,
        seq: u64,
        tree: Result<String, String>,
        /// Generación de `rebase` leída justo antes de que git leyera el
        /// disco: lo anotado hasta entonces ya está en la instantánea.
        gen_before: u64,
        text: String,
    },
    Diff {
        id: AgentId,
        turn: Option<u32>,
        reply: oneshot::Sender<Result<(u32, Vec<DiffEntry>), String>>,
    },
    Revert {
        id: AgentId,
        turn: Option<u32>,
        force: bool,
        reply: oneshot::Sender<Result<(u32, Vec<RevertedFile>), String>>,
    },
    GateWrite {
        id: AgentId,
        path: std::path::PathBuf,
        /// Lo que se va a escribir: si ya está en disco, el agente lo
        /// escribió por su cuenta.
        content: Vec<u8>,
        reply: oneshot::Sender<Result<Grant, String>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    // Internos (los envían las tareas de turno y de lanzamiento).
    Launched {
        id: AgentId,
        /// Número de lanzamiento: descarta el resultado de uno abortado.
        launch: u64,
        result: Result<Arc<dyn Driver>, String>,
    },
    Event {
        id: AgentId,
        seq: u64,
        event: TurnEvent,
    },
    TurnDone {
        id: AgentId,
        seq: u64,
        end: TurnEnd,
    },
    TimeCheck {
        id: AgentId,
        seq: u64,
    },
}

/// Asa clonable hacia el supervisor. Al soltarse la última copia, el
/// supervisor cierra como con [`shutdown`](Self::shutdown): no deja procesos.
#[derive(Clone)]
pub struct Handle {
    tx: mpsc::UnboundedSender<Cmd>,
    updates: broadcast::Sender<Update>,
    _last: Arc<LastHandle>,
}

/// Pide el cierre cuando se suelta la última asa. Las puertas de escritura
/// no cuentan: viven dentro de los drivers que el propio supervisor posee.
struct LastHandle(mpsc::UnboundedSender<Cmd>);

impl Drop for LastHandle {
    fn drop(&mut self) {
        let (reply, _) = oneshot::channel();
        let _ = self.0.send(Cmd::Shutdown { reply });
    }
}

/// Respuesta pendiente a `delegate` o `park`. Si quien la espera se suelta
/// (su `ask` se canceló), el encargo que el supervisor ya creó se deshace:
/// nadie más lo cerraría.
struct DelegationReply {
    rx: oneshot::Receiver<Result<Delegation, OrchError>>,
    tx: mpsc::UnboundedSender<Cmd>,
    /// Encargo con turno (`delegate`): ese turno se cancela.
    turn: bool,
    done: bool,
}

impl DelegationReply {
    async fn recv(mut self) -> Result<Delegation, OrchError> {
        let r = (&mut self.rx).await;
        self.done = true;
        r.map_err(|_| OrchError::Closed)?
    }
}

impl Drop for DelegationReply {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Desde aquí el supervisor ya no puede responder (lo deshace él); lo
        // que respondió antes se deshace aquí.
        self.rx.close();
        if let Ok(Ok(d)) = self.rx.try_recv() {
            let _ = self.tx.send(Cmd::Undelegate { ticket: d.ticket });
            if self.turn {
                let (reply, _) = oneshot::channel();
                let _ = self.tx.send(Cmd::Cancel { id: d.child, reply });
            }
        }
    }
}

impl Handle {
    async fn call<T>(&self, mk: impl FnOnce(Reply<T>) -> Cmd) -> Result<T, OrchError> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(mk(reply)).map_err(|_| OrchError::Closed)?;
        rx.await.map_err(|_| OrchError::Closed)?
    }

    async fn call_delegation(
        &self,
        turn: bool,
        mk: impl FnOnce(Reply<Delegation>) -> Cmd,
    ) -> Result<Delegation, OrchError> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(mk(reply)).map_err(|_| OrchError::Closed)?;
        DelegationReply {
            rx,
            tx: self.tx.clone(),
            turn,
            done: false,
        }
        .recv()
        .await
    }

    /// Registra un agente y encola su primer turno.
    pub async fn submit(
        &self,
        spec: AgentSpec,
        prompt: impl Into<String>,
    ) -> Result<AgentId, OrchError> {
        let prompt = prompt.into();
        self.call(|reply| Cmd::Submit {
            spec,
            prompt,
            reply,
        })
        .await
    }
    /// Registra un agente y lo lanza sin turno: queda en reposo, sin cupo,
    /// con su sesión abierta. El primer [`prompt`](Self::prompt) aprovecha
    /// ese lanzamiento aunque aún no haya terminado.
    pub async fn start(&self, spec: AgentSpec) -> Result<AgentId, OrchError> {
        self.call(|reply| Cmd::Start { spec, reply }).await
    }
    /// Otro turno para un agente en reposo.
    pub async fn prompt(&self, id: AgentId, text: impl Into<String>) -> Result<(), OrchError> {
        let text = text.into();
        self.call(|reply| Cmd::Prompt { id, text, reply }).await
    }
    /// Encarga a `child`, en reposo, un turno con `text` de parte de `parent`,
    /// que está en pleno turno y espera la respuesta (ver [`Delegation`]).
    pub async fn delegate(
        &self,
        parent: AgentId,
        child: AgentId,
        text: impl Into<String>,
    ) -> Result<Delegation, OrchError> {
        let text = text.into();
        self.call_delegation(true, |reply| Cmd::Delegate {
            parent,
            child,
            text,
            reply,
        })
        .await
    }
    /// `parent`, en pleno turno, espera a que `child`, ocupado, quede libre
    /// para encargarle uno: mientras, cede su cupo (si no, `child` podría no
    /// arrancar nunca) y su reloj no corre. Esperar a quien te espera es un
    /// ciclo. Se cierra con [`undelegate`](Self::undelegate).
    pub async fn park(&self, parent: AgentId, child: AgentId) -> Result<Delegation, OrchError> {
        self.call_delegation(false, |reply| Cmd::Park {
            parent,
            child,
            reply,
        })
        .await
    }
    /// Da por terminado un encargo, sin esperar. El supervisor lo cierra solo
    /// cuando el turno encargado termina; esto hace falta si no llega a
    /// terminar (se canceló en la cola, falló el lanzamiento) o si quien lo
    /// esperaba deja de esperar.
    pub fn undelegate(&self, d: Delegation) {
        let _ = self.tx.send(Cmd::Undelegate { ticket: d.ticket });
    }
    pub async fn pause(&self, id: AgentId) -> Result<(), OrchError> {
        self.call(|reply| Cmd::Pause { id, reply }).await
    }
    pub async fn resume(&self, id: AgentId) -> Result<(), OrchError> {
        self.call(|reply| Cmd::Resume { id, reply }).await
    }
    /// Cancela el turno en curso; el agente queda en reposo.
    pub async fn cancel(&self, id: AgentId) -> Result<(), OrchError> {
        self.call(|reply| Cmd::Cancel { id, reply }).await
    }
    /// Como [`cancel`](Self::cancel), sin esperar la respuesta: la orden entra
    /// ya en la cola del supervisor, en orden con las siguientes.
    pub fn cancel_now(&self, id: AgentId) {
        let (reply, _) = oneshot::channel();
        let _ = self.tx.send(Cmd::Cancel { id, reply });
    }
    /// Termina al agente y su árbol de procesos.
    pub async fn stop(&self, id: AgentId) -> Result<(), OrchError> {
        self.call(|reply| Cmd::Stop { id, reply }).await
    }
    pub async fn status(&self) -> Result<Vec<Snapshot>, OrchError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Status { reply })
            .map_err(|_| OrchError::Closed)?;
        rx.await.map_err(|_| OrchError::Closed)
    }
    /// Resumen de cambios del turno (el último si `turn` es `None`).
    pub async fn diff(
        &self,
        id: AgentId,
        turn: Option<u32>,
    ) -> Result<(u32, Vec<DiffEntry>), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Diff { id, turn, reply })
            .map_err(|_| OrchError::Closed.to_string())?;
        rx.await.map_err(|_| OrchError::Closed.to_string())?
    }

    /// Deshace lo que el agente escribió en un turno (el último si `None`).
    /// Sin `force`, se niega si alguien más cambió esos archivos después.
    pub async fn revert(
        &self,
        id: AgentId,
        turn: Option<u32>,
        force: bool,
    ) -> Result<(u32, Vec<RevertedFile>), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Revert {
                id,
                turn,
                force,
                reply,
            })
            .map_err(|_| OrchError::Closed.to_string())?;
        rx.await.map_err(|_| OrchError::Closed.to_string())?
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Update> {
        self.updates.subscribe()
    }
    /// Cierra: mata a todos los agentes y espera a que terminen.
    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Cmd::Shutdown { reply }).is_ok() {
            let _ = rx.await;
        }
    }
}

struct Agent {
    spec: AgentSpec,
    state: AgentState,
    driver: Option<Arc<dyn Driver>>,
    usage: Usage,
    detector: LoopDetector,
    /// Turnos esperando (el primero es el que se lanzará con el cupo).
    pending: VecDeque<String>,
    /// Número de turno en curso; descarta eventos de turnos viejos.
    seq: u64,
    /// Instante desde el que corre el turno (None si pausado o sin turno).
    running_since: Option<Instant>,
    /// Tiene cupo (Running o Paused) o está lanzándose con cupo.
    slot: bool,
    note: Option<String>,
    stopping: bool,
    /// Lanzamiento en curso (proceso + handshake ACP). Abortarlo suelta el
    /// proceso, cuyo `Drop` mata al grupo.
    launch: Option<tokio::task::JoinHandle<()>>,
    /// Instantánea git del turno en curso.
    tree: Option<String>,
    /// El prompt del turno en curso ya salió hacia el driver.
    prompted: bool,
    /// Se pidió cancelar antes de enviar el prompt.
    cancel_pending: bool,
    /// Ya se avisó de que la instantánea falló (una vez por agente).
    snap_warned: bool,
    /// Número del último lanzamiento (ver `Cmd::Launched`).
    launch_seq: u64,
    /// Lo que otros agentes dejaron en sus archivos al terminar un turno
    /// durante el de este (o lo que dejó un revert): es el contenido previo
    /// de esas rutas, más reciente que la instantánea. Ruta relativa →
    /// (generación, contenido).
    rebase: HashMap<String, (u64, Prev)>,
    /// Rutas cuyo choque ya se avisó en este turno.
    conflicts: std::collections::HashSet<std::path::PathBuf>,
    /// El presupuesto se agotó en este turno: ya se avisó y se canceló.
    exceeded: bool,
    /// Cómo terminó el último turno.
    last_end: Option<TurnEnd>,
    /// Archivos que tomó en este turno de quien espera su encargo, con su
    /// dueño: vuelven a él al terminar.
    borrowed: Vec<(std::path::PathBuf, String)>,
    /// Lanzado con `start`: es la instancia de una sesión, y cancelar un
    /// turno en cola no aborta su arranque.
    keep: bool,
}

/// Cómo se entera el supervisor de que un agente toca un archivo.
#[derive(Clone, Copy)]
enum Touch<'a> {
    /// Lo informó en una herramienta: puede haberlo escrito ya.
    Reported,
    /// Pide escribir `content` por `fs/write_text_file`.
    Gate(&'a [u8]),
}

/// Encargos anidados como mucho: el autor habla con A, A encarga a B, B a C
/// y C a D.
pub const MAX_DEPTH: usize = 3;

/// Un encargo: `parent`, en pleno turno, espera a que `child` haga uno.
///
/// Mientras espera, `parent` no ocupa cupo (el encargo pasa delante en la
/// cola) y su reloj de presupuesto no corre. Al terminar el encargo vuelve a
/// ocupar su cupo, aunque se pase del máximo un momento: esperar lo dejaría
/// colgado a mitad de turno. `child` puede editar los archivos de quien lo
/// espera (o espera a quien lo espera); vuelven a su dueño al acabar el turno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delegation {
    pub ticket: u64,
    pub parent: AgentId,
    pub child: AgentId,
    /// Número del turno encargado en `child` (el de su `diff`); 0 en una
    /// espera (`park`).
    pub turn: u32,
}

/// Un encargo en curso: `parent` espera a `child`. Con `turn`, el turno
/// encargado está en la cola de `child` o corriendo; sin él (`park`),
/// `parent` espera a que `child`, ocupado, quede libre.
#[derive(Debug, Clone, Copy)]
struct Edge {
    parent: AgentId,
    child: AgentId,
    turn: bool,
}

/// Permiso de escritura concedido por la puerta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// Ruta canónica (dentro del proyecto) en la que escribir.
    pub path: std::path::PathBuf,
    /// Turno al que pertenece la escritura.
    pub turn: u32,
}

/// Puerta de escritura de un agente: el broker de `acp_south` la consulta
/// antes de cada `fs/write_text_file`.
#[derive(Clone)]
pub struct Gate {
    id: AgentId,
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Gate {
    /// Reclama el archivo y guarda su checkpoint antes de escribir
    /// `content`. Devuelve dónde escribir y en qué turno; `Err` es el motivo
    /// de la negativa (choque con otro agente, archivo fuera del proyecto,
    /// agente parado, …).
    pub async fn write(&self, path: &std::path::Path, content: &[u8]) -> Result<Grant, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::GateWrite {
                id: self.id,
                path: path.to_path_buf(),
                content: content.to_vec(),
                reply,
            })
            .map_err(|_| "el supervisor está cerrado".to_string())?;
        rx.await
            .map_err(|_| "el supervisor está cerrado".to_string())?
    }

    /// Registra lo escrito, para que revertir detecte cambios de terceros.
    pub fn written(&self, grant: &Grant) {
        let _ = self.tx.send(Cmd::Written {
            id: self.id,
            path: grant.path.clone(),
            turn: grant.turn,
        });
    }
}

pub struct Supervisor;

/// Contenido de `path` en disco como contenido previo (`None` si no es un
/// archivo regular).
fn disk_prev(path: &std::path::Path) -> Option<Prev> {
    use std::io::Read;
    match open_regular(path) {
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(Prev::Absent)
        }
        Ok(Some((mut f, md))) => {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                md.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = {
                let _ = md;
                false
            };
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).ok()?;
            Some(Prev::File { bytes, executable })
        }
        _ => None,
    }
}

/// ¿Tiene ya `path` exactamente `content`? Solo un archivo regular del mismo
/// tamaño puede tenerlo; se lee como mucho un byte más.
fn holds(path: &std::path::Path, content: &[u8]) -> bool {
    use std::io::Read;
    let Ok(Some((f, md))) = open_regular(path) else {
        return false;
    };
    if md.len() != content.len() as u64 {
        return false;
    }
    let mut buf = Vec::with_capacity(content.len());
    f.take(content.len() as u64 + 1)
        .read_to_end(&mut buf)
        .is_ok()
        && buf == content
}

/// Identificador de esta ejecución del supervisor. Los nombres de agente se
/// repiten entre ejecuciones (`opencode.1`); los checkpoints no deben.
fn run_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!(
        "{secs}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

impl Supervisor {
    /// Arranca el actor. `launcher` crea los drivers de los agentes.
    pub fn spawn(config: SupervisorConfig, launcher: Arc<dyn Launcher>) -> Handle {
        let (tx, rx) = mpsc::unbounded_channel();
        let (updates, _) = broadcast::channel(4096);
        let handle = Handle {
            tx: tx.clone(),
            updates: updates.clone(),
            _last: Arc::new(LastHandle(tx.clone())),
        };
        let state = State {
            config: config.clone(),
            launcher,
            tx,
            updates,
            agents: HashMap::new(),
            queue: VecDeque::new(),
            next_id: 1,
            owners: config
                .root
                .as_deref()
                .map_or_else(OwnerTable::new, OwnerTable::with_root),
            snapshots: if config.snapshots {
                config
                    .root
                    .as_deref()
                    .and_then(Snapshots::open)
                    .map(Arc::new)
            } else {
                None
            },
            checkpoints: config.root.as_deref().map(|r| {
                CheckpointStore::new(r)
                    .in_run(&run_id())
                    .expect("identificador de ejecución válido")
            }),
            rebase_gen: Arc::default(),
            closing: false,
            delegations: HashMap::new(),
            next_ticket: 1,
        };
        tokio::spawn(state.run(rx));
        handle
    }
}

struct State {
    config: SupervisorConfig,
    launcher: Arc<dyn Launcher>,
    tx: mpsc::UnboundedSender<Cmd>,
    updates: broadcast::Sender<Update>,
    agents: HashMap<AgentId, Agent>,
    /// Agentes con un turno por arrancar, en orden de llegada.
    queue: VecDeque<AgentId>,
    next_id: u32,
    owners: OwnerTable,
    checkpoints: Option<CheckpointStore>,
    snapshots: Option<Arc<Snapshots>>,
    /// Cuenta las anotaciones de `rebase`; la toma de la instantánea la lee
    /// justo antes de que git lea el disco, para saber cuáles ya incluye.
    rebase_gen: Arc<std::sync::atomic::AtomicU64>,
    closing: bool,
    /// Encargos en curso, por ticket.
    delegations: HashMap<u64, Edge>,
    next_ticket: u64,
}

impl State {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                Cmd::Shutdown { reply } => {
                    self.shutdown_all().await;
                    let _ = reply.send(());
                    return;
                }
                other => self.handle(other),
            }
        }
        // No se llega aquí mientras el estado guarde su emisor; el cierre
        // normal es `Cmd::Shutdown`, que la última asa envía al soltarse.
        self.shutdown_all().await;
    }

    fn emit(&self, u: Update) {
        let _ = self.updates.send(u);
    }

    fn set_state(&mut self, id: AgentId, state: AgentState) {
        if let Some(a) = self.agents.get_mut(&id)
            && a.state != state
        {
            a.state = state;
            self.emit(Update::State { id, state });
        }
    }

    fn notice(&self, id: AgentId, kind: NoticeKind, text: String) {
        self.emit(Update::Notice { id, kind, text });
    }

    /// Cupos ocupados: quien espera un encargo cede el suyo.
    fn active_slots(&self) -> usize {
        self.agents
            .iter()
            .filter(|(id, a)| a.slot && !self.waiting(**id))
            .count()
    }

    /// `id` espera la respuesta de algún encargo.
    fn waiting(&self, id: AgentId) -> bool {
        self.delegations.values().any(|e| e.parent == id)
    }

    /// `from` espera, directa o indirectamente, a `to`.
    fn reaches(&self, from: AgentId, to: AgentId) -> bool {
        let mut seen = vec![from];
        let mut next = vec![from];
        while let Some(x) = next.pop() {
            for e in self.delegations.values().filter(|e| e.parent == x) {
                if e.child == to {
                    return true;
                }
                if !seen.contains(&e.child) {
                    seen.push(e.child);
                    next.push(e.child);
                }
            }
        }
        false
    }

    /// Quienes esperan a `id`: quien le encargó el turno, quien encargó el de
    /// ese, etc.
    fn ancestors(&self, id: AgentId) -> Vec<AgentId> {
        let mut out = Vec::new();
        let mut cur = id;
        while let Some(p) = self
            .delegations
            .values()
            .find(|e| e.turn && e.child == cur)
            .map(|e| e.parent)
        {
            if p == id || out.contains(&p) {
                break;
            }
            out.push(p);
            cur = p;
        }
        out
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Submit {
                spec,
                prompt,
                reply,
            } => {
                let _ = reply.send(self.submit(spec, prompt));
            }
            Cmd::Start { spec, reply } => {
                let _ = reply.send(self.start(spec));
            }
            Cmd::Prompt { id, text, reply } => {
                let _ = reply.send(self.prompt(id, text));
            }
            Cmd::Delegate {
                parent,
                child,
                text,
                reply,
            } => {
                // Quien lo pidió ya no escucha (su `ask` se soltó): nadie
                // cerraría el encargo.
                if let Err(Ok(d)) = reply.send(self.delegate(parent, child, text)) {
                    self.undelegate(d.ticket);
                    let _ = self.cancel(d.child);
                }
            }
            Cmd::Park {
                parent,
                child,
                reply,
            } => {
                if let Err(Ok(d)) = reply.send(self.park(parent, child)) {
                    self.undelegate(d.ticket);
                }
            }
            Cmd::Undelegate { ticket } => self.undelegate(ticket),
            Cmd::Pause { id, reply } => {
                let _ = reply.send(self.pause(id, None));
            }
            Cmd::Resume { id, reply } => {
                let _ = reply.send(self.resume(id));
            }
            Cmd::Cancel { id, reply } => {
                let _ = reply.send(self.cancel(id));
            }
            Cmd::Stop { id, reply } => {
                let _ = reply.send(self.stop(id));
            }
            Cmd::Status { reply } => {
                let mut v: Vec<_> = self
                    .agents
                    .iter()
                    .map(|(id, a)| self.snapshot(*id, a))
                    .collect();
                v.sort_by_key(|s| s.id);
                let _ = reply.send(v);
            }
            Cmd::Launched { id, launch, result } => self.launched(id, launch, result),
            Cmd::Event { id, seq, event } => self.event(id, seq, event),
            Cmd::TurnDone { id, seq, end } => self.turn_done(id, seq, end),
            Cmd::TimeCheck { id, seq } => self.time_check(id, seq),
            Cmd::Written { id, path, turn } => self.written(id, &path, turn),
            Cmd::TurnTree {
                id,
                seq,
                tree,
                gen_before,
                text,
            } => self.turn_tree(id, seq, tree, gen_before, text),
            Cmd::Diff { id, turn, reply } => {
                let _ = reply.send(self.diff(id, turn));
            }
            Cmd::Revert {
                id,
                turn,
                force,
                reply,
            } => {
                let _ = reply.send(self.revert(id, turn, force));
            }
            Cmd::GateWrite {
                id,
                path,
                content,
                reply,
            } => {
                let _ = reply.send(self.gate_write(id, &path, &content));
            }
            Cmd::Shutdown { .. } => unreachable!("se atiende en run"),
        }
    }

    fn snapshot(&self, id: AgentId, a: &Agent) -> Snapshot {
        let mut usage = a.usage;
        if let Some(since) = a.running_since {
            usage.active += since.elapsed();
        }
        Snapshot {
            id,
            name: a.spec.name.clone(),
            state: a.state,
            usage,
            budget: a.spec.budget,
            note: a.note.clone(),
            last_end: a.last_end.clone(),
        }
    }

    fn submit(&mut self, spec: AgentSpec, prompt: String) -> Result<AgentId, OrchError> {
        if self.closing {
            return Err(OrchError::Closed);
        }
        let id = self.register(spec, VecDeque::from([prompt]), AgentState::Queued);
        self.queue.push_back(id);
        self.pump();
        Ok(id)
    }

    fn start(&mut self, spec: AgentSpec) -> Result<AgentId, OrchError> {
        if self.closing {
            return Err(OrchError::Closed);
        }
        let id = self.register(spec, VecDeque::new(), AgentState::Idle);
        if let Some(a) = self.agents.get_mut(&id) {
            a.keep = true;
        }
        self.launch(id);
        Ok(id)
    }

    /// Da de alta un agente con sus turnos pendientes.
    fn register(
        &mut self,
        mut spec: AgentSpec,
        pending: VecDeque<String>,
        state: AgentState,
    ) -> AgentId {
        // Propiedad y checkpoints van por nombre: dos agentes no lo comparten.
        let base = spec.name.clone();
        let mut k = 2;
        while self.agents.values().any(|a| a.spec.name == spec.name) {
            spec.name = format!("{base}-{k}");
            k += 1;
        }
        let id = AgentId(self.next_id);
        self.next_id += 1;
        let agent = Agent {
            detector: LoopDetector::new(self.config.loops),
            spec,
            state,
            driver: None,
            usage: Usage::default(),
            pending,
            seq: 0,
            running_since: None,
            slot: false,
            note: None,
            stopping: false,
            launch: None,
            tree: None,
            prompted: false,
            cancel_pending: false,
            snap_warned: false,
            launch_seq: 0,
            rebase: HashMap::new(),
            conflicts: Default::default(),
            exceeded: false,
            last_end: None,
            borrowed: Vec::new(),
            keep: false,
        };
        self.agents.insert(id, agent);
        self.emit(Update::State { id, state });
        id
    }

    /// Lanza el proceso del agente, con cupo o sin él (`start`); el
    /// resultado llega como `Cmd::Launched`.
    fn launch(&mut self, id: AgentId) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        let fut = self.launcher.launch(
            id,
            &a.spec,
            Gate {
                id,
                tx: self.tx.clone(),
            },
        );
        let tx = self.tx.clone();
        a.launch_seq += 1;
        let launch = a.launch_seq;
        a.launch = Some(tokio::spawn(async move {
            let result = fut.await;
            let _ = tx.send(Cmd::Launched { id, launch, result });
        }));
    }

    fn prompt(&mut self, id: AgentId, text: String) -> Result<(), OrchError> {
        let a = self.agents.get_mut(&id).ok_or(OrchError::Unknown(id))?;
        match a.state {
            AgentState::Idle => {
                if let Some(e) = a.usage.exceeded(&a.spec.budget) {
                    return Err(OrchError::Budget(e));
                }
                a.pending.push_back(text);
                a.state = AgentState::Queued;
                self.emit(Update::State {
                    id,
                    state: AgentState::Queued,
                });
                self.queue.push_back(id);
                self.pump();
                Ok(())
            }
            s => Err(OrchError::State(s)),
        }
    }

    /// Lo que comparten `delegate` y `park`: quien espera está en pleno
    /// turno, el encargado existe, y el encargo no cierra un ciclo ni anida
    /// demasiado.
    fn check_delegation(&self, parent: AgentId, child: AgentId) -> Result<(), OrchError> {
        if self.closing {
            return Err(OrchError::Closed);
        }
        let p = self.agents.get(&parent).ok_or(OrchError::Unknown(parent))?;
        if p.stopping || p.state != AgentState::Running || !p.prompted {
            // No `State`: ese error habla del estado del encargado.
            return Err(OrchError::Delegation(format!(
                "{} no está en pleno turno",
                p.spec.name
            )));
        }
        let c = self.agents.get(&child).ok_or(OrchError::Unknown(child))?;
        let (pname, cname) = (&p.spec.name, &c.spec.name);
        // Un ciclo de esperas no se resolvería nunca: es un error, no una espera.
        if child == parent || self.reaches(child, parent) {
            return Err(OrchError::Delegation(format!(
                "{cname} espera la respuesta de {pname}: el encargo sería un ciclo"
            )));
        }
        let depth = self.ancestors(parent).len();
        if depth >= MAX_DEPTH {
            return Err(OrchError::Delegation(format!(
                "{pname} ya está a {depth} encargos del autor; el máximo es {MAX_DEPTH}"
            )));
        }
        Ok(())
    }

    fn delegate(
        &mut self,
        parent: AgentId,
        child: AgentId,
        text: String,
    ) -> Result<Delegation, OrchError> {
        self.check_delegation(parent, child)?;
        let c = &self.agents[&child];
        if c.stopping || c.state != AgentState::Idle {
            return Err(OrchError::State(c.state));
        }
        if let Some(e) = c.usage.exceeded(&c.spec.budget) {
            return Err(OrchError::Budget(e));
        }
        // En reposo y sin nada en cola: su próximo turno es el encargado.
        let turn = c.usage.turns + 1;
        let mut d = self.add_edge(parent, child, true);
        d.turn = turn;
        if let Some(c) = self.agents.get_mut(&child) {
            c.pending.push_back(text);
        }
        // Pasa delante: es parte de un turno que ya corre.
        self.queue.push_front(child);
        self.set_state(child, AgentState::Queued);
        self.pump();
        Ok(d)
    }

    fn park(&mut self, parent: AgentId, child: AgentId) -> Result<Delegation, OrchError> {
        self.check_delegation(parent, child)?;
        let d = self.add_edge(parent, child, false);
        // El cupo que cede puede arrancar a quien espera.
        self.pump();
        Ok(d)
    }

    fn add_edge(&mut self, parent: AgentId, child: AgentId, turn: bool) -> Delegation {
        let was_waiting = self.waiting(parent);
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        self.delegations.insert(
            ticket,
            Edge {
                parent,
                child,
                turn,
            },
        );
        if !was_waiting {
            self.clock_off(parent);
        }
        Delegation {
            ticket,
            parent,
            child,
            turn: 0,
        }
    }

    fn undelegate(&mut self, ticket: u64) {
        if let Some(e) = self.delegations.remove(&ticket) {
            self.clock_on(e.parent);
        }
    }

    /// Cierra los encargos de `id`: el turno que hacía (quien lo esperaba
    /// vuelve a ocupar su cupo) y los que esperaba (su turno acabó). Quien
    /// espera a que `id` quede libre sigue esperando: ahora lo intentará.
    fn finish_delegations(&mut self, id: AgentId) {
        let mut parents = Vec::new();
        let mut orphans = Vec::new();
        self.delegations.retain(|_, e| {
            if e.turn && e.child == id {
                parents.push(e.parent);
                false
            } else if e.parent == id {
                if e.turn {
                    orphans.push(e.child);
                }
                false
            } else {
                true
            }
        });
        for p in parents {
            self.clock_on(p);
        }
        // Nadie espera ya esos turnos encargados: se cancelan.
        for c in orphans {
            let _ = self.cancel(c);
        }
    }

    /// Devuelve lo que `name` tomó prestado a quien se lo prestó, si sigue en
    /// su turno. Si un encargado de `name` lo tiene a su vez, pasa a debérselo
    /// a ese prestamista: así vuelve a él aunque `name` acabe antes.
    fn give_back(&mut self, name: &str, borrowed: Vec<(std::path::PathBuf, String)>) {
        for (path, lender) in borrowed {
            let mut relinked = false;
            for b in self.agents.values_mut() {
                for (p, l) in b.borrowed.iter_mut() {
                    if *p == path && l == name {
                        *l = lender.clone();
                        relinked = true;
                    }
                }
            }
            if relinked {
                continue;
            }
            if self
                .agents
                .values()
                .any(|b| b.spec.name == lender && b.prompted && !b.stopping)
            {
                self.owners.release(name, &path);
                let _ = self.owners.claim(&lender, &path);
            }
        }
    }

    /// Para el reloj de presupuesto de `id` (espera un encargo).
    fn clock_off(&mut self, id: AgentId) {
        if let Some(a) = self.agents.get_mut(&id)
            && let Some(since) = a.running_since.take()
        {
            a.usage.active += since.elapsed();
        }
    }

    /// Vuelve a correr el reloj de `id` si su turno sigue corriendo y no
    /// espera a nadie.
    fn clock_on(&mut self, id: AgentId) {
        if self.waiting(id) {
            return;
        }
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        if a.state != AgentState::Running || a.stopping || a.running_since.is_some() {
            return;
        }
        a.running_since = Some(Instant::now());
        let (seq, left) = (a.seq, a.usage.time_left(&a.spec.budget));
        if let Some(left) = left {
            self.arm_timer(id, seq, left);
        }
    }

    /// Reparte cupos: arranca turnos mientras haya sitio.
    fn pump(&mut self) {
        while self.active_slots() < self.config.max_active {
            let Some(id) = self.queue.pop_front() else {
                break;
            };
            let Some(a) = self.agents.get_mut(&id) else {
                continue;
            };
            if a.state != AgentState::Queued || a.pending.is_empty() {
                continue;
            }
            if a.launch.is_some() {
                // Se está lanzando: al terminar arrancará el turno pendiente con
                // este cupo (uno de `start` se lanzó sin él).
                a.slot = true;
                continue;
            }
            if let Some(e) = a.usage.exceeded(&a.spec.budget) {
                a.pending.clear();
                a.note = Some(format!("presupuesto agotado: {e}"));
                let text = format!(
                    "{} no puede seguir: presupuesto de {e} agotado",
                    a.spec.name
                );
                // El aviso va antes del cambio de estado: quien sigue el turno
                // deja de escuchar al ver el estado final.
                self.notice(id, NoticeKind::Budget, text);
                self.set_state(id, AgentState::Idle);
                continue;
            }
            a.slot = true;
            match a.driver.clone() {
                Some(d) => {
                    self.start_turn(id, d);
                }
                None => self.launch(id),
            }
        }
    }

    fn launched(&mut self, id: AgentId, launch: u64, result: Result<Arc<dyn Driver>, String>) {
        let Some(a) = self.agents.get_mut(&id) else {
            if let Ok(d) = result {
                tokio::spawn(async move { d.shutdown().await });
            }
            return;
        };
        if a.launch_seq != launch || a.stopping || self.closing {
            // Abortado (cancelado o parado) o cerrando: el resultado sobra.
            if let Ok(d) = result {
                tokio::spawn(async move { d.shutdown().await });
            }
            return;
        }
        a.launch = None;
        match result {
            Ok(d) => {
                a.driver = Some(d.clone());
                // Sin cupo (lanzado con `start`) queda en reposo, o en la cola
                // si ya le llegó un turno: `pump` lo arrancará.
                if a.slot && !self.start_turn(id, d) {
                    self.pump();
                }
            }
            Err(e) => {
                a.slot = false;
                a.pending.clear();
                a.note = Some(e.clone());
                self.notice(id, NoticeKind::Error, format!("no se pudo lanzar: {e}"));
                self.set_state(id, AgentState::Failed);
                self.finish_delegations(id);
                self.pump();
            }
        }
    }

    /// Arranca el siguiente turno pendiente. `false` si no había ninguno (el
    /// agente suelta el cupo).
    fn start_turn(&mut self, id: AgentId, driver: Arc<dyn Driver>) -> bool {
        let a = self.agents.get_mut(&id).expect("agente existente");
        let Some(text) = a.pending.pop_front() else {
            a.slot = false;
            return false;
        };
        a.seq += 1;
        a.usage.turns += 1;
        a.running_since = Some(Instant::now());
        a.tree = None;
        a.prompted = false;
        a.cancel_pending = false;
        a.rebase.clear();
        a.conflicts.clear();
        a.borrowed.clear();
        a.exceeded = false;
        let seq = a.seq;
        let left = a.usage.time_left(&a.spec.budget);
        self.set_state(id, AgentState::Running);
        if let Some(left) = left {
            self.arm_timer(id, seq, left);
        }
        match self.snapshots.clone() {
            // Primero la instantánea (fuera del actor); el prompt sale al
            // recibirla, en `turn_tree`.
            Some(snaps) => {
                let tx = self.tx.clone();
                let generation = self.rebase_gen.clone();
                tokio::spawn(async move {
                    let r = tokio::task::spawn_blocking(move || {
                        snaps.take_marked(|| generation.load(std::sync::atomic::Ordering::SeqCst))
                    })
                    .await;
                    let (gen_before, tree) = match r {
                        Ok((g, t)) => (g, t.map_err(|e| e.to_string())),
                        Err(e) => (0, Err(e.to_string())),
                    };
                    let _ = tx.send(Cmd::TurnTree {
                        id,
                        seq,
                        tree,
                        gen_before,
                        text,
                    });
                });
            }
            None => self.send_prompt(id, seq, driver, text),
        }
        true
    }

    fn turn_tree(
        &mut self,
        id: AgentId,
        seq: u64,
        tree: Result<String, String>,
        gen_before: u64,
        text: String,
    ) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        if a.seq != seq || a.stopping || a.prompted {
            return;
        }
        let Some(driver) = a.driver.clone() else {
            return;
        };
        let mut warn = None;
        match tree {
            Ok(t) => {
                a.tree = Some(t);
                // Lo anotado antes de tomarla ya está en la instantánea, que es
                // más reciente; lo posterior pudo escapársele.
                a.rebase.retain(|_, (g, _)| *g > gen_before);
            }
            Err(e) if !a.snap_warned => {
                a.snap_warned = true;
                warn = Some(format!(
                    "{}: sin instantánea git ({e}); para revertir se usará el disco",
                    a.spec.name
                ));
            }
            Err(_) => {}
        }
        if let Some(text) = warn {
            self.notice(id, NoticeKind::Error, text);
        }
        if let Some(a) = self.agents.get_mut(&id)
            && a.cancel_pending
        {
            // Cancelado mientras se tomaba la instantánea: el turno no llega
            // a enviarse, pero se cierra como los demás (`turn_done` solo
            // cierra turnos enviados).
            a.prompted = true;
            self.turn_done(id, seq, TurnEnd::Cancelled);
            return;
        }
        self.send_prompt(id, seq, driver, text);
    }

    /// Envía el prompt desde el actor (ver `Driver::prompt`) y sigue el turno
    /// en otra tarea.
    fn send_prompt(&mut self, id: AgentId, seq: u64, driver: Arc<dyn Driver>, text: String) {
        if let Some(a) = self.agents.get_mut(&id) {
            a.prompted = true;
        }
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let turn = driver.prompt(text, ev_tx);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::pin!(turn);
            let end = loop {
                tokio::select! {
                    biased;
                    Some(event) = ev_rx.recv() => {
                        if tx.send(Cmd::Event { id, seq, event }).is_err() {
                            return;
                        }
                    }
                    end = &mut turn => break end,
                }
            };
            // Lo que el driver dejó en el canal antes de terminar, sin esperar
            // a que suelte su emisor (podría no hacerlo nunca).
            while let Ok(event) = ev_rx.try_recv() {
                let _ = tx.send(Cmd::Event { id, seq, event });
            }
            let _ = tx.send(Cmd::TurnDone { id, seq, end });
        });
    }

    /// Cancela el turno en curso: si el prompt aún no salió, lo deja anotado.
    fn cancel_turn(&mut self, id: AgentId) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        if !a.prompted {
            a.cancel_pending = true;
            return;
        }
        if let Some(d) = a.driver.clone() {
            d.cancel();
        }
    }

    fn arm_timer(&self, id: AgentId, seq: u64, left: Duration) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(left).await;
            let _ = tx.send(Cmd::TimeCheck { id, seq });
        });
    }

    fn time_check(&mut self, id: AgentId, seq: u64) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        if a.seq != seq || a.state != AgentState::Running {
            // En pausa el tiempo no corre; al reanudar se rearma el plazo.
            return;
        }
        let mut usage = a.usage;
        if let Some(since) = a.running_since {
            usage.active += since.elapsed();
        }
        // Los turnos se comprueban al empezar uno, no a mitad.
        let budget = Budget {
            max_turns: None,
            ..a.spec.budget
        };
        if let Some(e) = usage.exceeded(&budget) {
            self.exceed(id, e);
        }
    }

    fn exceed(&mut self, id: AgentId, e: super::Exceeded) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        // Una vez por turno: los eventos que siguen llegando no repiten el
        // aviso ni la cancelación.
        if std::mem::replace(&mut a.exceeded, true) {
            return;
        }
        a.note = Some(format!("presupuesto agotado: {e}"));
        let text = format!(
            "{} agotó su presupuesto de {e}; turno cancelado",
            a.spec.name
        );
        self.notice(id, NoticeKind::Budget, text);
        // Congelado no atendería la cancelación.
        self.thaw(id);
        self.cancel_turn(id);
    }

    /// Si está pausado, lo reanuda (para que atienda una cancelación) con el
    /// estado y el plazo de tiempo al día.
    fn thaw(&mut self, id: AgentId) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        if a.state != AgentState::Paused {
            return;
        }
        if let Some(d) = &a.driver {
            let _ = d.resume();
        }
        self.set_state(id, AgentState::Running);
        // Si espera un encargo, su reloj sigue parado.
        self.clock_on(id);
    }

    fn event(&mut self, id: AgentId, seq: u64, event: TurnEvent) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        if a.seq != seq {
            return;
        }
        let mut pause_reason: Option<(NoticeKind, String)> = None;
        let mut over = None;
        let mut touched = None;
        match &event {
            TurnEvent::Tokens(n) => {
                a.usage.tokens += n;
                let mut u = a.usage;
                if let Some(since) = a.running_since {
                    u.active += since.elapsed();
                }
                over = u.exceeded(&Budget {
                    max_turns: None,
                    ..a.spec.budget
                });
            }
            TurnEvent::ToolCall { name, input } => {
                if let Some(LoopKind::Tool { tool, count }) = a.detector.note_tool_call(name, input)
                {
                    pause_reason = Some((
                        NoticeKind::Loop,
                        format!(
                            "bucle: {} llamó a {tool} con los mismos argumentos {count} veces seguidas; pausado",
                            a.spec.name
                        ),
                    ));
                }
            }
            TurnEvent::Edit { path } => {
                // Después de emitir el evento: reclama y guarda la copia previa
                // (de la instantánea, porque el agente pudo escribir ya).
                touched = Some(path.clone());
            }
            _ => {}
        }
        self.emit(Update::Event { id, event });
        if let Some(path) = touched {
            // Los errores (fuera del proyecto, no es un archivo) no detienen
            // al agente; un choque ya pausa y avisa dentro de `touch`.
            let _ = self.touch(id, &path, Touch::Reported);
        }
        if let Some(e) = over {
            self.exceed(id, e);
        }
        if let Some((kind, text)) = pause_reason {
            self.notice(id, kind, text.clone());
            let _ = self.pause(id, Some(&text));
        }
    }

    /// Antes de que un agente escriba: propiedad y copia previa. Devuelve la
    /// ruta canónica en la que escribir.
    fn gate_write(
        &mut self,
        id: AgentId,
        path: &std::path::Path,
        content: &[u8],
    ) -> Result<Grant, String> {
        let Some(a) = self.agents.get(&id) else {
            return Err("agente desconocido".into());
        };
        if a.stopping || !matches!(a.state, AgentState::Running | AgentState::Paused) {
            return Err(format!("{} no tiene un turno en curso", a.spec.name));
        }
        if self.checkpoints.is_none() {
            return Err("sin proyecto: WARI no escribe fuera de un proyecto".into());
        }
        let turn = a.usage.turns;
        self.touch(id, path, Touch::Gate(content))
            .map(|path| Grant { path, turn })
    }

    /// El agente toca `path` en su turno: lo reclama y guarda su contenido
    /// previo en el checkpoint del turno. Un choque con otro dueño pausa y
    /// avisa. Devuelve la ruta canónica.
    ///
    /// El contenido previo es el del disco si el agente aún no escribió (pide
    /// escribir algo distinto de lo que hay); si pudo escribir ya, lo que
    /// dejó otro agente después del inicio del turno o, si no, la instantánea
    /// del inicio del turno.
    fn touch(
        &mut self,
        id: AgentId,
        path: &std::path::Path,
        how: Touch<'_>,
    ) -> Result<std::path::PathBuf, String> {
        let Some(a) = self.agents.get_mut(&id) else {
            return Err("agente desconocido".into());
        };
        if a.stopping || !matches!(a.state, AgentState::Running | AgentState::Paused) {
            return Err(format!("{} no tiene un turno en curso", a.spec.name));
        }
        let name = a.spec.name.clone();
        let turn = a.usage.turns;
        let tree = a.tree.clone();
        a.detector.note_edit();
        // Con proyecto, la clave es la ruta relativa canónica; sin él, la ruta tal cual.
        let (abs, key) = match &self.checkpoints {
            Some(store) => {
                let (abs, rel) = store.resolve_path(path).map_err(|e| e.to_string())?;
                (abs, std::path::PathBuf::from(rel))
            }
            None => (path.to_path_buf(), path.to_path_buf()),
        };
        let rebased = a
            .rebase
            .get(&*key.to_string_lossy())
            .map(|(_, p)| p.clone());
        let already_mine = self.owners.owner_of(&key) == Some(name.as_str());
        let mut lent_by = None;
        if let Err(c) = self.owners.claim(&name, &key) {
            // Quien espera este encargo le presta sus archivos.
            let lender = self
                .ancestors(id)
                .into_iter()
                .any(|p| self.agents.get(&p).is_some_and(|b| b.spec.name == c.owner));
            if lender {
                self.owners.release(&c.owner, &key);
                if self.owners.claim(&name, &key).is_ok() {
                    if let Some(a) = self.agents.get_mut(&id) {
                        a.borrowed.push((key.clone(), c.owner.clone()));
                    }
                    lent_by = Some(c.owner.clone());
                }
            }
        }
        if lent_by.is_none()
            && let Err(c) = self.owners.claim(&name, &key)
        {
            let text = format!(
                "choque: {name} quiere editar {} pero es de {}; pausado",
                c.path.display(),
                c.owner
            );
            // Un aviso por ruta y turno: los eventos ya en camino lo repetirían.
            if self
                .agents
                .get_mut(&id)
                .is_some_and(|a| a.conflicts.insert(key.clone()))
            {
                self.notice(id, NoticeKind::Conflict, text.clone());
            }
            let _ = self.pause(id, Some(&text));
            return Err(text);
        }
        if let Some(store) = &self.checkpoints {
            let written_already = match how {
                Touch::Reported => true,
                Touch::Gate(content) => holds(&abs, content),
            };
            let base = match (written_already, &rebased, &self.snapshots, &tree) {
                (false, ..) => Base::Disk,
                (true, Some(p), ..) => Base::Prev(p),
                (true, None, Some(s), Some(t)) => Base::Snapshot(s, t),
                _ => Base::Disk,
            };
            if let Err(e) = store.save_from(&name, turn, &abs, base) {
                if !already_mine {
                    self.owners.release(&name, &key);
                    if let Some(owner) = &lent_by {
                        let _ = self.owners.claim(owner, &key);
                        if let Some(a) = self.agents.get_mut(&id) {
                            a.borrowed.pop();
                        }
                    }
                }
                return Err(format!("checkpoint: {e}"));
            }
        }
        Ok(abs)
    }

    fn written(&mut self, id: AgentId, path: &std::path::Path, turn: u32) {
        let (Some(a), Some(store)) = (self.agents.get(&id), &self.checkpoints) else {
            return;
        };
        if let Err(e) = store.record_written(&a.spec.name, turn, path) {
            self.notice(id, NoticeKind::Error, format!("checkpoint: {e}"));
        }
    }

    /// Agente, almacén y turno (el último con checkpoint si no se indica).
    fn turn_of(
        &self,
        id: AgentId,
        turn: Option<u32>,
    ) -> Result<(String, &CheckpointStore, u32), String> {
        let a = self
            .agents
            .get(&id)
            .ok_or_else(|| OrchError::Unknown(id).to_string())?;
        let store = self
            .checkpoints
            .as_ref()
            .ok_or("sin proyecto: no hay checkpoints")?;
        let name = a.spec.name.clone();
        let turn = match turn {
            Some(t) => t,
            None => *store
                .turns(&name)
                .map_err(|e| e.to_string())?
                .last()
                .ok_or_else(|| format!("{name} no ha escrito nada todavía"))?,
        };
        Ok((name, store, turn))
    }

    fn diff(&self, id: AgentId, turn: Option<u32>) -> Result<(u32, Vec<DiffEntry>), String> {
        let (name, store, turn) = self.turn_of(id, turn)?;
        Ok((
            turn,
            store.diff_summary(&name, turn).map_err(|e| e.to_string())?,
        ))
    }

    fn revert(
        &mut self,
        id: AgentId,
        turn: Option<u32>,
        force: bool,
    ) -> Result<(u32, Vec<RevertedFile>), String> {
        let state = self.agents.get(&id).map(|a| a.state);
        if matches!(
            state,
            Some(AgentState::Running | AgentState::Paused | AgentState::Queued)
        ) {
            return Err("el agente tiene un turno en curso: páralo o espera a que termine".into());
        }
        if self
            .agents
            .get(&id)
            .is_some_and(|a| a.stopping && a.prompted)
        {
            // Parado, pero su proceso aún puede escribir y el turno no se selló.
            return Err("el agente aún está terminando su turno: espera un momento".into());
        }
        let (name, store, turn) = self.turn_of(id, turn)?;
        // Otro agente con turno en curso trabaja sobre esos archivos: no se
        // pisan, ni con `--force`.
        let busy: Vec<String> = store
            .list(&name, turn)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter_map(|e| {
                let owner = self.owners.owner_of(std::path::Path::new(&e.path))?;
                (owner != name).then(|| format!("{} (de {owner})", e.path))
            })
            .collect();
        if !busy.is_empty() {
            return Err(format!(
                "otro agente tiene un turno en curso sobre {}: espera a que termine o páralo",
                busy.join(", ")
            ));
        }
        let r = if force {
            store.revert_force(&name, turn)
        } else {
            store.revert(&name, turn)
        };
        let files = r.map_err(|e| e.to_string())?;
        let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        self.rebase_others(id, &paths);
        Ok((turn, files))
    }

    /// `id` acaba de cambiar `paths` (terminó un turno o se revirtió): para
    /// los demás agentes con turno en curso, lo que hay ahora es el contenido
    /// previo de esas rutas, no lo de su instantánea.
    fn rebase_others(&mut self, id: AgentId, paths: &[String]) {
        let Some(root) = self.checkpoints.as_ref().map(|s| s.root().to_path_buf()) else {
            return;
        };
        let others: Vec<AgentId> = self
            .agents
            .iter()
            .filter(|(o, b)| {
                **o != id
                    && !b.stopping
                    && matches!(b.state, AgentState::Running | AgentState::Paused)
            })
            .map(|(o, _)| *o)
            .collect();
        if others.is_empty() || paths.is_empty() {
            return;
        }
        let now: Vec<(String, Prev)> = paths
            .iter()
            .filter_map(|p| disk_prev(&root.join(p)).map(|v| (p.clone(), v)))
            .collect();
        let g = self
            .rebase_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        for o in others {
            if let Some(b) = self.agents.get_mut(&o) {
                for (p, v) in &now {
                    b.rebase.insert(p.clone(), (g, v.clone()));
                }
            }
        }
    }

    fn turn_done(&mut self, id: AgentId, seq: u64, end: TurnEnd) {
        let Some(a) = self.agents.get_mut(&id) else {
            return;
        };
        // Una sola vez por turno: `stop` puede enviar un segundo final.
        if a.seq != seq || !a.prompted {
            return;
        }
        a.prompted = false;
        a.last_end = Some(end.clone());
        if let Some(since) = a.running_since.take() {
            a.usage.active += since.elapsed();
        }
        // Si el turno terminó estando pausado (la señal llegó tarde), el grupo
        // no debe quedar congelado en reposo: el siguiente turno se colgaría.
        if a.state == AgentState::Paused
            && let Some(d) = &a.driver
        {
            let _ = d.resume();
        }
        a.slot = false;
        let name = a.spec.name.clone();
        let borrowed = std::mem::take(&mut a.borrowed);
        let can_edit = a.spec.can_edit;
        let looped = if matches!(end, TurnEnd::Completed) {
            a.detector.note_turn_end(can_edit)
        } else {
            None
        };
        let stopping = a.stopping;
        let turn = a.usage.turns;
        self.owners.release_agent(&name);
        self.give_back(&name, borrowed);
        // Lo que el turno dejó en sus archivos pasa a ser "lo último escrito".
        if let Some(store) = &self.checkpoints
            && let Err(e) = store.seal(&name, turn)
        {
            self.notice(id, NoticeKind::Error, format!("checkpoint: {e}"));
        }
        let touched = self
            .checkpoints
            .as_ref()
            .and_then(|s| s.list(&name, turn).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.path)
            .collect::<Vec<_>>();
        self.rebase_others(id, &touched);
        // Avisos antes de `TurnEnded` y del estado: quien sigue el turno deja
        // de escuchar en cuanto los ve.
        if !stopping {
            if let TurnEnd::Failed(e) = &end {
                if let Some(a) = self.agents.get_mut(&id) {
                    a.note = Some(e.clone());
                }
                self.notice(id, NoticeKind::Error, format!("{name}: {e}"));
            }
            if let Some(LoopKind::Turns { count }) = looped {
                self.notice(
                    id,
                    NoticeKind::Loop,
                    format!(
                        "bucle: {name} hizo {count} turnos seguidos sin cambiar ningún archivo"
                    ),
                );
            }
        }
        self.emit(Update::TurnEnded {
            id,
            end: end.clone(),
        });
        if !stopping {
            let state = if matches!(end, TurnEnd::Failed(_)) {
                AgentState::Failed
            } else {
                AgentState::Idle
            };
            self.set_state(id, state);
        }
        // Antes de repartir: quien esperaba este turno recupera su cupo.
        self.finish_delegations(id);
        self.pump();
    }

    fn pause(&mut self, id: AgentId, why: Option<&str>) -> Result<(), OrchError> {
        let a = self.agents.get_mut(&id).ok_or(OrchError::Unknown(id))?;
        if a.state != AgentState::Running {
            return Err(OrchError::State(a.state));
        }
        let driver = a.driver.clone().ok_or(OrchError::State(a.state))?;
        driver.pause().map_err(OrchError::Launch)?;
        if let Some(since) = a.running_since.take() {
            a.usage.active += since.elapsed();
        }
        a.note = why.map(str::to_string);
        self.set_state(id, AgentState::Paused);
        Ok(())
    }

    fn resume(&mut self, id: AgentId) -> Result<(), OrchError> {
        let a = self.agents.get_mut(&id).ok_or(OrchError::Unknown(id))?;
        if a.state != AgentState::Paused {
            return Err(OrchError::State(a.state));
        }
        let driver = a.driver.clone().ok_or(OrchError::State(a.state))?;
        driver.resume().map_err(OrchError::Launch)?;
        a.note = None;
        self.set_state(id, AgentState::Running);
        // Si espera un encargo, su reloj sigue parado.
        self.clock_on(id);
        Ok(())
    }

    fn cancel(&mut self, id: AgentId) -> Result<(), OrchError> {
        let a = self.agents.get_mut(&id).ok_or(OrchError::Unknown(id))?;
        match a.state {
            AgentState::Running | AgentState::Paused => {
                if a.driver.is_none() {
                    return Err(OrchError::State(a.state));
                }
                self.thaw(id);
                self.cancel_turn(id);
                Ok(())
            }
            AgentState::Queued => {
                a.pending.clear();
                if a.launch.is_some() {
                    // Lanzándose con cupo: el cupo queda libre ya, no al acabar
                    // el arranque.
                    a.slot = false;
                    // Lanzado para este turno, se aborta (el proceso muere con
                    // el futuro). Con `start` es la instancia de una sesión:
                    // sigue arrancando y queda en reposo.
                    if !a.keep
                        && let Some(h) = a.launch.take()
                    {
                        h.abort();
                        a.launch_seq += 1;
                    }
                }
                self.queue.retain(|q| *q != id);
                self.set_state(id, AgentState::Idle);
                self.finish_delegations(id);
                self.pump();
                Ok(())
            }
            s => Err(OrchError::State(s)),
        }
    }

    fn stop(&mut self, id: AgentId) -> Result<(), OrchError> {
        let a = self.agents.get_mut(&id).ok_or(OrchError::Unknown(id))?;
        if a.state == AgentState::Stopped {
            return Ok(());
        }
        // Con un turno en vuelo, el proceso escribe hasta morir: la propiedad
        // se suelta en `turn_done`, junto al sellado, cuando ya no puede.
        let in_turn = a.prompted
            && a.driver.is_some()
            && matches!(a.state, AgentState::Running | AgentState::Paused);
        let seq = a.seq;
        a.stopping = true;
        a.pending.clear();
        a.slot = false;
        a.running_since = None;
        let name = a.spec.name.clone();
        let driver = a.driver.take();
        let borrowed = std::mem::take(&mut a.borrowed);
        if let Some(h) = a.launch.take() {
            // Soltar el lanzamiento suelta el proceso: su `Drop` mata al grupo.
            h.abort();
        }
        self.queue.retain(|q| *q != id);
        if !in_turn {
            self.owners.release_agent(&name);
        }
        // Lo prestado vuelve ya: quien lo prestó deja de esperar ahora, y un
        // agente que se para no reclama nada más.
        self.give_back(&name, borrowed);
        self.set_state(id, AgentState::Stopped);
        self.finish_delegations(id);
        if let Some(d) = driver {
            let tx = self.tx.clone();
            tokio::spawn(async move {
                // Un agente pausado no atiende SIGTERM hasta SIGCONT: lo cubre el driver.
                d.shutdown().await;
                if in_turn {
                    // Muerto el proceso, el turno ya no escribe. Si el driver no
                    // lo cerró (un descendiente fuera del grupo retiene su
                    // salida), se cierra aquí; `turn_done` ignora un segundo final.
                    let _ = tx.send(Cmd::TurnDone {
                        id,
                        seq,
                        end: TurnEnd::Cancelled,
                    });
                }
            });
        }
        self.pump();
        Ok(())
    }

    async fn shutdown_all(&mut self) {
        self.closing = true;
        self.queue.clear();
        let mut drivers = Vec::new();
        let mut launches = Vec::new();
        for a in self.agents.values_mut() {
            a.stopping = true;
            a.state = AgentState::Stopped;
            if let Some(d) = a.driver.take() {
                drivers.push(d);
            }
            if let Some(h) = a.launch.take() {
                h.abort();
                launches.push(h);
            }
        }
        // Esperar a que los lanzamientos abortados suelten sus procesos.
        for h in launches {
            let _ = h.await;
        }
        // En paralelo: cada uno puede tardar su gracia.
        futures::future::join_all(drivers.iter().map(|d| d.shutdown())).await;
    }
}
