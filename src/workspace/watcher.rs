//! Detección de cambios en disco con `notify`, con debounce de ~150 ms.
//!
//! No usa un watch recursivo: recorre el árbol y vigila cada carpeta (sin
//! seguir symlinks) saltando `.git/`, `.wari/`, `target/` y `node_modules/`,
//! para no gastar los watches del sistema en árboles enormes. Las carpetas
//! nuevas se añaden al vuelo. También se ignoran los temporales `.wari-*`.
//! Quién hizo el cambio no se decide aquí.
//!
//! En macOS, FSEvents arrastra «creado» en los eventos siguientes de un
//! archivo recién creado; se corrige recordando de qué archivos ya se avisó.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;

/// Silencio por archivo antes de emitir.
pub const DEBOUNCE: Duration = Duration::from_millis(150);
/// Espera máxima aunque el archivo siga cambiando.
const MAX_WAIT: Duration = Duration::from_secs(1);
/// Cada cuánto despierta el hilo para comprobar `stop` y vencimientos.
const TICK: Duration = Duration::from_millis(25);
const IGNORED_DIRS: [&str; 4] = [".git", ".wari", "target", "node_modules"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Modified,
    Removed,
}

/// Un cambio detectado. `path` es absoluto (bajo la raíz canonicalizada).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    pub path: PathBuf,
    pub kind: ChangeKind,
}

#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    #[error("raíz inválida {}: {source}", path.display())]
    Root {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("la raíz no es una carpeta: {}", .0.display())]
    NotADir(PathBuf),
    #[error(transparent)]
    Notify(#[from] notify::Error),
}

/// Si `path` (absoluta bajo `root`) debe ignorarse.
pub fn is_ignored(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().any(|c| match c {
        Component::Normal(s) => {
            let s = s.to_string_lossy();
            IGNORED_DIRS.contains(&&*s) || s.starts_with(".wari-")
        }
        _ => false,
    })
}

/// Combina el cambio pendiente con uno nuevo; `None` si se anulan (apareció y
/// desapareció dentro de la ventana: era un temporal).
fn merge(old: ChangeKind, new: ChangeKind) -> Option<ChangeKind> {
    use ChangeKind::*;
    match (old, new) {
        (Created, Modified) | (Created, Created) => Some(Created),
        (Created, Removed) => None,
        (Removed, Created) | (Modified, Created) => Some(Modified),
        (_, n) => Some(n),
    }
}

/// Como [`merge`], sabiendo si ya se avisó de que el archivo existe: entonces
/// no era un temporal, y si se anulan, quedó borrado.
fn merge_known(old: ChangeKind, new: ChangeKind, known: bool) -> Option<ChangeKind> {
    merge(old, new).or(known.then_some(ChangeKind::Removed))
}

/// El tipo que se emite, y lo que se recuerda de él. FSEvents (macOS)
/// arrastra «creado» en los eventos siguientes de un archivo recién creado:
/// si ya se avisó de que existe, es una modificación.
fn settle(known: &mut HashSet<PathBuf>, path: &Path, kind: ChangeKind) -> ChangeKind {
    let kind = match kind {
        ChangeKind::Created if known.contains(path) => ChangeKind::Modified,
        k => k,
    };
    if kind == ChangeKind::Removed {
        known.remove(path);
    } else {
        known.insert(path.to_path_buf());
    }
    kind
}

struct Pending {
    kind: ChangeKind,
    first: Instant,
    last: Instant,
}

