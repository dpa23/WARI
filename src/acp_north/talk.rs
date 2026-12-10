//! Agentes que se hablan (R9): las herramientas MCP que WARI da a cada hijo.
//!
//! `ask` encarga un turno a otro agente de la misma sesión de Zed y devuelve
//! su respuesta; `agents` dice quiénes hay. En Zed, el encargo es una
//! tarjeta «claude → agy: …» con el texto del encargado; sus herramientas se
//! ven como las de cualquier agente y sus pausas se preguntan igual.

use std::time::Duration;

use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    ContentBlock, SessionId, SessionUpdate, StopReason, TextContent, ToolCall, ToolCallContent,
    ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use serde_json::json;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use super::{North, send_chunk};
use crate::mcp::server::{Progress, ToolDef, ToolOutput, Tools};
use crate::orch::{AgentId, AgentState, BoxFuture, Delegation, Handle, OrchError, Update};

/// Cuánto espera un encargo a que el agente pedido quede libre.
const BUSY_LIMIT: Duration = Duration::from_secs(600);
/// Cada cuánto se refresca el texto de una tarjeta de encargo.
pub(super) const CARD_EVERY: Duration = Duration::from_millis(300);

/// A dónde va el texto de un turno que se sigue.
pub(super) enum Sink {
    /// Al chat, tras `**@agente**`.
    Chat,
    /// A la tarjeta de un encargo.
    Card { call: ToolCallId, ask: String },
}

/// Quien llama al servidor MCP: un agente lanzado por WARI.
#[derive(Debug, Clone)]
pub(super) struct Caller {
    pub id: AgentId,
    pub profile: String,
    /// Sesión de Zed en la que trabaja.
    pub key: String,
}

/// Las herramientas de WARI para los hijos.
pub(super) struct Talk(pub North);

impl Tools for Talk {
    type Caller = Caller;

    fn instructions(&self, caller: &Caller) -> Option<String> {
        Some(format!(
            "Servidor de WARI, el orquestador que te lanzó (eres {}). `agents` dice qué agentes \
             hay, para qué sirve cada uno y si está libre; `ask` le encarga un trabajo a uno y \
             espera su respuesta: su texto y los archivos que cambió. El otro agente no ve tu \
             conversación, así que el encargo debe bastar por sí solo. Puedes hacer varios `ask` \
             a la vez a agentes distintos.",
            caller.profile
        ))
    }

    fn list(&self, caller: &Caller) -> Vec<ToolDef> {
        let others: Vec<&String> = self
            .0
            .installed
            .iter()
            .filter(|p| **p != caller.profile)
            .collect();
        let mut agent = json!({"type": "string", "description": "A quién se lo encargas"});
        if !others.is_empty() {
            agent["enum"] = json!(others);
        }
        vec![
            ToolDef {
                name: "agents".into(),
                description: "Agentes de WARI: para qué sirve cada uno y su estado en esta sesión."
                    .into(),
                input_schema: json!({"type": "object", "properties": {}}),
            },
            ToolDef {
                name: "ask".into(),
                description: "Encarga un trabajo a otro agente (un turno suyo en este mismo \
                              proyecto) y espera su respuesta: devuelve su texto y los archivos \
                              que cambió. El encargo debe ser autocontenido."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "agent": agent,
                        "message": {
                            "type": "string",
                            "description": "El encargo completo: qué hacer, dónde y qué devolver"
                        }
                    },
                    "required": ["agent", "message"]
                }),
            },
        ]
    }

    fn call(
        &self,
        caller: Caller,
        name: String,
        args: serde_json::Value,
        progress: Progress,
    ) -> BoxFuture<'static, ToolOutput> {
        let north = self.0.clone();
        Box::pin(async move {
            let arg = |k: &str| {
                args.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            match name.as_str() {
                "agents" => ToolOutput {
                    text: north.agents_for(&caller).await,
                    is_error: false,
                },
                "ask" => {
                    let agent = arg("agent").trim_start_matches('@').to_string();
                    north.ask(&caller, &agent, arg("message"), &progress).await
                }
                other => ToolOutput {
                    text: format!("herramienta desconocida: {other}"),
                    is_error: true,
                },
            }
        })
    }
}

