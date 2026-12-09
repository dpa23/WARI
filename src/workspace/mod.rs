//! Espacio de trabajo compartido: propiedad de archivos entre agentes,
//! checkpoints reversibles y detección de cambios en disco.
//!
//! Todo es un valor simple que posee un actor (sin `Arc`/`Mutex`), salvo
//! `snapshot`, que se comparte con la tarea bloqueante que la toma. Las
//! operaciones de disco son síncronas (usa `spawn_blocking` si hace falta).

pub mod checkpoint;
pub mod owner;
pub mod snapshot;
pub mod watcher;

/// Operaciones de archivo reutilizables.
pub mod fs_ops {
    pub use super::checkpoint::write_atomic;
}

/// Abre `path` para leer, sin seguir un enlace final ni bloquearse, y lo
/// devuelve solo si es un archivo regular (comprobado sobre lo abierto: no
/// cabe cambiarlo entre la comprobación y la lectura). Abrir una FIFO sin
/// escritor de forma normal se queda esperando: congelaría al supervisor.
pub(crate) fn open_regular(
    path: &std::path::Path,
) -> std::io::Result<Option<(std::fs::File, std::fs::Metadata)>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut opts,
        nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW,
    );
    // Sin `O_NOFOLLOW`: el enlace se descarta antes (aquí no hay FIFO que temer).
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Ok(None);
    }
    let f = opts.open(path)?;
    let md = f.metadata()?;
    Ok(md.is_file().then_some((f, md)))
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Carpeta temporal única que se borra al soltarla.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("wari-ws-{tag}-{}-{nanos}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).expect("crear carpeta temporal");
            // Rutas canónicas: evita falsas diferencias por symlinks del sistema.
            Self(p.canonicalize().expect("canonicalizar"))
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
