//! Pipelines: pasos encadenados entre agentes, con gates de aprobación.
//! Formato (`.wari/pipeline.json` o `.wari/pipelines/<nombre>.json`):
//!
//! ```json
//! { "name": "feature",
//!   "steps": [
//!     { "name": "plan", "agent": "agy", "prompt": "Planea: {{input}}", "mode": "semi" },
//!     { "name": "impl", "agent": "opencode", "prompt": "Implementa:\n{{prev}}",
//!       "mode": "auto", "budget": { "max_turns": 3, "max_seconds": 600 } },
//!     { "name": "review", "agent": "agy", "prompt": "Revisa los cambios", "require": "LISTO" } ] }
//! ```
//!
//! - `{{prev}}` es el texto del paso anterior; `{{input}}`, lo que el usuario
//!   escribió tras `/wari pipeline`.
//! - `manual` (por omisión) y `semi`: al terminar el paso, si hay otro, se pide
//!   aprobación (gate). `auto`: sigue sin gate y exige presupuesto.
//! - `require`: el texto del paso debe contenerlo para pasar.
//!
//! Este módulo solo describe y valida; la ejecución vive en `acp_north`,
//! que es quien puede preguntar al usuario.

use std::collections::HashSet;
use std::path::Path;

use serde::Deserialize;

use crate::config::BudgetConfig;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Manual,
    Semi,
    Auto,
}

impl Mode {
    /// ¿Hay gate al terminar este paso (si no es el último)?
    pub fn gated(self) -> bool {
        self != Mode::Auto
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: String,
    pub agent: String,
    pub prompt: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub budget: Option<BudgetConfig>,
    #[serde(default)]
    pub require: Option<String>,
}

impl Step {
    /// Presupuesto del paso: el suyo sin superar `outer` (el de la
    /// configuración), porque un pipeline del proyecto no puede ampliar los
    /// topes del usuario; sin uno propio, `outer`.
    pub fn effective_budget(&self, outer: &BudgetConfig) -> crate::orch::Budget {
        self.budget
            .as_ref()
            .map_or_else(|| outer.clone(), |b| b.within(outer))
            .budget()
    }

    /// Prompt con `{{prev}}` y `{{input}}` sustituidos, en una sola pasada:
    /// lo que traen `prev` e `input` no se vuelve a sustituir.
    pub fn render(&self, prev: &str, input: &str) -> String {
        let mut out = String::with_capacity(self.prompt.len() + prev.len() + input.len());
        let mut rest = self.prompt.as_str();
        while let Some(i) = rest.find("{{") {
            out.push_str(&rest[..i]);
            let tail = &rest[i..];
            if let Some(t) = tail.strip_prefix("{{prev}}") {
                out.push_str(prev);
                rest = t;
            } else if let Some(t) = tail.strip_prefix("{{input}}") {
                out.push_str(input);
                rest = t;
            } else {
                out.push_str("{{");
                rest = &tail[2..];
            }
        }
        out.push_str(rest);
        out
    }

    /// ¿El resultado del paso cumple su condición?
    pub fn passes(&self, text: &str) -> bool {
        self.require.as_deref().is_none_or(|r| text.contains(r))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pipeline {
    pub name: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("{0}: {1}")]
    Read(String, std::io::Error),
    #[error("{0}: {1}")]
    Parse(String, serde_json::Error),
    #[error("pipeline inválido: {0}")]
    Invalid(String),
}

impl Pipeline {
    pub fn parse(json: &str, origin: &str) -> Result<Self, PipelineError> {
        let p: Pipeline =
            serde_json::from_str(json).map_err(|e| PipelineError::Parse(origin.into(), e))?;
        p.validate()?;
        Ok(p)
    }

    /// Carga `.wari/pipeline.json` (sin nombre) o `.wari/pipelines/<nombre>.json`.
    pub fn load(root: &Path, name: Option<&str>) -> Result<Self, PipelineError> {
        use std::io::Read;
        const MAX_PIPELINE_BYTES: u64 = 1024 * 1024;
        let path = match name {
            None => root.join(".wari/pipeline.json"),
            Some(n) => {
                if n.is_empty()
                    || !n
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                    || n.starts_with('.')
                {
                    return Err(PipelineError::Invalid(format!(
                        "nombre de pipeline no válido: {n}"
                    )));
                }
                root.join(".wari/pipelines").join(format!("{n}.json"))
            }
        };
        let shown = path.display().to_string();
        let canon_root = root
            .canonicalize()
            .map_err(|e| PipelineError::Read(shown.clone(), e))?;
        let canon = path
            .canonicalize()
            .map_err(|e| PipelineError::Read(shown.clone(), e))?;
        if !canon.starts_with(&canon_root) {
            return Err(PipelineError::Invalid(format!(
                "{shown}: fuera del proyecto"
            )));
        }
        let Some((f, md)) = crate::workspace::open_regular(&canon)
            .map_err(|e| PipelineError::Read(shown.clone(), e))?
        else {
            return Err(PipelineError::Invalid(format!(
                "{shown}: no es un archivo regular"
            )));
        };
        if md.len() > MAX_PIPELINE_BYTES {
            return Err(PipelineError::Invalid(format!("{shown}: demasiado grande")));
        }
        let mut bytes = Vec::with_capacity(md.len() as usize);
        f.take(MAX_PIPELINE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| PipelineError::Read(shown.clone(), e))?;
        if bytes.len() as u64 > MAX_PIPELINE_BYTES {
            return Err(PipelineError::Invalid(format!("{shown}: demasiado grande")));
        }
        let s = String::from_utf8(bytes)
            .map_err(|e| PipelineError::Invalid(format!("{shown}: {e}")))?;
        Self::parse(&s, &shown)
    }