/// Instrucciones del agente principal del modo auto. `None` si no hay a
/// quién encargar nada.
pub(super) fn lead_instructions(lead: &str, agents: &[(String, String)]) -> Option<String> {
    let list: String = agents
        .iter()
        .filter(|(p, _)| p != lead)
        .map(|(p, d)| format!("- {p}: {d}\n"))
        .collect();
    if list.is_empty() {
        return None;
    }
    Some(format!(
        "Trabajas dentro de WARI, un orquestador de agentes de programación, como agente \
         principal: el autor te habla a ti y tú repartes el trabajo cuando conviene. Con la \
         herramienta `ask` del servidor MCP `wari` le encargas un trabajo a otro agente y \
         recibes su respuesta y los archivos que cambió; con `agents` ves quién está libre. \
         Los otros agentes:\n{list}\nEncarga cuando ayude: una revisión independiente, \
         investigar mientras tú programas, tareas en paralelo o lo que otro hace mejor. Cada \
         encargo debe ser autocontenido, porque el otro no ve esta conversación. Revisa lo que \
         te devuelven antes de darlo por bueno. Lo pequeño, hazlo tú."
    ))
}

impl North {
    /// Texto de la herramienta `agents`.
    async fn agents_for(&self, caller: &Caller) -> String {
        let snaps = self.handle.status().await.unwrap_or_default();
        let mine = {
            let st = self.state.lock().expect("estado");
            st.sessions
                .get(&caller.key)
                .map(|s| s.agents.clone())
                .unwrap_or_default()
        };
        let mut out = String::new();
        for p in self.installed.iter() {
            let state = mine
                .get(p)
                .and_then(|id| snaps.iter().find(|s| s.id == *id))
                .map(|s| match s.state {
                    AgentState::Idle => "libre",
                    AgentState::Queued => "en cola",
                    AgentState::Running => "trabajando",
                    AgentState::Paused => "pausado",
                    AgentState::Stopped | AgentState::Failed => {
                        "parado (se relanza al pedirle algo)"
                    }
                })
                .unwrap_or("sin lanzar (se lanza al pedirle algo)");
            let me = if *p == caller.profile { " (tú)" } else { "" };
            out += &format!("- {p}{me}: {} [{state}]\n", self.description(p));
        }
        out
    }

