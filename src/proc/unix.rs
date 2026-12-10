//! Implementación Unix de [`Process`]: grupos de procesos y señales con `nix`.
//!
//! # Por qué el líder no se recolecta hasta el final
//!
//! Señalar a un grupo por su PGID solo es seguro mientras ese PID no pueda
//! reutilizarse. Un líder que terminó pero no se recolectó sigue siendo un
//! zombi: conserva su PID (y por tanto el PGID), así que ningún otro proceso
//! puede heredarlo. Por eso la salida del líder se *detecta* sin recolectarlo
//! (`waitid(WNOWAIT)`, o `waitpid(WNOWAIT)` fuera de Linux) y solo se recolecta
//! con `try_wait` cuando el grupo ya está limpio y `gone` quedó marcado.
//!
//! El `tokio::process::Child` se conserva (sin `wait()` ni `Drop` hasta el
//! final), de modo que nadie lo recolecta antes de tiempo.
//!
//! # Orden de la salida
//!
//! líder zombi → escalada sobre el grupo (TERM+CONT, gracia, KILL, hasta que
//! solo quede el zombi líder) → marcar `gone` y recolectar al líder bajo el
//! mismo mutex → drenar stderr → publicar `Exit`.
//!
//! Todo envío de señal pasa por [`Inner::signal`] con el mutex de `gone`
//! tomado (nunca a través de un `.await`), así que ningún `killpg` ocurre
//! después de recolectar.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::signal::unix::{SignalKind, signal};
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

/// Intervalo de sondeo del estado del grupo.
const POLL: Duration = Duration::from_millis(5);

/// Red de seguridad para el sondeo de la salida del líder cuando no llega
/// SIGCHLD (o no se pudo registrar el manejador).
const LEADER_POLL: Duration = Duration::from_millis(50);

/// Estado compartido entre el [`Process`], su tarea de recolección, la tarea de
/// escalada y `Drop`.
struct Inner {
    pgid: Pid,
    grace: Duration,
    /// `true` cuando el líder se está recolectando (o ya se recolectó) y las
    /// señales ya no son seguras (el PGID podría reutilizarse). Se marca y se
    /// recolecta con este mutex tomado; todo `killpg` lo comprueba con él
    /// tomado. Nunca se mantiene a través de un `.await`.
    gone: Mutex<bool>,
    /// Receptor de la única escalada de terminación (TERM, gracia, KILL). Pasa
    /// a `true` cuando termina. Se crea una sola vez, en la primera llamada.
    escalation: Mutex<Option<watch::Receiver<bool>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn is_gone(&self) -> bool {
        *lock(&self.gone)
    }

    /// Envía `sig` al grupo si el líder aún no se recolectó.
    fn signal(&self, sig: Signal) -> Result<(), ProcError> {
        let gone = lock(&self.gone);
        if *gone {
            return Err(ProcError::NotRunning);
        }
        signal_group(self.pgid, sig)
    }

    /// `SIGKILL` síncrono si aún no se recolectó al líder (`Drop` y rutas de
    /// emergencia).
    fn kill_if_alive(&self) {
        let _ = self.signal(Signal::SIGKILL);
    }

