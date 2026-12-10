//! Pruebas de integración de `wari::mcp` (servidor JSON-RPC 2.0 sobre TCP real,
//! puente `wari mcp` y cliente MCP en `acp_north::echo`).

use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, ContentChunk, EnvVariable, InitializeRequest, McpServer,
    McpServerStdio, NewSessionRequest, PromptRequest, SessionNotification, SessionUpdate,
    StopReason, TextContent, WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::{ByteStreams, Client};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use wari::mcp::{ADDR_ENV, Progress, Server, TOKEN_ENV, ToolDef, ToolOutput, Tools};
use wari::orch::BoxFuture;

/// Marca en `Drop` cuando el servidor suelta el futuro de una herramienta.
struct DropMark {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Drop for DropMark {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_one();
    }
}

struct FakeTools {
    slow_entered: Arc<Notify>,
    slow_release: Arc<Notify>,
    hang_entered: Arc<Notify>,
    hang_dropped: Arc<AtomicBool>,
    hang_dropped_notify: Arc<Notify>,
}

impl Default for FakeTools {
    fn default() -> Self {
        Self {
            slow_entered: Arc::new(Notify::new()),
            slow_release: Arc::new(Notify::new()),
            hang_entered: Arc::new(Notify::new()),
            hang_dropped: Arc::new(AtomicBool::new(false)),
            hang_dropped_notify: Arc::new(Notify::new()),
        }
    }
}

impl Tools for FakeTools {
    type Caller = String;

    fn instructions(&self, caller: &Self::Caller) -> Option<String> {
        if caller == "con-instrucciones" {
            Some("usa ask para delegar".into())
        } else {
            None
        }
    }

    fn list(&self, caller: &Self::Caller) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "rapida".into(),
                description: format!("herramienta rápida para {caller}"),
                input_schema: json!({
                    "type": "object",
                    "properties": { "x": { "type": "string" } }
                }),
            },
            ToolDef {
                name: "lenta".into(),
                description: "espera señal".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDef {
                name: "colgada".into(),
                description: "nunca acaba; marca Drop".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDef {
                name: "progreso".into(),
                description: "emite avisos de progreso".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDef {
                name: "falla".into(),
                description: "devuelve is_error=true".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDef {
                name: "ask".into(),
                description: "encargo simulado".into(),
                input_schema: json!({ "type": "object" }),
            },
        ]
    }

    fn call(
        &self,
        caller: Self::Caller,
        name: String,
        args: Value,
        progress: Progress,
    ) -> BoxFuture<'static, ToolOutput> {
        match name.as_str() {
            "rapida" => Box::pin(async move {
                ToolOutput {
                    text: format!("{caller}:{args}"),
                    is_error: false,
                }
            }),
            "lenta" => {
                let entered = Arc::clone(&self.slow_entered);
                let release = Arc::clone(&self.slow_release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    ToolOutput {
                        text: "lenta-ok".into(),
                        is_error: false,
                    }
                })
            }
            "colgada" => {
                let entered = Arc::clone(&self.hang_entered);
                let mark = DropMark {
                    flag: Arc::clone(&self.hang_dropped),
                    notify: Arc::clone(&self.hang_dropped_notify),
                };
                Box::pin(async move {
                    let _mark = mark;
                    entered.notify_one();
                    std::future::pending::<()>().await;
                    unreachable!()
                })
            }
            "progreso" => Box::pin(async move {
                if let Some(steps) = args.get("pasos").and_then(Value::as_array) {
                    for s in steps {
                        if let Some(msg) = s.as_str() {
                            progress.send(msg);
                        }
                    }
                }
                ToolOutput {
                    text: "hecho".into(),
                    is_error: false,
                }
            }),
            "falla" => Box::pin(async move {
                ToolOutput {
                    text: "algo salió mal".into(),
                    is_error: true,
                }
            }),
            "ask" => {
                let agent = args
                    .get("agent")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let msg = args
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let entered = Arc::clone(&self.hang_entered);
                let flag = Arc::clone(&self.hang_dropped);
                let notify = Arc::clone(&self.hang_dropped_notify);
                Box::pin(async move {
                    if agent == "lento" {
                        let _mark = DropMark { flag, notify };
                        entered.notify_one();
                        std::future::pending::<()>().await;
                    }
                    if agent == "malo" {
                        return ToolOutput {
                            text: format!("agente inválido: {msg}"),
                            is_error: true,
                        };
                    }
                    progress.send("trabajando");
                    ToolOutput {
                        text: format!("ok({msg})"),
                        is_error: false,
                    }
                })
            }
            _ => Box::pin(async move {
                ToolOutput {
                    text: "no debería llegar".into(),
                    is_error: true,
                }
            }),
        }
    }
}

