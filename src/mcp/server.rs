//! Servidor MCP JSON-RPC 2.0 (un mensaje JSON por línea) sobre TCP en
//! `127.0.0.1`, autenticado por una primera línea con el token del agente.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

/// Límite de la primera línea (el token de autenticación).
const MAX_TOKEN_LINE: usize = 128;

/// Plazo máximo para recibir la línea del token al abrir la conexión.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Límite por línea de mensaje JSON-RPC (4 MiB).
const MAX_MESSAGE_LINE: usize = 4 * 1024 * 1024;

/// Versiones del protocolo MCP que este servidor acepta tal cual.
const SUPPORTED_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// Versión negociada por omisión cuando la del cliente no está en la lista.
const DEFAULT_VERSION: &str = "2025-06-18";

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

/// Avisos de progreso de una llamada; no hace nada si el cliente no dio `progressToken`.
#[derive(Clone, Default)]
pub struct Progress {
    inner: Option<Arc<ProgressInner>>,
}

struct ProgressInner {
    token: Value,
    tx: mpsc::UnboundedSender<String>,
    /// Protege el contador y el envío al canal para que `progress` salga
    /// siempre en orden estrictamente creciente (`1, 2, …`) y nunca tras
    /// cancelarse la llamada.
    state: Mutex<ProgressState>,
}

struct ProgressState {
    seq: u64,
    cancelled: bool,
}

impl Progress {
    fn with_token(token: Value, tx: mpsc::UnboundedSender<String>) -> (Self, Arc<ProgressInner>) {
        let inner = Arc::new(ProgressInner {
            token,
            tx,
            state: Mutex::new(ProgressState {
                seq: 0,
                cancelled: false,
            }),
        });
        (
            Self {
                inner: Some(Arc::clone(&inner)),
            },
            inner,
        )
    }

    pub fn send(&self, message: impl Into<String>) {
        let Some(inner) = &self.inner else {
            return;
        };
        let msg = message.into();
        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            return;
        }
        st.seq += 1;
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": inner.token,
                "progress": st.seq,
                "message": msg,
            }
        });
        if let Ok(line) = serde_json::to_string(&notif) {
            let _ = inner.tx.send(line);
        }
    }
}

impl ProgressInner {
    fn cancel(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled = true;
    }
}

pub trait Tools: Send + Sync + 'static {
    /// Quién llama: lo identifica su token.
    type Caller: Clone + Send + Sync + 'static;
    fn instructions(&self, caller: &Self::Caller) -> Option<String>;
    fn list(&self, caller: &Self::Caller) -> Vec<ToolDef>;
    fn call(
        &self,
        caller: Self::Caller,
        name: String,
        args: serde_json::Value,
        progress: Progress,
    ) -> crate::orch::BoxFuture<'static, ToolOutput>;
}

pub struct Server<T: Tools> {
    addr: SocketAddr,
    tools: Arc<T>,
    tokens: Mutex<HashMap<String, T::Caller>>,
    token_seq: AtomicU64,
}

struct AcceptStop {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Drop for AcceptStop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
    }
}

impl<T: Tools> Server<T> {
    /// Escucha en `127.0.0.1` con un puerto libre y lanza con `tokio::spawn`
    /// la tarea que acepta conexiones (debe llamarse dentro de un runtime).
    pub fn bind(tools: Arc<T>) -> io::Result<Arc<Self>> {
        // Comprobamos que haya un runtime de Tokio activo antes de abrir hilos.
        let _rt = tokio::runtime::Handle::try_current()
            .map_err(|e| io::Error::other(format!("sin runtime de tokio: {e}")))?;

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;

        let server = Arc::new(Self {
            addr,
            tools,
            tokens: Mutex::new(HashMap::new()),
            token_seq: AtomicU64::new(0),
        });

        let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<TcpStream>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);

