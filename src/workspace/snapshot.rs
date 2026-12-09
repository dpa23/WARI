//! Instantáneas del árbol de trabajo con git, para conocer el contenido previo
//! de un archivo aunque el agente lo escriba por su cuenta (sin pasar por
//! `fs/write_text_file`, o antes de llamarlo).
//!
//! Al empezar cada turno se guarda el árbol de trabajo (seguidos y no
//! ignorados) como un objeto árbol de git, con un índice propio
//! (`.wari/git-index`): el índice, las ramas y el stash del usuario no
//! cambian. Los objetos quedan sueltos en el repositorio y `git gc` los poda
//! con el tiempo. Fuera de un repositorio no hay instantáneas.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Tope para cualquier orden de git: un repositorio enorme no debe colgar un
/// turno.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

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
    index: PathBuf,
    /// Índice del usuario, para sembrar el propio (caché de stat).
    user_index: Option<PathBuf>,
    /// Serializa `take`: comparten índice.
    lock: Mutex<()>,
}

impl Snapshots {
    /// `None` si `root` no está en un repositorio git o no hay git.
    pub fn open(root: &Path) -> Option<Snapshots> {
        let out = git(
            root,
            &["rev-parse", "--is-inside-work-tree", "--show-prefix"],
            None,
        )
        .ok()?;
        let text = String::from_utf8(out).ok()?;
        let mut lines = text.lines();
        if lines.next()? != "true" {
            return None;
        }
        let prefix = lines.next().unwrap_or("").to_string();
        let user_index = git(root, &["rev-parse", "--git-path", "index"], None)
            .ok()
            .and_then(|o| String::from_utf8(o).ok())
            .map(|p| root.join(p.trim()));
        Some(Snapshots {
            root: root.to_path_buf(),
            prefix,
            index: root.join(".wari").join("git-index"),
            user_index,
            lock: Mutex::new(()),
        })
    }

    /// Guarda el estado actual del proyecto y devuelve el id del árbol.
    pub fn take(&self) -> io::Result<String> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let wari = self.root.join(".wari");
        std::fs::create_dir_all(&wari)?;
        ignore_own_files(&wari);
        if !self.index.exists()
            && let Some(user) = &self.user_index
        {
            // Sembrar con el índice del usuario: los archivos sin cambios no
            // se vuelven a leer.
            let _ = std::fs::copy(user, &self.index);
        }
        let index = Some(self.index.as_path());
        if let Err(e) = git(
            &self.root,
            &["add", "-A", "--ignore-errors", "--", ".", ":(exclude).wari"],
            index,
        ) {
            // Un índice propio dañado no debe impedir las siguientes.
            let _ = std::fs::remove_file(&self.index);
            return Err(e);
        }
        let out = git(&self.root, &["write-tree"], index)?;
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
        let out = git(
            &self.root,
            &["ls-tree", "-z", "--full-tree", tree, "--", &full],
            None,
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
        )?;
        Ok(Some(Prev::File { bytes, executable }))
    }

    /// ¿Ignora git esta ruta (por patrones, esté o no seguida)?
    fn ignored(&self, rel: &str) -> io::Result<bool> {
        match git_status(&self.root, &["check-ignore", "-q", "--no-index", "--", rel])? {
            0 => Ok(true),
            1 => Ok(false),
            c => Err(io::Error::other(format!("git check-ignore: código {c}"))),
        }
    }
}

/// `.wari/.gitignore` para que git no vea checkpoints ni el índice propio
/// (la configuración de `.wari/` sí puede versionarse).
fn ignore_own_files(wari: &Path) {
    let path = wari.join(".gitignore");
    if !path.exists() {
        let _ = std::fs::write(&path, "checkpoints/\ngit-index*\n");
    }
}

fn command(root: &Path, args: &[&str], index: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(root)
        .args(args)
        // Que nada del entorno de quien lanzó WARI redirija a otro repositorio.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(i) = index {
        cmd.env("GIT_INDEX_FILE", i);
    }
    cmd
}

/// Ejecuta git y devuelve su salida estándar (error si no sale con 0).
fn git(root: &Path, args: &[&str], index: Option<&Path>) -> io::Result<Vec<u8>> {
    let (code, out, err) = run(command(root, args, index))?;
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
fn git_status(root: &Path, args: &[&str]) -> io::Result<i32> {
    Ok(run(command(root, args, None))?.0)
}

/// Lanza la orden, lee sus salidas y la mata si pasa de [`GIT_TIMEOUT`].
fn run(mut cmd: Command) -> io::Result<(i32, Vec<u8>, Vec<u8>)> {
    let mut child = cmd.spawn()?;
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let out = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = stdout.read_to_end(&mut v);
        v
    });
    let err = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = stderr.read_to_end(&mut v);
        v
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "git tardó demasiado",
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    Ok((status.code().unwrap_or(-1), out, err))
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
        git(t.path(), &["init", "-q"], None).unwrap();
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
        let staged = git(root, &["diff", "--cached", "--name-only"], None).unwrap();
        assert!(staged.is_empty(), "{}", String::from_utf8_lossy(&staged));
        // Y git del usuario no ve los archivos de WARI.
        let status = git(root, &["status", "--porcelain"], None).unwrap();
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
}
