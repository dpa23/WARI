//! Configuración: `.wari/config.json` en el proyecto (todo opcional).
//!
//! ```json
//! { "max_active": 2, "default_agent": "opencode", "permissions": "forward",
//!   "snapshots": true,
//!   "budget": { "max_turns": 20, "max_tokens": 500000, "max_seconds": 900 },
//!   "agents": { "mio": { "command": "mi-agente", "args": ["--acp"] } } }
//! ```

use std::collections::BTreeMap;
use std::path::Path;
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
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
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}: {1}")]
    Read(String, std::io::Error),
    #[error("{0}: {1}")]
    Parse(String, serde_json::Error),
    #[error("{0}: {1}")]
    Invalid(String, &'static str),
}

impl Config {
    /// Carga `<root>/.wari/config.json`; si no existe, valores por omisión.
    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        let path = root.join(".wari").join("config.json");
        match std::fs::read_to_string(&path) {
            Ok(s) => {
                let c: Self = serde_json::from_str(&s)
                    .map_err(|e| ConfigError::Parse(path.display().to_string(), e))?;
                if c.max_active == 0 {
                    // Ningún turno empezaría nunca.
                    return Err(ConfigError::Invalid(
                        path.display().to_string(),
                        "max_active debe ser al menos 1",
                    ));
                }
                Ok(c)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Read(path.display().to_string(), e)),
        }
    }

    /// Perfiles integrados más los de la configuración.
    pub fn registry(&self) -> Registry {
        let mut r = Registry::builtin();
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
        let c = Config::load(&d).unwrap();
        assert_eq!(c.max_active, 2);
        assert_eq!(c.permissions, Permissions::Forward);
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
        let r = c.registry();
        assert_eq!(r.get("mio").unwrap().args, ["--acp"]);
        assert!(r.get("opencode").is_some());
    }

    #[test]
    fn sin_cupo_no_arranca() {
        let d = std::env::temp_dir().join(format!("wari-cfg3-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".wari")).unwrap();
        std::fs::write(d.join(".wari/config.json"), r#"{"max_active":0}"#).unwrap();
        let e = Config::load(&d).unwrap_err().to_string();
        assert!(e.contains("max_active"), "{e}");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn json_roto_da_error_con_ruta() {
        let d = std::env::temp_dir().join(format!("wari-cfg2-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".wari")).unwrap();
        std::fs::write(d.join(".wari/config.json"), "{").unwrap();
        let e = Config::load(&d).unwrap_err().to_string();
        assert!(e.contains("config.json"), "{e}");
        std::fs::remove_dir_all(d).ok();
    }
}