        // `tokio` en `Cargo.toml` no activa la feature `net` (que añadiría
        // `socket2`), así que aceptamos con `std::net::TcpListener` en un hilo
        // dedicado y despertamos `accept` al caer la tarea del runtime.
        std::thread::Builder::new()
            .name("wari-mcp-accept".into())
            .spawn(move || {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stop_accept.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = stream.set_nodelay(true);
                            if conn_tx.send(stream).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            if stop_accept.load(Ordering::Acquire) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            })?;

        let srv = Arc::clone(&server);
        let guard = AcceptStop { addr, stop };
        tokio::spawn(async move {
            let _guard = guard;
            while let Some(stream) = conn_rx.recv().await {
                let srv = Arc::clone(&srv);
                tokio::spawn(async move {
                    serve_connection(srv, stream).await;
                });
            }
        });

        Ok(server)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Token nuevo para `caller`: 32 caracteres hex (128 bits).
    pub fn register(&self, caller: T::Caller) -> String {
        let mut map = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let tok = self.generate_token();
            if !map.contains_key(&tok) {
                map.insert(tok.clone(), caller);
                return tok;
            }
        }
    }

    /// Retira los tokens de los `caller` que cumplen `f`.
    pub fn revoke(&self, f: impl Fn(&T::Caller) -> bool) {
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, c| !f(c));
    }

    fn generate_token(&self) -> String {
        let seq = self.token_seq.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut words = [0u64; 2];
        for (idx, slot) in words.iter_mut().enumerate() {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(seq);
            hasher.write_u64(idx as u64);
            hasher.write_u128(nanos);
            *slot = hasher.finish();
        }
        format!("{:016x}{:016x}", words[0], words[1])
    }

    fn authenticate(&self, token: &str) -> Option<T::Caller> {
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .cloned()
    }
}

struct InFlightEntry {
    req_key: Option<String>,
    abort: AbortHandle,
    progress: Option<Arc<ProgressInner>>,
}

/// Aborta todas las herramientas en curso cuando la conexión termina o cae.
struct ConnGuard {
    in_flight: Arc<Mutex<HashMap<u64, InFlightEntry>>>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        for (_, entry) in map.drain() {
            if let Some(p) = entry.progress {
                p.cancel();
            }
            entry.abort.abort();
        }
    }
}

