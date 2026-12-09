//! Broker de las peticiones que un agente hijo hace a su cliente (WARI):
//! lectura/escritura de archivos y permisos, más la traducción de las
//! notificaciones de sesión a eventos del supervisor.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    ClientCapabilities, FileSystemCapabilities, PermissionOptionKind, ReadTextFileRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionUpdate, ToolCallContent, ToolCallLocation, ToolKind,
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

/// Tope de lectura por `fs/read_text_file`: evita agotar la memoria si un
/// agente pide un binario o volcado enorme del proyecto.
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

/// Lectura limitada al proyecto: el broker no da a un agente más alcance que
/// la carpeta en la que trabaja. Las rutas relativas son del proyecto.
pub fn read_text_file(
    root: &Path,
    req: &ReadTextFileRequest,
) -> Result<String, agent_client_protocol::Error> {
    read_text_file_capped(root, req, MAX_READ_BYTES)
}

fn read_text_file_capped(
    root: &Path,
    req: &ReadTextFileRequest,
    max_bytes: u64,
) -> Result<String, agent_client_protocol::Error> {
    use std::io::Read;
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
    let Some((f, md)) =
        crate::workspace::open_regular(&abs).map_err(|e| internal(format!("{shown}: {e}")))?
    else {
        return Err(internal(format!("{shown}: no es un archivo regular")));
    };
    if md.len() > max_bytes {
        return Err(internal(format!(
            "{shown}: supera el límite de lectura ({max_bytes} bytes)"
        )));
    }
    let mut bytes = Vec::with_capacity(md.len() as usize);
    f.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| internal(format!("{shown}: {e}")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(internal(format!(
            "{shown}: supera el límite de lectura ({max_bytes} bytes)"
        )));
    }
    let text = String::from_utf8(bytes).map_err(|e| internal(format!("{shown}: {e}")))?;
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
    let bytes = req.content.clone().into_bytes();
    // La puerta devuelve la ruta canónica (dentro del proyecto), ya reclamada
    // y con su copia previa guardada. Ve el contenido para saber si el agente
    // ya lo escribió por su cuenta.
    let grant = gate.write(&asked, &bytes).await.map_err(internal)?;
    let (p, root) = (grant.path.clone(), root.to_path_buf());
    tokio::task::spawn_blocking(move || write_inside(&root, &p, &bytes))
        .await
        .map_err(|e| internal(e.to_string()))?
        .map_err(|e| internal(format!("{}: {e}", grant.path.display())))?;
    gate.written(&grant);
    Ok(())
}

/// Escribe `path` creando las carpetas que falten. Antes y después de
/// crearlas comprueba que el camino sigue dentro de `root` y fuera de
/// `.wari/`: una carpeta pudo cambiarse por un enlace después de la puerta.
fn write_inside(root: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let root = root.canonicalize()?;
    let outside = || std::io::Error::other("fuera del proyecto");
    let check = |dir: &Path| -> std::io::Result<PathBuf> {
        let c = dir.canonicalize()?;
        if c.is_dir() && c.starts_with(&root) && !c.starts_with(root.join(".wari")) {
            Ok(c)
        } else {
            Err(outside())
        }
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(outside());
    };
    // El ancestro que ya existe, antes de crear nada.
    let mut existing = parent;
    while std::fs::symlink_metadata(existing).is_err() {
        existing = existing.parent().ok_or_else(outside)?;
    }
    check(existing)?;
    std::fs::create_dir_all(parent)?;
    let target = check(parent)?.join(name);
    if target.starts_with(root.join(".wari")) {
        return Err(outside());
    }
    if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(std::io::Error::other("el destino es un enlace simbólico"));
    }
    crate::workspace::fs_ops::write_atomic(&target, bytes)
}

/// Cuenta de tokens de un agente hijo, por turno.
///
/// ACP no tiene un dato estable de consumo: `UsageUpdate.used` es el tamaño
/// del contexto, y el uso que trae `PromptResponse.usage` es inestable,
/// opcional y ambiguo (el campo dice "de este turno"; sus totales, "de la
/// sesión"). Se cuenta el crecimiento del contexto durante el turno y, al
/// acabar, lo que falte hasta el total que dé el agente tomado como del
/// turno: así nunca se cuenta de menos (si el agente diera el acumulado de la
/// sesión, el presupuesto se agotaría antes, no después).
#[derive(Debug, Default)]
pub struct TokenMeter {
    /// (último tamaño de contexto visto, tokens informados en este turno)
    inner: std::sync::Mutex<(u64, u64)>,
}

impl TokenMeter {
    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, u64)> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Empieza un turno.
    pub fn begin_turn(&self) {
        self.lock().1 = 0;
    }

    fn on_context(&self, used: u64) -> Option<u64> {
        let mut g = self.lock();
        let grown = used.checked_sub(g.0);
        g.0 = used;
        let grown = grown.filter(|n| *n > 0)?;
        g.1 += grown;
        Some(grown)
    }

    /// Total del turno según el agente: devuelve lo que falta por informar.
    pub fn on_turn_total(&self, total: u64) -> Option<u64> {
        let mut g = self.lock();
        let missing = total.checked_sub(g.1).filter(|n| *n > 0)?;
        g.1 = total;
        Some(missing)
    }
}

/// Actualización para mostrar tal cual al usuario (llamadas a herramientas,
/// diffs, planes). El supervisor no la interpreta.
fn display(u: &SessionUpdate) -> TurnEvent {
    TurnEvent::Display(serde_json::to_value(u).unwrap_or(serde_json::Value::Null))
}

