//! Tabla de propiedad de archivos: un archivo, un dueño activo.
//!
//! Las rutas se normalizan de forma léxica (sin tocar el disco): se quitan
//! `.` y se resuelven `..`; una ruta que sale de la raíz se rechaza. Es un
//! valor simple, sin sincronización: lo posee el actor que decide.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// Choque: `path` ya pertenece a `owner`. Si la ruta es inválida (vacía, sale
/// de la raíz con `..` o es absoluta y está fuera de ella) `owner` es vacío
/// (ver [`Conflict::is_invalid_path`]) y `path` es la ruta tal como llegó.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub path: PathBuf,
    pub owner: String,
}

impl Conflict {
    pub fn is_invalid_path(&self) -> bool {
        self.owner.is_empty()
    }
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_invalid_path() {
            write!(
                f,
                "ruta inválida o fuera de la raíz: {}",
                self.path.display()
            )
        } else {
            write!(f, "{} ya pertenece a {}", self.path.display(), self.owner)
        }
    }
}

impl std::error::Error for Conflict {}

/// Limpia `path` de forma léxica. Devuelve la ruta y su profundidad (número de
/// componentes normales), o `None` si un `..` sale por encima del inicio.
fn lexical(path: &Path) -> Option<(PathBuf, usize)> {
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for c in path.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return None;
                }
                out.pop();
                depth -= 1;
            }
            Component::Normal(s) => {
                out.push(s);
                depth += 1;
            }
        }
    }
    Some((out, depth))
}

/// Normaliza `path` sin tocar el disco. `None` si queda vacía o un `..`
/// escapa del inicio (relativa) o de la raíz del sistema (absoluta).
pub fn normalize(path: &Path) -> Option<PathBuf> {
    match lexical(path) {
        Some((p, depth)) if depth > 0 => Some(p),
        _ => None,
    }
}

/// Tabla `ruta normalizada -> agente`.
#[derive(Debug, Default, Clone)]
pub struct OwnerTable {
    root: Option<PathBuf>,
    claims: BTreeMap<PathBuf, String>,
}

impl OwnerTable {
    /// Tabla sin raíz: las rutas relativas son relativas a la raíz implícita y
    /// las absolutas se guardan tal cual (normalizadas).
    pub fn new() -> Self {
        Self::default()
    }

    /// Tabla con raíz: las rutas absolutas deben estar bajo `root` y se
    /// guardan relativas a ella, de modo que `/p/a.rs` y `a.rs` son la misma.
    pub fn with_root(root: impl AsRef<Path>) -> Self {
        let root = lexical(root.as_ref()).map(|(p, _)| p);
        Self {
            root,
            claims: BTreeMap::new(),
        }
    }

    /// Clave canónica de `path`, o `None` si es inválida o queda fuera.
    fn key(&self, path: &Path) -> Option<PathBuf> {
        let n = normalize(path)?;
        match &self.root {
            Some(root) if n.is_absolute() => n
                .strip_prefix(root)
                .ok()
                .filter(|r| !r.as_os_str().is_empty())
                .map(Path::to_path_buf),
            _ => Some(n),
        }
    }

    /// Reclama `path` para `agent`. Reclamar lo que ya es suyo no hace nada.
    pub fn claim(&mut self, agent: &str, path: &Path) -> Result<(), Conflict> {
        let key = self.check_key(agent, path)?;
        self.claims.insert(key, agent.to_string());
        Ok(())
    }

    /// Dice si `agent` podría reclamar `path`, sin reclamar nada.
    pub fn check(&self, agent: &str, path: &Path) -> Result<(), Conflict> {
        self.check_key(agent, path).map(|_| ())
    }

    fn check_key(&self, agent: &str, path: &Path) -> Result<PathBuf, Conflict> {
        let key = self.key(path).ok_or_else(|| Conflict {
            path: path.to_path_buf(),
            owner: String::new(),
        })?;
        match self.claims.get(&key) {
            Some(owner) if owner != agent => Err(Conflict {
                path: key,
                owner: owner.clone(),
            }),
            _ => Ok(key),
        }
    }

    /// Libera todo lo de `agent`; devuelve las rutas liberadas (ordenadas).
    pub fn release_agent(&mut self, agent: &str) -> Vec<PathBuf> {
        let released = self.paths_of(agent);
        self.claims.retain(|_, a| a != agent);
        released
    }

