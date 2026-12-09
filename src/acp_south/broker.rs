//! Broker de las peticiones que un agente hijo hace a su cliente (WARI):
//! lectura/escritura de archivos y permisos, más la traducción de las
//! notificaciones de sesión a eventos del supervisor.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_client_protocol::v1::schema::{
    ClientCapabilities, FileSystemCapabilities, PermissionOptionKind, ReadTextFileRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionUpdate, ToolKind,
};

use crate::orch::{AgentId, BoxFuture, Gate, TurnEvent};

/// Qué hacer con `session/request_permission` de un hijo.
#[derive(Clone)]
pub enum PermissionPolicy {
    /// Aprobar la opción "permitir una vez" si existe.
    AllowOnce,
    /// Rechazar siempre.
    Deny,
    /// Reenviar a quien manda (Zed, por la cara norte).
    Forward(
        Arc<
            dyn Fn(
                    AgentId,
                    RequestPermissionRequest,
                ) -> BoxFuture<'static, RequestPermissionResponse>
                + Send
                + Sync,
        >,
    ),
}

impl PermissionPolicy {
    pub async fn decide(
        &self,
        id: AgentId,
        req: &RequestPermissionRequest,
    ) -> RequestPermissionResponse {
        match self {
            PermissionPolicy::Forward(f) => f(id, req.clone()).await,
            PermissionPolicy::AllowOnce => pick(req, &[PermissionOptionKind::AllowOnce]),
            PermissionPolicy::Deny => pick(
                req,
                &[
                    PermissionOptionKind::RejectOnce,
                    PermissionOptionKind::RejectAlways,
                ],
            ),
        }
    }
}

impl std::fmt::Debug for PermissionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PermissionPolicy::AllowOnce => "AllowOnce",
            PermissionPolicy::Deny => "Deny",
            PermissionPolicy::Forward(_) => "Forward",
        })
    }
}

fn pick(
    req: &RequestPermissionRequest,
    kinds: &[PermissionOptionKind],
) -> RequestPermissionResponse {
    for k in kinds {
        if let Some(o) = req.options.iter().find(|o| o.kind == *k) {
            return RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(o.option_id.clone()),
            ));
        }
    }
    RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
}

/// Capacidades que WARI ofrece al hijo: archivos de texto sí (para poder
/// interponer propiedad y checkpoint); terminal no, el hijo usa la suya.
pub fn client_capabilities() -> ClientCapabilities {
    ClientCapabilities::new().fs(FileSystemCapabilities::new()
        .read_text_file(true)
        .write_text_file(true))
}

fn internal(msg: impl Into<String>) -> agent_client_protocol::Error {
    agent_client_protocol::Error::internal_error().data(msg.into())
}

pub fn read_text_file(req: &ReadTextFileRequest) -> Result<String, agent_client_protocol::Error> {
    let text = std::fs::read_to_string(&req.path)
        .map_err(|e| internal(format!("{}: {e}", req.path.display())))?;
    let start = req.line.map_or(0, |l| l.saturating_sub(1) as usize);
    if start == 0 && req.limit.is_none() {
        return Ok(text);
    }
    let lines = text.split_inclusive('\n').skip(start);
    Ok(match req.limit {
        Some(n) => lines.take(n as usize).collect(),
        None => lines.collect(),
    })
}

/// Escritura con puerta: propiedad + checkpoint antes de tocar disco.
pub async fn write_text_file(
    gate: &Gate,
    root: &Path,
    req: &agent_client_protocol::v1::schema::WriteTextFileRequest,
) -> Result<(), agent_client_protocol::Error> {
    let path: PathBuf = if req.path.is_absolute() {
        req.path.clone()
    } else {
        root.join(&req.path)
    };
    gate.write(&path).await.map_err(internal)?;
    let bytes = req.content.clone().into_bytes();
    let p = path.clone();
    tokio::task::spawn_blocking(move || crate::workspace::fs_ops::write_atomic(&p, &bytes))
        .await
        .map_err(|e| internal(e.to_string()))?
        .map_err(|e| internal(format!("{}: {e}", path.display())))
}

/// Traduce una actualización de sesión a eventos. `used` guarda el último
/// tamaño de contexto visto: los tokens se cuentan como el crecimiento.
pub fn events_from_update(u: &SessionUpdate, used: &AtomicU64) -> Vec<TurnEvent> {
    use agent_client_protocol::v1::schema::ContentBlock;
    let text_of = |c: &ContentBlock| match c {
        ContentBlock::Text(t) => Some(t.text.clone()),
        _ => None,
    };
    match u {
        SessionUpdate::AgentMessageChunk(c) => text_of(&c.content)
            .map(TurnEvent::Text)
            .into_iter()
            .collect(),
        SessionUpdate::AgentThoughtChunk(c) => text_of(&c.content)
            .map(TurnEvent::Thought)
            .into_iter()
            .collect(),
        SessionUpdate::ToolCall(tc) => {
            let mut v = vec![TurnEvent::ToolCall {
                name: tc.name.clone().unwrap_or_else(|| tc.title.clone()),
                input: tc.raw_input.clone().unwrap_or(serde_json::Value::Null),
            }];
            if matches!(tc.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move) {
                v.extend(tc.locations.iter().map(|l| TurnEvent::Edit {
                    path: l.path.clone(),
                }));
            }
            v
        }
        SessionUpdate::UsageUpdate(us) => {
            let prev = used.swap(us.used, Ordering::Relaxed);
            if us.used > prev {
                vec![TurnEvent::Tokens(us.used - prev)]
            } else {
                vec![]
            }
        }
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wari-broker-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lectura_con_rango() {
        let d = tmp("read");
        let f = d.join("a.txt");
        std::fs::write(&f, "uno\ndos\ntres\ncuatro\n").unwrap();
        let mut req = ReadTextFileRequest::new("s", f.clone());
        assert_eq!(read_text_file(&req).unwrap(), "uno\ndos\ntres\ncuatro\n");
        req.line = Some(2);
        req.limit = Some(2);
        assert_eq!(read_text_file(&req).unwrap(), "dos\ntres\n");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn tokens_son_el_crecimiento_del_contexto() {
        let used = AtomicU64::new(0);
        let up = |n| {
            SessionUpdate::UsageUpdate(agent_client_protocol::v1::schema::UsageUpdate::new(n, 1000))
        };
        assert_eq!(
            events_from_update(&up(100), &used),
            vec![TurnEvent::Tokens(100)]
        );
        assert_eq!(
            events_from_update(&up(250), &used),
            vec![TurnEvent::Tokens(150)]
        );
        assert!(events_from_update(&up(50), &used).is_empty());
    }
}
