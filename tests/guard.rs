//! El guardián mata su grupo cuando muere su padre, incluso con el grupo
//! pausado por SIGSTOP.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;

fn alive(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => !s
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => false,
    }
}

fn wait_dead(pid: i32) {
    for _ in 0..400 {
        if !alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("{pid} sigue vivo");
}

/// Padre `sh` en su propio grupo → guardián → `sh` que deja un `sleep` de nieto.
fn arbol() -> (std::process::Child, i32) {
    use std::os::unix::process::CommandExt;
    let wari = env!("CARGO_BIN_EXE_wari");
    let script = format!("{wari} __guard sh -c 'sleep 300 & echo $!; wait' & wait");
    let mut parent = Command::new("sh")
        .args(["-c", &script])
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(parent.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    (parent, line.trim().parse().unwrap())
}

#[test]
fn muere_el_padre_muere_el_grupo() {
    let (mut parent, nieto) = arbol();
    assert!(alive(nieto));
    kill(Pid::from_raw(parent.id() as i32), Signal::SIGKILL).unwrap();
    let _ = parent.wait();
    wait_dead(nieto);
}

/// El guardián (único hijo del `sh` padre) encabeza su propio grupo.
fn guard_of(parent: u32) -> i32 {
    let path = format!("/proc/{parent}/task/{parent}/children");
    for _ in 0..100 {
        if let Some(pid) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse().ok())
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("sin guardián");
}

#[test]
fn tambien_con_el_grupo_pausado() {
    let (mut parent, nieto) = arbol();
    let guard = Pid::from_raw(guard_of(parent.id()));
    std::thread::sleep(Duration::from_millis(200)); // que el guardián fije su PDEATHSIG
    killpg(guard, Signal::SIGSTOP).unwrap();
    kill(Pid::from_raw(parent.id() as i32), Signal::SIGKILL).unwrap();
    let _ = parent.wait();
    wait_dead(nieto);
    let _ = killpg(guard, Signal::SIGKILL);
}

#[test]
fn no_toca_el_grupo_de_quien_lo_lanza() {
    // Lanzado sin grupo propio: el guardián se crea uno y, al limpiar, no
    // alcanza a este proceso de pruebas (si lo hiciera, la prueba moriría).
    let st = Command::new(env!("CARGO_BIN_EXE_wari"))
        .args(["__guard", "sh", "-c", "sleep 300 & exit 0"])
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(0));
}

#[test]
fn sale_con_el_codigo_del_programa() {
    let st = Command::new(env!("CARGO_BIN_EXE_wari"))
        .args(["__guard", "sh", "-c", "exit 7"])
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(7));
    let st = Command::new(env!("CARGO_BIN_EXE_wari"))
        .args(["__guard", "no-existe-xyz"])
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(127));
}
