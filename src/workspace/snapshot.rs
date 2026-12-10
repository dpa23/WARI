//! Instantáneas del árbol de trabajo con git, para conocer el contenido previo
//! de un archivo aunque el agente lo escriba por su cuenta (sin pasar por
//! `fs/write_text_file`, o antes de llamarlo).
//!
//! Al empezar cada turno se guarda el árbol de trabajo (seguidos y no
//! ignorados) como un objeto árbol de git, con un índice temporal propio
//! (`.wari/git-index-<pid>-<n>`, sembrado con una copia del del usuario y
//! borrado al terminar): el índice, las ramas y el stash del usuario no
//! cambian, y dos WARI sobre el mismo repositorio no se pisan. Los objetos
//! quedan sueltos en el repositorio y `git gc` los poda con el tiempo. Fuera
//! de un repositorio no hay instantáneas.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Tope para tomar una instantánea: un repositorio enorme no debe colgar un
/// turno.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Tope para leer de una instantánea. Corre dentro del supervisor: un filtro
/// lento (LFS sin red) no debe congelarlo; al vencer se usa el disco.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Contenido de una ruta en una instantánea.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prev {
    /// Archivo regular.
    File { bytes: Vec<u8>, executable: bool },
    /// No existía (ni estaba ignorado: git lo habría guardado).
    Absent,
}

/// Instantáneas de un proyecto dentro de un repositorio git.
#[derive(Debug)]
pub struct Snapshots {
    root: PathBuf,
    /// Raíz del proyecto relativa a la del repositorio (`""` o `sub/dir/`).
    prefix: String,
    /// Índice del usuario, para sembrar el propio (caché de stat).
    user_index: Option<PathBuf>,
    /// Numera los índices temporales.
    seq: AtomicU64,
    /// Serializa `take` (no hace falta para la corrección: ahorra CPU).
    lock: Mutex<()>,
}

impl Snapshots {
    /// `None` si `root` no está en un repositorio git o no hay git.
    pub fn open(root: &Path) -> Option<Snapshots> {
        let out = git(
            root,
            &["rev-parse", "--is-inside-work-tree", "--show-prefix"],
            None,
            GIT_TIMEOUT,
        )
        .ok()?;
        let text = String::from_utf8(out).ok()?;
        let mut lines = text.lines();
        if lines.next()? != "true" {
            return None;
        }
        let prefix = lines.next().unwrap_or("").to_string();
        let user_index = git(
            root,
            &["rev-parse", "--git-path", "index"],
            None,
            GIT_TIMEOUT,
        )
        .ok()
        .and_then(|o| String::from_utf8(o).ok())
        .map(|p| root.join(p.trim()));
        Some(Snapshots {
            root: root.to_path_buf(),
            prefix,
            user_index,
            seq: AtomicU64::new(0),
            lock: Mutex::new(()),
        })
    }

    /// Guarda el estado actual del proyecto y devuelve el id del árbol.
    pub fn take(&self) -> io::Result<String> {
        self.take_marked(|| ()).1
    }

