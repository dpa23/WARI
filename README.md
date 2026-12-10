# WARI

Orquestador de agentes ACP para [Zed](https://zed.dev), escrito en Rust. `wari acp` aparece en el panel de agentes de Zed como un agente más. Por detrás lanza y supervisa otros agentes ACP: `opencode acp`, `agy acp`, `claude-agent-acp` y `codex-acp`.

> El editor TUI en Go anterior vive en el tag `v0-go-tui` (`git checkout v0-go-tui`), con su propio README.

## Qué añade a Zed

- **Procesos bajo control.** Cada agente corre en su propio grupo de procesos, con pausa real (`SIGSTOP`) y cierre escalonado. No quedan huérfanos aunque WARI o Zed mueran de golpe.
- **Cupo y cola.** Como máximo `max_active` agentes trabajan a la vez (2 por omisión); el resto espera en cola.
- **Presupuestos** de turnos, tokens y tiempo por agente. Al agotarse, el agente se detiene y avisa.
- **Detección de bucles.** Si un agente repite la misma herramienta con los mismos argumentos, o encadena turnos sin cambiar nada, WARI lo pausa y pregunta en Zed qué hacer.
- **Propiedad de archivos.** Dos agentes no editan el mismo archivo a la vez: el segundo se pausa y WARI avisa del choque.
- **Checkpoints por turno.** `/wari diff` muestra lo que cambió un agente en un turno y `/wari revert` lo deshace. Funciona también con lo que el agente escribe por su cuenta, gracias a una instantánea git del inicio de cada turno.
- **Pipelines** de varios pasos y agentes, con aprobación entre pasos.

## Requisitos

- Linux. macOS compila y pasa la CI, con una recolección de procesos degradada (ver límites); en Windows solo compila.
- Rust 1.88 o posterior para compilar.
- Zed con agentes externos (ACP).
- Al menos un agente ACP instalado y con sesión iniciada: `opencode`, `agy`, `claude-agent-acp` o `codex-acp`. `/wari agents` muestra cuáles encuentra en el `PATH`.
- `git` (recomendado): sin él, revertir lo que un agente escribe por su cuenta no es fiable.

## Instalación

```sh
cargo install --path . --locked
```

El binario queda en `~/.cargo/bin/wari`. Si tienes el `wari` en Go en `~/.local/bin`, no lo pisa: Zed usa la ruta absoluta.

## Registro en Zed

En `~/.config/zed/settings.json`:

```jsonc
"agent_servers": {
  "wari": {
    "type": "custom",
    "command": "/home/<usuario>/.cargo/bin/wari",
    "args": ["acp"],
    "env": {}
  }
}
```

Después abre el panel de agentes, crea un hilo nuevo y elige **wari**. WARI supervisa la carpeta en la que Zed lo lanza, que es la raíz del proyecto; si una sesión llega con otra carpeta, avisa en el primer mensaje. Con `dev: open acp logs` ves el tráfico entre Zed y WARI. Los registros de WARI van a stderr: stdout es el canal ACP.

## Uso

En el chat del hilo de WARI:

| Escribe | Qué hace |
|---|---|
| `@opencode texto` | Manda el texto a ese agente; lo crea si no existe. Sin `@`, va al último agente. |
| `/wari status` | Estado, turnos, tokens y tiempo de cada agente. |
| `/wari agents` | Perfiles instalados. |
| `/wari pause N` · `/wari resume N` · `/wari stop N` | Controla al agente N. |
| `/wari diff N [turno]` | Archivos que cambió el agente N (último turno por omisión). |
| `/wari revert N [turno] [--force]` | Deshace lo que escribió. Sin `--force`, se niega si alguien más cambió esos archivos después. |
| `/wari pipeline [@nombre] texto` | Corre `.wari/pipeline.json` (o `.wari/pipelines/<nombre>.json`). |
| `/wari` | Ayuda. |

Ejemplo:

```text
@opencode añade validación de correo al formulario de alta
@agy revisa lo que cambió opencode y dime si falta algún caso
/wari status
/wari diff 1
/wari revert 1
```

Cuando un agente se pausa (por un bucle, un choque o `/wari pause`), Zed pregunta si reanudarlo o cancelar el turno. Los permisos que piden los agentes también se preguntan en Zed, salvo que la configuración diga otra cosa.

## Configuración

Todo es opcional. Hay dos niveles:

- **Usuario (`~/.config/wari/config.json`, o la ruta en `$WARI_CONFIG`):** de confianza; admite todos los campos, incluidos `agents` y `permissions: "allow"`.
- **Proyecto (`.wari/config.json` en la raíz):** puede venir en un repositorio ajeno, así que solo puede elegir `default_agent` y endurecer lo demás: bajar `max_active` y los topes de `budget`, `permissions: "deny"` y `snapshots: true`. Si intenta definir `agents`, relajar `permissions` o quitar las instantáneas, WARI lo ignora y avisa en el chat. Un cupo o un tope más alto que el vigente se queda en el vigente.

```json
{
  "max_active": 2,
  "default_agent": "opencode",
  "permissions": "forward",
  "snapshots": true,
  "budget": { "max_turns": 20, "max_tokens": 500000, "max_seconds": 900 },
  "agents": { "mio": { "command": "mi-agente", "args": ["--acp"] } }
}
```

| Campo | Por omisión | Significado |
|---|---|---|
| `max_active` | `2` | Agentes trabajando a la vez. |
| `default_agent` | el primero instalado | Agente para el texto sin `@` en una sesión nueva. |
| `permissions` | `forward` | Permisos de los agentes: `forward` (se preguntan en Zed), `allow` (solo en configuración de usuario) o `deny` (se rechazan). |
| `snapshots` | `true` | Instantánea git al empezar cada turno. |
| `budget` | sin límites | Topes por agente: turnos, tokens y segundos de trabajo. |
| `agents` | — | Perfiles extra o que reemplazan a los integrados (`opencode`, `agy`, `claude`, `codex`); solo en configuración de usuario. |

### Pipelines

`.wari/pipeline.json`:

```json
{ "name": "feature",
  "steps": [
    { "name": "plan", "agent": "agy", "prompt": "Planea: {{input}}", "mode": "semi" },
    { "name": "impl", "agent": "opencode", "prompt": "Implementa:\n{{prev}}",
      "mode": "auto", "budget": { "max_turns": 3, "max_seconds": 600 } },
    { "name": "review", "agent": "agy", "prompt": "Revisa los cambios", "require": "LISTO" } ] }
```

- `{{input}}` es lo que escribiste tras `/wari pipeline`; `{{prev}}`, la respuesta del paso anterior.
- Con `manual` (por omisión) y `semi`, al terminar un paso que no es el último Zed pregunta si seguir, revertir el paso o parar. `auto` sigue sin preguntar y exige presupuesto.
- `require`: la respuesta del paso debe contener ese texto para pasar.
- El `budget` de un paso solo endurece los topes de la configuración, nunca los amplía: el pipeline es del proyecto.
- Los topes son por agente y cada paso es un agente: un pipeline de N pasos puede gastar hasta N veces el tope, y los pasos `auto` no preguntan entre sí. Antes de lanzar un pipeline ajeno, léelo. Se puede parar en cualquier momento desde Zed.

## Agentes probados

| Agente | Cómo escribe | Resultado |
|---|---|---|
| opencode 2.0.18 | Escribe el archivo y después llama a `fs/write_text_file` con el mismo contenido. | Editar, `diff` y `revert` funcionan. |
| agy 1.5.27 | No usa `fs/*`: lee y escribe por su cuenta e informa la ruta en sus herramientas. | Editar, `diff` y `revert` funcionan (en un repositorio git). |

El tráfico real, saneado, está en `testdata/acp/`.

## Límites conocidos

- Lo que un agente cambia por shell sin informarlo en sus herramientas no entra en los checkpoints, así que `revert` no lo deshace.
- Fuera de un repositorio git (o con `"snapshots": false`), el contenido previo se toma del disco. Si el agente ya escribió por su cuenta, `revert` no lo deshace. Lo mismo pasa con los archivos que git ignora.
- Si cambias un archivo en pleno turno y el agente lo reescribe por su cuenta, `revert` vuelve al estado del inicio del turno.
- Un proceso que se separa de su grupo con `setsid` escapa del control de WARI.
- En macOS el agente se recolecta antes de limpiar su grupo de procesos. En teoría, otro proceso podría reutilizar ese identificador de grupo en ese instante, pero en la práctica no ocurre.
- No se ofrece `terminal` a los agentes: ejecutan sus comandos por su cuenta.
- No hay worktrees por agente: el aislamiento entre agentes concurrentes lo dan la propiedad de archivos y los checkpoints.

## Desarrollo

```sh
source ~/.cargo/env
scripts/check.sh                 # fmt, clippy -D warnings y tests
cargo test <filtro>
cargo run --example acp_client -- --allow target/debug/wari acp -- "@opencode di hola" "/wari status"
scripts/orphans.sh <pgid>        # procesos que quedaron vivos de un grupo
```

`wari acp --echo` es un agente de eco para las pruebas: `tests/` lo usa como hijo y como agente de caja negra.

```text
src/proc        procesos: grupo propio, pausa, cierre escalonado, guardián
src/workspace   propiedad, checkpoints, instantáneas git, watcher
src/orch        supervisor (actor): cupo, cola, presupuestos, bucles, puerta de escritura
src/acp_north   wari acp hacia Zed: comandos, diálogos, pipelines
src/acp_south   cliente ACP hacia cada agente: broker de fs y permisos, tokens
```

Documentos: `docs/PLAN-RUST.md` (plan), `docs/decisions.md` (decisiones), `docs/progress.md` (estado), `AGENTS.md` (reglas para agentes).

## Licencia

AGPL-3.0. Ver `LICENSE`.