/// Cliente síncrono sencillo sobre `std::net::TcpStream` ejecutado en
/// `spawn_blocking` para probar el protocolo línea a línea.
struct BlockingClient {
    writer: TcpStream,
    reader: StdBufReader<TcpStream>,
}

impl BlockingClient {
    fn connect(addr: SocketAddr, token: &str) -> Self {
        let mut writer = TcpStream::connect(addr).unwrap();
        writer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let reader = StdBufReader::new(writer.try_clone().unwrap());
        writer.write_all(format!("{token}\n").as_bytes()).unwrap();
        writer.flush().unwrap();
        Self { writer, reader }
    }

    fn send_raw(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    fn send(&mut self, v: &Value) {
        let mut s = serde_json::to_string(v).unwrap();
        s.push('\n');
        self.send_raw(&s);
    }

    fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(line.trim_end()).unwrap()),
            Err(_) => None,
        }
    }
}

#[tokio::test]
async fn token_malo_cierra_la_conexion() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(tools).unwrap();
    let t1 = srv.register("uno".into());
    let t2 = srv.register("dos".into());
    assert_eq!(t1.len(), 32);
    assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(t1, t2);

    let addr = srv.addr();
    let closed = tokio::task::spawn_blocking(move || {
        let mut c = BlockingClient::connect(addr, "token-desconocido");
        // Aunque el cliente envíe una petición detrás, el servidor cierra sin contestar.
        let _ = c
            .writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        let _ = c.writer.flush();
        c.recv().is_none()
    })
    .await
    .unwrap();
    assert!(closed, "el servidor debía cerrar ante un token desconocido");

    // Una primera línea de más de 128 bytes también cierra sin responder.
    let closed_long = tokio::task::spawn_blocking(move || {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let long_tok = format!("{}\n", "a".repeat(200));
        let _ = s.write_all(long_tok.as_bytes());
        let _ = s.flush();
        let mut out = [0u8; 16];
        matches!(s.read(&mut out), Ok(0) | Err(_))
    })
    .await
    .unwrap();
    assert!(closed_long);

    // Un token retirado ya no entra; los demás, sí.
    srv.revoke(|c| c == "uno");
    let (gone, alive) = tokio::task::spawn_blocking(move || {
        let ping = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
        let mut c1 = BlockingClient::connect(addr, &t1);
        let _ = c1.writer.write_all(ping);
        let _ = c1.writer.flush();
        let mut c2 = BlockingClient::connect(addr, &t2);
        let _ = c2.writer.write_all(ping);
        let _ = c2.writer.flush();
        (c1.recv().is_none(), c2.recv().is_some())
    })
    .await
    .unwrap();
    assert!(gone, "el token retirado debía cerrar la conexión");
    assert!(alive, "el otro token debía seguir valiendo");
}

