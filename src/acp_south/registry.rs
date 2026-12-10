//! Perfiles de agentes hijos: qué comando lanza cada uno.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use serde::Deserialize;

use crate::proc::Spec;

const MAX_ZED_REGISTRY_BYTES: u64 = 4 * 1024 * 1024;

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

    pub fn spec(&self, cwd: Option<PathBuf>) -> Spec {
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

    /// Incorpora agentes ACP ya instalados en el registro externo de Zed
    /// (`registry.json` más subdirectorios de versión).
    ///
    /// Si un perfil ya existe y su ejecutable está disponible (por ejemplo,
    /// en `PATH`), se conserva; solo se reemplaza si no estaba instalado.
    pub fn merge_zed_dir(&mut self, dir: &Path) {
        for p in discover_zed_dir(dir) {
            if let Some(existing) = self.profiles.get(&p.name)
                && which(&existing.program).is_some()
            {
                continue;
            }
            self.insert(p);
        }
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

/// Directorio donde Zed guarda sus agentes ACP externos descargados.
/// `WARI_ZED_REGISTRY` lo sustituye; vacío, no se usa ninguno.
pub fn zed_registry_dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("WARI_ZED_REGISTRY") {
        return (!v.is_empty()).then(|| PathBuf::from(v));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("zed/external_agents/registry"));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(home).join(".local/share/zed/external_agents/registry"));
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| {
            PathBuf::from(h).join("Library/Application Support/Zed/external_agents/registry")
        })
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|d| {
                PathBuf::from(d)
                    .join("Zed")
                    .join("external_agents")
                    .join("registry")
            })
    }
}

#[derive(Deserialize)]
struct ZedRegistryFile {
    #[serde(default)]
    agents: Vec<ZedAgent>,
}

#[derive(Deserialize)]
struct ZedAgent {
    id: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    distribution: ZedDistribution,
}

#[derive(Default, Deserialize)]
struct ZedDistribution {
    #[serde(default)]
    binary: BTreeMap<String, ZedBinary>,
}

#[derive(Deserialize)]
struct ZedBinary {
    cmd: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn zed_platform_keys() -> &'static [&'static str] {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        &["linux-x86_64", "linux-x86_64-musl"]
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        &["linux-aarch64", "linux-aarch64-musl"]
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        &["darwin-aarch64"]
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        &["darwin-x86_64"]
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        &["windows-x86_64"]
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        &["windows-aarch64"]
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
    )))]
    {
        &[]
    }
}

fn zed_profile_name(id: &str) -> &str {
    match id {
        "claude-acp" => "claude",
        "codex-acp" => "codex",
        "antigravity-acp" => "agy",
        other => other,
    }
}

fn is_single_normal(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn resolve_cmd_in_dir(ver_dir: &Path, cmd: &str) -> Option<PathBuf> {
    let mut rel = PathBuf::new();
    for comp in Path::new(cmd).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => rel.push(part),
            _ => return None,
        }
    }
    if rel.as_os_str().is_empty() {
        return None;
    }
    let candidate = ver_dir.join(rel);
    if !is_executable_file(&candidate) {
        return None;
    }
    let canon_dir = ver_dir.canonicalize().ok()?;
    let canon_bin = candidate.canonicalize().ok()?;
    if !canon_bin.starts_with(&canon_dir) {
        return None;
    }
    Some(candidate)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn pick_installed_binary(agent_dir: &Path, version: &str, cmd: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(agent_dir).ok()?;
    let exact = (!version.is_empty()).then(|| format!("v_{version}"));
    let prefix = (!version.is_empty()).then(|| format!("v_{version}_"));
    let mut best: Option<(bool, SystemTime, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(bin) = resolve_cmd_in_dir(&path, cmd) else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let matches_ver = exact.as_deref().is_some_and(|e| name == e)
            || prefix.as_deref().is_some_and(|p| name.starts_with(p));
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let candidate = (matches_ver, mtime, name, bin);
        if best
            .as_ref()
            .is_none_or(|b| (candidate.0, candidate.1, &candidate.2) > (b.0, b.1, &b.2))
        {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, _, bin)| bin)
}

