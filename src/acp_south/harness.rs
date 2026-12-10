//! Lo que cada agente hijo ofrece de su harness (comandos `/`, opciones de
//! sesión, modos, capacidades) y el canal para cambiar sus opciones.
//!
//! Lo llena la sesión de cada hijo (`run_session`) y lo lee la cara norte
//! para enseñárselo a Zed. Es propio de ACP y no afecta a la supervisión:
//! por eso va de sur a norte sin pasar por el supervisor.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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
    /// La sesión que la llena (ver [`Seat`]).
    session: u64,
}

/// Registro compartido de harnesses, por agente.
pub struct Hub {
    entries: Mutex<HashMap<AgentId, Entry>>,
    changes: broadcast::Sender<AgentId>,
    next_session: AtomicU64,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            changes: broadcast::channel(256).0,
            next_session: AtomicU64::new(0),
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

    /// Abre la entrada de una sesión nueva de `id`. La de una sesión anterior
    /// del mismo agente (un lanzamiento abortado que aún se cierra) deja de
    /// contar: lo que escriba después se descarta.
    pub(crate) fn seat(self: &Arc<Self>, id: AgentId) -> Seat {
        let session = self.next_session.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(
            id,
            Entry {
                harness: Harness::default(),
                orders: None,
                session,
            },
        );
        let _ = self.changes.send(id);
        Seat {
            hub: self.clone(),
            id,
            session,
        }
    }

    /// Aplica `f` a la entrada de `id` si sigue siendo de `session`, y avisa.
    fn with(&self, id: AgentId, session: u64, f: impl FnOnce(&mut Entry)) {
        {
            let mut m = self.lock();
            match m.get_mut(&id) {
                Some(e) if e.session == session => f(e),
                _ => return,
            }
        }
        let _ = self.changes.send(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<AgentId, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// La entrada de una sesión en el [`Hub`]. Al soltarse (la sesión terminó)
/// la borra, salvo que ya sea de una sesión posterior del mismo agente.
pub(crate) struct Seat {
    hub: Arc<Hub>,
    id: AgentId,
    session: u64,
}

impl Seat {
    /// Modifica el harness del agente y avisa del cambio.
    pub(crate) fn update(&self, f: impl FnOnce(&mut Harness)) {
        self.hub.with(self.id, self.session, |e| f(&mut e.harness));
    }

    /// La sesión del agente está abierta: ya admite peticiones.
    pub(crate) fn attach(&self, orders: mpsc::UnboundedSender<Order>) {
        self.hub.with(self.id, self.session, |e| {
            e.orders = Some(orders);
            e.harness.ready = true;
        });
    }

    /// La sesión terminó: borra su entrada. Lo que llegue después se descarta.
    pub(crate) fn close(&self) {
        let mut m = self.hub.lock();
        if m.get(&self.id).is_some_and(|e| e.session == self.session) {
            m.remove(&self.id);
            drop(m);
            let _ = self.hub.changes.send(self.id);
        }
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.close();
    }
}

fn gone() -> String {
    "el agente no tiene una sesión abierta".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn una_sesion_vieja_no_toca_la_entrada_de_la_nueva() {
        let hub = Arc::new(Hub::default());
        let id = AgentId(1);
        // Un lanzamiento abortado aún se cierra cuando ya corre el siguiente.
        let old = hub.seat(id);
        let new = hub.seat(id);
        let (tx, _rx) = mpsc::unbounded_channel();
        new.attach(tx);
        old.update(|h| h.caps = Some(AgentCapabilities::default()));
        assert!(hub.get(id).is_some_and(|h| h.caps.is_none()));
        drop(old);
        assert!(hub.get(id).is_some_and(|h| h.ready));
        new.close();
        assert!(hub.get(id).is_none());
    }
}
