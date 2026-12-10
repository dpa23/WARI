//! Puente `wari mcp`: relé de bytes entre stdio (el agente hijo) y el servidor
//! MCP de WARI en `127.0.0.1`.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

/// Conecta por TCP a `addr`, presenta `token` en la primera línea y copia bytes
/// en ambos sentidos (stdin → socket y socket → stdout) hasta que uno cierre.
pub async fn run(addr: &str, token: &str) -> io::Result<()> {
    let addr = addr.to_string();
    let header = format!("{token}\n");
    let stream = tokio::task::spawn_blocking(move || -> io::Result<TcpStream> {
        let mut s = TcpStream::connect(&addr)?;
        let _ = s.set_nodelay(true);
        s.write_all(header.as_bytes())?;
        s.flush()?;
        Ok(s)
    })
    .await
    .map_err(|e| io::Error::other(e.to_string()))??;

    let sock_read = stream.try_clone()?;
    let ctrl_in = stream.try_clone()?;
    let ctrl_out = stream.try_clone()?;
    let sock_write = stream;

    let (done_tx, done_rx) = oneshot::channel::<io::Result<()>>();
    let done = Arc::new(Mutex::new(Some(done_tx)));

    // Usamos hilos del sistema (y no `tokio::io::stdin`) para que al cerrarse
    // el socket el proceso pueda salir enseguida sin que el runtime de Tokio
    // quede esperando una lectura bloqueante en stdin.
    let done_in = Arc::clone(&done);
    std::thread::Builder::new()
        .name("wari-mcp-in".into())
        .spawn(move || {
            let r = pump(io::stdin().lock(), sock_write);
            let _ = ctrl_in.shutdown(Shutdown::Both);
            finish(&done_in, r);
        })?;

    let done_out = Arc::clone(&done);
    std::thread::Builder::new()
        .name("wari-mcp-out".into())
        .spawn(move || {
            let r = pump(sock_read, io::stdout().lock());
            let _ = ctrl_out.shutdown(Shutdown::Both);
            finish(&done_out, r);
        })?;

    done_rx.await.unwrap_or(Ok(()))
}

fn finish(slot: &Mutex<Option<oneshot::Sender<io::Result<()>>>>, res: io::Result<()>) {
    if let Some(tx) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = tx.send(res);
    }
}

fn pump(mut r: impl Read, mut w: impl Write) -> io::Result<()> {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if let Err(e) = w.write_all(&buf[..n]).and_then(|()| w.flush()) {
                    return if is_peer_closed(&e) { Ok(()) } else { Err(e) };
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_peer_closed(&e) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

fn is_peer_closed(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}