/// Descubre agentes ACP ya descargados en un directorio del registro de Zed.
pub fn discover_zed_dir(dir: &Path) -> Vec<Profile> {
    let reg_path = dir.join("registry.json");
    let Ok(file) = std::fs::File::open(&reg_path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_ZED_REGISTRY_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_ZED_REGISTRY_BYTES
    {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_slice::<ZedRegistryFile>(&bytes) else {
        return Vec::new();
    };
    let keys = zed_platform_keys();
    let mut out = Vec::new();
    for agent in parsed.agents {
        if !is_single_normal(&agent.id) {
            continue;
        }
        let Some(bin) = keys.iter().find_map(|k| agent.distribution.binary.get(*k)) else {
            continue;
        };
        let agent_dir = dir.join(&agent.id);
        let Some(exe) = pick_installed_binary(&agent_dir, &agent.version, &bin.cmd) else {
            continue;
        };
        out.push(Profile {
            name: zed_profile_name(&agent.id).to_string(),
            program: exe.display().to_string(),
            args: bin.args.clone(),
            env: bin
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        });
    }
    out
}

/// Busca un ejecutable en el PATH.
pub fn which(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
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

    fn write_exec(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    fn current_platform_key() -> &'static str {
        zed_platform_keys()[0]
    }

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

    #[test]
    fn descubre_agentes_del_registro_de_zed() {
        let dir = std::env::temp_dir().join(format!("wari-zed-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plat = current_platform_key();
        let json = serde_json::json!({
            "agents": [
                {
                    "id": "claude-acp",
                    "version": "0.116.0",
                    "distribution": {
                        "binary": {
                            plat: { "cmd": "./claude-agent-acp" }
                        }
                    }
                },
                {
                    "id": "cursor",
                    "version": "2026.12.04",
                    "distribution": {
                        "binary": {
                            plat: {
                                "cmd": "./dist-package/cursor-agent",
                                "args": ["acp"],
                                "env": { "FOO": "bar" }
                            }
                        }
                    }
                },
                {
                    "id": "no-instalado",
                    "version": "1.0.0",
                    "distribution": {
                        "binary": {
                            plat: { "cmd": "./no-existe" }
                        }
                    }
                },
                {
                    "id": "escape",
                    "version": "1.0.0",
                    "distribution": {
                        "binary": {
                            plat: { "cmd": "../fuera" }
                        }
                    }
                }
            ]
        });
        std::fs::write(dir.join("registry.json"), json.to_string()).unwrap();

        let claude_old = dir.join("claude-acp/v_0.100.0_aaa/claude-agent-acp");
        let claude_cur = dir.join("claude-acp/v_0.116.0_bbb/claude-agent-acp");
        write_exec(&claude_old);
        write_exec(&claude_cur);
        let cursor_bin = dir.join("cursor/v_2026.12.04_ccc/dist-package/cursor-agent");
        write_exec(&cursor_bin);
        write_exec(&dir.join("escape/fuera"));
        std::fs::create_dir_all(dir.join("escape/v_1.0.0_ddd")).unwrap();

        let found = discover_zed_dir(&dir);
        assert_eq!(found.len(), 2, "{found:?}");

        let claude = found.iter().find(|p| p.name == "claude").unwrap();
        assert_eq!(claude.program, claude_cur.display().to_string());
        assert!(claude.args.is_empty());

        let cursor = found.iter().find(|p| p.name == "cursor").unwrap();
        assert_eq!(cursor.program, cursor_bin.display().to_string());
        assert_eq!(cursor.args, ["acp"]);
        assert_eq!(cursor.env, [("FOO".to_string(), "bar".to_string())]);

        // merge_zed_dir conserva perfiles ya presentes en PATH y rellena los faltantes.
        let mut reg = Registry::default();
        reg.insert(Profile::new("claude", "no-existe-este-binario-xyz", &[]));
        reg.insert(Profile::new("cursor", "sh", &[]));
        reg.merge_zed_dir(&dir);
        assert_eq!(
            reg.get("claude").unwrap().program,
            claude_cur.display().to_string()
        );
        assert_eq!(
            reg.get("cursor").unwrap().program,
            "sh",
            "no debe pisar un perfil ya disponible en PATH"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