    pub fn validate(&self) -> Result<(), PipelineError> {
        let bad = |m: String| Err(PipelineError::Invalid(m));
        if self.steps.is_empty() {
            return bad("no tiene pasos".into());
        }
        let mut names = HashSet::new();
        for s in &self.steps {
            if s.name.trim().is_empty() {
                return bad("un paso no tiene nombre".into());
            }
            if !names.insert(s.name.as_str()) {
                return bad(format!("paso repetido: {}", s.name));
            }
            if s.agent.trim().is_empty() || s.prompt.trim().is_empty() {
                return bad(format!("{}: faltan agent o prompt", s.name));
            }
            if s.mode == Mode::Auto {
                let b = s
                    .budget
                    .as_ref()
                    .map(BudgetConfig::budget)
                    .unwrap_or_default();
                if b.max_turns.is_none() && b.max_tokens.is_none() && b.max_active.is_none() {
                    return bad(format!("{}: un paso auto necesita presupuesto", s.name));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lo_sustituido_no_se_vuelve_a_sustituir() {
        let s = Step {
            name: "s".into(),
            agent: "a".into(),
            prompt: "{{ {{prev}} | {{input}} {{x}}".into(),
            mode: Mode::default(),
            budget: None,
            require: None,
        };
        assert_eq!(
            s.render("dice {{input}}", "ENTRADA"),
            "{{ dice {{input}} | ENTRADA {{x}}"
        );
    }

    #[test]
    fn un_paso_no_amplia_el_presupuesto_de_la_configuracion() {
        let p = Pipeline::parse(
            r#"{"name":"f","steps":[
                {"name":"a","agent":"x","prompt":"p","budget":{"max_turns":999,"max_seconds":30}},
                {"name":"b","agent":"x","prompt":"p","budget":{}},
                {"name":"c","agent":"x","prompt":"p"}]}"#,
            "x",
        )
        .unwrap();
        let outer = BudgetConfig {
            max_turns: Some(10),
            max_tokens: Some(500),
            max_seconds: None,
        };
        let b = p.steps[0].effective_budget(&outer);
        assert_eq!(b.max_turns, Some(10), "no amplía");
        assert_eq!(
            b.max_active,
            Some(std::time::Duration::from_secs(30)),
            "sí endurece"
        );
        assert_eq!(b.max_tokens, Some(500), "hereda lo que no trae");
        // Un presupuesto vacío no quita los topes.
        assert_eq!(p.steps[1].effective_budget(&outer), outer.budget());
        assert_eq!(p.steps[2].effective_budget(&outer), outer.budget());
    }

    const OK: &str = r#"{"name":"f","steps":[
        {"name":"plan","agent":"agy","prompt":"Planea {{input}}","mode":"semi"},
        {"name":"impl","agent":"opencode","prompt":"Hazlo:\n{{prev}}","mode":"auto","budget":{"max_turns":2}},
        {"name":"rev","agent":"agy","prompt":"Revisa","require":"LISTO"}]}"#;

    #[test]
    fn parsea_y_sustituye() {
        let p = Pipeline::parse(OK, "x").unwrap();
        assert_eq!(p.steps.len(), 3);
        assert_eq!(p.steps[0].mode, Mode::Semi);
        assert_eq!(p.steps[2].mode, Mode::Manual);
        assert_eq!(p.steps[0].render("", "un login"), "Planea un login");
        assert_eq!(p.steps[1].render("paso 1", ""), "Hazlo:\npaso 1");
        assert!(p.steps[2].passes("todo LISTO"));
        assert!(!p.steps[2].passes("falta"));
        assert!(p.steps[0].passes("lo que sea"));
        assert!(p.steps[0].mode.gated() && !p.steps[1].mode.gated());
    }

    #[test]
    fn rechaza_lo_invalido() {
        let cases = [
            r#"{"name":"f","steps":[]}"#,
            r#"{"name":"f","steps":[{"name":"a","agent":"x","prompt":"p"},{"name":"a","agent":"x","prompt":"p"}]}"#,
            r#"{"name":"f","steps":[{"name":"a","agent":"x","prompt":"p","mode":"auto"}]}"#,
            r#"{"name":"f","steps":[{"name":"a","agent":"","prompt":"p"}]}"#,
            r#"{"name":"f","steps":[{"name":"a","agent":"x","prompt":"p","otro":1}]}"#,
            r#"{"name":"f","steps":[{"name":"a","agent":"x","prompt":"p","mode":"turbo"}]}"#,
        ];
        for c in cases {
            assert!(Pipeline::parse(c, "x").is_err(), "{c}");
        }
    }

    #[test]
    fn nombres_de_archivo_seguros() {
        let d = std::env::temp_dir();
        for n in ["../x", "a/b", "", ".oculto"] {
            assert!(
                matches!(Pipeline::load(&d, Some(n)), Err(PipelineError::Invalid(_))),
                "{n}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rechaza_enlace_fuera_y_fifo_en_pipeline() {
        use std::os::unix::fs::symlink;
        let root = crate::workspace::testutil::TempDir::new("pipe-sec");
        let out = crate::workspace::testutil::TempDir::new("pipe-sec-out");
        std::fs::create_dir_all(root.path().join(".wari")).unwrap();
        let outside = out.path().join("p.json");
        std::fs::write(&outside, OK).unwrap();
        symlink(&outside, root.path().join(".wari/pipeline.json")).unwrap();
        assert!(matches!(
            Pipeline::load(root.path(), None),
            Err(PipelineError::Invalid(_))
        ));
        std::fs::remove_file(root.path().join(".wari/pipeline.json")).unwrap();
        let fifo = root.path().join(".wari/pipeline.json");
        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(matches!(
                Pipeline::load(root.path(), None),
                Err(PipelineError::Invalid(_))
            ));
        }
    }
}