    /// Como [`take`](Self::take); `mark` corre justo antes de que git lea el
    /// disco (tras esperar a otra toma en curso) y su valor vuelve con el
    /// árbol: lo anterior a `mark` está en la instantánea.
    pub fn take_marked<T>(&self, mark: impl FnOnce() -> T) -> (T, io::Result<String>) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let wari = match prepare_wari(&self.root) {
            Ok(w) => w,
            Err(e) => return (mark(), Err(e)),
        };
        let index = wari.join(format!(
            "git-index-{}-{}",
            std::process::id(),
            self.seq.fetch_add(1, Ordering::Relaxed)
        ));
        // Sembrar con el índice del usuario: los archivos sin cambios no se
        // vuelven a leer.
        let seeded = self
            .user_index
            .as_ref()
            .is_some_and(|u| seed_index(u, &index));
        let marked = mark();
        let mut tree = self.write_tree(&index);
        if seeded
            && tree
                .as_ref()
                .is_err_and(|e| e.kind() != io::ErrorKind::TimedOut)
        {
            // La semilla solo acelera: con conflictos sin resolver fuera del
            // proyecto (o dañada) se repite desde un índice vacío. Tras un
            // tope vencido no: duplicaría la espera.
            remove_index(&index);
            tree = self.write_tree(&index);
        }
        remove_index(&index);
        (marked, tree)
    }

    fn write_tree(&self, index: &Path) -> io::Result<String> {
        let index = Some(index);
        git(
            &self.root,
            &["add", "-A", "--ignore-errors", "--", ".", ":(exclude).wari"],
            index,
            GIT_TIMEOUT,
        )?;
        let out = git(&self.root, &["write-tree"], index, GIT_TIMEOUT)?;
        let tree = String::from_utf8_lossy(&out).trim().to_string();
        if tree.is_empty() || !tree.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other(format!("git write-tree: {tree:?}")));
        }
        Ok(tree)
    }

    /// Contenido de `rel` (relativa a la raíz del proyecto, con `/`) en el
    /// árbol `tree`. `None` si la instantánea no sirve para esa ruta: está
    /// ignorada, es un enlace o un submódulo; quien llama recurre al disco.
    pub fn read(&self, tree: &str, rel: &str) -> io::Result<Option<Prev>> {
        let full = format!("{}{rel}", self.prefix);
        let out = git_literal(
            &self.root,
            &["ls-tree", "-z", "--full-tree", tree, "--", &full],
            READ_TIMEOUT,
        )?;
        let entry = String::from_utf8_lossy(&out);
        let Some(meta) = entry.split('\t').next().filter(|m| !m.is_empty()) else {
            // No está en el árbol: no existía, salvo que git lo ignore.
            return Ok(if self.ignored(rel)? {
                None
            } else {
                Some(Prev::Absent)
            });
        };
        let mode = meta.split(' ').next().unwrap_or("");
        let executable = match mode {
            "100644" => false,
            "100755" => true,
            _ => return Ok(None),
        };
        // `--filters`: el contenido como quedaría en el árbol de trabajo
        // (fin de línea, LFS, …), el inverso de lo que hizo `git add`.
        let bytes = git(
            &self.root,
            &["cat-file", "--filters", &format!("{tree}:{full}")],
            None,
            READ_TIMEOUT,
        )?;
        Ok(Some(Prev::File { bytes, executable }))
    }

    /// ¿Ignora git esta ruta (por patrones, esté o no seguida)?
    fn ignored(&self, rel: &str) -> io::Result<bool> {
        // `git check-ignore` rechaza `--literal-pathspecs` (código 128); con
        // `./` delante, un nombre como `:b.txt` no se lee como magia de
        // pathspec (sería `b.txt`).
        match git_status(
            &self.root,
            &[
                "check-ignore",
                "-q",
                "--no-index",
                "--",
                &format!("./{rel}"),
            ],
            READ_TIMEOUT,
        )? {
            0 => Ok(true),
            1 => Ok(false),
            c => Err(io::Error::other(format!("git check-ignore: código {c}"))),
        }
    }
}

/// Asegura `<root>/.wari` como carpeta real (sin seguir un enlace simbólico) y
/// escribe `.wari/.gitignore` de forma segura.
fn prepare_wari(root: &Path) -> io::Result<PathBuf> {
    let canon = root.canonicalize()?;
    let wari = canon.join(".wari");
    match std::fs::symlink_metadata(&wari) {
        Ok(md) if md.file_type().is_symlink() || !md.is_dir() => {
            return Err(io::Error::other(".wari no es una carpeta válida"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => match std::fs::create_dir(&wari) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let md = std::fs::symlink_metadata(&wari)?;
                if md.file_type().is_symlink() || !md.is_dir() {
                    return Err(io::Error::other(".wari no es una carpeta válida"));
                }
            }
            Err(e) => return Err(e),
        },
        Err(e) => return Err(e),
    }
    ignore_own_files(&wari);
    Ok(wari)
}

/// Copia el índice del usuario a `dst` solo si el origen es un archivo regular
/// y `dst` no existe aún (sin seguir enlaces simbólicos en ninguno de los dos).
fn seed_index(src: &Path, dst: &Path) -> bool {
    let Ok(Some((mut r, _))) = super::open_regular(src) else {
        return false;
    };
    let Ok(mut w) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
    else {
        return false;
    };
    io::copy(&mut r, &mut w).is_ok()
}

/// Borra un índice temporal y su cerrojo (git lo deja si muere a medias).
fn remove_index(index: &Path) {
    let _ = std::fs::remove_file(index);
    let mut lock = index.as_os_str().to_owned();
    lock.push(".lock");
    let _ = std::fs::remove_file(PathBuf::from(lock));
}

/// `.wari/.gitignore` para que git no vea checkpoints ni el índice propio
/// (la configuración de `.wari/` sí puede versionarse). `create_new` no sigue
/// un enlace simbólico existente ni roto.
fn ignore_own_files(wari: &Path) {
    use std::io::Write;
    let path = wari.join(".gitignore");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        let _ = f.write_all(b"checkpoints/\ngit-index*\n");
    }
}

