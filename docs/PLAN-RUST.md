# WARI en Rust: orquestador ACP (`acp-orchestrator`)

Plan de ingeniería. Sustituye la versión didáctica anterior. El Go queda congelado en el tag `v0-go-tui` y es la referencia de comportamiento (`git show v0-go-tui:internal/proc/proc_unix.go`).

**Estado (2026-12-10):** R0–R10 terminadas; detalle en `docs/progress.md`. Tras probar R0–R7 en Zed, el autor pidió más: R8–R10 (abajo). Desviaciones respecto de este plan, con su motivo en `docs/decisions.md`:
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
| R8 | El harness completo de cada agente desde Zed (ver 3.1) | E2E con un hijo falso: Zed ve sus comandos, opciones y modos; `/cmd` llega tal cual; `set_config_option` llega al hijo; cambiar de agente cambia las opciones. Real: `/usage` de claude-agent-acp a través de WARI |
| R9 | Agentes que se hablan: servidor MCP de WARI (ver 3.2) | E2E: un hijo pide trabajo a otro por MCP con `max_active` 1 sin bloquearse; el encargado edita un archivo del que espera; cancelar en Zed cancela el árbol. Real: claude encarga a agy u opencode |
| R10 | Modo auto por omisión (ver 3.3) | Un mensaje sin destino va al agente principal con el preámbulo; el autor lo prueba en Zed |

### 3.1. R8: harness completo

Tras probar R0–R7, el autor pidió el harness entero de cada agente (comandos como `/usage`, herramientas, modos, modelos, subagentes) y que el `@` funcione. El `@` tecleado en Zed choca con su menú de menciones, que puede convertirlo en un enlace a un archivo; por eso se anuncian comandos `/`.

- **Sur:** `acp_south::harness::Hub`, compartido por el lanzador y el norte. Por agente guarda:
  - Sus comandos, sus opciones de sesión y sus modos. Se capturan también fuera de un turno: `available_commands_update` llega justo después de `session/new`.
  - Sus capacidades.
  - Un canal para `session/set_config_option` y `session/set_mode`.
- **Sur, servidores MCP:** cada `session/new` lleva los servidores MCP que da un gancho del lanzador: los que Zed pasó a la sesión y el de WARI (R9). Los `http`/`sse` se quitan si el hijo no los admite.
- **Orch:** `Handle::start(spec)` lanza un agente sin turno; queda en reposo y no ocupa cupo.
- **Norte, sesión:**
  - Cada sesión de Zed tiene un agente actual: Auto o un perfil.
  - Al abrirla se lanza el actual para conocer sus comandos y opciones.
  - El registro de perfiles se calcula una vez.
- **Norte, opciones (en orden):**
  - Primero «Agente» de WARI (`wari.agent`, categoría `mode`): Auto y cada agente instalado.
  - Después, las del agente actual tal cual (modelo, esfuerzo, velocidad, su propio modo…).
  - Los `modes` de la sesión son los mismos agentes, para clientes sin opciones de sesión.
  - Cada cambio del hijo llega a Zed como `config_option_update`, con la lista completa.
- **Norte, comandos anunciados:** `/wari`, un `/<perfil>` por agente instalado y los del agente actual.
- **Norte, enrutado:**
  - `/<perfil> texto` y `@<perfil> texto` van a ese agente; con `@claude /usage`, el texto `/usage` llega tal cual.
  - Otro `/cmd` va al agente actual.
  - Las menciones de archivo (`resource_link`) pasan como enlace en el texto.

### 3.2. R9: agentes que se hablan

- **Puente `wari mcp`:**
  - Es el servidor MCP (stdio) que WARI pasa a cada hijo.
  - Une la entrada y la salida del hijo con WARI por TCP en `127.0.0.1`.
  - La dirección y un token por agente van en variables de entorno; el token identifica al que llama.
  - El puente vive en el grupo de procesos del hijo y muere con él.
- **Servidor MCP del norte:** JSON-RPC 2.0, sin dependencias nuevas. Herramientas:
  - `agents`: agentes, descripción y estado en esta sesión.
  - `ask(agent, message)`: un turno del otro agente en la misma sesión de Zed. Espera y devuelve su texto y los archivos que cambió.
  - Sin `wait`: los clientes hacen varias llamadas a la vez y las largas mandan progreso.
  - `notifications/cancelled` cancela el turno encargado.
- **Reglas del encargo:**
  - Una instancia por perfil y sesión.
  - Si está ocupada, el encargo espera.
  - Pedir a quien espera la respuesta de uno mismo (ciclo) es error.
  - Profundidad máxima de 3.
- **Orch, `delegate(padre, hijo)`/`undelegate`:**
  - El padre que espera cede su cupo y su reloj de presupuesto no corre.
  - Al volver, recupera un cupo, esperando si hace falta.
  - El encargado puede editar archivos de un antepasado que espera: la propiedad pasa y vuelve al terminar su turno. Así no hay bloqueos con `max_active` 1 ni por propiedad.
- **Norte, flujo visible en Zed:**
  - Cada encargo es una tarjeta «claude → agy: …» con el texto del encargado.
  - Sus herramientas se ven con su nombre delante.
  - Sus pausas se preguntan.
  - Cancelar el turno en Zed cancela todo el árbol.

### 3.3. R10: modo auto

- Por omisión, el agente actual es Auto: el principal es `lead` de la configuración o el primero instalado de claude, codex, opencode, agy y cursor, en ese orden.
- El primer mensaje normal al principal lleva un preámbulo breve con los agentes disponibles (descripción configurable por agente) y cómo usar `ask`. Las `instructions` del servidor MCP dicen lo mismo.
- Los comandos `/` nunca llevan preámbulo.

## 4. Verificaciones obligatorias (no suponer)

- Firmas del SDK 5.7 (`Agent`, `Client`, `Send` frente a `!Send`): leer `cargo doc`/fuente al empezar R4.
- Si `process` del SDK usa `async-process` no da `process_group(0)`: se conecta el `Client` a los pipes de `proc`.
- Capacidades reales de `opencode acp` y `agy acp` (fs, terminal, permisos): grabar `initialize` sanitizado en `testdata/acp/` y anotar en `decisions.md`. `agy acp` existe (agy 1.5.27).
- Cómo renderiza Zed las opciones de `request_permission`.

## 5. Reparto de trabajo

El líder (Claude) define contratos y firma módulos de procesos y concurrencia; subagentes implementan módulos con carpeta propia; `agy` (Gemini, modo plan, en herdr) revisa. Solo el líder hace commit. Máximo 2 agentes a la vez y un solo `cargo` a la vez (2 núcleos, 5,6 GB; `jobs = 2`).
