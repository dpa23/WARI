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

/// Reenvío de permisos: recibe el agente (id y nombre en el supervisor) y la
/// petición del hijo, y devuelve la respuesta del usuario.
pub type Forwarder = Arc<
    dyn Fn(
            AgentId,
            String,
            RequestPermissionRequest,
        ) -> BoxFuture<'static, RequestPermissionResponse>
        + Send
        + Sync,
>;

/// Qué hacer con `session/request_permission` de un hijo.
#[derive(Clone)]
pub enum PermissionPolicy {
    /// Aprobar la opción "permitir una vez" si existe.
    AllowOnce,
    /// Rechazar siempre.
    Deny,
    /// Reenviar a quien manda (Zed, por la cara norte).
    Forward(Forwarder),
}

impl PermissionPolicy {
    /// `name` es el nombre del agente en el supervisor.
    pub async fn decide(
        &self,
        id: AgentId,
        name: &str,
        req: &RequestPermissionRequest,
    ) -> RequestPermissionResponse {
        match self {
            PermissionPolicy::Forward(f) => f(id, name.to_string(), req.clone()).await,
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

pub(crate) fn internal(msg: impl Into<String>) -> agent_client_protocol::Error {
    agent_client_protocol::Error::internal_error().data(msg.into())
}

/// Lectura limitada al proyecto: el broker no da a un agente más alcance que
/// la carpeta en la que trabaja. Las rutas relativas son del proyecto.
pub fn read_text_file(
    root: &Path,
    req: &ReadTextFileRequest,
) -> Result<String, agent_client_protocol::Error> {
    let shown = req.path.display();
    let joined = if req.path.is_absolute() {
        req.path.clone()
    } else {
        root.join(&req.path)
    };
    let abs = joined
        .canonicalize()
        .map_err(|e| internal(format!("{shown}: {e}")))?;
    let root = root
        .canonicalize()
        .map_err(|e| internal(format!("{}: {e}", root.display())))?;
    if !abs.starts_with(&root) {
        return Err(internal(format!("{shown}: fuera del proyecto")));
    }
    let text = std::fs::read_to_string(&abs).map_err(|e| internal(format!("{shown}: {e}")))?;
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
    let asked: PathBuf = if req.path.is_absolute() {
        req.path.clone()
    } else {
        root.join(&req.path)
    };
    // La puerta devuelve la ruta canónica (dentro del proyecto), ya reclamada
    // y con su copia previa guardada.
    let path = gate.write(&asked).await.map_err(internal)?;
    let bytes = req.content.clone().into_bytes();
    let p = path.clone();
    tokio::task::spawn_blocking(move || crate::workspace::fs_ops::write_atomic(&p, &bytes))
        .await
        .map_err(|e| internal(e.to_string()))?
        .map_err(|e| internal(format!("{}: {e}", path.display())))?;
    gate.written(&path);
    Ok(())
}

/// Cuenta de tokens de un agente hijo.
///
/// ACP no tiene un dato estable de consumo: `UsageUpdate.used` es el tamaño
/// del contexto, y el total por sesión (`PromptResponse.usage`) es inestable
/// y opcional. Se usa el total cuando llega y, si no, el crecimiento del
/// contexto como cota inferior.
#[derive(Debug, Default)]
pub struct TokenMeter {
    /// Último tamaño de contexto visto.
    context: AtomicU64,
    /// Tokens ya informados al supervisor.
    reported: AtomicU64,
}

impl TokenMeter {
    fn on_context(&self, used: u64) -> Option<u64> {
        let prev = self.context.swap(used, Ordering::Relaxed);
        let grown = used.checked_sub(prev).filter(|n| *n > 0)?;
        self.reported.fetch_add(grown, Ordering::Relaxed);
        Some(grown)
    }

    /// Total acumulado de la sesión según el agente: devuelve lo que falta
    /// por informar.
    pub fn on_session_total(&self, total: u64) -> Option<u64> {
        let prev = self.reported.fetch_max(total, Ordering::Relaxed);
        total.checked_sub(prev).filter(|n| *n > 0)
    }
}

/// Actualización para mostrar tal cual al usuario (llamadas a herramientas,
/// diffs, planes). El supervisor no la interpreta.
fn display(u: &SessionUpdate) -> TurnEvent {
    TurnEvent::Display(serde_json::to_value(u).unwrap_or(serde_json::Value::Null))
}

/// Traduce una actualización de sesión a eventos.
pub fn events_from_update(u: &SessionUpdate, meter: &TokenMeter) -> Vec<TurnEvent> {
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
            let mut v = vec![
                display(u),
                TurnEvent::ToolCall {
                    name: tc.name.clone().unwrap_or_else(|| tc.title.clone()),
                    input: tc.raw_input.clone().unwrap_or(serde_json::Value::Null),
                },
            ];
            if matches!(tc.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move) {
                v.extend(tc.locations.iter().map(|l| TurnEvent::Edit {
                    path: l.path.clone(),
                }));
            }
            v
        }
        SessionUpdate::ToolCallUpdate(_) | SessionUpdate::Plan(_) => vec![display(u)],
        SessionUpdate::UsageUpdate(us) => meter
            .on_context(us.used)
            .map(TurnEvent::Tokens)
            .into_iter()
            .collect(),
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wari-broker-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lectura_con_rango_y_solo_dentro_del_proyecto() {
        let d = tmp("read");
        let f = d.join("a.txt");
        std::fs::write(&f, "uno\ndos\ntres\ncuatro\n").unwrap();
        let mut req = ReadTextFileRequest::new("s", f.clone());
        assert_eq!(
            read_text_file(&d, &req).unwrap(),
            "uno\ndos\ntres\ncuatro\n"
        );
        req.line = Some(2);
        req.limit = Some(2);
        assert_eq!(read_text_file(&d, &req).unwrap(), "dos\ntres\n");
        let rel = ReadTextFileRequest::new("s", "a.txt");
        assert!(read_text_file(&d, &rel).unwrap().starts_with("uno"));
        let outside =
            std::env::temp_dir().join(format!("wari-broker-fuera-{}", std::process::id()));
        std::fs::write(&outside, "secreto").unwrap();
        let fuera = ReadTextFileRequest::new("s", outside.clone());
        assert!(read_text_file(&d, &fuera).is_err());
        let escape = ReadTextFileRequest::new(
            "s",
            format!("../{}", outside.file_name().unwrap().to_string_lossy()),
        );
        assert!(read_text_file(&d, &escape).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, d.join("enlace")).unwrap();
            let link = ReadTextFileRequest::new("s", d.join("enlace"));
            assert!(
                read_text_file(&d, &link).is_err(),
                "un symlink no saca del proyecto"
            );
        }
        std::fs::remove_file(outside).ok();
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn tokens_por_contexto_y_total_de_sesion() {
        let m = TokenMeter::default();
        let up = |n| {
            SessionUpdate::UsageUpdate(agent_client_protocol::v1::schema::UsageUpdate::new(n, 1000))
        };
        assert_eq!(
            events_from_update(&up(100), &m),
            vec![TurnEvent::Tokens(100)]
        );
        assert_eq!(
            events_from_update(&up(250), &m),
            vec![TurnEvent::Tokens(150)]
        );
        assert!(events_from_update(&up(50), &m).is_empty());
        // El total de la sesión manda: falta lo que no se había contado.
        assert_eq!(m.on_session_total(1000), Some(750));
        assert_eq!(m.on_session_total(900), None);
        assert_eq!(m.on_session_total(1200), Some(200));
    }

    #[test]
    fn las_herramientas_se_muestran_y_cuentan() {
        use agent_client_protocol::v1::schema::ToolCall;
        let m = TokenMeter::default();
        let tc = SessionUpdate::ToolCall(ToolCall::new("t1", "leer").kind(ToolKind::Edit));
        let ev = events_from_update(&tc, &m);
        assert!(matches!(ev[0], TurnEvent::Display(_)));
        assert!(matches!(ev[1], TurnEvent::ToolCall { .. }));
    }
}
