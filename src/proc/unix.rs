//! Implementación Unix de [`Process`]: grupos de procesos y señales con `nix`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

use super::{Exit, ProcError, Spec, TailBuffer};

/// Cuánto se espera a que stderr llegue a EOF después de que el grupo murió:
/// un descendiente que escapó del grupo podría mantenerlo abierto.
const STDERR_DRAIN: Duration = Duration::from_secs(1);

/// Tope para que un grupo SIGKILLeado desaparezca de verdad (p. ej. si sus
/// zombis no los recoge nadie, no esperamos eternamente).
const REAP_CAP: Duration = Duration::from_secs(5);

/// Intervalo de sondeo de la existencia del grupo.
const POLL: Duration = Duration::from_millis(5);

/// Estado compartido entre el [`Process`], su tarea de recolección y `Drop`.
struct Inner {
    pgid: Pid,
    grace: Duration,
    /// El líder salió, el grupo se limpió y las señales ya no son seguras
    /// (el PGID podría reutilizarse).
    gone: AtomicBool,
}

/// Proceso lanzado como líder de su propio grupo. Ver la documentación del
/// módulo para las garantías.
pub struct Process {
    pid: u32,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    tail: Arc<Mutex<TailBuffer>>,
    inner: Arc<Inner>,
    exit_rx: watch::Receiver<Option<Exit>>,
}

impl std::fmt::Debug for Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Process")
            .field("pid", &self.pid)
            .field("gone", &self.inner.gone.load(Ordering::SeqCst))
            .finish()
    }
}

