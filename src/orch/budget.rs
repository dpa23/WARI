//! Presupuestos por agente: turnos, tokens y tiempo con un turno corriendo.
//! El tiempo en cola, en pausa o entre turnos no cuenta.

use std::time::Duration;

/// Límites de un agente. `None` significa sin límite.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Budget {
    pub max_turns: Option<u32>,
    pub max_tokens: Option<u64>,
    pub max_active: Option<Duration>,
}

/// Qué límite se agotó.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exceeded {
    Turns,
    Tokens,
    Time,
}

impl std::fmt::Display for Exceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Exceeded::Turns => "turnos",
            Exceeded::Tokens => "tokens",
            Exceeded::Time => "tiempo activo",
        })
    }
}

/// Consumo acumulado de un agente.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub turns: u32,
    pub tokens: u64,
    pub active: Duration,
}

impl Usage {
    /// Primer límite agotado, si lo hay. Los turnos se comprueban antes de
    /// empezar uno (`turns >= max` impide otro); tokens y tiempo, en cuanto
    /// se superan.
    pub fn exceeded(&self, b: &Budget) -> Option<Exceeded> {
        if b.max_turns.is_some_and(|m| self.turns >= m) {
            return Some(Exceeded::Turns);
        }
        if b.max_tokens.is_some_and(|m| self.tokens >= m) {
            return Some(Exceeded::Tokens);
        }
        if b.max_active.is_some_and(|m| self.active >= m) {
            return Some(Exceeded::Time);
        }
        None
    }

    /// Tiempo activo que le queda a un turno en curso, para armar un plazo.
    pub fn time_left(&self, b: &Budget) -> Option<Duration> {
        b.max_active.map(|m| m.saturating_sub(self.active))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sin_limites_nunca_se_agota() {
        let u = Usage {
            turns: 99,
            tokens: 1 << 40,
            active: Duration::from_secs(1 << 20),
        };
        assert_eq!(u.exceeded(&Budget::default()), None);
    }

    #[test]
    fn cada_limite_se_detecta() {
        let b = Budget {
            max_turns: Some(2),
            max_tokens: Some(100),
            max_active: Some(Duration::from_secs(5)),
        };
        let mut u = Usage::default();
        assert_eq!(u.exceeded(&b), None);
        u.tokens = 100;
        assert_eq!(u.exceeded(&b), Some(Exceeded::Tokens));
        u = Usage {
            active: Duration::from_secs(5),
            ..Usage::default()
        };
        assert_eq!(u.exceeded(&b), Some(Exceeded::Time));
        u = Usage {
            turns: 2,
            ..Usage::default()
        };
        assert_eq!(u.exceeded(&b), Some(Exceeded::Turns));
    }

    #[test]
    fn tiempo_restante_no_baja_de_cero() {
        let b = Budget {
            max_active: Some(Duration::from_secs(3)),
            ..Budget::default()
        };
        let u = Usage {
            active: Duration::from_secs(10),
            ..Usage::default()
        };
        assert_eq!(u.time_left(&b), Some(Duration::ZERO));
    }
}