#[tokio::test]
async fn initialize_tools_list_tools_call_y_errores_jsonrpc() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(tools).unwrap();
    let tok_inst = srv.register("con-instrucciones".into());
    let tok_plain = srv.register("agente-a".into());
    let addr = srv.addr();

    tokio::task::spawn_blocking(move || {
        // 1) Versión conocida + instructions presentes.
        let mut c1 = BlockingClient::connect(addr, &tok_inst);
        c1.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }));
        let r = c1.recv().unwrap();
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(r["result"]["capabilities"]["tools"]["listChanged"], false);
        assert_eq!(r["result"]["serverInfo"]["name"], "wari");
        assert_eq!(
            r["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(r["result"]["instructions"], "usa ask para delegar");

        // 2) Versión desconocida -> 2025-06-18, y sin `instructions` cuando da `None`.
        let mut c2 = BlockingClient::connect(addr, &tok_plain);
        c2.send(&json!({
            "jsonrpc": "2.0",
            "id": "init-2",
            "method": "initialize",
            "params": { "protocolVersion": "1999-01-01" }
        }));
        let r = c2.recv().unwrap();
        assert_eq!(r["id"], "init-2");
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert!(r["result"].get("instructions").is_none());

        // Las notificaciones y respuestas del cliente se ignoran.
        c2.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        c2.send(&json!({ "jsonrpc": "2.0", "method": "notifications/otra" }));
        c2.send(&json!({ "jsonrpc": "2.0", "id": 77, "result": {} }));

        // ping -> {}
        c2.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
        let r = c2.recv().unwrap();
        assert_eq!(r["id"], 2);
        assert_eq!(r["result"], json!({}));

        // tools/list
        c2.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }));
        let r = c2.recv().unwrap();
        let list = r["result"]["tools"].as_array().unwrap();
        assert!(list.iter().any(|t| {
            t["name"] == "rapida"
                && t["description"] == "herramienta rápida para agente-a"
                && t["inputSchema"]["type"] == "object"
        }));

        // tools/call con argumentos y sin argumentos (por omisión `{}`).
        c2.send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "rapida", "arguments": { "x": "hola" } }
        }));
        let r = c2.recv().unwrap();
        assert_eq!(r["id"], 4);
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(
            r["result"]["content"][0],
            json!({ "type": "text", "text": "agente-a:{\"x\":\"hola\"}" })
        );

        c2.send(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "rapida" }
        }));
        let r = c2.recv().unwrap();
        assert_eq!(r["result"]["content"][0]["text"], "agente-a:{}");

        // Herramienta inexistente -> isError: true en `result`, NO error JSON-RPC.
        c2.send(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "no-existe" }
        }));
        let r = c2.recv().unwrap();
        assert!(r.get("error").is_none(), "{r}");
        assert_eq!(r["result"]["isError"], true);
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("no-existe")
        );

        // Errores JSON-RPC: -32601, -32700, -32600.
        c2.send(&json!({ "jsonrpc": "2.0", "id": 7, "method": "no/existe" }));
        let r = c2.recv().unwrap();
        assert_eq!(r["id"], 7);
        assert_eq!(r["error"]["code"], -32601);

        c2.send_raw("{json roto\n");
        let r = c2.recv().unwrap();
        assert!(r["id"].is_null());
        assert_eq!(r["error"]["code"], -32700);

        c2.send(&json!({ "jsonrpc": "2.0", "id": 8 }));
        let r = c2.recv().unwrap();
        assert_eq!(r["id"], 8);
        assert_eq!(r["error"]["code"], -32600);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dos_llamadas_concurrentes_la_lenta_no_bloquea_a_la_rapida() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(Arc::clone(&tools)).unwrap();
    let tok = srv.register("c".into());
    let addr = srv.addr();

    let (tx_fast, rx_fast) = tokio::sync::oneshot::channel();
    let (tx_done, rx_done) = tokio::sync::oneshot::channel();
    let entered = Arc::clone(&tools.slow_entered);
    let release = Arc::clone(&tools.slow_release);

    let client_handle = tokio::task::spawn_blocking(move || {
        let mut c = BlockingClient::connect(addr, &tok);
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": "lenta-1",
            "method": "tools/call",
            "params": { "name": "lenta" }
        }));
        let _ = tx_fast.send(c);
    });

    // Esperamos a que `lenta` esté efectivamente en ejecución.
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("lenta no arrancó");
    client_handle.await.unwrap();
    let mut c = rx_fast.await.unwrap();

    let second = tokio::task::spawn_blocking(move || {
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": "rapida-2",
            "method": "tools/call",
            "params": { "name": "rapida", "arguments": { "k": 1 } }
        }));
        // La primera respuesta en llegar debe ser `rapida-2`, aunque `lenta-1` siga abierta.
        let r1 = c.recv().unwrap();
        assert_eq!(r1["id"], "rapida-2");
        assert_eq!(r1["result"]["content"][0]["text"], "c:{\"k\":1}");
        let _ = tx_done.send(c);
    });
    second.await.unwrap();

    let mut c = rx_done.await.unwrap();
    release.notify_one();
    let r2 = tokio::task::spawn_blocking(move || c.recv().unwrap())
        .await
        .unwrap();
    assert_eq!(r2["id"], "lenta-1");
    assert_eq!(r2["result"]["content"][0]["text"], "lenta-ok");
}

