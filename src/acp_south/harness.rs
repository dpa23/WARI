//! Lo que cada agente hijo ofrece de su harness (comandos `/`, opciones de
//! sesión, modos, capacidades) y el canal para cambiar sus opciones.
//!
//! Lo llena la sesión de cada hijo (`run_session`) y lo lee la cara norte
//! para enseñárselo a Zed. Es propio de ACP y no afecta a la supervisión:
//! por eso va de sur a norte sin pasar por el supervisor.

use std::collections::HashMap;
use std::sync::Mutex;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, SessionConfigId, SessionConfigOption,
    SessionConfigOptionValue, SessionModeId, SessionModeState,
};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::Order;
use crate::orch::AgentId;

/// Foto del harness de un agente.
#[derive(Debug, Clone, Default)]
pub struct Harness {
    /// Comandos `/` que anuncia (`available_commands_update`).
    pub commands: Vec<AvailableCommand>,
    /// Opciones de sesión (modelo, esfuerzo, modo…), lista completa.
    pub config: Vec<SessionConfigOption>,
    /// Modos (mecanismo anterior a las opciones de sesión).
    pub modes: Option<SessionModeState>,
    /// Capacidades que declaró en `initialize`.
    pub caps: Option<AgentCapabilities>,
    /// Su sesión ACP ya está abierta.
    pub ready: bool,
}

/// Peticiones de la cara norte a la sesión de un hijo.
pub(crate) enum Control {
    SetConfig {
        id: SessionConfigId,
        value: SessionConfigOptionValue,
        reply: oneshot::Sender<Result<Vec<SessionConfigOption>, String>>,
    },
    SetMode {
        mode: SessionModeId,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

struct Entry {
    harness: Harness,
    orders: Option<mpsc::UnboundedSender<Order>>,
}

/// Registro compartido de harnesses, por agente.
pub struct Hub {
    entries: Mutex<HashMap<AgentId, Entry>>,
    changes: broadcast::Sender<AgentId>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            changes: broadcast::channel(256).0,
        }
    }
}

impl Hub {
    pub fn get(&self, id: AgentId) -> Option<Harness> {
        self.lock().get(&id).map(|e| e.harness.clone())
    }

    /// Avisa del agente cuyo harness cambió (o desapareció).
    pub fn subscribe(&self) -> broadcast::Receiver<AgentId> {
        self.changes.subscribe()
    }

    /// Cambia una opción de sesión del agente; devuelve su lista completa.
    pub async fn set_config(
        &self,
        id: AgentId,
        option: SessionConfigId,
        value: SessionConfigOptionValue,
    ) -> Result<Vec<SessionConfigOption>, String> {
        let (reply, rx) = oneshot::channel();
        self.send(
            id,
            Control::SetConfig {
                id: option,
                value,
                reply,
            },
        )?;
        rx.await.map_err(|_| gone())?
    }

    /// Cambia el modo del agente.
    pub async fn set_mode(&self, id: AgentId, mode: SessionModeId) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.send(id, Control::SetMode { mode, reply })?;
        rx.await.map_err(|_| gone())?
    }

    fn send(&self, id: AgentId, c: Control) -> Result<(), String> {
        let orders = self
            .lock()
            .get(&id)
            .and_then(|e| e.orders.clone())
            .ok_or_else(gone)?;
        orders.send(Order::Control(c)).map_err(|_| gone())
    }

    /// Modifica el harness del agente y avisa del cambio.
    pub(crate) fn update(&self, id: AgentId, f: impl FnOnce(&mut Harness)) {
        {
            let mut m = self.lock();
            let e = m.entry(id).or_insert_with(|| Entry {
                harness: Harness::default(),
                orders: None,
            });
            f(&mut e.harness);
        }
        let _ = self.changes.send(id);
    }

    /// La sesión del agente está abierta: ya admite peticiones.
    pub(crate) fn attach(&self, id: AgentId, orders: mpsc::UnboundedSender<Order>) {
        if let Some(e) = self.lock().get_mut(&id) {
            e.orders = Some(orders);
        }
        self.update(id, |h| h.ready = true);
    }

    /// La sesión del agente terminó.
    pub(crate) fn remove(&self, id: AgentId) {
        self.lock().remove(&id);
        let _ = self.changes.send(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<AgentId, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn gone() -> String {
    "el agente no tiene una sesión abierta".to_string()
}
