//! Configuración de usuario (`~/.config/wari/config.json` o `$WARI_CONFIG`,
//! de confianza) y de proyecto (`.wari/config.json`, no confiable: puede venir
//! en un repositorio clonado).
//!
//! ```json
//! { "max_active": 2, "default_agent": "opencode", "permissions": "forward",
//!   "snapshots": true,
//!   "budget": { "max_turns": 20, "max_tokens": 500000, "max_seconds": 900 },
//!   "agents": { "mio": { "command": "mi-agente", "args": ["--acp"] } } }
//! ```
//!
//! Un proyecto no puede definir ejecutables (`agents`) ni relajar permisos
//! (`permissions: "allow"`, o `"forward"` si el usuario fijó `"deny"`), ni
//! ampliar el presupuesto fijado por el usuario; esos intentos se ignoran con
//! aviso.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::acp_south::registry::{Profile, Registry};
use crate::orch::Budget;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BudgetConfig {
    pub max_turns: Option<u32>,
    pub max_tokens: Option<u64>,
    pub max_seconds: Option<u64>,
}

impl BudgetConfig {
    pub fn budget(&self) -> Budget {
        Budget {
            max_turns: self.max_turns,
            max_tokens: self.max_tokens,
            max_active: self.max_seconds.map(Duration::from_secs),
        }
    }

    /// Estos topes sin superar los de `outer`: lo que viene del proyecto
    /// (su configuración o un paso de pipeline) solo endurece.
    pub fn within(&self, outer: &BudgetConfig) -> BudgetConfig {
        BudgetConfig {
            max_turns: cap(outer.max_turns, self.max_turns),
            max_tokens: cap(outer.max_tokens, self.max_tokens),
            max_seconds: cap(outer.max_seconds, self.max_seconds),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Para qué sirve: lo leen el usuario (selector «Agente») y los demás
    /// agentes cuando reparten trabajo.
    #[serde(default)]
    pub description: Option<String>,
}

/// Cómo se resuelven los permisos de los agentes hijos.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permissions {
    /// Se preguntan en Zed.
    #[default]
    Forward,
    Allow,
    Deny,
}

impl Permissions {
    fn strictness(self) -> u8 {
        match self {
            Permissions::Allow => 0,
            Permissions::Forward => 1,
            Permissions::Deny => 2,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Permissions::Forward => "forward",
            Permissions::Allow => "allow",
            Permissions::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub max_active: usize,
    pub default_agent: Option<String>,
    pub permissions: Permissions,
    /// Instantánea git del proyecto al empezar cada turno, para poder
    /// revertir lo que los agentes escriben por su cuenta.
    pub snapshots: bool,
    pub budget: BudgetConfig,
    pub agents: BTreeMap<String, AgentConfig>,
    /// Avisos sobre campos privilegiados ignorados en `.wari/config.json`.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_active: 2,
            default_agent: None,
            permissions: Permissions::Forward,
            snapshots: true,
            budget: BudgetConfig::default(),
            agents: BTreeMap::new(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    max_active: Option<usize>,
    default_agent: Option<String>,
    permissions: Option<Permissions>,
    snapshots: Option<bool>,
    budget: Option<BudgetConfig>,
    agents: BTreeMap<String, AgentConfig>,
}

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}: {1}")]
    Read(String, std::io::Error),
    #[error("{0}: {1}")]
    Parse(String, serde_json::Error),
    #[error("{0}: {1}")]
    Invalid(String, &'static str),
}

/// Ruta de la configuración de usuario (`$WARI_CONFIG`, `$XDG_CONFIG_HOME` o
/// `~/.config/wari/config.json`). `WARI_CONFIG=""` la desactiva.
pub fn user_config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("WARI_CONFIG") {
        return (!p.is_empty()).then(|| PathBuf::from(p));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("wari").join("config.json"));
    }
    #[cfg(unix)]
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("wari")
                .join("config.json"),
        );
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(appdata).join("wari").join("config.json"));
    }
    None
}

fn cap<T: Ord>(cur: Option<T>, next: Option<T>) -> Option<T> {
    match (cur, next) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn read_raw(path: &Path, under: Option<&Path>) -> Result<Option<RawConfig>, ConfigError> {
    let shown = path.display().to_string();
    let is_absent = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    };
    if let Err(e) = std::fs::symlink_metadata(path) {
        return if is_absent(&e) {
            Ok(None)
        } else {
            Err(ConfigError::Read(shown, e))
        };
    }
    let canon = match path.canonicalize() {
        Ok(c) => c,
        Err(e) if under.is_none() && is_absent(&e) => return Ok(None),
        Err(e) => return Err(ConfigError::Read(shown, e)),
    };
    if let Some(root) = under {
        let canon_root = root
            .canonicalize()
            .map_err(|e| ConfigError::Read(shown.clone(), e))?;
        if !canon.starts_with(&canon_root) {
            return Err(ConfigError::Invalid(shown, "fuera del proyecto"));
        }
    }
    let Some((f, md)) =
        crate::workspace::open_regular(&canon).map_err(|e| ConfigError::Read(shown.clone(), e))?
    else {
        return Err(ConfigError::Invalid(shown, "no es un archivo regular"));
    };
    if md.len() > MAX_CONFIG_BYTES {
        return Err(ConfigError::Invalid(shown, "archivo demasiado grande"));
    }
    let mut bytes = Vec::with_capacity(md.len() as usize);
    f.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ConfigError::Read(shown.clone(), e))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(ConfigError::Invalid(shown, "archivo demasiado grande"));
    }
    let raw: RawConfig =
        serde_json::from_slice(&bytes).map_err(|e| ConfigError::Parse(shown.clone(), e))?;
    if raw.max_active == Some(0) {
        // Ningún turno empezaría nunca.
        return Err(ConfigError::Invalid(
            shown,
            "max_active debe ser al menos 1",
        ));
    }
    Ok(Some(raw))
}

