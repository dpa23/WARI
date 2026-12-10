//! Supervisor multiagente: un actor que posee todo el estado (cupos, cola FIFO,
//! presupuestos, bucles, propiedad de archivos). Se le habla por mensajes; no
//! hay `Mutex` compartido. No conoce ACP ni procesos: ejecuta turnos a través
//! de un [`Driver`] que le entrega quien lo construye (`acp_south`, o un falso
//! en las pruebas).

pub mod actor;
pub mod budget;
pub mod loop_detect;
pub mod pipeline;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub use actor::{Delegation, Gate, Grant, Handle, MAX_DEPTH, Supervisor, SupervisorConfig};
pub use budget::{Budget, Exceeded, Usage};
pub use loop_detect::{LoopKind, LoopLimits};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Identificador de un agente dentro del supervisor (empieza en 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentId(pub u32);

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Qué se pide lanzar. `profile` nombra un perfil del registro de `acp_south`.
#[derive(Debug, Clone)]
pub struct AgentSpec {
    pub name: String,
    pub profile: String,
    /// Si puede editar archivos (cuenta para los bucles de turnos sin cambios).
    pub can_edit: bool,
    pub budget: Budget,
}

/// Eventos normalizados que un turno emite al supervisor.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    Text(String),
    Thought(String),
    ToolCall {
        name: String,
        input: serde_json::Value,
    },
    /// El agente escribe (o propone escribir) este archivo.
    Edit {
        path: std::path::PathBuf,
    },
    /// Tokens consumidos desde el último evento (entrada + salida).
    Tokens(u64),
    /// Algo para mostrar tal cual (JSON del protocolo del agente: llamadas a
    /// herramientas, diffs, planes). El supervisor no lo interpreta.
    Display(serde_json::Value),
}

/// Cómo terminó un turno.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Cancelled,
    Failed(String),
}

/// Control de un agente ya lanzado. Los métodos de señal no son asíncronos:
/// el supervisor los llama sin esperar.
pub trait Driver: Send + Sync + 'static {
    /// Envía un turno; el futuro emite eventos y vuelve cuando termina.
    ///
    /// El envío ocurre al llamar, no al primer `poll`: el supervisor llama
    /// desde su tarea, así que una `cancel` posterior llega siempre detrás
    /// del turno al que se refiere.
    fn prompt(
        &self,
        text: String,
        events: tokio::sync::mpsc::UnboundedSender<TurnEvent>,
    ) -> BoxFuture<'static, TurnEnd>;
    /// Congela al agente (SIGSTOP al grupo).
    fn pause(&self) -> Result<(), String>;
    fn resume(&self) -> Result<(), String>;
    /// Pide cancelar el turno en curso sin matar al agente.
    fn cancel(&self);
    /// Termina al agente y a todos sus descendientes.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

/// Crea el driver de un agente (lanza el proceso y negocia ACP).
pub trait Launcher: Send + Sync + 'static {
    fn launch(
        &self,
        id: AgentId,
        spec: &AgentSpec,
        gate: Gate,
    ) -> BoxFuture<'static, Result<Arc<dyn Driver>, String>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Queued,
    Running,
    Paused,
    Idle,
    Stopped,
    Failed,
}

/// Foto de un agente para `/wari status`.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: AgentId,
    pub name: String,
    pub state: AgentState,
    pub usage: Usage,
    pub budget: Budget,
    pub note: Option<String>,
    /// Cómo terminó su último turno (`None` si aún no terminó ninguno).
    pub last_end: Option<TurnEnd>,
}

/// Novedades que el supervisor emite por `broadcast`.
#[derive(Debug, Clone)]
pub enum Update {
    State {
        id: AgentId,
        state: AgentState,
    },
    Event {
        id: AgentId,
        event: TurnEvent,
    },
    TurnEnded {
        id: AgentId,
        end: TurnEnd,
    },
    Notice {
        id: AgentId,
        kind: NoticeKind,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Loop,
    Budget,
    Conflict,
    Error,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum OrchError {
    #[error("el supervisor está cerrado")]
    Closed,
    #[error("agente {0} desconocido")]
    Unknown(AgentId),
    #[error("el agente está en estado {0:?}")]
    State(AgentState),
    #[error("no se pudo lanzar: {0}")]
    Launch(String),
    #[error("presupuesto agotado: {0}")]
    Budget(Exceeded),
    #[error("encargo imposible: {0}")]
    Delegation(String),
}