    /// La herramienta `ask`: un turno de `profile` en la sesión de `caller`.
    async fn ask(
        &self,
        caller: &Caller,
        profile: &str,
        message: String,
        progress: &Progress,
    ) -> ToolOutput {
        let fail = |text: String| ToolOutput {
            text,
            is_error: true,
        };
        if !self.installed.iter().any(|p| p == profile) {
            return fail(format!(
                "«{profile}» no es un agente instalado; elige uno de: {}",
                self.installed.join(", ")
            ));
        }
        if profile == caller.profile {
            return fail(format!("tú eres {profile}: encárgaselo a otro agente"));
        }
        if message.trim().is_empty() {
            return fail("el encargo está vacío".into());
        }
        let Some(cx) = self.conn.get().cloned() else {
            return fail("WARI aún no habla con el editor".into());
        };
        let key = caller.key.clone();
        let sid = SessionId::from(key.clone());
        let deadline = tokio::time::Instant::now() + BUSY_LIMIT;
        let mut replaced = false;
        let (d, mut rx) = loop {
            if self.cancelled(&key) {
                return fail("el turno se canceló".into());
            }
            let child = match self.ensure(&key, profile).await {
                Ok(i) => i,
                Err(e) => return fail(e),
            };
            // Antes del encargo: no se pierde ningún evento de su turno.
            let rx = self.handle.subscribe();
            match self
                .handle
                .delegate(caller.id, child, message.clone())
                .await
            {
                Ok(d) => break (d, rx),
                // Murió: `ensure` lo sustituye, una vez.
                Err(OrchError::State(AgentState::Stopped | AgentState::Failed)) if !replaced => {
                    replaced = true;
                }
                Err(OrchError::State(
                    AgentState::Queued | AgentState::Running | AgentState::Paused,
                )) => {
                    // Mientras espera cede su cupo: si no, un `child` en cola
                    // podría no arrancar nunca.
                    let parked = match self.handle.park(caller.id, child).await {
                        Ok(d) => Parked(self.handle.clone(), d),
                        Err(e) => return fail(format!("no se pudo encargar a {profile}: {e}")),
                    };
                    progress.send(format!("{profile} está ocupado; el encargo espera"));
                    let waited = tokio::time::timeout_at(deadline, idle(rx, child)).await;
                    drop(parked);
                    if waited.is_err() {
                        return fail(format!(
                            "{profile} siguió ocupado más de {} minutos",
                            BUSY_LIMIT.as_secs() / 60
                        ));
                    }
                }
                Err(e) => return fail(format!("no se pudo encargar a {profile}: {e}")),
            }
        };
        let child = d.child;
        let call = ToolCallId::from(format!("wari-ask-{}", d.ticket));
        send_chunk(
            &cx,
            &sid,
            SessionUpdate::ToolCall(
                ToolCall::new(
                    call.clone(),
                    format!("{} → {profile}: {}", caller.profile, summary(&message)),
                )
                .kind(ToolKind::Other)
                .status(ToolCallStatus::InProgress)
                .content(card_content(&message, "")),
            ),
        );
        let card = Card {
            cx: cx.clone(),
            sid: sid.clone(),
            call: call.clone(),
            ask: message.clone(),
        };
        let mut pending = Pending::new(self, d, &key, card);
        progress.send(format!("{profile} trabaja en el encargo"));
        let sink = Sink::Card {
            call: call.clone(),
            ask: message.clone(),
        };
        let out = self.stream(&cx, &sid, &mut rx, child, profile, &sink).await;
        pending.finish();
        // Los de su turno: si no cambió nada, ninguno (no los de otro turno).
        let files = match out.ok {
            true => self
                .handle
                .diff(child, Some(d.turn))
                .await
                .map(|(_, f)| f.into_iter().map(|e| e.path).collect::<Vec<_>>())
                .unwrap_or_default(),
            false => Vec::new(),
        };
        pending.close(out.ok, &out.text);
        // Hasta aquí cuenta como en vuelo: Zed recibe la tarjeta final antes
        // de que el turno de chat responda (ver `North::drain_asks`).
        drop(pending);
        let mut text = if out.text.trim().is_empty() {
            "(sin texto)".to_string()
        } else {
            out.text
        };
        if !files.is_empty() {
            text += &format!("\n\nArchivos que cambió: {}", files.join(", "));
        }
        if !out.ok {
            let why = match out.stop {
                StopReason::Cancelled => "se canceló",
                _ => "falló",
            };
            text = format!("{profile} no terminó el encargo: {why}.\n\n{text}");
        }
        ToolOutput {
            text,
            is_error: !out.ok,
        }
    }

    /// Anota (o quita) un encargo en vuelo de la sesión: cancelar en Zed
    /// cancela también al encargado. Al anotarlo, `false` si Zed ya canceló
    /// el turno (antes de que el encargo estuviera anotado).
    fn track(&self, key: &str, d: Delegation, on: bool) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = st.sessions.get_mut(key) else {
            return true;
        };
        if on {
            s.asks.insert(d.ticket, d.child);
            !s.cancelled
        } else {
            s.asks.remove(&d.ticket);
            true
        }
    }
}

/// La tarjeta de un encargo en Zed.
struct Card {
    cx: ConnectionTo<Client>,
    sid: SessionId,
    call: ToolCallId,
    ask: String,
}

impl Card {
    fn close(&self, ok: bool, answer: &str) {
        send_chunk(
            &self.cx,
            &self.sid,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                self.call.clone(),
                ToolCallUpdateFields::new()
                    .status(if ok {
                        ToolCallStatus::Completed
                    } else {
                        ToolCallStatus::Failed
                    })
                    .content(card_content(&self.ask, answer)),
            )),
        );
    }
}