async fn serve_connection<T: Tools>(srv: Arc<Server<T>>, stream: TcpStream) {
    let Ok(mut read_sock) = stream.try_clone() else {
        return;
    };
    let Ok(ctrl_sock) = stream.try_clone() else {
        return;
    };
    let mut write_sock = stream;

    // Una sola tarea escritora alimentada por `mpsc`: serializa las respuestas
    // y notificaciones concurrentes, una por línea.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let Ok(_) = std::thread::Builder::new()
        .name("wari-mcp-conn-w".into())
        .spawn(move || {
            while let Some(mut line) = out_rx.blocking_recv() {
                line.push('\n');
                if write_sock.write_all(line.as_bytes()).is_err() || write_sock.flush().is_err() {
                    break;
                }
            }
            let _ = write_sock.shutdown(Shutdown::Both);
        })
    else {
        let _ = ctrl_sock.shutdown(Shutdown::Both);
        return;
    };

    // Hilo lector hacia un `DuplexStream` para usar `BufReader::read_until` y
    // `take(límite)` asíncronos con plazos de Tokio.
    let (duplex_reader, mut duplex_writer) = tokio::io::duplex(64 * 1024);
    let Ok(_) = std::thread::Builder::new()
        .name("wari-mcp-conn-r".into())
        .spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match read_sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if futures::executor::block_on(duplex_writer.write_all(&buf[..n])).is_err()
                        {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
    else {
        let _ = ctrl_sock.shutdown(Shutdown::Both);
        return;
    };

    let mut reader = BufReader::new(duplex_reader);
    let mut buf = Vec::new();

    // 1. Primera línea: token (<= 128 bytes, plazo de 5 s).
    let tok_ok = tokio::time::timeout(
        TOKEN_TIMEOUT,
        (&mut reader)
            .take(MAX_TOKEN_LINE as u64)
            .read_until(b'\n', &mut buf),
    )
    .await;
    let caller = match tok_ok {
        Ok(Ok(n)) if n > 0 && buf.ends_with(b"\n") => {
            let raw = trim_newline(&buf);
            std::str::from_utf8(raw)
                .ok()
                .and_then(|tok| srv.authenticate(tok))
        }
        _ => None,
    };
    let Some(caller) = caller else {
        let _ = ctrl_sock.shutdown(Shutdown::Both);
        return;
    };

    let in_flight: Arc<Mutex<HashMap<u64, InFlightEntry>>> = Arc::new(Mutex::new(HashMap::new()));
    let _conn_guard = ConnGuard {
        in_flight: Arc::clone(&in_flight),
    };
    let mut next_seq: u64 = 0;

    // 2. Mensajes JSON-RPC: hasta 4 MiB por línea.
    loop {
        buf.clear();
        let read_res = (&mut reader)
            .take(MAX_MESSAGE_LINE as u64)
            .read_until(b'\n', &mut buf)
            .await;
        match read_res {
            Ok(0) => break,
            Ok(_) if !buf.ends_with(b"\n") => {
                // Línea de más de 4 MiB (o truncada sin `\n`): cerrar ya.
                let _ = ctrl_sock.shutdown(Shutdown::Both);
                break;
            }
            Ok(_) => {}
            Err(_) => {
                let _ = ctrl_sock.shutdown(Shutdown::Both);
                break;
            }
        }

        let line = trim_newline(&buf);
        let msg: Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(_) => {
                send_error(&out_tx, Value::Null, -32700, "JSON inválido");
                continue;
            }
        };

        let Some(obj) = msg.as_object() else {
            send_error(&out_tx, Value::Null, -32600, "petición inválida");
            continue;
        };

        match obj.get("method") {
            Some(Value::String(method)) => {
                let has_id = obj.contains_key("id");
                if !has_id {
                    handle_notification(method, obj.get("params"), &in_flight);
                    continue;
                }
                let id = obj.get("id").cloned().unwrap_or(Value::Null);
                if !valid_id(&id) {
                    send_error(&out_tx, Value::Null, -32600, "id inválido");
                    continue;
                }
                next_seq += 1;
                handle_request(
                    &srv.tools,
                    &caller,
                    id,
                    method,
                    obj.get("params"),
                    &out_tx,
                    &in_flight,
                    next_seq,
                );
            }
            Some(_) => {
                let id = obj
                    .get("id")
                    .filter(|v| valid_id(v))
                    .cloned()
                    .unwrap_or(Value::Null);
                send_error(&out_tx, id, -32600, "petición inválida");
            }
            None => {
                // Las respuestas del cliente (`result` o `error`) se ignoran.
                if obj.contains_key("result") || obj.contains_key("error") {
                    continue;
                }
                let id = obj
                    .get("id")
                    .filter(|v| valid_id(v))
                    .cloned()
                    .unwrap_or(Value::Null);
                send_error(&out_tx, id, -32600, "petición inválida");
            }
        }
    }
}

fn trim_newline(mut s: &[u8]) -> &[u8] {
    if let Some(rest) = s.strip_suffix(b"\n") {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix(b"\r") {
        s = rest;
    }
    s
}

fn valid_id(id: &Value) -> bool {
    matches!(id, Value::Null | Value::Number(_) | Value::String(_))
}

fn id_key(id: &Value) -> Option<String> {
    match id {
        Value::Number(_) | Value::String(_) => serde_json::to_string(id).ok(),
        _ => None,
    }
}

fn send_json(tx: &mpsc::UnboundedSender<String>, msg: &Value) {
    if let Ok(s) = serde_json::to_string(msg) {
        let _ = tx.send(s);
    }
}

fn send_result(tx: &mpsc::UnboundedSender<String>, id: Value, result: Value) {
    send_json(
        tx,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    );
}

fn send_error(tx: &mpsc::UnboundedSender<String>, id: Value, code: i32, message: &str) {
    send_json(
        tx,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        }),
    );
}