impl Process {
    /// Lanza el comando. Debe llamarse dentro de un runtime de tokio.
    pub fn spawn(spec: Spec) -> Result<Process, ProcError> {
        if spec.program.is_empty() {
            return Err(ProcError::EmptyProgram);
        }
        let spawn_err = |source| ProcError::Spawn {
            program: spec.program.clone(),
            source,
        };

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(false)
            .process_group(0);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        #[cfg(target_os = "linux")]
        {
            let parent = nix::unistd::getpid();
            // SAFETY: el cierre solo hace llamadas al sistema (prctl, getppid)
            // y no reserva memoria en el camino feliz, así que es seguro entre
            // fork y exec.
            unsafe {
                cmd.pre_exec(move || {
                    nix::sys::prctl::set_pdeathsig(Signal::SIGKILL)
                        .map_err(std::io::Error::from)?;
                    // Si el padre murió antes del prctl, no llegará la señal.
                    if nix::unistd::getppid() != parent {
                        return Err(std::io::ErrorKind::BrokenPipe.into());
                    }
                    Ok(())
                });
            }
        }

        let mut child = cmd.spawn().map_err(spawn_err)?;
        let pid = child
            .id()
            .ok_or_else(|| spawn_err(std::io::Error::other("el hijo ya fue recolectado")))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let inner = Arc::new(Inner {
            pgid: Pid::from_raw(pid as i32),
            grace: spec.kill_grace,
            gone: AtomicBool::new(false),
        });
        let tail = Arc::new(Mutex::new(TailBuffer::new(spec.stderr_tail_bytes)));
        let (tx, exit_rx) = watch::channel(None);

        let stderr_task = stderr.map(|s| tokio::spawn(drain_stderr(s, Arc::clone(&tail))));
        tokio::spawn(reap(child, stderr_task, Arc::clone(&inner), tx));

        Ok(Process {
            pid,
            stdin,
            stdout,
            tail,
            inner,
            exit_rx,
        })
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// El PGID del grupo; coincide con el PID del líder.
    pub fn pgid(&self) -> u32 {
        self.inner.pgid.as_raw() as u32
    }

    /// Los últimos bytes de stderr (acotados por `Spec::stderr_tail_bytes`).
    pub fn stderr_tail(&self) -> String {
        self.tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .to_string_lossy()
    }

    /// `SIGSTOP` al grupo entero.
    pub fn pause(&self) -> Result<(), ProcError> {
        self.signal(Signal::SIGSTOP)
    }

    /// `SIGCONT` al grupo entero.
    pub fn resume(&self) -> Result<(), ProcError> {
        self.signal(Signal::SIGCONT)
    }

    fn signal(&self, sig: Signal) -> Result<(), ProcError> {
        if self.inner.gone.load(Ordering::SeqCst) {
            return Err(ProcError::NotRunning);
        }
        signal_group(self.inner.pgid, sig)
    }

    /// Termina el grupo entero: `SIGTERM` + `SIGCONT`, espera `kill_grace` y
    /// después `SIGKILL`. Vuelve cuando el líder terminó y el grupo no tiene
    /// miembros vivos (con un tope de tiempo). Idempotente y apta para
    /// llamadas concurrentes.
    pub async fn kill(&self) {
        let inner = &self.inner;
        if inner.gone.load(Ordering::SeqCst) {
            return;
        }
        // Un grupo detenido no atiende SIGTERM hasta continuar.
        let _ = signal_group(inner.pgid, Signal::SIGTERM);
        let _ = signal_group(inner.pgid, Signal::SIGCONT);

        let mut rx = self.exit_rx.clone();
        if timeout(inner.grace, rx.wait_for(|v| v.is_some()))
            .await
            .is_ok()
        {
            return;
        }
        if !inner.gone.load(Ordering::SeqCst) {
            let _ = signal_group(inner.pgid, Signal::SIGKILL);
        }
        let _ = timeout(REAP_CAP, rx.wait_for(|v| v.is_some())).await;
    }

    /// Espera a que el líder termine y a que el grupo se limpie: lo que quede
    /// vivo recibe `SIGTERM` y, vencida la gracia, `SIGKILL`.
    pub async fn wait(&self) -> Exit {
        let mut rx = self.exit_rx.clone();
        match rx.wait_for(|v| v.is_some()).await {
            Ok(v) => v.unwrap_or(Exit {
                code: None,
                signal: None,
            }),
            // La tarea de recolección desapareció (cierre del runtime).
            Err(_) => Exit {
                code: None,
                signal: None,
            },
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.inner.gone.load(Ordering::SeqCst) {
            let _ = killpg(self.inner.pgid, Signal::SIGKILL);
        }
    }
}

fn signal_group(pgid: Pid, sig: Signal) -> Result<(), ProcError> {
    match killpg(pgid, sig) {
        Ok(()) => Ok(()),
        Err(Errno::ESRCH) => Err(ProcError::NotRunning),
        Err(e) if no_signalable_members(e) => Err(ProcError::NotRunning),
        Err(e) => Err(ProcError::Signal(e.to_string())),
    }
}

/// En macOS un grupo cuyos únicos miembros son zombis responde EPERM en vez de
/// ESRCH; como el grupo es nuestro, EPERM solo puede venir de ahí. En Linux
/// EPERM es un permiso denegado real.
fn no_signalable_members(e: Errno) -> bool {
    cfg!(target_os = "macos") && e == Errno::EPERM
}

/// ¿El grupo ya no tiene miembros? La señal 0 solo comprueba existencia.
fn group_empty(pgid: Pid) -> bool {
    match killpg(pgid, None) {
        Ok(()) => false,
        Err(e) => e == Errno::ESRCH || no_signalable_members(e),
    }
}

/// Sondea hasta que el grupo quede vacío o venza `limit`.
async fn wait_group_empty(pgid: Pid, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if group_empty(pgid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(POLL).await;
    }
}

fn exit_from(status: std::process::ExitStatus) -> Exit {
    use std::os::unix::process::ExitStatusExt;
    Exit {
        code: status.code(),
        signal: status.signal(),
    }
}

async fn drain_stderr(mut stderr: ChildStderr, tail: Arc<Mutex<TailBuffer>>) {
    let mut buf = [0u8; 4096];
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => tail
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(&buf[..n]),
        }
    }
}

