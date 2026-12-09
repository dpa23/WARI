//! Stub de Windows: compila, pero no lanza nada. La supervisión real (Job
//! Objects) queda para cuando se soporte la plataforma.

use tokio::process::{ChildStdin, ChildStdout};

use super::{Exit, ProcError, Spec};

#[derive(Debug)]
pub struct Process {
    _private: (),
}

impl Process {
    pub fn spawn(_spec: Spec) -> Result<Process, ProcError> {
        Err(ProcError::Unsupported)
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        None
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        None
    }

    pub fn pid(&self) -> u32 {
        0
    }

    pub fn pgid(&self) -> u32 {
        0
    }

    pub fn stderr_tail(&self) -> String {
        String::new()
    }

    pub fn pause(&self) -> Result<(), ProcError> {
        Err(ProcError::Unsupported)
    }

    pub fn resume(&self) -> Result<(), ProcError> {
        Err(ProcError::Unsupported)
    }

    pub async fn kill(&self) {}

    pub async fn wait(&self) -> Exit {
        Exit {
            code: None,
            signal: None,
        }
    }
}