#[tokio::test]
async fn notifications_cancelled_suelta_el_futuro_y_no_responde() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(Arc::clone(&tools)).unwrap();
    let tok = srv.register("c".into());
    let addr = srv.addr();

    let (tx_c, rx_c) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let mut c = BlockingClient::connect(addr, &tok);
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": "colgada-1",
            "method": "tools/call",
            "params": { "name": "colgada" }
        }));
        let _ = tx_c.send(c);
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), tools.hang_entered.notified())
        .await
        .expect("colgada no arrancó");
    assert!(!tools.hang_dropped.load(Ordering::Acquire));

    let mut c = rx_c.await.unwrap();
    let (tx_c2, rx_c2) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        c.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": "colgada-1" }
        }));
        let _ = tx_c2.send(c);
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), tools.hang_dropped_notify.notified())
        .await
        .expect("el futuro cancelado no se soltó");
    assert!(tools.hang_dropped.load(Ordering::Acquire));

    // La llamada cancelada ya no se responde: la siguiente línea es la de `ping`.
    let mut c = rx_c2.await.unwrap();
    let pong = tokio::task::spawn_blocking(move || {
        c.send(&json!({ "jsonrpc": "2.0", "id": 99, "method": "ping" }));
        c.recv().unwrap()
    })
    .await
    .unwrap();
    assert_eq!(pong["id"], 99);
}

#[tokio::test]
async fn cerrar_la_conexion_suelta_el_futuro_en_curso() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(Arc::clone(&tools)).unwrap();
    let tok = srv.register("c".into());
    let addr = srv.addr();

    let (tx_c, rx_c) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let mut c = BlockingClient::connect(addr, &tok);
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "colgada" }
        }));
        let _ = tx_c.send(c);
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), tools.hang_entered.notified())
        .await
        .expect("colgada no arrancó");

    let c = rx_c.await.unwrap();
    let _ = c.writer.shutdown(Shutdown::Both);
    drop(c);

    tokio::time::timeout(Duration::from_secs(5), tools.hang_dropped_notify.notified())
        .await
        .expect("cerrar la conexión no soltó el futuro");
    assert!(tools.hang_dropped.load(Ordering::Acquire));
}

#[tokio::test]
async fn el_progreso_llega_con_n_creciente() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(tools).unwrap();
    let tok = srv.register("p".into());
    let addr = srv.addr();

    tokio::task::spawn_blocking(move || {
        let mut c = BlockingClient::connect(addr, &tok);

        // Con `progressToken`: n = 1, 2, 3 antes de la respuesta.
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "progreso",
                "arguments": { "pasos": ["abrir", "editar", "cerrar"] },
                "_meta": { "progressToken": "pt-42" }
            }
        }));

        let mut progresses = Vec::new();
        let final_resp = loop {
            let msg = c.recv().unwrap();
            if msg.get("method") == Some(&json!("notifications/progress")) {
                progresses.push(msg["params"].clone());
            } else {
                break msg;
            }
        };
        assert_eq!(final_resp["id"], 10);
        assert_eq!(final_resp["result"]["content"][0]["text"], "hecho");
        assert_eq!(
            progresses,
            vec![
                json!({ "progressToken": "pt-42", "progress": 1, "message": "abrir" }),
                json!({ "progressToken": "pt-42", "progress": 2, "message": "editar" }),
                json!({ "progressToken": "pt-42", "progress": 3, "message": "cerrar" }),
            ]
        );

        // Sin `progressToken`: `Progress::send` no envía nada.
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "progreso",
                "arguments": { "pasos": ["silencioso"] }
            }
        }));
        let msg = c.recv().unwrap();
        assert_eq!(msg["id"], 11);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn una_linea_de_mas_de_4_mib_cierra_la_conexion() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(tools).unwrap();
    let tok = srv.register("big".into());
    let addr = srv.addr();

    let closed = tokio::task::spawn_blocking(move || {
        let mut c = BlockingClient::connect(addr, &tok);
        c.send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
        assert_eq!(c.recv().unwrap()["id"], 1);

        let mut huge = vec![b'x'; 4 * 1024 * 1024 + 1024];
        huge.push(b'\n');
        let write_res = c.writer.write_all(&huge).and_then(|()| c.writer.flush());
        if write_res.is_err() {
            return true;
        }
        c.recv().is_none()
    })
    .await
    .unwrap();
    assert!(closed, "una línea de más de 4 MiB debía cerrar la conexión");
}