/// Recolecta al líder, limpia lo que quede de su grupo y publica la salida.
async fn reap(
    mut child: tokio::process::Child,
    stderr_task: Option<JoinHandle<()>>,
    inner: Arc<Inner>,
    tx: watch::Sender<Option<Exit>>,
) {
    let exit = match child.wait().await {
        Ok(status) => exit_from(status),
        Err(_) => Exit {
            code: None,
            signal: None,
        },
    };

    // Mientras el grupo tenga miembros su PGID no puede reutilizarse, así que
    // estas señales son seguras.
    if !group_empty(inner.pgid) {
        let _ = signal_group(inner.pgid, Signal::SIGTERM);
        let _ = signal_group(inner.pgid, Signal::SIGCONT);
        if !wait_group_empty(inner.pgid, inner.grace).await {
            let _ = signal_group(inner.pgid, Signal::SIGKILL);
            wait_group_empty(inner.pgid, REAP_CAP).await;
        }
    }

    if let Some(mut task) = stderr_task
        && timeout(STDERR_DRAIN, &mut task).await.is_err()
    {
        task.abort();
    }

    inner.gone.store(true, Ordering::SeqCst);
    tx.send_replace(Some(exit));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant as StdInstant;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const CAP: Duration = Duration::from_secs(10);

    fn sh(script: &str) -> Spec {
        let mut s = Spec::new("sh");
        s.args = vec!["-c".into(), script.into()];
        s
    }

    fn group_is_empty(p: &Process) -> bool {
        group_empty(p.inner.pgid)
    }

    /// Lee una línea de stdout con tope de tiempo.
    async fn read_line<R: tokio::io::AsyncRead + Unpin>(r: &mut BufReader<R>) -> String {
        let mut line = String::new();
        timeout(CAP, r.read_line(&mut line))
            .await
            .expect("tiempo agotado leyendo stdout")
            .expect("error leyendo stdout");
        line.trim().to_string()
    }

    /// Sondea `cond` hasta que se cumpla o venza el tope.
    async fn poll_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = StdInstant::now() + CAP;
        while !cond() {
            assert!(StdInstant::now() < deadline, "tiempo agotado: {what}");
            sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(target_os = "linux")]
    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // El estado va tras el último ')' (el nombre puede contener paréntesis).
        let rest = &stat[stat.rfind(')')? + 2..];
        rest.chars().next()
    }

    /// Lanza `sh` con dos `sleep 300` en segundo plano y espera a que estén
    /// listos (la shell imprime `ready` después de lanzarlos).
    async fn spawn_tree(grace: Duration) -> (Process, BufReader<ChildStdout>) {
        let mut spec = sh("sleep 300 & sleep 300 & echo ready; wait");
        spec.kill_grace = grace;
        let mut p = Process::spawn(spec).unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        assert_eq!(read_line(&mut out).await, "ready");
        (p, out)
    }

    #[tokio::test]
    async fn kill_leaves_no_group_members() {
        let (p, _out) = spawn_tree(Duration::from_secs(2)).await;
        assert_eq!(p.pgid(), p.pid());
        assert!(!group_is_empty(&p));
        p.kill().await;
        assert_eq!(
            killpg(p.inner.pgid, None),
            Err(Errno::ESRCH),
            "el grupo sigue con miembros"
        );
        let exit = p.wait().await;
        assert_eq!(exit.signal, Some(Signal::SIGTERM as i32));
        assert_eq!(
            p.pause().unwrap_err().to_string(),
            ProcError::NotRunning.to_string()
        );
    }

    #[tokio::test]
    async fn kill_is_idempotent_and_concurrent() {
        let (p, _out) = spawn_tree(Duration::from_secs(2)).await;
        tokio::join!(p.kill(), p.kill());
        p.kill().await;
        assert!(group_is_empty(&p));
        let a = p.wait().await;
        let b = p.wait().await;
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn kill_on_already_exited_process_returns() {
        let p = Process::spawn(sh("exit 3")).unwrap();
        let exit = p.wait().await;
        assert_eq!(exit.code, Some(3));
        assert!(!exit.success());
        p.kill().await;
        assert!(matches!(p.resume(), Err(ProcError::NotRunning)));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pause_stops_and_resume_continues() {
        let mut spec = Spec::new("sleep");
        spec.args = vec!["300".into()];
        let p = Process::spawn(spec).unwrap();
        let pid = p.pid();
        // Esperar a que el exec haya ocurrido y el proceso esté vivo.
        poll_until("proceso vivo", || {
            matches!(proc_state(pid), Some('R' | 'S'))
        })
        .await;

        p.pause().unwrap();
        poll_until("estado T", || proc_state(pid) == Some('T')).await;

        p.resume().unwrap();
        poll_until("fuera de T", || matches!(proc_state(pid), Some('R' | 'S'))).await;

        p.kill().await;
        assert!(group_is_empty(&p));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn kill_terminates_a_paused_group() {
        let (p, _out) = spawn_tree(Duration::from_secs(5)).await;
        p.pause().unwrap();
        let t = StdInstant::now();
        p.kill().await;
        assert!(group_is_empty(&p));
        // SIGCONT tras SIGTERM: no hace falta agotar la gracia.
        assert!(t.elapsed() < Duration::from_secs(4));
    }

    #[tokio::test]
    async fn leader_exit_kills_lingering_grandchild() {
        let mut spec = sh("sleep 300 & echo $!; exit 0");
        spec.kill_grace = Duration::from_millis(500);
        let mut p = Process::spawn(spec).unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        let child: i32 = read_line(&mut out).await.parse().unwrap();

        let exit = p.wait().await;
        assert_eq!(exit.code, Some(0));
        // wait() vuelve con el grupo ya limpio.
        assert!(group_is_empty(&p));
        poll_until("nieto muerto", || {
            killpg(Pid::from_raw(child), None) == Err(Errno::ESRCH)
                && nix::sys::signal::kill(Pid::from_raw(child), None) == Err(Errno::ESRCH)
        })
        .await;
    }

    #[tokio::test]
    async fn grandchild_ignoring_sigterm_dies_by_sigkill_after_grace() {
        let grace = Duration::from_millis(400);
        // El líder no sale hasta que el nieto ya ignora SIGTERM (marca en disco).
        let marker = std::env::temp_dir().join(format!("wari-proc-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let m = marker.display();
        let mut spec = sh(&format!(
            "(trap '' TERM; : > '{m}'; exec sleep 300) & while [ ! -e '{m}' ]; do :; done; echo $!; exit 0"
        ));
        spec.kill_grace = grace;
        let mut p = Process::spawn(spec).unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        let _child: i32 = read_line(&mut out).await.parse().unwrap();
        let t = StdInstant::now();
        p.wait().await;
        assert!(group_is_empty(&p));
        assert!(t.elapsed() >= grace, "no se esperó la gracia");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn child_ignoring_sigterm_dies_by_sigkill_after_grace() {
        let grace = Duration::from_millis(400);
        let mut spec = sh("trap '' TERM; echo ready; while :; do sleep 1; done");
        spec.kill_grace = grace;
        let mut p = Process::spawn(spec).unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        assert_eq!(read_line(&mut out).await, "ready");

        let t = StdInstant::now();
        p.kill().await;
        let elapsed = t.elapsed();
        assert!(elapsed >= grace, "SIGKILL antes de la gracia: {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(5),
            "tardó demasiado: {elapsed:?}"
        );
        assert_eq!(killpg(p.inner.pgid, None), Err(Errno::ESRCH));
        let exit = p.wait().await;
        assert_eq!(exit.signal, Some(Signal::SIGKILL as i32));
    }

    #[tokio::test]
    async fn stderr_tail_is_bounded() {
        let mut spec = sh("yes xxxxxxxxxx | head -c 600000 >&2; echo END >&2");
        spec.stderr_tail_bytes = 1024;
        let p = Process::spawn(spec).unwrap();
        let exit = p.wait().await;
        assert!(exit.success());
        let tail = p.stderr_tail();
        assert!(!tail.is_empty());
        assert!(tail.len() <= 1024, "tail de {} bytes", tail.len());
        assert!(tail.ends_with("END\n"), "tail: {tail:?}");
    }

    #[tokio::test]
    async fn stderr_tail_small_output_is_complete() {
        let p = Process::spawn(sh("echo hola >&2")).unwrap();
        p.wait().await;
        assert_eq!(p.stderr_tail(), "hola\n");
    }

    #[tokio::test]
    async fn drop_kills_the_group() {
        let (p, _out) = spawn_tree(Duration::from_secs(2)).await;
        let pgid = p.inner.pgid;
        assert!(!group_empty(pgid));
        drop(p);
        // SIGKILL es síncrono; los zombis los recoge el reaper o init.
        poll_until("grupo vacío tras Drop", || group_empty(pgid)).await;
    }

    #[tokio::test]
    async fn stdin_and_stdout_pipes_work() {
        let mut p = Process::spawn(Spec::new("cat")).unwrap();
        let mut stdin = p.take_stdin().unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        assert!(p.take_stdin().is_none());
        stdin.write_all(b"hola\n").await.unwrap();
        assert_eq!(read_line(&mut out).await, "hola");
        drop(stdin);
        let exit = timeout(CAP, p.wait()).await.unwrap();
        assert!(exit.success());
    }

    #[tokio::test]
    async fn cwd_and_env_are_applied() {
        let dir = std::env::temp_dir();
        let mut spec = sh("echo $WARI_PROC_TEST; pwd -P");
        spec.env = vec![("WARI_PROC_TEST".into(), "valor".into())];
        spec.cwd = Some(dir.clone());
        let mut p = Process::spawn(spec).unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        assert_eq!(read_line(&mut out).await, "valor");
        let pwd = read_line(&mut out).await;
        assert_eq!(
            std::fs::canonicalize(pwd).unwrap(),
            std::fs::canonicalize(dir).unwrap()
        );
        p.wait().await;
    }

    #[tokio::test]
    async fn spawn_errors() {
        assert!(matches!(
            Process::spawn(Spec::default()),
            Err(ProcError::EmptyProgram)
        ));
        let err = Process::spawn(Spec::new("wari-no-existe-este-binario")).unwrap_err();
        assert!(matches!(err, ProcError::Spawn { .. }), "{err}");
    }
}