/// Vigilante activo; `Drop` lo detiene (y espera a su hilo).
pub struct Watcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    /// Empieza a vigilar `root` y envía los cambios a `tx`. Si el receptor se
    /// cierra, el hilo termina solo.
    pub fn start(root: impl AsRef<Path>, tx: Sender<Detected>) -> Result<Self, WatchError> {
        let root_in = root.as_ref();
        let root = root_in.canonicalize().map_err(|source| WatchError::Root {
            path: root_in.to_path_buf(),
            source,
        })?;
        if !root.is_dir() {
            return Err(WatchError::NotADir(root));
        }
        let (raw_tx, raw_rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = raw_tx.send(res);
        })?;
        let mut watched = HashSet::new();
        add_tree(&mut watcher, &root, &root, &mut watched, true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("wari-watcher".into())
            .spawn(move || run(root, watcher, watched, raw_rx, tx, stop2))
            .map_err(|source| WatchError::Root {
                path: root_in.to_path_buf(),
                source,
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Vigila `dir` y sus subcarpetas (no ignoradas, sin seguir symlinks).
/// Devuelve los archivos encontrados. Un error en la raíz (`strict`) se
/// propaga; en subcarpetas se registra y se sigue.
fn add_tree(
    w: &mut RecommendedWatcher,
    root: &Path,
    dir: &Path,
    watched: &mut HashSet<PathBuf>,
    strict: bool,
) -> Result<Vec<PathBuf>, notify::Error> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if is_ignored(root, &d) {
            continue;
        }
        if let Err(e) = w.watch(&d, RecursiveMode::NonRecursive) {
            if strict && d == dir {
                return Err(e);
            }
            tracing::warn!(dir = %d.display(), error = %e, "no se pudo vigilar la carpeta");
            continue;
        }
        watched.insert(d.clone());
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() && !is_ignored(root, &entry.path()) {
                files.push(entry.path());
            }
        }
    }
    Ok(files)
}