    /// Inicia la escalada de terminación si no se inició ya y devuelve un
    /// receptor que pasa a `true` cuando termina. La escalada vive en su propia
    /// tarea: cancelar a quien la espera no la interrumpe. Debe llamarse dentro
    /// de un runtime de tokio.
    fn escalation(self: &Arc<Self>) -> watch::Receiver<bool> {
        let mut slot = lock(&self.escalation);
        if let Some(rx) = slot.as_ref() {
            return rx.clone();
        }
        let (tx, rx) = watch::channel(false);
        *slot = Some(rx.clone());
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            escalate(&inner).await;
            tx.send_replace(true);
        });
        rx
    }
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
            .field("gone", &self.inner.is_gone())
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
            gone: Mutex::new(false),
            escalation: Mutex::new(None),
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
        self.inner.signal(sig)
    }

    /// Termina el grupo entero: `SIGTERM` + `SIGCONT`, espera `kill_grace` y
    /// después `SIGKILL`. Vuelve cuando el líder terminó y el grupo no tiene
    /// miembros vivos (con un tope de tiempo). Idempotente y apta para
    /// llamadas concurrentes.
    ///
    /// La escalada corre en una tarea propia, iniciada una sola vez y
    /// compartida con la recolección: cancelar este futuro (`select!`,
    /// `timeout`) no deja el grupo a medio terminar.
    pub async fn kill(&self) {
        let inner = &self.inner;
        // Con el líder ya recolectado no hay nada que señalar; solo se espera
        // a que se publique la salida.
        if !inner.is_gone() {
            let mut escalation = inner.escalation();
            if escalation.wait_for(|done| *done).await.is_err() {
                // La tarea de escalada desapareció sin terminar (cierre del
                // runtime o pánico): el líder sigue sin recolectar, así que
                // señalar es seguro.
                inner.kill_if_alive();
            }
        }

        let mut rx = self.exit_rx.clone();
        match timeout(REAP_CAP + STDERR_DRAIN, rx.wait_for(|v| v.is_some())).await {
            Ok(Ok(_)) | Err(_) => {}
            // El emisor desapareció sin publicar `Exit`: no terminó.
            Ok(Err(_)) => inner.kill_if_alive(),
        }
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
        self.inner.kill_if_alive();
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

/// ¿El grupo ya no tiene miembros? La señal 0 solo comprueba existencia. En
/// Linux un zombi sigue contando como miembro.
#[cfg(any(not(target_os = "linux"), test))]
fn group_empty(pgid: Pid) -> bool {
    match killpg(pgid, None) {
        Ok(()) => false,
        Err(e) => e == Errno::ESRCH || no_signalable_members(e),
    }
}

/// ¿Solo queda (como mucho) el zombi del líder? Cualquier otro miembro, vivo o
/// zombi pendiente de recolectar, o un líder vivo, cuenta como no asentado.
/// Si no se puede saber (sin `/proc`) responde `false`: la escalada seguirá por
/// tiempo (gracia, KILL y tope) en vez de por observación.
#[cfg(target_os = "linux")]
fn group_settled(pgid: Pid) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    let leader = pgid.as_raw();
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        // El proceso pudo desaparecer entre el listado y la lectura.
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Tras el último ')' (el nombre puede contener paréntesis):
        // estado, ppid, pgrp.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let state = fields.next();
        let group = fields.nth(1).and_then(|g| g.parse::<i32>().ok());
        if group == Some(leader) && !(pid == leader && state == Some("Z")) {
            return false;
        }
    }
    true
}

/// En otros Unix, un grupo de solo zombis responde EPERM (macOS) o ESRCH.
#[cfg(not(target_os = "linux"))]
fn group_settled(pgid: Pid) -> bool {
    group_empty(pgid)
}

/// Sondea hasta que el grupo quede asentado o venza `limit`.
async fn wait_group_settled(pgid: Pid, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if group_settled(pgid) {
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
            Ok(n) => lock(&tail).push(&buf[..n]),
        }
    }
}

/// ¿Salió el líder? Mira su estado sin recolectarlo: mientras sea un zombi su
/// PID (y su PGID) no se reutilizan.
fn leader_exited(pid: Pid) -> Result<bool, Errno> {
    use nix::sys::wait::WaitStatus;
    #[cfg(target_os = "linux")]
    let status = {
        use nix::sys::wait::{Id, WaitPidFlag, waitid};
        waitid(
            Id::Pid(pid),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
        )
    };
    // Linux rechaza WNOWAIT en waitpid; el resto de Unix no ofrece waitid en nix.
    #[cfg(not(target_os = "linux"))]
    let status = {
        use nix::sys::wait::{WaitPidFlag, waitpid};
        waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT))
    };
    Ok(!matches!(status?, WaitStatus::StillAlive))
}