fn handle_notification(
    method: &str,
    params: Option<&Value>,
    in_flight: &Mutex<HashMap<u64, InFlightEntry>>,
) {
    if method == "notifications/cancelled"
        && let Some(key) = params.and_then(|p| p.get("requestId")).and_then(id_key)
    {
        let mut map = in_flight.lock().unwrap_or_else(|e| e.into_inner());
        let seqs: Vec<u64> = map
            .iter()
            .filter(|(_, e)| e.req_key.as_deref() == Some(key.as_str()))
            .map(|(seq, _)| *seq)
            .collect();
        for seq in seqs {
            if let Some(entry) = map.remove(&seq) {
                if let Some(p) = entry.progress {
                    p.cancel();
                }
                entry.abort.abort();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_request<T: Tools>(
    tools: &Arc<T>,
    caller: &T::Caller,
    id: Value,
    method: &str,
    params: Option<&Value>,
    out_tx: &mpsc::UnboundedSender<String>,
    in_flight: &Arc<Mutex<HashMap<u64, InFlightEntry>>>,
    seq: u64,
) {
    match method {
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let version = match requested {
                Some(v) if SUPPORTED_VERSIONS.contains(&v) => v,
                _ => DEFAULT_VERSION,
            };
            let mut result = json!({
                "protocolVersion": version,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "wari",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            });
            if let Some(instructions) = tools.instructions(caller)
                && let Some(map) = result.as_object_mut()
            {
                map.insert("instructions".into(), Value::String(instructions));
            }
            send_result(out_tx, id, result);
        }
        "ping" => {
            send_result(out_tx, id, json!({}));
        }
        "tools/list" => {
            let list: Vec<Value> = tools
                .list(caller)
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema,
                    })
                })
                .collect();
            send_result(out_tx, id, json!({ "tools": list }));
        }
        "tools/call" => {
            let Some(params_obj) = params.and_then(Value::as_object) else {
                send_error(out_tx, id, -32602, "faltan parámetros en tools/call");
                return;
            };
            let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
                send_error(out_tx, id, -32602, "falta params.name");
                return;
            };
            let args = match params_obj.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v @ Value::Object(_)) => v.clone(),
                Some(_) => {
                    send_error(out_tx, id, -32602, "params.arguments debe ser un objeto");
                    return;
                }
            };

            let exists = tools.list(caller).iter().any(|t| t.name == name);
            if !exists {
                send_result(
                    out_tx,
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": format!("herramienta desconocida: {name}"),
                        }],
                        "isError": true,
                    }),
                );
                return;
            }

            let progress_tok = params_obj
                .get("_meta")
                .and_then(|m| m.get("progressToken"))
                .filter(|v| !v.is_null())
                .cloned();
            let (progress, progress_inner) = match progress_tok {
                Some(tok) => {
                    let (p, inner) = Progress::with_token(tok, out_tx.clone());
                    (p, Some(inner))
                }
                None => (Progress::default(), None),
            };

            let req_key = id_key(&id);
            let tools = Arc::clone(tools);
            let caller = caller.clone();
            let name = name.to_string();
            let out_tx = out_tx.clone();
            let in_flight_done = Arc::clone(in_flight);

            // Registramos la entrada antes de que la tarea pueda borrar su `seq`.
            let mut map = in_flight.lock().unwrap_or_else(|e| e.into_inner());
            let join = tokio::spawn(async move {
                let output = tools.call(caller, name, args, progress).await;
                let mut map = in_flight_done.lock().unwrap_or_else(|e| e.into_inner());
                if map.remove(&seq).is_some() {
                    send_result(
                        &out_tx,
                        id,
                        json!({
                            "content": [{
                                "type": "text",
                                "text": output.text,
                            }],
                            "isError": output.is_error,
                        }),
                    );
                }
            });
            map.insert(
                seq,
                InFlightEntry {
                    req_key,
                    abort: join.abort_handle(),
                    progress: progress_inner,
                },
            );
        }
        _ => {
            send_error(out_tx, id, -32601, "método desconocido");
        }
    }
}
