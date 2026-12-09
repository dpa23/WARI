//! Perfiles de agentes hijos: qué comando lanza cada uno.

use std::collections::BTreeMap;

use crate::proc::Spec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Profile {
    pub fn new(name: &str, program: &str, args: &[&str]) -> Self {
        Self {
            name: name.into(),
            program: program.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: Vec::new(),
        }
    }

    pub fn spec(&self, cwd: Option<std::path::PathBuf>) -> Spec {
        let mut s = Spec::new(self.program.clone());
        s.args = self.args.clone();
        s.env = self.env.clone();
        s.cwd = cwd;
        s
    }
}

/// Conjunto de perfiles por nombre.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    profiles: BTreeMap<String, Profile>,
}

impl Registry {
    /// Perfiles conocidos. Que existan no significa que estén instalados:
    /// `installed()` lo comprueba.
    pub fn builtin() -> Self {
        let mut r = Self::default();
        for p in [
            Profile::new("opencode", "opencode", &["acp"]),
            Profile::new("agy", "agy", &["acp"]),
            Profile::new("claude", "claude-agent-acp", &[]),
            Profile::new("codex", "codex-acp", &[]),
        ] {
            r.insert(p);
        }
        r
    }

    pub fn insert(&mut self, p: Profile) {
        self.profiles.insert(p.name.clone(), p);
    }

    pub fn get(&self, name: &str) -> Option<&Profile> {
        self.profiles.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.profiles.keys().map(String::as_str)
    }

    /// Perfiles cuyo ejecutable está en el PATH (o es una ruta existente).
    pub fn installed(&self) -> Vec<&Profile> {
        self.profiles
            .values()
            .filter(|p| which(&p.program).is_some())
            .collect()
    }
}

/// Busca un ejecutable en el PATH.
pub fn which(program: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(program);
    if path.components().count() > 1 {
        return path.is_file().then(|| path.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perfiles_por_omision() {
        let r = Registry::builtin();
        assert_eq!(r.get("opencode").unwrap().args, ["acp"]);
        assert_eq!(r.get("agy").unwrap().program, "agy");
        assert!(r.get("nada").is_none());
    }

    #[test]
    fn which_encuentra_sh_y_no_inventa() {
        assert!(which("sh").is_some());
        assert!(which("no-existe-este-binario-xyz").is_none());
    }
}
