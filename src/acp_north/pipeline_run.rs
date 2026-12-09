//! Ejecución de pipelines desde el chat, con gates como permisos de Zed.

use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    SessionId, SessionUpdate, StopReason, ToolCall, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};

use super::{North, send_chunk, send_text, size};
use crate::orch::pipeline::Pipeline;
use crate::orch::{AgentId, AgentSpec};

/// Qué decidió el usuario en un gate.
#[derive(Debug, PartialEq, Eq)]
enum Gate {
    Go,
    Stop,
    RevertAndStop,
}

impl North {
    pub(super) async fn run_pipeline(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &SessionId,
        key: &str,
        name: Option<String>,
        input: String,
    ) -> StopReason {
        let pipeline = match Pipeline::load(&self.root, name.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                send_text(cx, sid, format!("{e}"));
                return StopReason::EndTurn;
            }
        };
        let reg = self.config.registry();
        if let Some(s) = pipeline.steps.iter().find(|s| reg.get(&s.agent).is_none()) {
            send_text(
                cx,
                sid,
                format!(
                    "El paso «{}» usa «{}», que no es un perfil conocido.",
                    s.name, s.agent
                ),
            );
            return StopReason::EndTurn;
        }
        let session_no = match self.state.lock().expect("estado").sessions.get(key) {
            Some(s) => s.no,
            None => return StopReason::EndTurn,
        };
        let total = pipeline.steps.len();
        let mut prev = String::new();
        for (i, step) in pipeline.steps.iter().enumerate() {
            if self.cancelled(key) {
                send_text(cx, sid, "\n\nPipeline cancelado.".into());
                return StopReason::Cancelled;
            }
            send_text(
                cx,
                sid,
                format!(
                    "\n\n### ▶ {} · paso {}/{}: {} (@{})\n\n",
                    pipeline.name,
                    i + 1,
                    total,
                    step.name,
                    step.agent
                ),
            );
            let spec = AgentSpec {
                name: self.reserve(
                    key,
                    &format!("{}.{}.{}", step.agent, session_no, safe(&step.name)),
                ),
                profile: step.agent.clone(),
                can_edit: true,
                budget: step
                    .budget
                    .as_ref()
                    .map(|b| b.budget())
                    .unwrap_or_else(|| self.config.budget.budget()),
            };
            let mut rx = self.handle.subscribe();
            let id = match self.handle.submit(spec, step.render(&prev, &input)).await {
                Ok(id) => id,
                Err(e) => {
                    send_text(cx, sid, format!("No se pudo lanzar el paso: {e}"));
                    return StopReason::EndTurn;
                }
            };
            if !self.activate(key, id) {
                let _ = self.handle.cancel(id).await;
            }
            let out = self.stream(cx, sid, &mut rx, id, &step.agent).await;
            self.deactivate(key);
            // Cada paso es un agente propio: su contexto no se reutiliza. Parado,
            // su diff y su revert siguen disponibles.
            let _ = self.handle.stop(id).await;
            if out.stop == StopReason::Cancelled || self.cancelled(key) {
                send_text(cx, sid, "\n\nPipeline cancelado.".into());
                return StopReason::Cancelled;
            }
            if !out.ok {
                send_text(
                    cx,
                    sid,
                    format!(
                        "\n\nPipeline detenido: el paso «{}» no terminó bien.",
                        step.name
                    ),
                );
                return StopReason::EndTurn;
            }
            if !step.passes(&out.text) {
                send_text(
                    cx,
                    sid,
                    format!(
                        "\n\nPipeline detenido: el paso «{}» no contiene «{}».",
                        step.name,
                        step.require.as_deref().unwrap_or("")
                    ),
                );
                return StopReason::EndTurn;
            }
            prev = out.text;
            let Some(next) = pipeline.steps.get(i + 1) else {
                break;
            };
            if !step.mode.gated() {
                continue;
            }
            let decision = self.gate(cx, sid, key, id, i, &step.name, &next.name).await;
            if self.cancelled(key) {
                send_text(cx, sid, "\n\nPipeline cancelado.".into());
                return StopReason::Cancelled;
            }
            match decision {
                Gate::Go => {}
                Gate::Stop => {
                    send_text(cx, sid, "\n\nPipeline detenido por el usuario.".into());
                    return StopReason::EndTurn;
                }
                Gate::RevertAndStop => {
                    let msg = match self.handle.revert(id, None, false).await {
                        Ok((t, files)) => format!(
                            "Revertido el turno {t} ({} archivos). Pipeline detenido.",
                            files.len()
                        ),
                        Err(e) => format!("No se revirtió: {e}. Pipeline detenido."),
                    };
                    send_text(cx, sid, format!("\n\n{msg}"));
                    return StopReason::EndTurn;
                }
            }
        }
        send_text(
            cx,
            sid,
            format!("\n\n✓ Pipeline «{}» terminado.", pipeline.name),
        );
        StopReason::EndTurn
    }

    /// Muestra el resumen del paso y pregunta si seguir.
    #[allow(clippy::too_many_arguments)]
    async fn gate(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &SessionId,
        key: &str,
        id: AgentId,
        i: usize,
        step: &str,
        next: &str,
    ) -> Gate {
        let mut summary = format!("\n\n**Gate tras «{step}».** ");
        match self.handle.diff(id, None).await {
            Ok((_, files)) if !files.is_empty() => {
                summary += "Archivos cambiados:\n";
                for f in files {
                    summary += &format!(
                        "- `{}` {:?} ({} → {} bytes)\n",
                        f.path,
                        f.kind,
                        size(f.prev_size),
                        size(f.current_size)
                    );
                }
            }
            _ => summary += "No cambió archivos.\n",
        }
        send_text(cx, sid, summary);
        let call = format!("wari-gate-{}-{i}", id.0);
        let title = format!("¿Seguir con «{next}»?");
        send_chunk(
            cx,
            sid,
            SessionUpdate::ToolCall(
                ToolCall::new(call.clone(), title.clone())
                    .kind(ToolKind::Think)
                    .status(ToolCallStatus::Pending),
            ),
        );
        let req = RequestPermissionRequest::new(
            sid.clone(),
            ToolCallUpdate::new(call.clone(), ToolCallUpdateFields::new().title(title)),
            vec![
                PermissionOption::new(
                    "seguir",
                    format!("Seguir con «{next}»"),
                    PermissionOptionKind::AllowOnce,
                ),
                PermissionOption::new(
                    "revertir",
                    "Revertir este paso y parar",
                    PermissionOptionKind::RejectOnce,
                ),
                PermissionOption::new(
                    "parar",
                    "Parar el pipeline",
                    PermissionOptionKind::RejectAlways,
                ),
            ],
        );
        // Si Zed cancela el turno sin contestar al gate, no se espera más.
        let answer = match self.on_cancel(key) {
            None => None,
            Some(cancelled) => tokio::select! {
                r = cx.send_request(req).block_task() => Some(r),
                _ = cancelled => None,
            },
        };
        let decision = match answer.and_then(|r| r.ok()).map(|r| r.outcome) {
            Some(RequestPermissionOutcome::Selected(s)) => match &*s.option_id.0 {
                "seguir" => Gate::Go,
                "revertir" => Gate::RevertAndStop,
                _ => Gate::Stop,
            },
            _ => Gate::Stop,
        };
        let status = if decision == Gate::Go {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::Failed
        };
        send_chunk(
            cx,
            sid,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call,
                ToolCallUpdateFields::new().status(status),
            )),
        );
        decision
    }
}

/// Nombre de paso apto para un nombre de agente (checkpoints).
fn safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}
