//! Supervisión de procesos hijos.
//!
//! Cada hijo es líder de su propio grupo de procesos y se controla junto con
//! todos sus descendientes: pausar (`SIGSTOP`), reanudar (`SIGCONT`) y
//! terminar (`SIGTERM`, gracia, `SIGKILL`) sin dejar huérfanos. El código de
//! cada plataforma vive en `unix.rs` y `windows.rs`.
//!
//! Garantías de [`Process`]:
//! - stdin, stdout y stderr van por pipe; stderr lo drena una tarea propia a un
//!   [`TailBuffer`] acotado, así que un hijo ruidoso nunca se bloquea.
//! - Cuando el líder sale, lo que quede en su grupo recibe `SIGTERM` y, vencida
//!   la gracia, `SIGKILL`.
//! - `Drop` envía `SIGKILL` síncrono al grupo si no se terminó.
//! - En Linux el hijo directo lleva `PR_SET_PDEATHSIG(SIGKILL)`: si WARI muere,
//!   el hijo directo muere con él. La señal se asocia al *hilo* que lanzó el
//!   proceso, así que conviene llamar a [`Process::spawn`] desde una tarea del
//!   runtime y no desde un hilo efímero de `spawn_blocking`.

use std::path::PathBuf;
use std::time::Duration;

#[cfg(unix)]
pub mod guard;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::Process;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::Process;

/// Espera por omisión entre la terminación ordenada y la forzada.
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(2);

/// Bytes finales de stderr que se conservan por omisión.
pub const DEFAULT_STDERR_TAIL_BYTES: usize = 8 * 1024;

/// Descripción del comando a lanzar.
#[derive(Debug, Clone)]
pub struct Spec {
    pub program: String,
    pub args: Vec<String>,
    /// Variables que se añaden (o pisan) sobre el entorno heredado.
    pub env: Vec<(String, String)>,
    /// Directorio de trabajo; `None` usa el actual.
    pub cwd: Option<PathBuf>,
    /// Espera entre `SIGTERM` y `SIGKILL`.
    pub kill_grace: Duration,
    /// Cuántos bytes finales de stderr se conservan.
    pub stderr_tail_bytes: usize,
}

impl Spec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            kill_grace: DEFAULT_KILL_GRACE,
            stderr_tail_bytes: DEFAULT_STDERR_TAIL_BYTES,
        }
    }
}

impl Default for Spec {
    fn default() -> Self {
        Self::new(String::new())
    }
}

/// Cómo terminó el líder del proceso.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    /// Código de salida, si salió por su cuenta.
    pub code: Option<i32>,
    /// Señal que lo mató, si murió por una.
    pub signal: Option<i32>,
}

impl Exit {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Errores de [`Process`].
#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    #[error("falta el programa a lanzar")]
    EmptyProgram,
    #[error("no se pudo lanzar {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("el grupo de procesos ya terminó")]
    NotRunning,
    #[error("no se pudo señalar al grupo: {0}")]
    Signal(String),
    #[error("la supervisión de procesos no está soportada en esta plataforma")]
    Unsupported,
}

/// Buffer acotado que conserva solo los últimos `cap` bytes escritos.
#[derive(Debug, Clone)]
pub struct TailBuffer {
    cap: usize,
    data: Vec<u8>,
}

impl TailBuffer {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            data: Vec::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if self.cap == 0 {
            return;
        }
        if bytes.len() >= self.cap {
            self.data.clear();
            self.data
                .extend_from_slice(&bytes[bytes.len() - self.cap..]);
            return;
        }
        self.data.extend_from_slice(bytes);
        if self.data.len() > self.cap {
            let excess = self.data.len() - self.cap;
            self.data.drain(..excess);
        }
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// El contenido como texto; un corte en mitad de un carácter UTF-8 se
    /// sustituye por U+FFFD.
    pub fn to_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.data).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_defaults() {
        let s = Spec::new("echo");
        assert_eq!(s.program, "echo");
        assert_eq!(s.kill_grace, Duration::from_secs(2));
        assert_eq!(s.stderr_tail_bytes, 8 * 1024);
        assert_eq!(Spec::default().program, "");
    }

    #[test]
    fn tail_keeps_everything_below_cap() {
        let mut t = TailBuffer::new(10);
        t.push(b"abc");
        t.push(b"def");
        assert_eq!(t.as_bytes(), b"abcdef");
    }

    #[test]
    fn tail_keeps_only_last_bytes() {
        let mut t = TailBuffer::new(5);
        t.push(b"abc");
        t.push(b"defg");
        assert_eq!(t.as_bytes(), b"cdefg");
        t.push(b"0123456789");
        assert_eq!(t.as_bytes(), b"56789");
        t.push(b"x");
        assert_eq!(t.as_bytes(), b"6789x");
        assert_eq!(t.len(), 5);
    }

    #[test]
    fn tail_zero_cap_stores_nothing() {
        let mut t = TailBuffer::new(0);
        t.push(b"abc");
        assert!(t.is_empty());
    }

    #[test]
    fn tail_lossy_cut_in_utf8() {
        let mut t = TailBuffer::new(3);
        t.push("añb".as_bytes()); // a, 0xC3, 0xB1, b -> 3 últimos: ñ b
        assert_eq!(t.to_string_lossy(), "ñb");
        let mut t = TailBuffer::new(2);
        t.push("ñb".as_bytes());
        assert_eq!(t.to_string_lossy(), "\u{FFFD}b");
    }
}