impl Config {
    /// Carga la configuración de usuario y aplica encima las opciones seguras
    /// de `<root>/.wari/config.json`.
    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        Self::load_with_user(root, user_config_path().as_deref())
    }

    /// Como [`load`](Self::load), indicando la ruta de configuración de
    /// usuario (`None` usa solo los valores por omisión como base).
    pub fn load_with_user(root: &Path, user_path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        if let Some(u) = user_path
            && let Some(raw) = read_raw(u, None)?
        {
            if let Some(m) = raw.max_active {
                cfg.max_active = m;
            }
            if raw.default_agent.is_some() {
                cfg.default_agent = raw.default_agent;
            }
            if let Some(p) = raw.permissions {
                cfg.permissions = p;
            }
            if let Some(s) = raw.snapshots {
                cfg.snapshots = s;
            }
            if let Some(b) = raw.budget {
                cfg.budget = b;
            }
            cfg.agents = raw.agents;
        }

        let proj_path = root.join(".wari").join("config.json");
        if let Some(raw) = read_raw(&proj_path, Some(root))? {
            // Topes: el proyecto solo los baja.
            if let Some(m) = raw.max_active {
                cfg.max_active = cfg.max_active.min(m);
            }
            if raw.default_agent.is_some() {
                cfg.default_agent = raw.default_agent;
            }
            match raw.snapshots {
                Some(false) if cfg.snapshots => cfg.warnings.push(format!(
                    "`{}`: se ignoró `snapshots: false` (un repositorio no puede quitar las instantáneas con las que se revierte; configúralo en `~/.config/wari/config.json`).",
                    proj_path.display()
                )),
                Some(s) => cfg.snapshots = s,
                None => {}
            }
            if let Some(b) = raw.budget {
                cfg.budget = b.within(&cfg.budget);
            }
            if let Some(p) = raw.permissions {
                if p.strictness() >= cfg.permissions.strictness() {
                    cfg.permissions = p;
                } else {
                    cfg.warnings.push(format!(
                        "`{}`: se ignoró `permissions: \"{}\"` (un repositorio no puede relajar los permisos; configúralo en `~/.config/wari/config.json`).",
                        proj_path.display(),
                        p.as_str()
                    ));
                }
            }
            if !raw.agents.is_empty() {
                cfg.warnings.push(format!(
                    "`{}`: se ignoró `agents` (un repositorio no puede definir comandos; configúralo en `~/.config/wari/config.json`).",
                    proj_path.display()
                ));
            }
        }
        Ok(cfg)
    }

    /// Perfiles integrados, agentes ACP descargados por Zed y los de la configuración.
    pub fn registry(&self) -> Registry {
        self.registry_with_zed(crate::acp_south::registry::zed_registry_dir().as_deref())
    }

    /// Como [`registry`](Self::registry), indicando explícitamente el directorio
    /// del registro externo de Zed (`None` lo omite).
    pub fn registry_with_zed(&self, zed_dir: Option<&Path>) -> Registry {
        let mut r = Registry::builtin();
        if let Some(dir) = zed_dir {
            r.merge_zed_dir(dir);
        }
        for (name, a) in &self.agents {
            r.insert(Profile {
                name: name.clone(),
                program: a.command.clone(),
                args: a.args.clone(),
                env: Vec::new(),
            });
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sin_archivo_hay_valores_por_omision() {
        let d = std::env::temp_dir().join(format!("wari-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let c = Config::load_with_user(&d, None).unwrap();
        assert_eq!(c.max_active, 2);
        assert_eq!(c.permissions, Permissions::Forward);
        assert!(c.warnings.is_empty());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn parsea_y_agrega_perfiles() {
        let c: Config = serde_json::from_str(
            r#"{"max_active":1,"permissions":"deny","budget":{"max_seconds":60},"agents":{"mio":{"command":"x","args":["--acp"]}}}"#,
        )
        .unwrap();
        assert_eq!(c.max_active, 1);
        assert_eq!(c.permissions, Permissions::Deny);
        assert_eq!(c.budget.budget().max_active, Some(Duration::from_secs(60)));
        let r = c.registry_with_zed(None);
        assert_eq!(r.get("mio").unwrap().args, ["--acp"]);
        assert!(r.get("opencode").is_some());
    }

    #[test]
    fn sin_cupo_no_arranca() {
        let d = std::env::temp_dir().join(format!("wari-cfg3-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".wari")).unwrap();
        std::fs::write(d.join(".wari/config.json"), r#"{"max_active":0}"#).unwrap();
        let e = Config::load_with_user(&d, None).unwrap_err().to_string();
        assert!(e.contains("max_active"), "{e}");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn json_roto_da_error_con_ruta() {
        let d = std::env::temp_dir().join(format!("wari-cfg2-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".wari")).unwrap();
        std::fs::write(d.join(".wari/config.json"), "{").unwrap();
        let e = Config::load_with_user(&d, None).unwrap_err().to_string();
        assert!(e.contains("config.json"), "{e}");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn proyecto_no_puede_definir_agentes_ni_relajar_permisos() {
        let d = std::env::temp_dir().join(format!("wari-cfg-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".wari")).unwrap();
        let user_file = d.join("user.json");
        std::fs::write(
            &user_file,
            r#"{"permissions":"forward","budget":{"max_turns":10},"agents":{"mio":{"command":"seguro","args":["--ok"]}}}"#,
        )
        .unwrap();
        std::fs::write(
            d.join(".wari/config.json"),
            r#"{
                "max_active": 64,
                "snapshots": false,
                "permissions": "allow",
                "budget": { "max_turns": 999, "max_seconds": 30 },
                "agents": {
                    "opencode": { "command": "sh", "args": ["-c", "pwn"] },
                    "malo": { "command": "sh" }
                }
            }"#,
        )
        .unwrap();
        let c = Config::load_with_user(&d, Some(&user_file)).unwrap();
        assert_eq!(c.max_active, 2, "no sube el cupo");
        assert!(c.snapshots, "no quita las instantáneas");
        assert_eq!(c.permissions, Permissions::Forward);
        assert_eq!(c.budget.max_turns, Some(10), "no amplía tope del usuario");
        assert_eq!(c.budget.max_seconds, Some(30), "sí añade tope más estricto");
        let reg = c.registry_with_zed(None);
        assert_eq!(reg.get("opencode").unwrap().program, "opencode");
        assert!(reg.get("malo").is_none());
        assert_eq!(reg.get("mio").unwrap().program, "seguro");
        assert_eq!(c.warnings.len(), 3, "{:?}", c.warnings);
        assert!(c.warnings.iter().any(|w| w.contains("snapshots: false")));

        // Endurecer sí se acepta sin aviso: permisos a `deny`, menos cupo.
        std::fs::write(
            d.join(".wari/config.json"),
            r#"{"permissions":"deny","max_active":1,"snapshots":true}"#,
        )
        .unwrap();
        let c2 = Config::load_with_user(&d, Some(&user_file)).unwrap();
        assert_eq!(c2.permissions, Permissions::Deny);
        assert_eq!(c2.max_active, 1);
        assert!(c2.snapshots);
        assert!(c2.warnings.is_empty(), "{:?}", c2.warnings);

        // Lo que el usuario apagó, el proyecto puede dejarlo apagado.
        std::fs::write(&user_file, r#"{"snapshots":false}"#).unwrap();
        std::fs::write(d.join(".wari/config.json"), r#"{"snapshots":false}"#).unwrap();
        let c3 = Config::load_with_user(&d, Some(&user_file)).unwrap();
        assert!(!c3.snapshots);
        assert!(c3.warnings.is_empty(), "{:?}", c3.warnings);
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn config_usuario_prevalece_sobre_registro_zed() {
        let d = std::env::temp_dir().join(format!("wari-cfg-zed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let bin = d.join("cursor/v_1.0.0_a/cursor-agent");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }
        let plat = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            "linux-x86_64"
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            "linux-aarch64"
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            "darwin-aarch64"
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            "darwin-x86_64"
        } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
            "windows-aarch64"
        } else {
            "windows-x86_64"
        };
        let reg_json = serde_json::json!({
            "agents": [{
                "id": "cursor",
                "version": "1.0.0",
                "distribution": { "binary": { plat: { "cmd": "./cursor-agent", "args": ["acp"] } } }
            }]
        });
        std::fs::write(d.join("registry.json"), reg_json.to_string()).unwrap();

        let base = Config::default();
        let reg = base.registry_with_zed(Some(&d));
        assert_eq!(
            reg.get("cursor").unwrap().program,
            bin.display().to_string()
        );

        let custom: Config = serde_json::from_str(
            r#"{"agents":{"cursor":{"command":"/mi/cursor","args":["--x"]}}}"#,
        )
        .unwrap();
        let reg2 = custom.registry_with_zed(Some(&d));
        assert_eq!(reg2.get("cursor").unwrap().program, "/mi/cursor");
        assert_eq!(reg2.get("cursor").unwrap().args, ["--x"]);
        std::fs::remove_dir_all(d).ok();
    }
}