fn run(
    root: PathBuf,
    mut watcher: RecommendedWatcher,
    mut watched: HashSet<PathBuf>,
    raw_rx: mpsc::Receiver<notify::Result<notify::Event>>,
    tx: Sender<Detected>,
    stop: Arc<AtomicBool>,
) {
    let mut pending: HashMap<PathBuf, Pending> = HashMap::new();
    // Archivos de los que se avisó que existen (y no se borraron después).
    let mut known: HashSet<PathBuf> = HashSet::new();
    let note = |pending: &mut HashMap<PathBuf, Pending>,
                known: &HashSet<PathBuf>,
                path: PathBuf,
                kind: ChangeKind| {
        let now = Instant::now();
        match pending.get_mut(&path) {
            Some(p) => match merge_known(p.kind, kind, known.contains(&path)) {
                Some(k) => {
                    p.kind = k;
                    p.last = now;
                }
                None => {
                    pending.remove(&path);
                }
            },
            None => {
                pending.insert(
                    path,
                    Pending {
                        kind,
                        first: now,
                        last: now,
                    },
                );
            }
        }
    };

    while !stop.load(Ordering::Relaxed) {
        match raw_rx.recv_timeout(TICK) {
            Ok(Ok(ev)) => {
                for (path, kind) in classify(&ev) {
                    if is_ignored(&root, &path) {
                        continue;
                    }
                    match kind {
                        ChangeKind::Created => {
                            let is_dir = std::fs::symlink_metadata(&path)
                                .map(|m| m.is_dir())
                                .unwrap_or(false);
                            if is_dir {
                                // Carpeta nueva: vigilarla y recoger lo que ya
                                // contenga (pudo escribirse antes del watch).
                                match add_tree(&mut watcher, &root, &path, &mut watched, false) {
                                    Ok(files) => {
                                        for f in files {
                                            note(&mut pending, &known, f, ChangeKind::Created);
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!(error = %e, "carpeta nueva sin vigilar");
                                    }
                                }
                                continue;
                            }
                        }
                        ChangeKind::Removed if watched.contains(&path) => {
                            let gone: Vec<_> = watched
                                .iter()
                                .filter(|p| p.starts_with(&path))
                                .cloned()
                                .collect();
                            for g in gone {
                                let _ = watcher.unwatch(&g);
                                watched.remove(&g);
                            }
                            // Una carpeta borrada no se emite como archivo.
                            continue;
                        }
                        _ => {}
                    }
                    note(&mut pending, &known, path, kind);
                }
            }
            Ok(Err(e)) => tracing::warn!(error = %e, "error del watcher"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        let due: Vec<PathBuf> = pending
            .iter()
            .filter(|(_, p)| {
                now.duration_since(p.last) >= DEBOUNCE || now.duration_since(p.first) >= MAX_WAIT
            })
            .map(|(k, _)| k.clone())
            .collect();
        for path in due {
            let Some(p) = pending.remove(&path) else {
                continue;
            };
            let Some(kind) = reconcile(&path, p.kind) else {
                continue;
            };
            let kind = settle(&mut known, &path, kind);
            let mut msg = Detected { path, kind };
            loop {
                match tx.try_send(msg) {
                    Ok(()) => break,
                    Err(TrySendError::Closed(_)) => return,
                    Err(TrySendError::Full(m)) => {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        msg = m;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    }
}

/// Ajusta el tipo al estado real del disco; `None` si no hay nada que emitir
/// (carpetas).
fn reconcile(path: &Path, kind: ChangeKind) -> Option<ChangeKind> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => None,
        Ok(_) if kind == ChangeKind::Removed => Some(ChangeKind::Modified),
        Ok(_) => Some(kind),
        Err(_) => Some(ChangeKind::Removed),
    }
}

/// Traduce un evento de `notify` a pares (ruta, tipo); ignora los de acceso y
/// de metadatos.
fn classify(ev: &notify::Event) -> Vec<(PathBuf, ChangeKind)> {
    let one = |k: ChangeKind| ev.paths.iter().map(|p| (p.clone(), k)).collect();
    match ev.kind {
        EventKind::Create(_) => one(ChangeKind::Created),
        EventKind::Remove(_) => one(ChangeKind::Removed),
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => one(ChangeKind::Removed),
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => one(ChangeKind::Created),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            let mut out = Vec::new();
            if let Some(from) = ev.paths.first() {
                out.push((from.clone(), ChangeKind::Removed));
            }
            if let Some(to) = ev.paths.get(1) {
                out.push((to.clone(), ChangeKind::Created));
            }
            out
        }
        EventKind::Modify(ModifyKind::Metadata(_)) | EventKind::Access(_) => Vec::new(),
        EventKind::Modify(_) | EventKind::Any | EventKind::Other => one(ChangeKind::Modified),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testutil::TempDir;
    use tokio::sync::mpsc::{Receiver, channel};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(5);

    async fn next(rx: &mut Receiver<Detected>) -> Detected {
        timeout(WAIT, rx.recv())
            .await
            .expect("sin evento a tiempo")
            .expect("canal cerrado")
    }

    /// Lee eventos hasta que llegue uno para `path` (otros, p. ej. el del
    /// archivo creado antes, se descartan) y lo devuelve.
    async fn next_for(rx: &mut Receiver<Detected>, path: &Path) -> Detected {
        loop {
            let d = next(rx).await;
            if d.path == path {
                return d;
            }
        }
    }

    #[test]
    fn ignore_rules() {
        let root = Path::new("/p");
        for ign in [
            "/p/.git/HEAD",
            "/p/.wari/checkpoints/x",
            "/p/target/debug/a",
            "/p/a/node_modules/b.js",
            "/p/src/.wari-tmp-1-2",
        ] {
            assert!(is_ignored(root, Path::new(ign)), "{ign}");
        }
        for ok in [
            "/p/src/main.rs",
            "/p/.gitignore",
            "/p/targets/a",
            "/p/.warirc",
        ] {
            assert!(!is_ignored(root, Path::new(ok)), "{ok}");
        }
        // Una raíz que vive bajo un `target` no se ignora entera.
        assert!(!is_ignored(
            Path::new("/x/target/p"),
            Path::new("/x/target/p/a.rs")
        ));
    }

    #[test]
    fn merge_rules() {
        use ChangeKind::*;
        assert_eq!(merge(Created, Modified), Some(Created));
        assert_eq!(merge(Created, Removed), None);
        assert_eq!(merge(Removed, Created), Some(Modified));
        assert_eq!(merge(Modified, Removed), Some(Removed));
        assert_eq!(merge(Modified, Modified), Some(Modified));
    }

    /// Lo que FSEvents (macOS) manda para un archivo recién creado: «creado»
    /// sigue en sus eventos siguientes.
    #[test]
    fn un_archivo_ya_avisado_no_vuelve_a_ser_creado_ni_temporal() {
        use ChangeKind::*;
        let f = Path::new("/p/a.txt");
        let mut known = HashSet::new();
        assert_eq!(settle(&mut known, f, Created), Created);
        // La ráfaga siguiente trae creado y modificado: es una modificación.
        let burst = merge_known(Created, Modified, known.contains(f)).unwrap();
        assert_eq!(settle(&mut known, f, burst), Modified);
        // El borrado trae creado y borrado: no es un temporal, es un borrado.
        assert_eq!(merge_known(Created, Removed, true), Some(Removed));
        assert_eq!(settle(&mut known, f, Removed), Removed);
        assert!(!known.contains(f));
        // Uno que nunca se avisó y aparece y desaparece sí es un temporal.
        assert_eq!(merge_known(Created, Removed, false), None);
        // Tras borrarse, volver a crearlo es crearlo.
        assert_eq!(settle(&mut known, f, Created), Created);
    }

    #[tokio::test]
    async fn detects_real_file_write_and_modification() {
        let t = TempDir::new("w1");
        let (tx, mut rx) = channel(64);
        let _w = Watcher::start(t.path(), tx).unwrap();

        let f = t.path().join("a.txt");
        std::fs::write(&f, "uno").unwrap();
        let d = next_for(&mut rx, &f).await;
        assert!(matches!(d.kind, ChangeKind::Created | ChangeKind::Modified));

        // Una ráfaga de escrituras llega como un solo cambio.
        for i in 0..5 {
            std::fs::write(&f, format!("v{i}")).unwrap();
        }
        let d = next_for(&mut rx, &f).await;
        assert_eq!(d.kind, ChangeKind::Modified);
        assert!(
            timeout(Duration::from_millis(400), rx.recv())
                .await
                .is_err()
        );

        std::fs::remove_file(&f).unwrap();
        let d = next_for(&mut rx, &f).await;
        assert_eq!(d.kind, ChangeKind::Removed);
    }

    #[tokio::test]
    async fn ignores_git_wari_target_node_modules_and_temp_files() {
        let t = TempDir::new("w2");
        for d in [".git", ".wari", "target", "node_modules"] {
            std::fs::create_dir(t.path().join(d)).unwrap();
        }
        let (tx, mut rx) = channel(64);
        let _w = Watcher::start(t.path(), tx).unwrap();

        for ign in [
            ".git/x",
            ".wari/x",
            "target/x",
            "node_modules/x",
            ".wari-tmp-1-1",
        ] {
            std::fs::write(t.path().join(ign), "x").unwrap();
        }
        let visible = t.path().join("visible.txt");
        std::fs::write(&visible, "v").unwrap();
        let d = next(&mut rx).await;
        assert_eq!(d.path, visible);
        assert!(
            timeout(Duration::from_millis(400), rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn watches_directories_created_later() {
        let t = TempDir::new("w3");
        let (tx, mut rx) = channel(64);
        let _w = Watcher::start(t.path(), tx).unwrap();

        std::fs::create_dir_all(t.path().join("nuevo/sub")).unwrap();
        let f = t.path().join("nuevo/sub/b.txt");
        std::fs::write(&f, "b").unwrap();
        assert_eq!(next_for(&mut rx, &f).await.path, f);
        // Y los cambios posteriores en esa carpeta también llegan.
        std::fs::write(&f, "bb").unwrap();
        assert_eq!(next_for(&mut rx, &f).await.path, f);
    }

    #[tokio::test]
    async fn drop_stops_the_watcher_and_closes_the_channel() {
        let t = TempDir::new("w4");
        let (tx, mut rx) = channel(8);
        let w = Watcher::start(t.path(), tx).unwrap();
        drop(w);
        std::fs::write(t.path().join("a.txt"), "x").unwrap();
        // El hilo terminó: soltó su `tx`, así que el canal se cierra sin eventos.
        let r = timeout(WAIT, rx.recv())
            .await
            .expect("el canal debía cerrarse");
        assert_eq!(r, None);
    }

    #[test]
    fn rejects_missing_or_non_directory_root() {
        let t = TempDir::new("w5");
        let (tx, _rx) = channel(1);
        assert!(matches!(
            Watcher::start(t.path().join("no-existe"), tx.clone()),
            Err(WatchError::Root { .. })
        ));
        let f = t.path().join("f");
        std::fs::write(&f, "x").unwrap();
        assert!(matches!(
            Watcher::start(&f, tx),
            Err(WatchError::NotADir(_))
        ));
    }
}
