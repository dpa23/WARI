//! Checkpoints por (agente, turno) bajo `<raíz>/.wari/checkpoints/<agente>/<turno>/`
//! (o `<raíz>/.wari/checkpoints/<ejecución>/<agente>/<turno>/` con
//! [`CheckpointStore::in_run`], para que dos ejecuciones con los mismos
//! nombres de agente no compartan copias).
//!
//! Antes de que un agente toque un archivo se guarda su contenido previo (o
//! "no existía") **solo la primera vez** por (agente, turno, ruta). Un
//! manifiesto JSON lleva el SHA-256 del contenido previo y el del último
//! contenido escrito (`record_written`); `revert` se niega si el archivo
//! cambió por terceros desde entonces (`Diverged`), salvo `revert_force`.
//!
//! Toda ruta se valida bajo la raíz: se rechaza `..` que escape, rutas
//! absolutas fuera, la carpeta `.wari` y archivos que son symlinks; los
//! ancestros se resuelven con `canonicalize` (de modo que un symlink de
//! carpeta que sale de la raíz tampoco sirve).
//!
//! Layout en disco:
//! ```text
//! .wari/checkpoints/<agente>/<turno>/manifest.json
//! .wari/checkpoints/<agente>/<turno>/blobs/<sha256(ruta relativa)>
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::snapshot::{Prev, Snapshots};

/// De dónde sale el contenido previo de un archivo al guardarlo.
#[derive(Clone, Copy)]
pub enum Base<'a> {
    /// El disco en este momento. Si el agente ya escribió por su cuenta, es
    /// lo que escribió: solo vale si la copia se hace antes de escribir.
    Disk,
    /// La instantánea git del inicio del turno; si no sirve para la ruta
    /// (ignorada, enlace, …), el disco.
    Snapshot(&'a Snapshots, &'a str),
    /// Un contenido ya conocido: lo que dejó otro agente al terminar su
    /// turno, más reciente que la instantánea.
    Prev(&'a Prev),
}

pub type Result<T> = std::result::Result<T, CheckpointError>;

#[derive(Debug, thiserror::Error)]
pub enum CheckpointError {
    #[error("{op} {}: {source}", path.display())]
    Io {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("nombre inválido (solo [A-Za-z0-9._-], sin '.' ni '..'): {0:?}")]
    InvalidName(String),
    #[error("ruta fuera de la raíz del proyecto o reservada: {}", .0.display())]
    OutsideRoot(PathBuf),
    #[error("el archivo es un enlace simbólico: {}", .0.display())]
    Symlink(PathBuf),
    #[error("no es un archivo regular: {}", .0.display())]
    NotAFile(PathBuf),
    #[error("{0} no tiene checkpoint en este turno")]
    NotCheckpointed(String),
    #[error("no hay checkpoint para {agent}/{turn}")]
    NoCheckpoint { agent: String, turn: u32 },
    #[error("archivos cambiados por terceros desde el último escrito: {0:?}")]
    Diverged(Vec<String>),
    #[error("checkpoint corrupto: {0}")]
    Corrupt(String),
    #[error("manifiesto ilegible: {0}")]
    Manifest(#[from] serde_json::Error),
}

fn io_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> CheckpointError {
    let path = path.to_path_buf();
    move |source| CheckpointError::Io { op, path, source }
}

/// Estado de un archivo en un instante: no existe o su SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    Absent,
    Sha256(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob: Option<String>,
    /// Último contenido escrito registrado; `None` si no se registró.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written: Option<FileState>,
}

impl Record {
    fn absent() -> Record {
        Record {
            existed: false,
            mode: None,
            prev_sha256: None,
            blob: None,
            written: None,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Manifest {
    files: BTreeMap<String, Record>,
}

/// Entrada de un checkpoint (ver [`CheckpointStore::list`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointEntry {
    /// Ruta relativa a la raíz, con `/`.
    pub path: String,
    pub existed: bool,
    pub prev_sha256: Option<String>,
    pub written: Option<FileState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevertAction {
    Restored,
    Deleted,
    /// Ya estaba como en el checkpoint.
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertedFile {
    /// Ruta relativa a la raíz, con `/`.
    pub path: String,
    pub action: RevertAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    /// No existía y ahora sí.
    Added,
    Modified,
    /// Existía y ya no.
    Deleted,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: String,
    pub kind: DiffKind,
    /// Bytes del contenido previo (`None` si no existía).
    pub prev_size: Option<u64>,
    /// Bytes actuales (`None` si no existe).
    pub current_size: Option<u64>,
}

struct Resolved {
    abs: PathBuf,
    rel: String,
}

/// Almacén de checkpoints de un proyecto.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    root: PathBuf,
    run: Option<String>,
}

const MANIFEST: &str = "manifest.json";

impl CheckpointStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            run: None,
        }
    }

