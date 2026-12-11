//! Skills (`SKILL.md`) como comandos `/skill:<nombre>` para los agentes que
//! no las tienen instaladas (opencode, cursor…).
//!
//! Se leen de `~/.agents/skills`, `~/.claude/skills` y las mismas carpetas
//! del proyecto; solo se inyecta en el turno la que el usuario invoca.

use std::path::{Path, PathBuf};

/// Tope de lo que se inyecta de una skill.
const MAX_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    file: PathBuf,
}

/// Carpetas donde buscar, de más a menos prioritaria: gana la primera con
/// el mismo nombre.
pub fn dirs(home: Option<&Path>, project: &Path) -> Vec<PathBuf> {
    let mut v = vec![
        project.join(".agents/skills"),
        project.join(".claude/skills"),
    ];
    if let Some(h) = home {
        v.push(h.join(".agents/skills"));
        v.push(h.join(".claude/skills"));
    }
    v
}

pub fn scan(dirs: &[PathBuf]) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        let mut found: Vec<Skill> = rd
            .flatten()
            .filter_map(|e| {
                let dir = e.file_name().to_string_lossy().into_owned();
                valid_name(&dir).then_some(())?;
                let file = e.path().join("SKILL.md");
                let text = read_capped(&file)?;
                let (front, _) = split(&text);
                Some(Skill {
                    description: field(front, "description").unwrap_or_default(),
                    name: dir,
                    file,
                })
            })
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        for s in found {
            if !out.iter().any(|o| o.name == s.name) {
                out.push(s);
            }
        }
    }
    out
}

/// Nombres de carpeta seguros: sin separadores ni `..`.
fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !n.starts_with('.')
}

fn read_capped(p: &Path) -> Option<String> {
    use std::io::Read;
    let mut s = String::new();
    std::fs::File::open(p)
        .ok()?
        .take(MAX_BYTES as u64)
        .read_to_string(&mut s)
        .ok()?;
    Some(s)
}

/// `(cabecera, cuerpo)` de un `SKILL.md` con frontmatter `---`.
fn split(text: &str) -> (&str, &str) {
    let Some(rest) = text.strip_prefix("---\n") else {
        return ("", text);
    };
    match rest.split_once("\n---") {
        Some((front, body)) => (front, body.trim_start_matches(['\n', '-'])),
        None => ("", text),
    }
}

fn field(front: &str, key: &str) -> Option<String> {
    front.lines().find_map(|l| {
        let v = l.strip_prefix(key)?.strip_prefix(':')?.trim();
        Some(v.trim_matches(['"', '\'']).to_string())
    })
}

impl Skill {
    /// Texto para el turno: las instrucciones y la tarea del usuario.
    pub fn prompt(&self, task: &str) -> Option<String> {
        let text = read_capped(&self.file)?;
        let (_, body) = split(&text);
        let dir = self.file.parent()?.display();
        let task = if task.trim().is_empty() {
            "(sin tarea concreta: aplica la skill a lo que se estaba haciendo)"
        } else {
            task.trim()
        };
        Some(format!(
            "Sigue la skill «{}» (sus archivos auxiliares están en {dir}).\n\n<skill>\n{}\n</skill>\n\nTarea: {task}",
            self.name,
            body.trim()
        ))
    }
}

/// Si `text` invoca `/skill:<nombre> …`: `Some(Ok(prompt))`, o `Some(Err)`
/// con el aviso si no existe. `None` si no es una skill.
pub fn expand(text: &str, skills: &[Skill]) -> Option<Result<String, String>> {
    let rest = text.trim().strip_prefix("/skill:")?;
    let (name, task) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let Some(s) = skills.iter().find(|s| s.name == name) else {
        return Some(Err(format!("No hay una skill llamada «{name}».")));
    };
    Some(
        s.prompt(task)
            .ok_or_else(|| format!("No pude leer la skill «{name}».")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wari-skills-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn skill(root: &Path, name: &str, desc: &str, body: &str) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn lee_nombre_descripcion_y_gana_la_primera_carpeta() {
        let (a, b) = (tmp("a"), tmp("b"));
        skill(&a, "tdd", "del proyecto", "uno");
        skill(&b, "tdd", "del usuario", "dos");
        skill(&b, "otra", "otra skill", "tres");
        let s = scan(&[a.clone(), b.clone()]);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].description, "del proyecto");
        assert!(s.iter().any(|s| s.name == "otra"));
    }

    #[test]
    fn el_prompt_lleva_el_cuerpo_sin_frontmatter_y_la_tarea() {
        let d = tmp("p");
        skill(&d, "tdd", "x", "Haz el ciclo rojo-verde.");
        let s = scan(&[d]);
        let p = expand("/skill:tdd arregla el login", &s).unwrap().unwrap();
        assert!(p.contains("Haz el ciclo rojo-verde."));
        assert!(p.contains("Tarea: arregla el login"));
        assert!(!p.contains("description:"));
    }

    #[test]
    fn no_skill_o_desconocida() {
        let d = tmp("n");
        skill(&d, "tdd", "x", "y");
        let s = scan(&[d]);
        assert!(expand("hola", &s).is_none());
        assert!(expand("/skill:nada", &s).unwrap().is_err());
    }

    #[test]
    fn ignora_nombres_peligrosos_y_acota_el_tamano() {
        let d = tmp("s");
        skill(&d, "ok", "x", &"a".repeat(MAX_BYTES * 2));
        std::fs::create_dir_all(d.join(".oculta")).unwrap();
        let s = scan(&[d]);
        assert_eq!(s.len(), 1);
        assert!(s[0].prompt("t").unwrap().len() < MAX_BYTES + 400);
        assert!(!valid_name("../x") && !valid_name("a/b") && !valid_name(""));
    }
}