/// Espera a que el líder salga SIN recolectarlo. Devuelve `false` si no se pudo
/// observar (error inesperado): quien llama recurre a `Child::wait`.
async fn wait_leader_exit(pid: Pid) -> bool {
    // Registrar el manejador antes de la primera comprobación evita perder una
    // SIGCHLD entre ambas.
    let mut sigchld = signal(SignalKind::child()).ok();
    loop {
        match leader_exited(pid) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(Errno::EINTR) => continue,
            Err(_) => return false,
        }
        match sigchld.as_mut() {
            Some(s) => {
                let _ = timeout(LEADER_POLL * 20, s.recv()).await;
            }
            None => sleep(LEADER_POLL).await,
        }
    }
}

/// La escalada de terminación, única por proceso: `SIGTERM` + `SIGCONT`, gracia,
/// `SIGKILL` y espera (acotada) a que solo quede el zombi del líder. Se usa
/// tanto cuando el líder salió solo como en `kill()`. Es seguro señalar aquí
/// porque el líder no se recolecta hasta que termina.
async fn escalate(inner: &Inner) {
    if group_settled(inner.pgid) {
        return;
    }
    // Un grupo detenido no atiende SIGTERM hasta continuar.
    let _ = inner.signal(Signal::SIGTERM);
    let _ = inner.signal(Signal::SIGCONT);
    if wait_group_settled(inner.pgid, inner.grace).await {
        return;
    }
    let _ = inner.signal(Signal::SIGKILL);
    wait_group_settled(inner.pgid, REAP_CAP).await;
}