#[tokio::test]
async fn puente_wari_mcp_reenvia_y_sale_al_cerrar_stdin_o_socket_y_sin_entorno() {
    let exe = env!("CARGO_BIN_EXE_wari");

    // 1. Sin el entorno sale con 2 y no ensucia stdout.
    let out = Command::new(exe)
        .arg("mcp")
        .env_remove(ADDR_ENV)
        .env_remove(TOKEN_ENV)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "stdout debe quedar limpio");
    assert!(!out.stderr.is_empty());

    // Falta solo una de las dos variables -> también 2.
    let out = Command::new(exe)
        .arg("mcp")
        .env(ADDR_ENV, "127.0.0.1:9")
        .env_remove(TOKEN_ENV)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());

    // 2. Cierre por stdin: reenvía token y mensajes en ambos sentidos y sale.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();

    let mut child = Command::new(exe)
        .arg("mcp")
        .env(ADDR_ENV, addr.to_string())
        .env(TOKEN_ENV, "tok-puente-1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut c_in = child.stdin.take().unwrap();
    let mut c_out = BufReader::new(child.stdout.take().unwrap());

    let (sock, _) = tokio::task::spawn_blocking(move || {
        let (s, a) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (s, a)
    })
    .await
    .unwrap();

    c_in.write_all(b"desde-hijo\n").await.unwrap();
    c_in.flush().await.unwrap();

    let sock = tokio::task::spawn_blocking(move || {
        let mut r = StdBufReader::new(sock.try_clone().unwrap());
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert_eq!(line, "tok-puente-1\n");
        line.clear();
        r.read_line(&mut line).unwrap();
        assert_eq!(line, "desde-hijo\n");

        let mut w = sock;
        w.write_all(b"desde-servidor\n").unwrap();
        w.flush().unwrap();
        r
    })
    .await
    .unwrap();

    let mut back = String::new();
    c_out.read_line(&mut back).await.unwrap();
    assert_eq!(back, "desde-servidor\n");

    // Cerramos stdin del puente: debe salir por sí mismo y cerrar el socket.
    drop(c_in);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("wari mcp no salió al cerrar stdin")
        .unwrap();
    assert!(status.success());

    let eof_on_sock = tokio::task::spawn_blocking(move || {
        let mut r = sock;
        let mut tail = String::new();
        r.read_line(&mut tail).unwrap_or(0) == 0
    })
    .await
    .unwrap();
    assert!(eof_on_sock);

    // 3. Cierre por el socket (con stdin del puente todavía abierto): también sale.
    let listener2 = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr2 = listener2.local_addr().unwrap();

    let mut child2 = Command::new(exe)
        .arg("mcp")
        .env(ADDR_ENV, addr2.to_string())
        .env(TOKEN_ENV, "tok-puente-2")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let _keep_stdin_open = child2.stdin.take().unwrap();
    let mut c_out2 = BufReader::new(child2.stdout.take().unwrap());

    tokio::task::spawn_blocking(move || {
        let (mut s, _) = listener2.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut r = StdBufReader::new(s.try_clone().unwrap());
        let mut tok_line = String::new();
        r.read_line(&mut tok_line).unwrap();
        assert_eq!(tok_line, "tok-puente-2\n");
        s.write_all(b"ultimo-mensaje\n").unwrap();
        s.flush().unwrap();
        let _ = s.shutdown(Shutdown::Both);
    })
    .await
    .unwrap();

    let mut msg = String::new();
    c_out2.read_line(&mut msg).await.unwrap();
    assert_eq!(msg, "ultimo-mensaje\n");

    let status2 = tokio::time::timeout(Duration::from_secs(5), child2.wait())
        .await
        .expect("wari mcp no salió al cerrarse el socket")
        .unwrap();
    assert!(status2.success());
}