    /// Separa los checkpoints de esta ejecución en su propia carpeta. `run`
    /// sigue las reglas de los nombres de agente.
    pub fn in_run(mut self, run: &str) -> Result<Self> {
        validate_name(run)?;
        self.run = Some(run.to_string());
        Ok(self)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Copia el contenido previo de `path` (o registra que no existía) la
    /// primera vez por (agente, turno, ruta); las siguientes no hacen nada.
    pub fn save(&self, agent: &str, turn: u32, path: &Path) -> Result<()> {
        self.save_from(agent, turn, path, Base::Disk)
    }

    /// Como [`save`](Self::save), tomando el contenido previo de `base`.
    pub fn save_from(&self, agent: &str, turn: u32, path: &Path, base: Base<'_>) -> Result<()> {
        validate_name(agent)?;
        let r = self.resolve(path, true, true)?;
        let dir = self.turn_dir(agent, turn);
        let mut m = load_manifest(&dir)?.unwrap_or_default();
        if m.files.contains_key(&r.rel) {
            return Ok(());
        }
        let from_tree = match base {
            Base::Snapshot(snaps, tree) => snaps.read(tree, &r.rel).ok().flatten(),
            Base::Prev(p) => Some(p.clone()),
            Base::Disk => None,
        };
        if from_tree.is_some() {
            // Lo que hay ahora en la ruta debe poder compararse y restaurarse.
            match fs::symlink_metadata(&r.abs) {
                Ok(md) if !md.is_file() => return Err(CheckpointError::NotAFile(r.abs)),
                _ => {}
            }
        }
        let rec = match from_tree {
            Some(Prev::Absent) => Record::absent(),
            Some(Prev::File { bytes, executable }) => {
                // El modo actual si el archivo sigue ahí (más exacto que git).
                let mode = fs::symlink_metadata(&r.abs)
                    .ok()
                    .filter(|md| md.is_file())
                    .and_then(|md| mode_of(&md))
                    .or(Some(if executable { 0o755 } else { 0o644 }));
                self.record_bytes(&dir, &r.rel, &bytes, mode)?
            }
            None => match fs::symlink_metadata(&r.abs) {
                Err(e) if is_absent(&e) => Record::absent(),
                Err(e) => return Err(io_err("stat", &r.abs)(e)),
                Ok(md) if !md.is_file() => return Err(CheckpointError::NotAFile(r.abs)),
                Ok(_) => {
                    let Some((mut f, md)) =
                        super::open_regular(&r.abs).map_err(io_err("abrir", &r.abs))?
                    else {
                        return Err(CheckpointError::NotAFile(r.abs));
                    };
                    let mut bytes = Vec::new();
                    f.read_to_end(&mut bytes).map_err(io_err("leer", &r.abs))?;
                    self.record_bytes(&dir, &r.rel, &bytes, mode_of(&md))?
                }
            },
        };
        m.files.insert(r.rel, rec);
        self.ensure_dir(&dir)?;
        store_manifest(&dir, &m)
    }

    /// Guarda la copia de `bytes` y devuelve su registro.
    fn record_bytes(
        &self,
        dir: &Path,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
    ) -> Result<Record> {
        let blob = hex_sha(rel.as_bytes());
        let blobs = dir.join("blobs");
        self.ensure_dir(&blobs)?;
        write_atomic(&blobs.join(&blob), bytes).map_err(io_err("guardar copia", &blobs))?;
        Ok(Record {
            existed: true,
            mode,
            prev_sha256: Some(hex_sha(bytes)),
            blob: Some(blob),
            written: None,
        })
    }

    /// Al terminar el turno: lo que el turno dejó en cada archivo sin
    /// "último escrito" (el agente escribió por su cuenta) pasa a serlo, para
    /// que `revert` detecte los cambios de terceros posteriores.
    pub fn seal(&self, agent: &str, turn: u32) -> Result<()> {
        validate_name(agent)?;
        let dir = self.turn_dir(agent, turn);
        let Some(mut m) = load_manifest(&dir)? else {
            return Ok(());
        };
        // Una entrada que no se puede leer (la ruta es ahora una carpeta) no
        // impide sellar las demás; se informa la primera.
        let mut changed = false;
        let mut first_err = None;
        for (rel, rec) in m.files.iter_mut() {
            if rec.written.is_none() {
                match self
                    .resolve(Path::new(rel), false, false)
                    .and_then(|r| state_of(&r.abs))
                {
                    Ok(state) => {
                        rec.written = Some(state);
                        changed = true;
                    }
                    Err(e) => {
                        first_err.get_or_insert(e);
                    }
                }
            }
        }
        if changed {
            store_manifest(&dir, &m)?;
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Registra el contenido actual de `path` como "último escrito" por el
    /// agente; `revert` lo compara para detectar cambios de terceros. La ruta
    /// debe tener checkpoint (`save`) en ese turno.
    pub fn record_written(&self, agent: &str, turn: u32, path: &Path) -> Result<()> {
        validate_name(agent)?;
        let r = self.resolve(path, true, true)?;
        let dir = self.turn_dir(agent, turn);
        let mut m = load_manifest(&dir)?.unwrap_or_default();
        let rec = m
            .files
            .get_mut(&r.rel)
            .ok_or_else(|| CheckpointError::NotCheckpointed(r.rel.clone()))?;
        rec.written = Some(state_of(&r.abs)?);
        store_manifest(&dir, &m)
    }

    /// Revierte el turno: restaura el contenido previo o borra los archivos
    /// que no existían. Si algún archivo cambió por terceros respecto del
    /// último escrito registrado devuelve `Diverged` sin tocar nada.
    /// Archivos sin `record_written` no se comparan.
    pub fn revert(&self, agent: &str, turn: u32) -> Result<Vec<RevertedFile>> {
        self.revert_inner(agent, turn, false)
    }

    /// Como [`revert`](Self::revert) pero sin comprobar divergencias.
    pub fn revert_force(&self, agent: &str, turn: u32) -> Result<Vec<RevertedFile>> {
        self.revert_inner(agent, turn, true)
    }

    fn revert_inner(&self, agent: &str, turn: u32, force: bool) -> Result<Vec<RevertedFile>> {
        validate_name(agent)?;
        let dir = self.turn_dir(agent, turn);
        let mut m = load_manifest(&dir)?.ok_or_else(|| CheckpointError::NoCheckpoint {
            agent: agent.to_string(),
            turn,
        })?;

        // Fase 1: validar todo y detectar divergencias antes de tocar nada.
        let mut plan = Vec::with_capacity(m.files.len());
        let mut diverged = Vec::new();
        for (rel, rec) in &m.files {
            // Restaurar un archivo pide que su carpeta exista o se pueda
            // crear: si en su lugar hay un archivo, falla aquí, sin tocar nada.
            let r = self.resolve(Path::new(rel), false, rec.existed)?;
            if r.rel != *rel {
                return Err(CheckpointError::Corrupt(format!("ruta no canónica: {rel}")));
            }
            let cur = state_of(&r.abs)?;
            if !force && rec.written.as_ref().is_some_and(|w| *w != cur) {
                diverged.push(rel.clone());
            }
            plan.push((r, cur));
        }
        if !diverged.is_empty() {
            return Err(CheckpointError::Diverged(diverged));
        }

        // Fase 2: aplicar.
        let mut out = Vec::with_capacity(plan.len());
        for (r, cur) in plan {
            let rec = &m.files[&r.rel];
            let action = if rec.existed {
                let prev = rec
                    .prev_sha256
                    .clone()
                    .ok_or_else(|| CheckpointError::Corrupt(format!("{}: falta sha256", r.rel)))?;
                if cur == FileState::Sha256(prev.clone()) {
                    RevertAction::Unchanged
                } else {
                    let bytes = self.read_blob(&dir, rec, &r.rel, &prev)?;
                    if let Some(parent) = r.abs.parent() {
                        fs::create_dir_all(parent).map_err(io_err("crear carpeta", parent))?;
                        // La carpeta pudo no existir: revalida que sigue bajo la raíz.
                        self.resolve(Path::new(&r.rel), false, true)?;
                    }
                    write_atomic_mode(&r.abs, &bytes, rec.mode)
                        .map_err(io_err("restaurar", &r.abs))?;
                    RevertAction::Restored
                }
            } else if cur == FileState::Absent {
                RevertAction::Unchanged
            } else {
                fs::remove_file(&r.abs).map_err(io_err("borrar", &r.abs))?;
                RevertAction::Deleted
            };
            // Tras revertir, lo "último escrito" es el estado actual: repetir
            // el revert es idempotente.
            let now = state_of(&r.abs)?;
            if let Some(rec) = m.files.get_mut(&r.rel) {
                rec.written = Some(now);
            }
            out.push(RevertedFile {
                path: r.rel,
                action,
            });
        }
        store_manifest(&dir, &m)?;
        Ok(out)
    }

    /// Entradas del checkpoint (vacío si no hay), ordenadas por ruta.
    pub fn list(&self, agent: &str, turn: u32) -> Result<Vec<CheckpointEntry>> {
        validate_name(agent)?;
        let m = load_manifest(&self.turn_dir(agent, turn))?.unwrap_or_default();
        Ok(m.files
            .into_iter()
            .map(|(path, r)| CheckpointEntry {
                path,
                existed: r.existed,
                prev_sha256: r.prev_sha256,
                written: r.written,
            })
            .collect())
    }

    /// Turnos con checkpoint de `agent`, ascendentes.
    pub fn turns(&self, agent: &str) -> Result<Vec<u32>> {
        validate_name(agent)?;
        let base = self.agent_dir(agent);
        let rd = match fs::read_dir(&base) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(io_err("listar", &base)(e)),
        };
        let mut turns: Vec<u32> = rd
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        turns.sort_unstable();
        Ok(turns)
    }

    /// Resumen de cambios del turno: cada archivo del checkpoint comparado
    /// con su contenido actual.
    pub fn diff_summary(&self, agent: &str, turn: u32) -> Result<Vec<DiffEntry>> {
        validate_name(agent)?;
        let dir = self.turn_dir(agent, turn);
        let m = load_manifest(&dir)?.unwrap_or_default();
        let mut out = Vec::with_capacity(m.files.len());
        for (rel, rec) in &m.files {
            let r = self.resolve(Path::new(rel), false, false)?;
            let cur = state_of(&r.abs)?;
            let current_size = match cur {
                FileState::Absent => None,
                FileState::Sha256(_) => {
                    Some(fs::metadata(&r.abs).map_err(io_err("stat", &r.abs))?.len())
                }
            };
            let (kind, prev_size) = if rec.existed {
                let prev_size = match &rec.blob {
                    Some(b) => Some(
                        fs::metadata(dir.join("blobs").join(b))
                            .map_err(io_err("stat copia", &dir))?
                            .len(),
                    ),
                    None => return Err(CheckpointError::Corrupt(format!("{rel}: falta copia"))),
                };
                let prev = rec
                    .prev_sha256
                    .as_deref()
                    .map(|s| FileState::Sha256(s.to_string()));
                let kind = match &cur {
                    FileState::Absent => DiffKind::Deleted,
                    c if Some(c) == prev.as_ref() => DiffKind::Unchanged,
                    _ => DiffKind::Modified,
                };
                (kind, prev_size)
            } else if cur == FileState::Absent {
                (DiffKind::Unchanged, None)
            } else {
                (DiffKind::Added, None)
            };
            out.push(DiffEntry {
                path: rel.clone(),
                kind,
                prev_size,
                current_size,
            });
        }
        Ok(out)
    }

    // ---- internos ----

    fn agent_dir(&self, agent: &str) -> PathBuf {
        let base = self.root.join(".wari").join("checkpoints");
        match &self.run {
            Some(run) => base.join(run).join(agent),
            None => base.join(agent),
        }
    }

    fn turn_dir(&self, agent: &str, turn: u32) -> PathBuf {
        self.agent_dir(agent).join(turn.to_string())
    }

    fn canonical_root(&self) -> Result<PathBuf> {
        self.root
            .canonicalize()
            .map_err(io_err("resolver raíz", &self.root))
    }

    /// Crea `dir` (bajo `.wari`) paso a paso sin seguir enlaces simbólicos ni
    /// salir de la raíz: un `.wari` enlazado al exterior no llega a crear
    /// carpetas fuera.
    fn ensure_dir(&self, dir: &Path) -> Result<()> {
        let outside = || CheckpointError::OutsideRoot(dir.to_path_buf());
        let rel = dir.strip_prefix(&self.root).map_err(|_| outside())?;
        let mut cur = self.canonical_root()?;
        for c in rel.components() {
            let Component::Normal(name) = c else {
                return Err(outside());
            };
            cur.push(name);
            match fs::symlink_metadata(&cur) {
                Ok(md) if md.file_type().is_symlink() || !md.is_dir() => return Err(outside()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        let md = fs::symlink_metadata(&cur).map_err(io_err("stat", &cur))?;
                        if md.file_type().is_symlink() || !md.is_dir() {
                            return Err(outside());
                        }
                    }
                    Err(e) => return Err(io_err("crear carpeta", &cur)(e)),
                },
                Err(e) => return Err(io_err("stat", &cur)(e)),
            }
        }
        Ok(())
    }

    fn read_blob(&self, dir: &Path, rec: &Record, rel: &str, expected: &str) -> Result<Vec<u8>> {
        let blob = rec
            .blob
            .as_deref()
            .ok_or_else(|| CheckpointError::Corrupt(format!("{rel}: falta copia")))?;
        if blob != hex_sha(rel.as_bytes()) {
            return Err(CheckpointError::Corrupt(format!("{rel}: copia inesperada")));
        }
        let p = dir.join("blobs").join(blob);
        let bytes = fs::read(&p).map_err(io_err("leer copia", &p))?;
        if hex_sha(&bytes) != expected {
            return Err(CheckpointError::Corrupt(format!(
                "{rel}: la copia no coincide con su SHA-256"
            )));
        }
        Ok(bytes)
    }

    /// Ruta canónica bajo la raíz y su forma relativa (`a/b.rs`), con las
    /// mismas reglas que [`save`](Self::save): dentro de la raíz, fuera de
    /// `.wari/` y sin symlink final. Las rutas relativas son relativas a la raíz.
    pub fn resolve_path(&self, path: &Path) -> Result<(PathBuf, String)> {
        let r = self.resolve(path, true, true)?;
        Ok((r.abs, r.rel))
    }

    /// Valida `path` bajo la raíz. `allow_abs`: acepta rutas absolutas (las
    /// claves del manifiesto son siempre relativas). `require_dir`: el
    /// ancestro existente debe ser una carpeta (para guardar o escribir);
    /// sin él, una ruta bajo un archivo se resuelve igual y su estado es
    /// "no existe" (para sellar, comparar y revertir).
    fn resolve(&self, path: &Path, allow_abs: bool, require_dir: bool) -> Result<Resolved> {
        let root = self.canonical_root()?;
        let outside = || CheckpointError::OutsideRoot(path.to_path_buf());
        if path.is_absolute() && !allow_abs {
            return Err(outside());
        }
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            // Relativa: un `..` que escape de la raíz se rechaza ya, sin disco.
            super::owner::normalize(path).ok_or_else(outside)?;
            root.join(path)
        };
        let name = joined.file_name().ok_or_else(outside)?.to_os_string();
        // Resuelve el ancestro existente más cercano (el archivo puede no existir).
        let mut tail = vec![name];
        let mut cur = joined.parent().ok_or_else(outside)?.to_path_buf();
        let canon_parent = loop {
            match cur.canonicalize() {
                Ok(c) => break c,
                Err(e) if is_absent(&e) => {
                    tail.push(cur.file_name().ok_or_else(outside)?.to_os_string());
                    cur = cur.parent().ok_or_else(outside)?.to_path_buf();
                }
                Err(e) => return Err(io_err("resolver", &cur)(e)),
            }
        };
        if require_dir && !canon_parent.is_dir() {
            // Bajo un archivo no puede haber nada.
            return Err(CheckpointError::NotAFile(canon_parent));
        }
        let mut abs = canon_parent;
        for t in tail.iter().rev() {
            abs.push(t);
        }
        let rel_path = abs
            .strip_prefix(&root)
            .map_err(|_| outside())?
            .to_path_buf();
        let mut parts = Vec::new();
        for c in rel_path.components() {
            match c {
                Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
                _ => return Err(outside()),
            }
        }
        if parts.is_empty() || parts[0] == ".wari" {
            return Err(outside());
        }
        match fs::symlink_metadata(&abs) {
            Ok(md) if md.file_type().is_symlink() => return Err(CheckpointError::Symlink(abs)),
            Err(e) if !is_absent(&e) => return Err(io_err("stat", &abs)(e)),
            _ => {}
        }
        Ok(Resolved {
            abs,
            rel: parts.join("/"),
        })
    }
}

fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(CheckpointError::InvalidName(name.to_string()))
    }
}