fn command(root: &Path, args: &[&str], index: Option<&Path>, literal: bool) -> Command {
    let mut cmd = Command::new("git");
    if literal {
        cmd.arg("--literal-pathspecs");
    }
    cmd.arg("-C")
        .arg(root)
        .args(args)
        // Que nada del entorno de quien lanzó WARI redirija a otro repositorio.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        // Ni que cambie cómo se leen las rutas: con cualquiera de estas,
        // `check-ignore` (y `ls-tree` con glob o icase) sale con 128.
        .env_remove("GIT_LITERAL_PATHSPECS")
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(i) = index {
        cmd.env("GIT_INDEX_FILE", i);
    }
    // Su propio grupo: al vencer el tope se matan también sus filtros
    // (smudge, LFS), no solo git.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd
}

/// Ejecuta git y devuelve su salida estándar (error si no sale con 0).
fn git(root: &Path, args: &[&str], index: Option<&Path>, limit: Duration) -> io::Result<Vec<u8>> {
    git_inner(root, args, index, false, limit)
}

/// Como [`git`], pero tratando las rutas literalmente (sin globs ni `:(...)`).
fn git_literal(root: &Path, args: &[&str], limit: Duration) -> io::Result<Vec<u8>> {
    git_inner(root, args, None, true, limit)
}

fn git_inner(
    root: &Path,
    args: &[&str],
    index: Option<&Path>,
    literal: bool,
    limit: Duration,
) -> io::Result<Vec<u8>> {
    let (code, out, err) = run(command(root, args, index, literal), limit)?;
    if code == 0 {
        Ok(out)
    } else {
        Err(io::Error::other(format!(
            "git {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&err).trim()
        )))
    }
}

/// Ejecuta git y devuelve solo su código de salida.
fn git_status(root: &Path, args: &[&str], limit: Duration) -> io::Result<i32> {
    Ok(run(command(root, args, None, false), limit)?.0)
}

/// Lanza la orden, lee sus salidas y la mata (con su grupo) si pasa de `limit`.
/// También vence si, salida git, otro proceso (un filtro que heredó sus
/// tuberías) las mantiene abiertas: los hilos lectores quedan sueltos.
fn run(mut cmd: Command, limit: Duration) -> io::Result<(i32, Vec<u8>, Vec<u8>)> {
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");
    let out = reader(stdout);
    let err = reader(stderr);
    let deadline = Instant::now() + limit;
    let timed_out = || io::Error::new(io::ErrorKind::TimedOut, "git tardó demasiado");
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= deadline {
            // git sigue vivo: su grupo existe y es el suyo.
            #[cfg(unix)]
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            let _ = child.kill();
            let _ = child.wait();
            return Err(timed_out());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // Tras recolectar a git no se señala a su grupo: el PGID pudo reutilizarse.
    // Un margen mínimo: git pudo salir justo al vencer.
    let left = || {
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(200))
    };
    let out = out.recv_timeout(left()).map_err(|_| timed_out())?;
    let err = err.recv_timeout(left()).map_err(|_| timed_out())?;
    Ok((status.code().unwrap_or(-1), out, err))
}