#[tokio::test]
async fn eco_como_cliente_mcp_ask_escribe_sin_servidor_y_cancelacion() {
    let tools = Arc::new(FakeTools::default());
    let srv = Server::bind(Arc::clone(&tools)).unwrap();
    let tok = srv.register("echo".into());
    let addr = srv.addr();

    let dir = std::env::temp_dir().join(format!("wari-mcp-echo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let (client_io, agent_io) = tokio::io::duplex(64 * 1024);
    let echo_task = tokio::spawn(async move {
        let (r, w) = tokio::io::split(agent_io);
        let _ = wari::acp_north::echo::serve(ByteStreams::new(w.compat_write(), r.compat())).await;
    });

    let written: Arc<Mutex<Vec<(std::path::PathBuf, String)>>> = Arc::default();
    let written_cb = Arc::clone(&written);
    let chunks: Arc<Mutex<String>> = Arc::default();
    let chunks_cb = Arc::clone(&chunks);

    let (cr, cw) = tokio::io::split(client_io);
    let hang_entered = Arc::clone(&tools.hang_entered);
    let hang_dropped = Arc::clone(&tools.hang_dropped);
    let hang_dropped_notify = Arc::clone(&tools.hang_dropped_notify);
    let cwd = dir.clone();

    Client
        .v1()
        .on_receive_notification(
            async move |n: SessionNotification, _cx| {
                if let SessionUpdate::AgentMessageChunk(ContentChunk {
                    content: ContentBlock::Text(t),
                    ..
                }) = n.update
                {
                    chunks_cb.lock().unwrap().push_str(&t.text);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: WriteTextFileRequest, responder, _cx| {
                written_cb.lock().unwrap().push((req.path, req.content));
                responder.respond(WriteTextFileResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            ByteStreams::new(cw.compat_write(), cr.compat()),
            async move |cx| {
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;

                // 1) Sesión sin servidor `wari` -> "sin servidor wari".
                let s_no_mcp = cx
                    .send_request(NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;
                chunks.lock().unwrap().clear();
                let resp = cx
                    .send_request(PromptRequest::new(
                        s_no_mcp.session_id,
                        vec![ContentBlock::Text(TextContent::new("ask otro hola"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::EndTurn);
                assert_eq!(*chunks.lock().unwrap(), "sin servidor wari");

                // 2) Sesión con servidor MCP `wari` apuntando al puente real `wari mcp`.
                let stdio_srv = McpServerStdio::new("wari", env!("CARGO_BIN_EXE_wari"))
                    .args(vec!["mcp".into()])
                    .env(vec![
                        EnvVariable::new(ADDR_ENV, addr.to_string()),
                        EnvVariable::new(TOKEN_ENV, tok),
                    ]);
                let s = cx
                    .send_request(
                        NewSessionRequest::new(cwd.clone())
                            .mcp_servers(vec![McpServer::Stdio(stdio_srv)]),
                    )
                    .block_task()
                    .await?;

                // ask normal (con notificación de progreso intercalada que el eco ignora).
                chunks.lock().unwrap().clear();
                let resp = cx
                    .send_request(PromptRequest::new(
                        s.session_id.clone(),
                        vec![ContentBlock::Text(TextContent::new(
                            "ask agy hola desde eco",
                        ))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::EndTurn);
                assert_eq!(
                    *chunks.lock().unwrap(),
                    "respuesta de agy: ok(hola desde eco)"
                );

                // ask con isError: true -> "error de ask: ...".
                chunks.lock().unwrap().clear();
                let resp = cx
                    .send_request(PromptRequest::new(
                        s.session_id.clone(),
                        vec![ContentBlock::Text(TextContent::new("ask malo prueba"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::EndTurn);
                assert_eq!(
                    *chunks.lock().unwrap(),
                    "error de ask: agente inválido: prueba"
                );

                // ask --escribe <ruta> <agente> <mensaje…>
                chunks.lock().unwrap().clear();
                let resp = cx
                    .send_request(PromptRequest::new(
                        s.session_id.clone(),
                        vec![ContentBlock::Text(TextContent::new(
                            "ask --escribe nota.txt claude revisa esto",
                        ))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::EndTurn);
                let out = chunks.lock().unwrap().clone();
                assert!(out.contains("escrito nota.txt"), "{out:?}");
                assert!(
                    out.contains("respuesta de claude: ok(revisa esto)"),
                    "{out:?}"
                );
                assert_eq!(
                    *written.lock().unwrap(),
                    vec![(cwd.join("nota.txt"), "del padre".to_string())]
                );

                // Cancelación durante `ask`: mata `wari mcp` y suelta el futuro del servidor.
                let pending = cx
                    .send_request(PromptRequest::new(
                        s.session_id.clone(),
                        vec![ContentBlock::Text(TextContent::new("ask lento espera"))],
                    ))
                    .block_task();
                tokio::pin!(pending);

                tokio::select! {
                    _ = &mut pending => panic!("no debía terminar antes de cancelar"),
                    r = tokio::time::timeout(Duration::from_secs(5), hang_entered.notified()) => {
                        r.expect("ask lento no llegó al servidor MCP");
                    }
                }
                cx.send_notification(CancelNotification::new(s.session_id))?;
                let resp = tokio::time::timeout(Duration::from_secs(5), pending)
                    .await
                    .expect("prompt cancelado no volvió")?;
                assert_eq!(resp.stop_reason, StopReason::Cancelled);

                tokio::time::timeout(Duration::from_secs(5), hang_dropped_notify.notified())
                    .await
                    .expect("el servidor MCP no soltó el futuro tras morir wari mcp");
                assert!(hang_dropped.load(Ordering::Acquire));

                Ok(())
            },
        )
        .await
        .unwrap();

    echo_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
