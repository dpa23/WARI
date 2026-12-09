//! Detección de bucles (paridad con `internal/orch/loop.go` del Go).
//!
//! - `SameTool`: la misma herramienta con los mismos argumentos N veces
//!   seguidas en un turno.
//! - `IdleTurns`: N turnos seguidos sin cambios de archivo (solo agentes que
//!   pueden editar).
//!
//! Al detectar, los contadores se reinician: hacen falta otras N repeticiones
//! para volver a avisar.

/// Límites. `0` usa el valor por omisión (3); un valor negativo desactiva la señal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoopLimits {
    pub same_tool: i32,
    pub idle_turns: i32,
}

const DEFAULT_LIMIT: u32 = 3;

fn resolve(n: i32) -> Option<u32> {
    match n {
        0 => Some(DEFAULT_LIMIT),
        n if n < 0 => None,
        n => Some(n as u32),
    }
}

/// Qué bucle se detectó.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopKind {
    /// Misma herramienta y argumentos `count` veces seguidas.
    Tool { tool: String, count: u32 },
    /// `count` turnos seguidos sin cambiar archivos.
    Turns { count: u32 },
}

/// Estado de detección de un agente.
#[derive(Debug, Default)]
pub struct LoopDetector {
    limits: LoopLimits,
    last_key: Option<String>,
    run: u32,
    idle_turns: u32,
    turn_edited: bool,
}

impl LoopDetector {
    pub fn new(limits: LoopLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Registra una llamada a herramienta. `input` es JSON; se compacta para
    /// que el espaciado no distinga llamadas.
    pub fn note_tool_call(&mut self, name: &str, input: &serde_json::Value) -> Option<LoopKind> {
        let n = resolve(self.limits.same_tool)?;
        let key = format!("{name}\0{input}");
        if self.last_key.as_deref() == Some(&key) {
            self.run += 1;
        } else {
            self.last_key = Some(key);
            self.run = 1;
        }
        if self.run < n {
            return None;
        }
        self.last_key = None;
        self.run = 0;
        Some(LoopKind::Tool {
            tool: name.to_string(),
            count: n,
        })
    }

    /// Marca que el turno en curso cambió (o propuso cambiar) un archivo.
    pub fn note_edit(&mut self) {
        self.turn_edited = true;
    }

    /// Fin de turno. `can_edit` es si el agente puede editar archivos.
    pub fn note_turn_end(&mut self, can_edit: bool) -> Option<LoopKind> {
        let edited = std::mem::take(&mut self.turn_edited);
        self.last_key = None;
        self.run = 0;
        let n = resolve(self.limits.idle_turns)?;
        if !can_edit {
            return None;
        }
        if edited {
            self.idle_turns = 0;
            return None;
        }
        self.idle_turns += 1;
        if self.idle_turns >= n {
            self.idle_turns = 0;
            return Some(LoopKind::Turns { count: n });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tres_llamadas_identicas_son_bucle() {
        let mut d = LoopDetector::new(LoopLimits::default());
        let a = json!({"path": "a.rs"});
        assert_eq!(d.note_tool_call("read", &a), None);
        assert_eq!(d.note_tool_call("read", &a), None);
        assert_eq!(
            d.note_tool_call("read", &a),
            Some(LoopKind::Tool {
                tool: "read".into(),
                count: 3
            })
        );
        // reinicia: hacen falta otras tres
        assert_eq!(d.note_tool_call("read", &a), None);
    }

    #[test]
    fn argumentos_distintos_cortan_la_racha() {
        let mut d = LoopDetector::new(LoopLimits::default());
        d.note_tool_call("read", &json!({"p": 1}));
        d.note_tool_call("read", &json!({"p": 1}));
        assert_eq!(d.note_tool_call("read", &json!({"p": 2})), None);
        assert_eq!(d.note_tool_call("read", &json!({"p": 2})), None);
    }

    #[test]
    fn el_espaciado_del_json_no_cuenta() {
        let a: serde_json::Value = serde_json::from_str("{\"a\": 1,  \"b\": 2}").unwrap();
        let b: serde_json::Value = serde_json::from_str("{\"a\":1,\"b\":2}").unwrap();
        let mut d = LoopDetector::new(LoopLimits {
            same_tool: 2,
            idle_turns: 0,
        });
        assert_eq!(d.note_tool_call("t", &a), None);
        assert!(d.note_tool_call("t", &b).is_some());
    }

    #[test]
    fn turnos_sin_cambios() {
        let mut d = LoopDetector::new(LoopLimits::default());
        assert_eq!(d.note_turn_end(true), None);
        assert_eq!(d.note_turn_end(true), None);
        assert_eq!(d.note_turn_end(true), Some(LoopKind::Turns { count: 3 }));
    }

    #[test]
    fn un_cambio_reinicia_y_solo_editores_cuentan() {
        let mut d = LoopDetector::new(LoopLimits::default());
        d.note_turn_end(true);
        d.note_turn_end(true);
        d.note_edit();
        assert_eq!(d.note_turn_end(true), None);
        for _ in 0..5 {
            assert_eq!(d.note_turn_end(false), None);
        }
    }

    #[test]
    fn negativo_desactiva() {
        let mut d = LoopDetector::new(LoopLimits {
            same_tool: -1,
            idle_turns: -1,
        });
        for _ in 0..10 {
            assert_eq!(d.note_tool_call("x", &json!(null)), None);
            assert_eq!(d.note_turn_end(true), None);
        }
    }
}
