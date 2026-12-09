# WARI en Rust: orquestador ACP (`acp-orchestrator`)

Plan de ingeniería. Sustituye la versión didáctica anterior. El Go queda congelado en el tag `v0-go-tui` y es la referencia de comportamiento (`git show v0-go-tui:internal/proc/proc_unix.go`).

**Estado (2026-12-09):** R0–R7 terminadas; detalle en `docs/progress.md`. Desviaciones respecto de este plan, con su motivo en `docs/decisions.md`:
- Se añadieron instantáneas git por turno: los agentes reales escriben por su cuenta.
- El watcher (`notify`) no está conectado.
- No se ofrece `terminal` a los hijos.
- No hay worktrees por agente.

## 1. Qué se construye

Un binario `wari acp` que Zed lanza como **agente ACP** (cara norte) y que por detrás supervisa **agentes ACP hijos** (cara sur: `opencode acp`, `agy acp`, `claude-agent-acp`, `codex-acp`). El valor está en lo que Zed no hace:

- Procesos: cada hijo en su grupo, `SIGSTOP`/`SIGCONT` reales, cierre escalonado (`SIGTERM`, gracia, `SIGKILL`), cero huérfanos aunque Zed muera.
- Supervisión: cupo de agentes activos (`max_active`, 2 por omisión), cola FIFO, presupuestos de turnos/tokens/tiempo, detección de bucles.
- Propiedad de archivos: las escrituras que el hijo delega por `fs/write_text_file` pasan por `OwnerTable` y checkpoint **antes** de tocar disco; `notify` atribuye las que se hacen por fuera.
- Pipelines con gates (`.wari/pipeline.json`) que piden aprobación con `session/request_permission`.

```
Zed ⇄ (stdio, ACP) ⇄ acp_north ⇄ orch (actor) ⇄ acp_south ⇄ (stdio, ACP) ⇄ agente hijo
                                     │                 └── proc (grupo de procesos)
                                     └── workspace (owner, checkpoint, watcher, worktree)
```

## 2. Diseño

- Crate único `wari` (lib + bin), Rust estable, edición 2024. Tokio multihilo, `nix` para señales, `thiserror`, `serde`/`serde_json`, `tracing`, `notify`, `sha2`. SDK: `agent-client-protocol` 5.7 (verificado en crates.io; las versiones `3.x` que citaba el borrador eran antiguas).
- **Actor, no mutex:** `orch` es una tarea que posee todo el estado; se le habla por `mpsc` con `oneshot` de respuesta y emite `broadcast<Update>`. Nada de `Arc<Mutex>` cruzando `.await`.
- `editor` y `acp_south` no se importan: `acp_north` y `orch` los unen con mensajes.
- Código de plataforma en `cfg(unix)`/`cfg(windows)`; el stub de Windows solo compila.
- Logs por `stderr` (stdout es el canal ACP; nunca se imprime nada más en él).

```
src/
  main.rs lib.rs config.rs error.rs
  proc/        mod.rs unix.rs windows.rs      # Spec, Process, pause/resume/kill, TailBuffer
  workspace/   owner.rs checkpoint.rs watcher.rs worktree.rs
  orch/        mod.rs actor.rs budget.rs loop_detect.rs pipeline.rs
  acp_north/   mod.rs commands.rs             # agente hacia Zed, `@agente` y `/wari ...`
  acp_south/   mod.rs broker.rs registry.rs   # cliente hacia hijos, fs/terminal/permisos
tests/         # integración con agentes ACP simulados (bin de prueba) y sin red
testdata/acp/  # handshakes reales sanitizados
```

## 3. Fases y aceptación

Una fase cierra con `scripts/check.sh` en verde (`cargo fmt --check`, `clippy -D warnings`, `cargo test`, `scripts/orphans.sh` vacío).

| Fase | Entrega | Aceptación |
|---|---|---|
| R0 | Toolchain, crate, `check.sh`, CI, docs | `cargo build` limpio |
| R1 | `proc`: grupo propio, pause/resume, kill escalonado, cola de stderr | tests con árbol de procesos real: sin descendientes vivos tras kill/EOF/drop |
| R2 | `workspace`: `OwnerTable`, checkpoints SHA-256 y reversión, watcher | tests de choque, reversión byte a byte, escritura atómica |
| R3 | `orch`: actor, cupo, cola FIFO, presupuestos, bucles | tests deterministas con reloj y agentes falsos |
| R4 | `acp_north` con agente eco; registro en Zed | `initialize`/`session/new`/`prompt` por stdio en test de caja negra |
| R5 | `acp_south`: cliente por hijo sobre `proc`, broker `fs`/`terminal`/permisos | hijo simulado delega escritura: checkpoint antes de escribir |
| R6 | Norte+orch+sur: `@agente`, `/wari status|pause|resume|stop` | E2E con `opencode acp` y `agy acp` reales |
| R7 | Pipelines con gates por `request_permission`, revert, worktrees | pipeline de 3 pasos con rechazo y reversión; bucle detectado y pausado |

## 4. Verificaciones obligatorias (no suponer)

- Firmas del SDK 5.7 (`Agent`, `Client`, `Send` frente a `!Send`): leer `cargo doc`/fuente al empezar R4.
- Si `process` del SDK usa `async-process` no da `process_group(0)`: se conecta el `Client` a los pipes de `proc`.
- Capacidades reales de `opencode acp` y `agy acp` (fs, terminal, permisos): grabar `initialize` sanitizado en `testdata/acp/` y anotar en `decisions.md`. `agy acp` existe (agy 1.5.27).
- Cómo renderiza Zed las opciones de `request_permission`.

## 5. Reparto de trabajo

El líder (Claude) define contratos y firma módulos de procesos y concurrencia; subagentes implementan módulos con carpeta propia; `agy` (Gemini, modo plan, en herdr) revisa. Solo el líder hace commit. Máximo 2 agentes a la vez y un solo `cargo` a la vez (2 núcleos, 5,6 GB; `jobs = 2`).