fn hex_sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// SHA-256 del archivo en `abs` (sin cargarlo entero) o `Absent`.
fn state_of(abs: &Path) -> Result<FileState> {
    match fs::symlink_metadata(abs) {
        Err(e) if is_absent(&e) => return Ok(FileState::Absent),
        Err(e) => return Err(io_err("stat", abs)(e)),
        Ok(md) if md.file_type().is_symlink() => {
            return Err(CheckpointError::Symlink(abs.to_path_buf()));
        }
        Ok(md) if !md.is_file() => return Err(CheckpointError::NotAFile(abs.to_path_buf())),
        Ok(_) => {}
    }
    let Some((mut f, _)) = super::open_regular(abs).map_err(io_err("abrir", abs))? else {
        return Err(CheckpointError::NotAFile(abs.to_path_buf()));
    };
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(io_err("leer", abs))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(FileState::Sha256(hex::encode(h.finalize())))
}

/// La ruta no existe: no está, o una carpeta de su camino es un archivo.
fn is_absent(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

#[cfg(unix)]
fn mode_of(md: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(md.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_md: &fs::Metadata) -> Option<u32> {
    None
}

fn load_manifest(dir: &Path) -> Result<Option<Manifest>> {
    let p = dir.join(MANIFEST);
    match fs::read(&p) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err("leer manifiesto", &p)(e)),
    }
}