    /// Libera `path` si es de `agent`. Devuelve si liberó algo.
    pub fn release(&mut self, agent: &str, path: &Path) -> bool {
        let Some(key) = self.key(path) else {
            return false;
        };
        if self.claims.get(&key).is_some_and(|a| a == agent) {
            self.claims.remove(&key);
            true
        } else {
            false
        }
    }

    /// Dueño actual de `path`.
    pub fn owner_of(&self, path: &Path) -> Option<&str> {
        self.claims.get(&self.key(path)?).map(String::as_str)
    }

    /// Rutas reclamadas por `agent`, ordenadas.
    pub fn paths_of(&self, agent: &str) -> Vec<PathBuf> {
        self.claims
            .iter()
            .filter(|(_, a)| a.as_str() == agent)
            .map(|(p, _)| p.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn one_file_one_owner() {
        let mut t = OwnerTable::new();
        t.claim("a1", &p("src/main.rs")).unwrap();
        // Reclamar lo propio es idempotente.
        t.claim("a1", &p("src/main.rs")).unwrap();
        let err = t.claim("a2", &p("src/main.rs")).unwrap_err();
        assert_eq!(
            err,
            Conflict {
                path: p("src/main.rs"),
                owner: "a1".into()
            }
        );
        assert_eq!(t.owner_of(&p("src/main.rs")), Some("a1"));
    }

    #[test]
    fn paths_are_normalized_lexically() {
        let mut t = OwnerTable::new();
        t.claim("a1", &p("src/./x/../main.rs")).unwrap();
        assert_eq!(t.owner_of(&p("src/main.rs")), Some("a1"));
        assert!(t.claim("a2", &p("./src//main.rs")).is_err());
        assert_eq!(t.paths_of("a1"), vec![p("src/main.rs")]);
    }

    #[test]
    fn escaping_paths_are_rejected() {
        let mut t = OwnerTable::new();
        for bad in ["../x", "a/../../x", "..", ".", ""] {
            assert!(
                t.claim("a1", &p(bad)).is_err_and(|c| c.is_invalid_path()),
                "{bad:?}"
            );
        }
        assert!(t.paths_of("a1").is_empty());
        assert_eq!(t.owner_of(&p("../x")), None);
    }

    #[test]
    fn root_maps_absolute_and_relative_to_the_same_key() {
        let mut t = OwnerTable::with_root("/proj");
        t.claim("a1", &p("/proj/src/lib.rs")).unwrap();
        assert_eq!(t.owner_of(&p("src/lib.rs")), Some("a1"));
        assert!(t.claim("a2", &p("src/lib.rs")).is_err());
        assert_eq!(t.paths_of("a1"), vec![p("src/lib.rs")]);
        // Fuera de la raíz, también vía `..`.
        assert!(matches!(
            t.claim("a1", &p("/other/x")),
            Err(c) if c.is_invalid_path()
        ));
        assert!(matches!(
            t.claim("a1", &p("/proj/../other/x")),
            Err(c) if c.is_invalid_path()
        ));
        assert!(matches!(
            t.claim("a1", &p("/proj")),
            Err(c) if c.is_invalid_path()
        ));
    }

    #[test]
    fn release_agent_frees_everything_and_is_sorted() {
        let mut t = OwnerTable::new();
        t.claim("a1", &p("b.rs")).unwrap();
        t.claim("a1", &p("a.rs")).unwrap();
        t.claim("a2", &p("c.rs")).unwrap();
        assert_eq!(t.release_agent("a1"), vec![p("a.rs"), p("b.rs")]);
        assert_eq!(t.owner_of(&p("a.rs")), None);
        t.claim("a2", &p("a.rs")).unwrap();
        assert_eq!(t.paths_of("a2"), vec![p("a.rs"), p("c.rs")]);
        assert!(t.release_agent("nadie").is_empty());
    }

    #[test]
    fn check_does_not_claim_and_release_checks_owner() {
        let mut t = OwnerTable::new();
        t.check("a1", &p("x.rs")).unwrap();
        assert_eq!(t.owner_of(&p("x.rs")), None);
        t.claim("a1", &p("x.rs")).unwrap();
        assert!(t.check("a2", &p("x.rs")).is_err());
        assert!(!t.release("a2", &p("x.rs")));
        assert!(t.release("a1", &p("x.rs")));
        assert!(t.check("a2", &p("x.rs")).is_ok());
    }
}