/// Detecta la salida del líder, limpia su grupo, lo recolecta y publica la
/// salida.
async fn reap(
    mut child: Child,
    stderr_task: Option<JoinHandle<()>>,
    inner: Arc<Inner>,
    tx: watch::Sender<Option<Exit>>,
) {
    let no_exit = Exit {
        code: None,
        signal: None,
    };

    let exit = if wait_leader_exit(inner.pgid).await {
        // El líder es un zombi: su PGID sigue reservado. Se une a la escalada
        // (iniciada ya por `kill()` o por esta llamada).
        if inner.escalation().wait_for(|done| *done).await.is_err() {
            inner.kill_if_alive();
        }
        // Marcar `gone` y recolectar con el mismo mutex: ningún `killpg`
        // puede ocurrir después de recolectar.
        let status = {
            let mut gone = lock(&inner.gone);
            *gone = true;
            child.try_wait()
        };
        match status {
            Ok(Some(status)) => exit_from(status),
            // No debería ocurrir (el líder era un zombi); `gone` ya está
            // marcado, así que esperar es inofensivo.
            Ok(None) => child.wait().await.map(exit_from).unwrap_or(no_exit),
            Err(_) => no_exit,
        }
    } else {
        // No se pudo observar al líder sin recolectarlo (p. ej. un Unix sin
        // `waitid` con WNOWAIT): ruta degradada. Se recolecta y después se
        // limpia el grupo igualmente: mientras le queden miembros, POSIX no
        // reutiliza su PGID, así que el riesgo se limita a que se vacíe justo
        // entre la comprobación y la señal. Dejar nietos vivos sería peor.
        let exit = child.wait().await.map(exit_from).unwrap_or(no_exit);
        if inner.escalation().wait_for(|done| *done).await.is_err() {
            inner.kill_if_alive();
        }
        *lock(&inner.gone) = true;
        exit
    };

    if let Some(mut task) = stderr_task
        && timeout(STDERR_DRAIN, &mut task).await.is_err()
    {
        task.abort();
    }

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

    /// Si quien espera `kill()` lo cancela a mitad, la escalada sigue en su
    /// propia tarea: el grupo (pausado, que ignora SIGTERM) termina por SIGKILL.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelled_kill_still_terminates_a_paused_group() {
        // Sin un bucle de `sleep` en primer plano: dash (el `sh` de Ubuntu)
        // los lanza con vfork, y un SIGSTOP antes del exec deja al hijo
        // detenido y al padre en D esperándolo, nunca en T. Lo de segundo
        // plano va con fork, y `wait` es interno.
        let mut spec = sh("trap '' TERM; sleep 300 & echo ready; wait");
        spec.kill_grace = Duration::from_millis(400);
        let mut p = Process::spawn(spec).unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        assert_eq!(read_line(&mut out).await, "ready");
        p.pause().unwrap();
        poll_until("estado T", || proc_state(p.pid()) == Some('T')).await;

        // Se cancela mucho antes de que venza la gracia.
        assert!(
            timeout(Duration::from_millis(50), p.kill()).await.is_err(),
            "kill() no debería haber terminado dentro de la gracia"
        );
        // Nadie vuelve a llamar a kill(): la escalada continúa sola.
        let exit = timeout(CAP, p.wait()).await.expect("el grupo no terminó");
        assert_eq!(exit.signal, Some(Signal::SIGKILL as i32));
        assert_eq!(killpg(p.inner.pgid, None), Err(Errno::ESRCH));
    }

    /// Un líder que sale solo, sin descendientes, no provoca ninguna señal:
    /// `gone` queda marcado antes de que se publique `Exit`, y desde entonces
    /// todo envío se rechaza.
    #[tokio::test]
    async fn leader_exit_marks_gone_before_exit_and_blocks_signals() {
        let p = Process::spawn(sh("exit 0")).unwrap();
        let mut rx = p.exit_rx.clone();
        let exit = rx.wait_for(|v| v.is_some()).await.unwrap().unwrap();
        assert!(exit.success());
        assert!(p.inner.is_gone(), "Exit publicado antes de marcar gone");
        for sig in [Signal::SIGTERM, Signal::SIGKILL, Signal::SIGCONT] {
            assert!(matches!(p.inner.signal(sig), Err(ProcError::NotRunning)));
        }
        p.kill().await;
    }

    /// stderr retenido por un proceso fuera del grupo (`setsid`) retrasa
    /// `Exit`, pero `gone` se marca en cuanto el líder se recolecta: durante
    /// ese retraso ya no se señala al grupo.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stderr_held_outside_the_group_does_not_delay_gone() {
        if std::process::Command::new("setsid")
            .arg("--version")
            .output()
            .is_err()
        {
            return; // sin util-linux no hay forma de escapar del grupo
        }
        let mut spec = sh("setsid sleep 300 & echo $!; exit 0");
        spec.kill_grace = Duration::from_millis(50);
        let mut p = Process::spawn(spec).unwrap();
        let mut out = BufReader::new(p.take_stdout().unwrap());
        let outsider = Pid::from_raw(read_line(&mut out).await.parse().unwrap());

        poll_until("gone marcado", || p.inner.is_gone()).await;
        assert!(
            p.exit_rx.borrow().is_none(),
            "Exit debería esperar al drenado de stderr"
        );
        assert!(matches!(p.pause(), Err(ProcError::NotRunning)));
        assert!(matches!(
            p.inner.signal(Signal::SIGKILL),
            Err(ProcError::NotRunning)
        ));

        // kill() con gracia corta vuelve y tampoco señala tras recolectar.
        let t = StdInstant::now();
        p.kill().await;
        assert!(t.elapsed() < Duration::from_secs(4));
        assert!(p.exit_rx.borrow().is_some());
        // El proceso ajeno al grupo sigue vivo: el grupo no lo alcanzó.
        assert_eq!(nix::sys::signal::kill(outsider, None), Ok(()));
        let _ = nix::sys::signal::kill(outsider, Signal::SIGKILL);
    }

    /// Varias llamadas concurrentes a `kill()` (una cancelada) comparten una
    /// sola escalada.
    #[tokio::test]
    async fn concurrent_kills_share_one_escalation() {
        let (p, _out) = spawn_tree(Duration::from_secs(2)).await;
        tokio::select! {
            _ = p.kill() => unreachable!("el grupo no puede terminar en 0 ms"),
            _ = std::future::ready(()) => {}
        }
        tokio::join!(p.kill(), p.kill());
        assert!(group_is_empty(&p));
        assert!(p.exit_rx.borrow().is_some());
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
