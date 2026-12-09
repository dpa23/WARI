# AGENTS.md — WARI

Orquestador de agentes ACP en Rust (`wari acp`), pensado para usarse desde Zed. Supervisa agentes hijos (`opencode acp`, `agy acp`, …): procesos, cupos, presupuestos, bucles, propiedad de archivos y pipelines con gates. Plan: `docs/PLAN-RUST.md`. Decisiones: `docs/decisions.md`. Estado: `docs/progress.md`. El Go anterior vive en el tag `v0-go-tui`.

## Reglas
1. **Una fase a la vez** (R0…R7 del plan), cada una con su criterio de aceptación.
2. **Pequeño y verificable.** Un cambio lógico por commit. Antes de entregar: `scripts/check.sh` en verde.
3. **Tests primero en lo difícil:** procesos, supervisor, checkpoints, protocolo.
4. **No inventes flags ni formatos de las CLIs ni del SDK.** Ejecuta `<cli> --help`, lee el código del SDK en `~/.cargo/registry`, y graba handshakes reales sanitizados en `testdata/acp/`.
5. **Dependencias mínimas** (ver `Cargo.toml`). Otra requiere entrada en `docs/decisions.md`. Tests con `std`/`tokio` solamente.
6. **Procesos:** todo hijo en su propio grupo, terminable con sus descendientes (`src/proc`). Nada se da por terminado si `scripts/orphans.sh` muestra huérfanos.
7. **Nada destructivo sin confirmar.** Push solo a pedido del autor.
8. **stdout es el canal ACP:** nunca imprimas nada más en él; los logs van a stderr.

## Arquitectura
- `orch` es un actor: posee el estado y se le habla por mensajes; sin `Arc<Mutex>` cruzando `.await`. No conoce ACP ni procesos (usa `Driver`/`Launcher`).
- `acp_north` (hacia Zed) y `acp_south` (hacia hijos) se unen por `orch`.
- Plataforma en `cfg(unix)`/`cfg(windows)`.

## Trabajo con varios agentes
- Cada tarea declara sus carpetas; edita solo esas. Contratos (`orch/mod.rs`, `Cargo.toml`, `AGENTS.md`, `docs/decisions.md`) son del líder. Solo el líder hace commit.
- Un solo `cargo` a la vez (2 núcleos, 5,6 GB).

## Comandos
```sh
source ~/.cargo/env
scripts/check.sh                 # fmt, clippy -D warnings, test
cargo test <filtro>
scripts/orphans.sh <pgid>
```