/// Encargo en vuelo. Si `ask` se suelta antes de acabar (el cliente MCP lo
/// canceló o se fue), cancela el turno encargado; siempre cierra el encargo
/// y su tarjeta.
struct Pending {
    north: North,
    d: Delegation,
    key: String,
    done: bool,
    card: Option<Card>,
}

impl Pending {
    fn new(north: &North, d: Delegation, key: &str, card: Card) -> Pending {
        if !north.track(key, d, true) {
            north.handle.cancel_now(d.child);
        }
        Pending {
            north: north.clone(),
            d,
            key: key.to_string(),
            done: false,
            card: Some(card),
        }
    }

    /// El turno encargado terminó: soltarlo ya no lo cancela.
    fn finish(&mut self) {
        self.done = true;
    }

    /// Cierra la tarjeta con la respuesta del encargado.
    fn close(&mut self, ok: bool, answer: &str) {
        if let Some(c) = self.card.take() {
            c.close(ok, answer);
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.done {
            self.north.handle.cancel_now(self.d.child);
        }
        // Abierta, quedaría girando en Zed para siempre.
        if let Some(c) = self.card.take() {
            c.close(false, "_(encargo cancelado)_");
        }
        self.north.handle.undelegate(self.d);
        self.north.track(&self.key, self.d, false);
    }
}

/// Espera a que un agente ocupado quede libre (ver `Handle::park`); al
/// soltarse, deja de esperar.
struct Parked(Handle, Delegation);

impl Drop for Parked {
    fn drop(&mut self) {
        self.0.undelegate(self.1);
    }
}

/// Espera a que `id` quede en reposo o muera. Si se perdieron eventos,
/// vuelve: quien llama lo intenta de nuevo.
async fn idle(mut rx: broadcast::Receiver<Update>, id: AgentId) {
    loop {
        match rx.recv().await {
            Ok(Update::State {
                id: i,
                state: AgentState::Idle | AgentState::Stopped | AgentState::Failed,
            }) if i == id => return,
            Ok(_) => {}
            Err(RecvError::Lagged(_) | RecvError::Closed) => return,
        }
    }
}

/// Primera línea del encargo, como mucho 60 caracteres.
fn summary(s: &str) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        out.push('…');
    }
    out
}

/// Contenido de la tarjeta: el encargo y lo que lleva dicho el encargado.
pub(super) fn card_content(ask: &str, answer: &str) -> Vec<ToolCallContent> {
    let mut v = vec![ToolCallContent::from(ContentBlock::Text(TextContent::new(
        format!("**Encargo:** {ask}"),
    )))];
    if !answer.is_empty() {
        v.push(ToolCallContent::from(ContentBlock::Text(TextContent::new(
            answer.to_string(),
        ))));
    }
    v
}

/// Refresca la tarjeta de un encargo con el texto que lleva.
pub(super) fn card_progress(
    cx: &agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
    sid: &SessionId,
    call: &ToolCallId,
    ask: &str,
    answer: &str,
) {
    send_chunk(
        cx,
        sid,
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            call.clone(),
            ToolCallUpdateFields::new().content(card_content(ask, answer)),
        )),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_resumen_es_la_primera_linea_corta() {
        assert_eq!(summary("\n  revisa src/a.rs\nluego b"), "revisa src/a.rs");
        let largo = "x".repeat(80);
        assert_eq!(summary(&largo).chars().count(), 61);
    }

    #[test]
    fn el_principal_conoce_a_los_demas() {
        let agents = vec![
            ("claude".to_string(), "programa".to_string()),
            ("agy".to_string(), "investiga".to_string()),
        ];
        let t = lead_instructions("claude", &agents).unwrap();
        assert!(t.contains("- agy: investiga") && !t.contains("- claude"));
        assert!(t.contains("`ask`"));
        assert!(lead_instructions("claude", &agents[..1]).is_none());
    }
}
