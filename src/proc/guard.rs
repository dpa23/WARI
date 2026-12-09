//! Guardián de grupo: `wari __guard <programa> [args…]`.
//!
//! `PR_SET_PDEATHSIG` solo alcanza al hijo directo de WARI. Si WARI muere de
//! golpe (SIGKILL, Zed se cierra mal), los nietos del agente quedarían
//! huérfanos. El guardián es el hijo directo y líder del grupo: lanza el
//! programa dentro de su mismo grupo y, si su padre desaparece, termina el
//! grupo entero (SIGCONT, SIGTERM, gracia, SIGKILL).
//!
//! - Su `PDEATHSIG` es `SIGCONT`: despierta al guardián aunque el grupo esté
//!   pausado con SIGSTOP (la acción por omisión de SIGCONT es continuar).
//! - Sondea `getppid()` cada 100 ms; así también funciona donde no hay
//!   `PDEATHSIG` (macOS), salvo con el grupo pausado.
//! - stdin, stdout y stderr pasan directos al programa: el guardián no toca
//!   el canal ACP.
//! - Sale con el código del programa (o 128+señal).

use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, getpgrp, getppid};

const POLL: Duration = Duration::from_millis(100);
const GRACE: Duration = Duration::from_secs(2);

/// Ejecuta el guardián; devuelve el código de salida.
pub fn run(args: &[String]) -> i32 {
    let Some((program, rest)) = args.split_first() else {
        eprintln!("wari __guard: falta el programa");
        return 2;
    };
    let parent = getppid();
    // Solo se limpia un grupo propio: si no lo encabezamos (lanzado a mano o
    // por otro supervisor), se crea uno. Con `proc` ya somos líderes y esto no
    // cambia nada.
    if getpgrp() != nix::unistd::getpid()
        && nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0)).is_err()
    {
        eprintln!("wari __guard: no se pudo crear un grupo propio");
        return 1;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = nix::sys::prctl::set_pdeathsig(Signal::SIGCONT);
    }
    if getppid() != parent {
        return 1;
    }
    let mut child = match std::process::Command::new(program).args(rest).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wari __guard: {program}: {e}");
            return 127;
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // El programa salió. Si su padre murió, lo normal es que haya
                // salido por EOF *antes* de que el kernel nos reasignara de
                // padre (cierra los fds antes de reasignar), así que no se puede
                // fiar de getppid aquí: se limpia el grupo si queda alguien.
                if !only_me_left(getpgrp()) || orphaned_soon(parent) {
                    kill_group();
                }
                return status
                    .code()
                    .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            }
            Ok(None) => {}
            Err(_) => return 1,
        }
        if getppid() != parent {
            kill_group();
            return 1;
        }
        std::thread::sleep(POLL);
    }
}

/// En sistemas sin /proc no se sabe si queda alguien en el grupo: se espera
/// un momento a ver si el padre desaparece.
fn orphaned_soon(parent: Pid) -> bool {
    if cfg!(target_os = "linux") {
        return false;
    }
    std::thread::sleep(Duration::from_millis(200));
    getppid() != parent
}

/// Termina el grupo propio (incluido el guardián, al final). Nunca toca un
/// grupo que no encabeza.
fn kill_group() {
    let pg: Pid = getpgrp();
    if pg != nix::unistd::getpid() {
        return;
    }
    let _ = killpg(pg, Signal::SIGCONT);
    // Ignorar SIGTERM aquí para sobrevivir a la ronda ordenada.
    unsafe {
        let _ = nix::sys::signal::signal(Signal::SIGTERM, nix::sys::signal::SigHandler::SigIgn);
    }
    let _ = killpg(pg, Signal::SIGTERM);
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline {
        // Reaper de los hijos directos que terminen.
        while let Ok(st) = nix::sys::wait::waitpid(
            Pid::from_raw(-1),
            Some(nix::sys::wait::WaitPidFlag::WNOHANG),
        ) {
            if matches!(st, nix::sys::wait::WaitStatus::StillAlive) {
                break;
            }
        }
        if only_me_left(pg) {
            return;
        }
        let _ = killpg(pg, Signal::SIGTERM);
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = killpg(pg, Signal::SIGKILL);
}

/// ¿Queda alguien más en el grupo? Solo se puede saber en Linux leyendo /proc.
fn only_me_left(pg: Pid) -> bool {
    #[cfg(target_os = "linux")]
    {
        let me = std::process::id().to_string();
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return false;
        };
        for e in dir.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == me || !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{name}/stat")) else {
                continue;
            };
            let Some(after) = stat.rsplit_once(')').map(|(_, a)| a) else {
                continue;
            };
            let fields: Vec<&str> = after.split_whitespace().collect();
            // fields[0]=estado, fields[2]=pgrp
            if fields.get(2) == Some(&pg.as_raw().to_string().as_str())
                && fields.first() != Some(&"Z")
            {
                return false;
            }
        }
        true
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pg;
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn ve_a_otros_miembros_del_grupo() {
        let mut c = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!only_me_left(getpgrp()));
        c.kill().unwrap();
        c.wait().unwrap();
    }
}