/// Lee `r` entero en un hilo; el resultado llega por el canal.
fn reader(mut r: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = r.read_to_end(&mut v);
        let _ = tx.send(v);
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testutil::TempDir;

    fn has_git() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    fn repo(tag: &str) -> TempDir {
        let t = TempDir::new(tag);
        git(t.path(), &["init", "-q"], None, GIT_TIMEOUT).unwrap();
        t
    }

    #[test]
    fn fuera_de_un_repositorio_no_hay_instantaneas() {
        if !has_git() {
            return;
        }
        let t = TempDir::new("snap-nogit");
        assert!(Snapshots::open(t.path()).is_none());
    }

    #[test]
    fn guarda_el_contenido_previo_sin_tocar_el_indice_del_usuario() {
        if !has_git() {
            return;
        }
        let t = repo("snap-basic");
        let root = t.path();
        std::fs::write(root.join("a.txt"), "antes").unwrap();
        std::fs::write(root.join(".gitignore"), "ignorado.txt\n").unwrap();
        std::fs::write(root.join("ignorado.txt"), "x").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/b.rs"), "fn b() {}").unwrap();
        let s = Snapshots::open(root).unwrap();
        let tree = s.take().unwrap();
        // Después el agente escribe y crea.
        std::fs::write(root.join("a.txt"), "después").unwrap();
        std::fs::write(root.join("nuevo.txt"), "n").unwrap();
        assert_eq!(
            s.read(&tree, "a.txt").unwrap(),
            Some(Prev::File {
                bytes: b"antes".to_vec(),
                executable: false
            })
        );
        assert!(matches!(
            s.read(&tree, "src/b.rs").unwrap(),
            Some(Prev::File { .. })
        ));
        assert_eq!(s.read(&tree, "nuevo.txt").unwrap(), Some(Prev::Absent));
        // Ignorado: la instantánea no sabe; se usa el disco.
        assert_eq!(s.read(&tree, "ignorado.txt").unwrap(), None);
        // El índice del usuario no cambió: nada quedó preparado.
        let staged = git(
            root,
            &["diff", "--cached", "--name-only"],
            None,
            GIT_TIMEOUT,
        )
        .unwrap();
        assert!(staged.is_empty(), "{}", String::from_utf8_lossy(&staged));
        // Y git del usuario no ve los archivos de WARI.
        let status = git(root, &["status", "--porcelain"], None, GIT_TIMEOUT).unwrap();
        let status = String::from_utf8_lossy(&status);
        assert!(!status.contains("git-index"), "{status}");
    }

    #[test]
    fn un_proyecto_en_una_subcarpeta_del_repositorio() {
        if !has_git() {
            return;
        }
        let t = repo("snap-sub");
        let root = t.path().join("app");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("m.txt"), "uno").unwrap();
        std::fs::write(t.path().join("fuera.txt"), "otro").unwrap();
        let s = Snapshots::open(&root).unwrap();
        assert_eq!(s.prefix, "app/");
        let tree = s.take().unwrap();
        std::fs::write(root.join("m.txt"), "dos").unwrap();
        assert_eq!(
            s.read(&tree, "m.txt").unwrap(),
            Some(Prev::File {
                bytes: b"uno".to_vec(),
                executable: false
            })
        );
    }

    /// git con identidad fija y sin firmas ni hooks del usuario.
    fn g(root: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
        let mut all = vec![
            "-c",
            "user.name=wari",
            "-c",
            "user.email=wari@localhost",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ];
        all.extend_from_slice(args);
        git(root, &all, None, GIT_TIMEOUT)
    }

    fn own_indexes(root: &Path) -> Vec<String> {
        std::fs::read_dir(root.join(".wari"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("git-index"))
            .collect()
    }

    #[test]
    fn no_deja_indices_propios() {
        if !has_git() {
            return;
        }
        let t = repo("snap-clean");
        std::fs::write(t.path().join("a.txt"), "x").unwrap();
        let s = Snapshots::open(t.path()).unwrap();
        s.take().unwrap();
        s.take().unwrap();
        assert!(
            own_indexes(t.path()).is_empty(),
            "{:?}",
            own_indexes(t.path())
        );
    }

    #[test]
    fn un_conflicto_sin_resolver_fuera_del_proyecto_no_impide_la_instantanea() {
        if !has_git() {
            return;
        }
        let t = repo("snap-merge");
        let r = t.path();
        std::fs::write(r.join("fuera.txt"), "base").unwrap();
        std::fs::create_dir_all(r.join("app")).unwrap();
        std::fs::write(r.join("app/m.txt"), "uno").unwrap();
        g(r, &["add", "-A"]).unwrap();
        g(r, &["commit", "-qm", "base"]).unwrap();
        g(r, &["checkout", "-qb", "otra"]).unwrap();
        std::fs::write(r.join("fuera.txt"), "otra").unwrap();
        g(r, &["commit", "-qam", "otra"]).unwrap();
        g(r, &["checkout", "-q", "-"]).unwrap();
        std::fs::write(r.join("fuera.txt"), "principal").unwrap();
        g(r, &["commit", "-qam", "principal"]).unwrap();
        assert!(g(r, &["merge", "-q", "otra"]).is_err(), "debía chocar");
        let s = Snapshots::open(&r.join("app")).unwrap();
        let tree = s.take().unwrap();
        assert_eq!(
            s.read(&tree, "m.txt").unwrap(),
            Some(Prev::File {
                bytes: b"uno".to_vec(),
                executable: false
            })
        );
        assert!(own_indexes(&r.join("app")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn un_nieto_que_retiene_la_salida_no_cuelga() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 1 & echo hola"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let t0 = Instant::now();
        let r = run(cmd, Duration::from_millis(300));
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn enlaces_y_ejecutables() {
        use std::os::unix::fs::PermissionsExt;
        if !has_git() {
            return;
        }
        let t = repo("snap-modes");
        let root = t.path();
        std::fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(root.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("run.sh", root.join("enlace")).unwrap();
        let s = Snapshots::open(root).unwrap();
        let tree = s.take().unwrap();
        assert!(matches!(
            s.read(&tree, "run.sh").unwrap(),
            Some(Prev::File {
                executable: true,
                ..
            })
        ));
        assert_eq!(s.read(&tree, "enlace").unwrap(), None);
    }

    #[test]
    #[cfg(unix)] // `:` no vale en un nombre de archivo de Windows
    fn rutas_con_dos_puntos_o_comodines_se_leen_literalmente() {
        if !has_git() {
            return;
        }
        let t = repo("snap-glob");
        let root = t.path();
        std::fs::write(root.join("a[0].txt"), "cero").unwrap();
        std::fs::write(root.join("a0.txt"), "otro").unwrap();
        // Sin `--literal-pathspecs`, `ls-tree` busca `:a.txt` como `a.txt`
        // (magia de pathspec): no lo encuentra, `:a.txt` contaría como
        // ausente y revertir lo borraría.
        std::fs::write(root.join(":a.txt"), "dos puntos").unwrap();
        // Y `check-ignore` tomaría `:b.txt` por `b.txt`, que está ignorado.
        std::fs::write(root.join(".gitignore"), "/b.txt\n").unwrap();
        let s = Snapshots::open(root).unwrap();
        let tree = s.take().unwrap();
        std::fs::write(root.join("a[0].txt"), "cambiado").unwrap();
        let file = |b: &[u8]| {
            Some(Prev::File {
                bytes: b.to_vec(),
                executable: false,
            })
        };
        assert_eq!(s.read(&tree, "a[0].txt").unwrap(), file(b"cero"));
        assert_eq!(s.read(&tree, ":a.txt").unwrap(), file(b"dos puntos"));
        assert_eq!(s.read(&tree, "nuevo[1].txt").unwrap(), Some(Prev::Absent));
        assert_eq!(s.read(&tree, ":b.txt").unwrap(), Some(Prev::Absent));
    }

    /// Fijarlas en el entorno de las pruebas afectaría a las demás, que
    /// corren en paralelo: se comprueba que la orden las quita.
    #[test]
    fn git_no_hereda_variables_que_cambian_las_rutas() {
        let cmd = command(Path::new("."), &["status"], None, false);
        let removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for v in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            assert!(removed.iter().any(|r| r == v), "{v}: {removed:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn enlaces_en_wari_no_escriben_fuera_del_proyecto() {
        use std::os::unix::fs::symlink;
        if !has_git() {
            return;
        }
        let t = repo("snap-wari-link");
        let out = TempDir::new("snap-wari-link-out");
        std::fs::write(t.path().join("a.txt"), "uno").unwrap();
        symlink(out.path(), t.path().join(".wari")).unwrap();
        let s = Snapshots::open(t.path()).unwrap();
        assert!(s.take().is_err(), "debía rechazar .wari como enlace");
        assert!(
            std::fs::read_dir(out.path()).unwrap().next().is_none(),
            "escribió fuera del proyecto"
        );

        // Y un enlace roto en `.wari/.gitignore` no crea el archivo destino.
        std::fs::remove_file(t.path().join(".wari")).unwrap();
        std::fs::create_dir(t.path().join(".wari")).unwrap();
        let target = out.path().join("creado-por-gitignore");
        symlink(&target, t.path().join(".wari/.gitignore")).unwrap();
        s.take().unwrap();
        assert!(
            !target.exists(),
            "siguió el enlace roto de .wari/.gitignore"
        );
    }
}