/// Archivos que una llamada a herramienta dice tocar: las ubicaciones de una
/// edición (borrado, movimiento) y los diffs que muestra. Los agentes que
/// escriben por su cuenta solo se delatan así.
fn edits(
    kind: Option<ToolKind>,
    locations: Option<&Vec<ToolCallLocation>>,
    content: Option<&Vec<ToolCallContent>>,
) -> Vec<TurnEvent> {
    let mut v = Vec::new();
    if matches!(
        kind,
        Some(ToolKind::Edit | ToolKind::Delete | ToolKind::Move)
    ) {
        v.extend(locations.into_iter().flatten().map(|l| TurnEvent::Edit {
            path: l.path.clone(),
        }));
    }
    for c in content.into_iter().flatten() {
        if let ToolCallContent::Diff(d) = c
            && !v
                .iter()
                .any(|e| matches!(e, TurnEvent::Edit { path } if *path == d.path))
        {
            v.push(TurnEvent::Edit {
                path: d.path.clone(),
            });
        }
    }
    v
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
            v.extend(edits(Some(tc.kind), Some(&tc.locations), Some(&tc.content)));
            v
        }
        SessionUpdate::ToolCallUpdate(tu) => {
            let f = &tu.fields;
            let mut v = vec![display(u)];
            v.extend(edits(f.kind, f.locations.as_ref(), f.content.as_ref()));
            v
        }
        SessionUpdate::Plan(_) => vec![display(u)],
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
            // Un symlink interno hacia un archivo del proyecto sí vale.
            std::os::unix::fs::symlink(&f, d.join("interno")).unwrap();
            let inside_link = ReadTextFileRequest::new("s", d.join("interno"));
            assert!(read_text_file(&d, &inside_link).unwrap().starts_with("uno"));
            // Una FIFO dentro del proyecto se rechaza sin bloquearse.
            let fifo = d.join("tubo");
            if std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .is_ok_and(|s| s.success())
            {
                let fifo_req = ReadTextFileRequest::new("s", &fifo);
                assert!(read_text_file(&d, &fifo_req).is_err());
            }
        }
        // Tope de tamaño.
        let capped = ReadTextFileRequest::new("s", &f);
        assert!(read_text_file_capped(&d, &capped, 5).is_err());
        std::fs::remove_file(outside).ok();
        std::fs::remove_dir_all(d).ok();
    }

    #[cfg(unix)]
    #[test]
    fn escribir_no_crea_nada_fuera_ni_dentro_de_wari_por_un_enlace() {
        let d = tmp("write-link");
        let fuera = tmp("write-link-fuera");
        std::fs::create_dir_all(d.join(".wari/checkpoints")).unwrap();
        // Una carpeta del camino cambiada por un enlace tras la puerta.
        std::os::unix::fs::symlink(&fuera, d.join("sub")).unwrap();
        assert!(write_inside(&d, &d.join("sub/nueva/x.rs"), b"x").is_err());
        assert!(!fuera.join("nueva").exists(), "creó carpetas fuera");
        std::os::unix::fs::symlink(d.join(".wari"), d.join("w")).unwrap();
        assert!(write_inside(&d, &d.join("w/checkpoints/m.json"), b"x").is_err());
        assert!(!d.join(".wari/checkpoints/m.json").exists());
        // Lo normal: crea las carpetas que faltan.
        write_inside(&d, &d.join("src/a/b.rs"), b"hola").unwrap();
        assert_eq!(std::fs::read(d.join("src/a/b.rs")).unwrap(), b"hola");
        std::fs::remove_dir_all(d).ok();
        std::fs::remove_dir_all(fuera).ok();
    }

    #[test]
    fn tokens_por_contexto_y_total_del_turno() {
        let m = TokenMeter::default();
        let up = |n| {
            SessionUpdate::UsageUpdate(agent_client_protocol::v1::schema::UsageUpdate::new(n, 1000))
        };
        m.begin_turn();
        assert_eq!(
            events_from_update(&up(100), &m),
            vec![TurnEvent::Tokens(100)]
        );
        assert_eq!(
            events_from_update(&up(250), &m),
            vec![TurnEvent::Tokens(150)]
        );
        assert!(events_from_update(&up(50), &m).is_empty());
        // Al acabar el turno, lo que falte hasta el total que da el agente.
        assert_eq!(m.on_turn_total(1000), Some(750));
        // Turno 2: el total es del turno, no se compara con el anterior.
        m.begin_turn();
        assert_eq!(
            events_from_update(&up(300), &m),
            vec![TurnEvent::Tokens(250)]
        );
        assert_eq!(m.on_turn_total(800), Some(550));
        m.begin_turn();
        assert_eq!(m.on_turn_total(0), None);
    }

    #[test]
    fn los_diffs_delatan_ediciones_aunque_no_haya_ubicaciones() {
        use agent_client_protocol::v1::schema::{
            Diff, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
        };
        let m = TokenMeter::default();
        let up = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "t1",
            ToolCallUpdateFields::new()
                .status(ToolCallStatus::Completed)
                .content(vec![ToolCallContent::Diff(Diff::new("main.rs", "nuevo"))]),
        ));
        let ev = events_from_update(&up, &m);
        assert!(matches!(ev[0], TurnEvent::Display(_)));
        assert_eq!(
            ev[1],
            TurnEvent::Edit {
                path: "main.rs".into()
            }
        );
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