fn store_manifest(dir: &Path, m: &Manifest) -> Result<()> {
    let p = dir.join(MANIFEST);
    let bytes = serde_json::to_vec_pretty(m)?;
    write_atomic(&p, &bytes).map_err(io_err("guardar manifiesto", &p))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Escribe `bytes` en `path` de forma atómica: temporal `.wari-tmp-*` en la
/// misma carpeta, `fsync` y `rename`. Si `path` existe conserva sus permisos.
/// No crea carpetas.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_mode(path, bytes, None)
}

/// Como [`write_atomic`]; `mode` (solo Unix) fija los permisos del resultado
/// en lugar de copiar los del archivo existente.
fn write_atomic_mode(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ruta sin nombre de archivo",
        ));
    }
    let tmp = dir.join(format!(
        ".wari-tmp-{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        match (mode, fs::metadata(path)) {
            #[cfg(unix)]
            (Some(m), _) => {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(m))?;
            }
            (_, Ok(md)) => f.set_permissions(md.permissions())?,
            _ => {}
        }
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    match res {
        Ok(()) => {
            #[cfg(unix)]
            if let Ok(d) = fs::File::open(dir) {
                let _ = d.sync_all();
            }
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testutil::TempDir;

    fn write(root: &Path, rel: &str, body: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        p
    }

    fn read(root: &Path, rel: &str) -> String {
        fs::read_to_string(root.join(rel)).unwrap()
    }

    fn git_repo(t: &TempDir) -> Option<Snapshots> {
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(t.path())
            .status()
            .is_ok_and(|s| s.success());
        if ok { Snapshots::open(t.path()) } else { None }
    }

    #[test]
    fn con_instantanea_el_previo_es_el_del_inicio_del_turno_aunque_el_agente_ya_escribiera() {
        let t = TempDir::new("cp-snap");
        let Some(snaps) = git_repo(&t) else {
            return; // sin git
        };
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "antes");
        let tree = snaps.take().unwrap();
        // El agente escribe por su cuenta y crea otro; WARI se entera después.
        fs::write(&a, "después").unwrap();
        let b = write(t.path(), "b.txt", "nuevo");
        s.save_from("oc", 1, &a, Base::Snapshot(&snaps, &tree))
            .unwrap();
        s.save_from("oc", 1, &b, Base::Snapshot(&snaps, &tree))
            .unwrap();
        s.seal("oc", 1).unwrap();
        let d = s.diff_summary("oc", 1).unwrap();
        assert_eq!(d[0].kind, DiffKind::Modified);
        assert_eq!(d[1].kind, DiffKind::Added);
        let out = s.revert("oc", 1).unwrap();
        assert_eq!(out[0].action, RevertAction::Restored);
        assert_eq!(out[1].action, RevertAction::Deleted);
        assert_eq!(read(t.path(), "a.txt"), "antes");
        assert!(!b.exists());
    }

    #[test]
    fn bajo_un_archivo_no_hay_rutas() {
        let t = TempDir::new("cp-notdir");
        let s = CheckpointStore::new(t.path());
        write(t.path(), "src/main.rs", "fn main() {}");
        let bajo = t.path().join("src/main.rs/foo.rs");
        assert!(matches!(
            s.save("oc", 1, &bajo),
            Err(CheckpointError::NotAFile(_))
        ));
        assert!(matches!(
            s.save_from("oc", 1, &bajo, Base::Prev(&Prev::Absent)),
            Err(CheckpointError::NotAFile(_))
        ));
        assert!(s.list("oc", 1).unwrap().is_empty());
    }

    #[test]
    fn una_carpeta_nueva_no_se_registra_como_archivo_ausente() {
        let t = TempDir::new("cp-newdir");
        let s = CheckpointStore::new(t.path());
        fs::create_dir_all(t.path().join("src/nueva")).unwrap();
        assert!(matches!(
            s.save_from(
                "oc",
                1,
                &t.path().join("src/nueva"),
                Base::Prev(&Prev::Absent)
            ),
            Err(CheckpointError::NotAFile(_))
        ));
    }

    #[test]
    fn sellar_sigue_aunque_una_entrada_ya_no_sea_un_archivo() {
        let t = TempDir::new("cp-seal-dir");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "antes");
        let n = t.path().join("n");
        s.save("oc", 1, &a).unwrap();
        s.save("oc", 1, &n).unwrap();
        fs::write(&a, "del agente").unwrap();
        // El agente crea una carpeta donde se esperaba un archivo.
        fs::create_dir_all(&n).unwrap();
        assert!(matches!(s.seal("oc", 1), Err(CheckpointError::NotAFile(_))));
        // a.txt quedó sellado: un cambio de terceros se detecta.
        let list = s.list("oc", 1).unwrap();
        assert!(
            list.iter()
                .find(|e| e.path == "a.txt")
                .unwrap()
                .written
                .is_some()
        );
        assert!(
            list.iter()
                .find(|e| e.path == "n")
                .unwrap()
                .written
                .is_none()
        );
    }

    #[test]
    fn dos_niveles_bajo_un_archivo_tampoco() {
        let t = TempDir::new("cp-notdir2");
        let s = CheckpointStore::new(t.path());
        write(t.path(), "src/main.rs", "fn main() {}");
        assert!(matches!(
            s.save("oc", 1, &t.path().join("src/main.rs/a/b.rs")),
            Err(CheckpointError::NotAFile(_))
        ));
    }

    #[test]
    fn una_carpeta_cambiada_por_un_archivo_no_bloquea_el_turno() {
        let t = TempDir::new("cp-dir-file");
        let s = CheckpointStore::new(t.path());
        let ok = write(t.path(), "ok.txt", "antes");
        s.save("oc", 1, &ok).unwrap();
        s.save("oc", 1, &t.path().join("dir/f.txt")).unwrap();
        fs::write(&ok, "del agente").unwrap();
        write(t.path(), "dir/f.txt", "nuevo");
        s.seal("oc", 1).unwrap();
        // La carpeta pasa a ser un archivo: dir/f.txt ya no existe.
        fs::remove_dir_all(t.path().join("dir")).unwrap();
        fs::write(t.path().join("dir"), "archivo").unwrap();
        let d = s.diff_summary("oc", 1).unwrap();
        assert_eq!(d.len(), 2);
        // Revertir con --force: dir/f.txt ya está ausente; ok.txt se restaura.
        let out = s.revert_force("oc", 1).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(read(t.path(), "ok.txt"), "antes");
        assert_eq!(read(t.path(), "dir"), "archivo");
    }

    #[test]
    fn restaurar_bajo_un_archivo_falla_sin_tocar_nada() {
        let t = TempDir::new("cp-restore-notdir");
        let s = CheckpointStore::new(t.path());
        let ok = write(t.path(), "ok.txt", "antes");
        let f = write(t.path(), "dir/f.txt", "antes");
        s.save("oc", 1, &ok).unwrap();
        s.save("oc", 1, &f).unwrap();
        fs::write(&ok, "del agente").unwrap();
        fs::write(&f, "del agente").unwrap();
        s.seal("oc", 1).unwrap();
        fs::remove_dir_all(t.path().join("dir")).unwrap();
        fs::write(t.path().join("dir"), "archivo").unwrap();
        assert!(matches!(
            s.revert_force("oc", 1),
            Err(CheckpointError::NotAFile(_))
        ));
        assert_eq!(read(t.path(), "ok.txt"), "del agente");
        assert_eq!(read(t.path(), "dir"), "archivo");
    }

    #[cfg(unix)]
    #[test]
    fn un_enlace_en_wari_no_crea_carpetas_fuera() {
        use std::os::unix::fs::symlink;
        let t = TempDir::new("cp-wari-link");
        let out = TempDir::new("cp-wari-link-out");
        let a = write(t.path(), "a.txt", "antes");
        symlink(out.path(), t.path().join(".wari")).unwrap();
        let s = CheckpointStore::new(t.path());
        assert!(matches!(
            s.save("oc", 1, &a),
            Err(CheckpointError::OutsideRoot(_))
        ));
        assert!(
            !out.path().join("checkpoints").exists(),
            "creó carpetas fuera del proyecto"
        );
    }

    #[cfg(unix)]
    #[test]
    fn una_fifo_no_se_lee() {
        let t = TempDir::new("cp-fifo");
        let s = CheckpointStore::new(t.path());
        let p = t.path().join("tubo");
        let made = std::process::Command::new("mkfifo")
            .arg(&p)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return;
        }
        // Abrirla para leer de forma normal se quedaría esperando a un escritor.
        assert!(matches!(state_of(&p), Err(CheckpointError::NotAFile(_))));
        assert!(matches!(
            s.save("oc", 1, &p),
            Err(CheckpointError::NotAFile(_))
        ));
        assert!(super::super::open_regular(&p).unwrap().is_none());
    }

    #[test]
    fn el_previo_conocido_manda_sobre_el_disco() {
        let t = TempDir::new("cp-prev");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "del agente");
        let prev = Prev::File {
            bytes: b"de otro agente".to_vec(),
            executable: false,
        };
        s.save_from("oc", 1, &a, Base::Prev(&prev)).unwrap();
        s.seal("oc", 1).unwrap();
        s.revert("oc", 1).unwrap();
        assert_eq!(read(t.path(), "a.txt"), "de otro agente");
    }

    #[test]
    fn sellar_detecta_cambios_de_terceros_tras_el_turno() {
        let t = TempDir::new("cp-seal");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "antes");
        s.save("oc", 1, &a).unwrap();
        fs::write(&a, "del agente").unwrap();
        s.seal("oc", 1).unwrap();
        fs::write(&a, "del autor").unwrap();
        assert!(matches!(
            s.revert("oc", 1),
            Err(CheckpointError::Diverged(_))
        ));
        assert_eq!(read(t.path(), "a.txt"), "del autor");
    }

    #[test]
    fn save_then_revert_restores_content_and_deletes_new_files() {
        let t = TempDir::new("cp1");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "src/a.rs", "original");
        let b = t.path().join("src/nuevo.rs");

        s.save("claude", 1, &a).unwrap();
        s.save("claude", 1, &b).unwrap();
        fs::write(&a, "editado").unwrap();
        fs::write(&b, "creado").unwrap();
        s.record_written("claude", 1, &a).unwrap();
        s.record_written("claude", 1, &b).unwrap();

        let out = s.revert("claude", 1).unwrap();
        assert_eq!(
            out,
            vec![
                RevertedFile {
                    path: "src/a.rs".into(),
                    action: RevertAction::Restored
                },
                RevertedFile {
                    path: "src/nuevo.rs".into(),
                    action: RevertAction::Deleted
                },
            ]
        );
        assert_eq!(read(t.path(), "src/a.rs"), "original");
        assert!(!b.exists());

        // Repetir el revert es idempotente.
        let again = s.revert("claude", 1).unwrap();
        assert!(again.iter().all(|r| r.action == RevertAction::Unchanged));
    }

    #[test]
    fn only_first_save_per_turn_counts() {
        let t = TempDir::new("cp2");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "v0");
        s.save("x", 1, &a).unwrap();
        fs::write(&a, "v1").unwrap();
        s.save("x", 1, &a).unwrap(); // no debe sobrescribir la copia
        fs::write(&a, "v2").unwrap();
        s.revert_force("x", 1).unwrap();
        assert_eq!(read(t.path(), "a.txt"), "v0");

        // Otro turno guarda su propia copia.
        fs::write(&a, "v3").unwrap();
        s.save("x", 2, &a).unwrap();
        fs::write(&a, "v4").unwrap();
        s.revert_force("x", 2).unwrap();
        assert_eq!(read(t.path(), "a.txt"), "v3");
        assert_eq!(s.turns("x").unwrap(), vec![1, 2]);
    }

    #[test]
    fn manifest_records_sha256_of_previous_content() {
        let t = TempDir::new("cp3");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "hola");
        s.save("x", 7, &a).unwrap();
        let l = s.list("x", 7).unwrap();
        assert_eq!(l.len(), 1);
        assert!(l[0].existed);
        assert_eq!(l[0].prev_sha256.as_deref(), Some(hex_sha(b"hola").as_str()));
        assert!(
            t.path()
                .join(".wari/checkpoints/x/7/manifest.json")
                .is_file()
        );
        assert!(s.list("x", 99).unwrap().is_empty());
    }

    #[test]
    fn revert_refuses_when_third_party_changed_file() {
        let t = TempDir::new("cp4");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "orig");
        let b = write(t.path(), "b.txt", "orig-b");
        s.save("x", 1, &a).unwrap();
        s.save("x", 1, &b).unwrap();
        fs::write(&a, "agente").unwrap();
        fs::write(&b, "agente-b").unwrap();
        s.record_written("x", 1, &a).unwrap();
        s.record_written("x", 1, &b).unwrap();
        // Un tercero toca solo a.txt.
        fs::write(&a, "tercero").unwrap();

        match s.revert("x", 1) {
            Err(CheckpointError::Diverged(v)) => assert_eq!(v, vec!["a.txt".to_string()]),
            other => panic!("se esperaba Diverged, hubo {other:?}"),
        }
        // Nada se tocó, ni siquiera b.txt.
        assert_eq!(read(t.path(), "a.txt"), "tercero");
        assert_eq!(read(t.path(), "b.txt"), "agente-b");

        s.revert_force("x", 1).unwrap();
        assert_eq!(read(t.path(), "a.txt"), "orig");
        assert_eq!(read(t.path(), "b.txt"), "orig-b");
    }

    #[test]
    fn deleted_by_third_party_counts_as_divergence() {
        let t = TempDir::new("cp5");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "orig");
        s.save("x", 1, &a).unwrap();
        fs::write(&a, "agente").unwrap();
        s.record_written("x", 1, &a).unwrap();
        fs::remove_file(&a).unwrap();
        assert!(matches!(
            s.revert("x", 1),
            Err(CheckpointError::Diverged(_))
        ));
        s.revert_force("x", 1).unwrap();
        assert_eq!(read(t.path(), "a.txt"), "orig");
    }

    #[test]
    fn record_written_requires_checkpoint_and_revert_requires_turn() {
        let t = TempDir::new("cp6");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "x");
        assert!(matches!(
            s.record_written("x", 1, &a),
            Err(CheckpointError::NotCheckpointed(_))
        ));
        assert!(matches!(
            s.revert("x", 1),
            Err(CheckpointError::NoCheckpoint { .. })
        ));
    }

    #[test]
    fn rejects_bad_names_and_escaping_paths() {
        let t = TempDir::new("cp7");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "x");
        for bad in ["", ".", "..", "../x", "a/b", "a b"] {
            assert!(
                matches!(s.save(bad, 1, &a), Err(CheckpointError::InvalidName(_))),
                "{bad:?}"
            );
        }
        for bad in [
            "../fuera.txt",
            "a/../../fuera.txt",
            ".wari/checkpoints/x/1/manifest.json",
            ".wari",
        ] {
            assert!(
                matches!(
                    s.save("x", 1, Path::new(bad)),
                    Err(CheckpointError::OutsideRoot(_))
                ),
                "{bad:?}"
            );
        }
        let outside = TempDir::new("cp7-out");
        let f = write(outside.path(), "f.txt", "x");
        assert!(matches!(
            s.save("x", 1, &f),
            Err(CheckpointError::OutsideRoot(_))
        ));
        // Una carpeta no es un archivo.
        fs::create_dir(t.path().join("d")).unwrap();
        assert!(matches!(
            s.save("x", 1, &t.path().join("d")),
            Err(CheckpointError::NotAFile(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_that_escape_root() {
        use std::os::unix::fs::symlink;
        let t = TempDir::new("cp8");
        let out = TempDir::new("cp8-out");
        write(out.path(), "secreto.txt", "s");
        let s = CheckpointStore::new(t.path());

        // Symlink de carpeta hacia fuera.
        symlink(out.path(), t.path().join("enlace")).unwrap();
        assert!(matches!(
            s.save("x", 1, Path::new("enlace/secreto.txt")),
            Err(CheckpointError::OutsideRoot(_))
        ));
        assert!(matches!(
            s.save("x", 1, Path::new("enlace/nuevo.txt")),
            Err(CheckpointError::OutsideRoot(_))
        ));
        // Archivo que es un symlink (aunque apunte dentro).
        write(t.path(), "real.txt", "r");
        symlink(t.path().join("real.txt"), t.path().join("ln.txt")).unwrap();
        assert!(matches!(
            s.save("x", 1, Path::new("ln.txt")),
            Err(CheckpointError::Symlink(_))
        ));
        assert_eq!(read(out.path(), "secreto.txt"), "s");
    }

    #[cfg(unix)]
    #[test]
    fn tampered_manifest_cannot_escape_root() {
        let t = TempDir::new("cp9");
        let out = TempDir::new("cp9-out");
        let victim = write(out.path(), "v.txt", "intacto");
        let s = CheckpointStore::new(t.path());
        let dir = t.path().join(".wari/checkpoints/x/1");
        fs::create_dir_all(&dir).unwrap();
        for key in [
            victim.to_string_lossy().into_owned(),
            "../../x.txt".to_string(),
        ] {
            let m = format!(
                r#"{{"files":{{{}:{{"existed":false}}}}}}"#,
                serde_json::to_string(&key).unwrap()
            );
            fs::write(dir.join(MANIFEST), m).unwrap();
            assert!(s.revert_force("x", 1).is_err(), "{key}");
            assert!(s.diff_summary("x", 1).is_err(), "{key}");
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "intacto");
    }

    #[test]
    fn corrupted_blob_is_detected() {
        let t = TempDir::new("cp10");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "a.txt", "orig");
        s.save("x", 1, &a).unwrap();
        fs::write(&a, "nuevo").unwrap();
        let blobs = t.path().join(".wari/checkpoints/x/1/blobs");
        let blob = fs::read_dir(&blobs)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(blob, "manipulado").unwrap();
        assert!(matches!(
            s.revert_force("x", 1),
            Err(CheckpointError::Corrupt(_))
        ));
        assert_eq!(read(t.path(), "a.txt"), "nuevo");
    }

    #[test]
    fn diff_summary_classifies_changes() {
        let t = TempDir::new("cp11");
        let s = CheckpointStore::new(t.path());
        let m = write(t.path(), "mod.txt", "abc");
        let d = write(t.path(), "del.txt", "abcd");
        let u = write(t.path(), "same.txt", "z");
        let n = t.path().join("add.txt");
        let none = t.path().join("nada.txt");
        for p in [&m, &d, &u, &n, &none] {
            s.save("x", 1, p).unwrap();
        }
        fs::write(&m, "abcdef").unwrap();
        fs::remove_file(&d).unwrap();
        fs::write(&n, "xy").unwrap();
        let sum: BTreeMap<_, _> = s
            .diff_summary("x", 1)
            .unwrap()
            .into_iter()
            .map(|e| (e.path.clone(), e))
            .collect();
        let get = |k: &str| (sum[k].kind, sum[k].prev_size, sum[k].current_size);
        assert_eq!(get("mod.txt"), (DiffKind::Modified, Some(3), Some(6)));
        assert_eq!(get("del.txt"), (DiffKind::Deleted, Some(4), None));
        assert_eq!(get("same.txt"), (DiffKind::Unchanged, Some(1), Some(1)));
        assert_eq!(get("add.txt"), (DiffKind::Added, None, Some(2)));
        assert_eq!(get("nada.txt"), (DiffKind::Unchanged, None, None));
    }

    #[test]
    fn write_atomic_replaces_and_leaves_no_temp_files() {
        let t = TempDir::new("cp12");
        let p = t.path().join("f.txt");
        write_atomic(&p, b"uno").unwrap();
        write_atomic(&p, b"dos").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"dos");
        let names: Vec<_> = fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["f.txt".to_string()]);
        // Sin carpeta padre: error limpio y sin restos.
        assert!(write_atomic(&t.path().join("no/existe.txt"), b"x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn permissions_are_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new("cp13");
        let s = CheckpointStore::new(t.path());
        let p = write(t.path(), "run.sh", "#!/bin/sh\n");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o750)).unwrap();
        // write_atomic conserva los permisos del destino.
        write_atomic(&p, b"#!/bin/sh\necho\n").unwrap();
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o750
        );

        // Revert restaura contenido y modo aunque el archivo se haya borrado.
        s.save("x", 1, &p).unwrap();
        fs::remove_file(&p).unwrap();
        s.revert_force("x", 1).unwrap();
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn revert_recreates_missing_directories() {
        let t = TempDir::new("cp14");
        let s = CheckpointStore::new(t.path());
        let a = write(t.path(), "deep/dir/a.txt", "orig");
        s.save("x", 1, &a).unwrap();
        fs::remove_dir_all(t.path().join("deep")).unwrap();
        s.revert_force("x", 1).unwrap();
        assert_eq!(read(t.path(), "deep/dir/a.txt"), "orig");
    }
}
