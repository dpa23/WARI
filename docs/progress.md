# Progreso

## Fase actual: orquestador ACP en Rust (rama `rust-acp`)
**R0–R10 del plan (`docs/PLAN-RUST.md`) terminadas.** Pendiente del autor: probar R8–R10 en Zed. R0–R7 se cerraron con `scripts/check.sh` en verde y sin huérfanos (`scripts/orphans.sh` sobre el grupo de un opencode real tras editar y revertir: "sin procesos"). Pruebas: 103 de librería, 4 del guardián, 29 del supervisor, 9 de la cara sur con un agente de eco y 21 de extremo a extremo con `wari acp`.

La rama está en GitHub y la CI pasa en Linux, macOS y Windows (2026-12-10). Pendiente del autor: probarlo en Zed (ya registrado).

### R0 — Arranque
- Crate `wari` (lib + bin, edición 2024, Rust ≥ 1.88), `scripts/check.sh` (fmt, clippy `-D warnings`, tests), CI en GitHub Actions (Linux, macOS; Windows solo compila).

### R1 — Procesos (`src/proc`)
- Grupo propio por hijo, pausa y reanudación reales, cierre escalonado, cola de stderr.
- El líder se recolecta al final (`waitid` con `WNOWAIT`).
- Guardián `wari __guard`: sin huérfanos aunque WARI muera de golpe.

### R2 — Espacio de trabajo (`src/workspace`)
- `OwnerTable`, checkpoints SHA-256 por ejecución, agente y turno, con reversión byte a byte, sellado al final del turno y detección de cambios de terceros.
- Instantáneas git por turno con un índice temporal propio.
- Watcher `notify` (con pruebas, sin conectar).

### R3 — Supervisor (`src/orch`)
- Actor con cupo (`max_active`), cola FIFO, presupuestos de turnos, tokens y tiempo, y detección de bucles.
- Puerta de escritura (`Gate`): reclamo más checkpoint antes de escribir.
- Contenido previo correcto con escrituras propias, de otros agentes y del autor.

### R4–R5 — Caras ACP
- `acp_north`: `wari acp` para Zed, con un agente de eco para pruebas de caja negra.
- `acp_south`: cliente ACP por hijo sobre `proc`, y broker de `fs` (lectura dentro del proyecto, escritura con puerta) y de permisos.

### R6 — Integración
- `@agente`, `/wari status|agents|pause|resume|stop|diff|revert`.
- Diálogo en Zed para agentes pausados.
- Probado de punta a punta con **opencode 2.0.18** y **agy 1.5.27** reales, en un repositorio git: editar, `diff` y `revert` restauran el archivo. Tráfico saneado en `testdata/acp/`.

### R7 — Pipelines
- `/wari pipeline` con pasos `manual`/`semi`/`auto`, `require` y gates en Zed (seguir, revertir, parar), cancelables. Probado con tres pasos: revertir o parar en el segundo gate deja el primer paso y no corre el tercero.
- **Worktrees por agente: no implementados.** El plan los listaba en R7 pero no en su aceptación. El aislamiento entre agentes concurrentes lo dan la propiedad de archivos y los checkpoints.

### R8 — El harness de cada agente
- Selector «Agente» (Auto o un agente instalado) y, tras él, las opciones del agente actual (modelo, esfuerzo, velocidad, modo); sus comandos `/` en el menú de Zed junto a `/wari` y un `/<perfil>` por agente.
- `/claude /usage` o `@claude /usage` pasan el comando tal cual; `/usage` va al agente actual. Las menciones de archivo llegan como enlace.
- Agentes del registro de Zed (claude-agent-acp) y servidores MCP de la sesión para cada hijo.
- Probado con claude-agent-acp 0.116.0 real. Pruebas: 23 de extremo a extremo, 32 del supervisor.

### R9 — Agentes que se hablan
- Servidor MCP `wari` para cada hijo, con un puente `wari mcp` por stdio y un token por agente. Herramientas: `ask` (encarga un turno a otro agente y devuelve su texto y los archivos que cambió) y `agents`.
- En el supervisor, `Handle::delegate`: quien espera cede su cupo y no gasta tiempo, el encargado puede editar sus archivos, y un ciclo o más de 3 niveles es un error. `Handle::park`: esperar a un agente ocupado también cede el cupo.
- Tarjetas «claude → opencode: …» en Zed. Cancelar en Zed cancela también los encargos, y la respuesta espera a que se cierren sus tarjetas; si quien encargó acaba su turno, el encargo se cancela.
- Probado con claude-agent-acp encargando a opencode, otra vez tras las revisiones, sin huérfanos (`scripts/orphans.sh`). Pruebas: 114 de la biblioteca, 9 del servidor MCP, 44 del supervisor y 27 de extremo a extremo.

### R10 — Modo auto
- Por omisión, los mensajes van al agente principal, que recibe instrucciones para repartir el trabajo (prompt de sistema o preámbulo).

### Revisiones
- Siete rondas de agy (Gemini 4, en herdr) y `/code-review` (high) sobre la rama, cada hallazgo verificado antes de aplicarlo y con una prueba que falla sin el arreglo. `/security-review`: los arreglos los hizo agy (`39ad457`) y Claude los revisó después. Detalle en `docs/decisions.md`.
- R8–R10: `/code-review` (high) con 6 hallazgos (`7e9a310`) y revisión cruzada de agy con 8, uno repetido (`778edb6`); todos verificados y con su prueba de mutación. Al probarlos apareció otro: un `ask` soltado a mitad dejaba su tarjeta girando en Zed.

### Límites conocidos (ver `docs/decisions.md`)
- Un descendiente con `setsid` escapa del grupo.
- Lo que un agente cambia por shell sin informarlo no entra en los checkpoints.
- Los archivos ignorados por git usan el disco como contenido previo.
- macOS sigue una ruta degradada para recolectar al líder; Windows solo compila.
- No se ofrece `terminal` a los hijos: ejecutan comandos por su cuenta.

## Historial: TUI en Go (tag `v0-go-tui`)
Las 14 fases del PLAN en Go están implementadas en el tag. Pendientes de entonces: pruebas con servidores LSP/DAP reales.

## Hecho
### Fase 0 — Arranque
- Módulo Go `github.com/dpa23/wari` (Go 1.26); `docs/PLAN.md`, `docs/decisions.md`, `AGENTS.md`, `CLAUDE.md`, `.gitignore`.
- Scripts de verificación, CI (Linux, macOS, build Windows), skills del proyecto y permisos compartidos.

### Fase 1 — Proceso y streaming
- `internal/proc`: procesos como líderes de su propio grupo; Pause/Resume (SIGSTOP/SIGCONT al grupo); Kill ordenado y luego forzado; limpieza de restos al salir el líder; stub de Windows que compila.
- `internal/agent`: contrato `Agent`, eventos normalizados (más `Started`), `PermissionMode` explícito.
- `internal/agent/claude`: parser de `stream-json` (claude 2.1.302) y adaptador por turnos con `--resume`; prompt después de `--`; permisos nunca heredados del usuario.
- `testdata/claude/*.jsonl`: 6 salidas reales, regrabables con `scripts/record-claude-fixtures.sh`, sin datos personales ni huella del entorno.
- `cmd/wari -prompt "..." [-model m] [-kill-after d]`: vuelca el streaming y termina el grupo con Ctrl+C o el plazo.
- Aceptación con la CLI real: kill a los 10 s tras 251 palabras, SIGINT tras 218 y turno completo; en los tres, `scripts/orphans.sh` sin procesos y ningún descendiente vivo.
- Revisiones: `/code-review` (10 hallazgos, todos atendidos), Antigravity (8: 2 nuevos aplicados, 1 en parte, 4 ya resueltos, 1 rechazado con motivo), `/security-review` (sin hallazgos; observación de privacidad aplicada).

### Fase 2 — TUI mínimo con un agente
- `internal/tui`: panel de chat en Bubble Tea v2 (historial, estado, entrada); eventos en lotes; Esc cancela, el siguiente mensaje reanuda con el ID de sesión; ctrl+n sesión nueva; ctrl+c sale.
- `cmd/wari`: sin flags abre el TUI; registro de agentes y SIGHUP para no dejar huérfanos.
- Aceptación en herdr con la CLI real: conversar, cancelar a mitad de respuesta, reanudar (`--resume` con la misma sesión; el agente recuerda el pedido, no el texto parcial), ctrl+n, cerrar la terminal a mitad de turno: sin procesos vivos.
- Revisiones: `/code-review` (9, atendidos), Antigravity por herdr (3: 1 aplicado, 2 rechazados), `/simplify` (aplicados los de eficiencia, simplificación y el error tipado; el refactor de altitud queda para la fase 5).

### Fase 3 — Editor núcleo
- `internal/editor`: buffer `[][]rune`, cursor y selección, movimientos (carácter, palabra, línea, doc), copy/cut/paste sin portapapeles del sistema.
- Inserción con auto-indentación al insertar salto de línea (copia la indentación de la línea anterior).
- Undo/redo con pila de operaciones inversas; agrupación por pausa configurable (por defecto 1 s); reloj inyectable para tests.
- Abrir/guardar UTF-8 preservando estilo de salto de línea (LF o CRLF) y trailing newline; guardado atómico (temp + fsync + rename) conservando permisos.
- Búsqueda y reemplazo con regexp de Go: siguiente coincidencia desde el cursor con wrap-around, reemplazar una y todas; expansión de grupos de captura; todo deshacible como un solo paso.
- Aceptación: `TestAcceptanceLargeJavaFile` (5000 líneas: abrir ~1,4 ms, 100 ediciones ~0,2 ms, 100 undos y guardado idéntico byte a byte).
- Revisiones: staticcheck (bug de undo en DeleteForward), test de aceptación (undo partido por lecturas de reloj), Gemini 3.8 (5 hallazgos de redo, saltos y permisos, los 5 reproducidos con tests y corregidos).

### Fase 4 — Layout editor + chat
- `internal/config`: atajos desde JSON (usuario y proyecto). Implementado por Gemini 3.8 vía herdr.
- `internal/tui/editorview`: editor con resaltado chroma (Java, Kotlin, C#), selección y scroll; ~3,6 ms por render con 5000 líneas.
- `internal/tui/filetree` y `internal/tui/layout`: árbol, editor y agentes; foco con tab/shift+tab; paleta ctrl+p con búsqueda difusa; plegado automático al achicar; todo desde `config.Keymap`.
- E2e en herdr: abrir por paleta, editar y guardar, redimensionar sin desbordes (paneles plegados a 35 columnas y restaurados), chatear con el agente desde el panel derecho, salir sin huérfanos.

### Fase 5 — Multiagente, cola y presupuestos
- Refactor: `internal/agent/turn.Runner` genérico; contrato con `Cancel` (turno) y `Close` (agente).
- `internal/orch`: cola FIFO con límite de activos (2), presupuestos de turnos, tokens y tiempo; pausa, parada por agente y global; carreras halladas por Gemini corregidas con tests.
- Panel multiagente: lista con estado, turnos, tokens y costo; chat por agente; ctrl+t, alt+↑/↓, ctrl+o, ctrl+x, ctrl+k; barra con activos y cola siempre visible.
- E2e en herdr con agentes reales: 3 agentes con límite 2 (uno en cola), pausa que conserva cupo, stop que arranca la cola, parada global y salida con un agente pausado sin huérfanos.
- Revisiones: /code-review de la fase 4 (10, atendidos), Gemini sobre orch (5: 4 reproducidos y corregidos, 1 ya correcto), /security-review (sin hallazgos).

### Fase 6 — Seguridad de cambios
- `internal/workspace/checkpoint` (Gemini vía herdr), `watch` y `owner`; integración en `orch`; diff y reversión desde el panel; `-accept-edits`.
- Aceptación: tests de dos agentes en paralelo, choque con pausa previa y reversión con SHA256 idéntico; e2e con la CLI real (editar, diff, revertir).

### Fase 7 — Gates y pipeline
- Pipeline de pasos con gates de aprobación (resumen y diff), detección de bucles con pausa automática; atajos alt+p/alt+y/alt+n/alt+e.
- Aceptación (tests): pipeline de 3 pasos que se detiene en el gate y sigue al aprobar; rechazar detiene; agente en bucle se pausa solo.
- Seguridad de la fase 6: vulnerabilidad de manifest fabricado corregida con os.Root (tests reproducen el ataque).

### Fase 8 — Adaptador agy
- `internal/agent/agy` sobre el ejecutor genérico; `-agent claude|agy`; pipeline mixto claude → agy. agy no tiene modo de solo lectura (ver decisiones).

### Fase 9 — Snippets y plantillas
- Motores `internal/snippets` y `internal/templates` (Sonnet); datos en `assets/` (34 snippets, 17 plantillas, mapas de imports; Gemini vía herdr), embebidos en el binario.
- Tab expande snippets con sesión de tabstops; alt+f crea archivos desde plantilla con `package`/`namespace` derivados.
- UX de Gemini: ayuda de atajos (?/F1), paleta ampliada, alertas de presupuesto (docs/ux-review.md).

### Fase 10 — Imports y Spring Boot
- `internal/imports`: inserción ordenada y sin duplicar (Java/Kotlin `import`, C# `using`); alt+i con selector si hay varios candidatos (List → java.util primero).
- Editor: `ReplaceRange` y grupos de undo; `filetree.Refresh`.
- Seguridad (Gemini): creación de archivos vía os.Root; lectura acotada de datos del proyecto.

### Fase 11 — Estructura e índice
- `internal/index`: indexador en Go puro (Java, Kotlin, C#) consciente de comentarios y cadenas; 5000 líneas en ~1,7 ms; ctags opt-in con `-ctags`.
- Outline (alt+o), ir a definición (F12/alt+d), completar (alt+/), imports de tipos propios. Revisión de Gemini sin hallazgos nuevos.

### Fase 12 — LSP opcional
- `internal/lsp`: cliente JSON-RPC (initialize, didOpen/didChange, completion, definition, diagnósticos, cancelación), gestor bajo demanda para jdtls, kotlin-language-server y csharp-ls, RSS por grupo de procesos. `proc.Spec.Stdin` para hablar con el servidor.

### Fase 13 — Sandbox (Podman/Docker)
- `internal/sandbox`: overlay en podman o copia en docker, red none por defecto, límites, salidas fuera del proyecto y Promote con os.Root. Integración real con podman: proyecto idéntico por hash.
- Seguridad (Gemini): 4 fallos corregidos (lectura de archivos del anfitrión vía symlink en el log, contenedor huérfano al cancelar, montaje de sockets del motor, Promote durante la ejecución).
- TUI: alt+g ejecuta el perfil (maven/gradle/dotnet) con logs y alt+x para detener; alt+w promueve un artefacto.

### Fase 14 — Debugger (DAP)
- `internal/dap`: cliente y sesión (breakpoints, pasos, pila, ámbitos, árbol de variables), netcoredbg y java-debug (vía hook de puerto).
- TUI: F9/F5/F8/F10/F11 (con alternativas alt+letra), línea resaltada, paneles de pila y variables navegables; `.wari/launch.json` con argumentos opacos.
- Sin probar con adaptadores reales (no instalados); java-debug requiere integrar el plugin en jdtls.

### UX de Gemini (puntos 7 y 10)
- UX puntos 7 y 10 de `docs/ux-review.md`: banner de choques visible con el panel plegado y resolución asistida; colores adaptativos para fondos claros y oscuros. Verificado en herdr (editor y colores) y con tests.

### Rama newclis (2026-10-18)
- Adaptadores de `codex` y `opencode` (`-agent codex|opencode`, pasos de pipeline), `turn.Finisher`, README reescrito, arreglos de macOS y de SIGPIPE. CI en verde en Linux, macOS y Windows.
- Sin verificar con la CLI real: el parser de codex salvo errores (sin sesión iniciada; ver `testdata/codex/SYNTHETIC.md`).

### Pulido (2026-10-20)
- Atajos por SO con tecla líder para macOS, iconos `auto|nerd|emoji|off` por omisión, `scripts/install.sh`, uso en tokens por agente. Verificado en herdr (iconos emoji, `ctrl+e f` abre las plantillas). Ver `docs/decisions.md`.

### Giro a terminal real (2026-10-20)
- Fase 1: `proc.Spec.PTY`, `internal/term.Pane` (x/vt) y el modo terminal del panel de agentes; `claude` real con `/usage` dentro de WARI. Faltan: estado por título/salida (fase 3), uso desde los registros de cada CLI (4), MCP y hooks (5) y orquestación entre paneles (6). Ver `docs/decisions.md`.

## Pendiente

- CI se ejecuta por primera vez con el primer push que apruebe el autor.
- Límite conocido: un descendiente que escape del grupo con `setsid` no se controla (ver `docs/decisions.md`).

### Tiling libre (2026-10-22)
- `internal/tui/tile` (motor), `tui.TermAgent`, `layout/tiles.go`. Agentes en terminal como tiles movibles con teclado y ratón; panel de chat oculto por omisión; iconos Nerd/emoji/ASCII (`internal/tui/icons`) y fuente JetBrainsMono Nerd en `assets/fonts` (`scripts/install-font.sh`). Verificado en herdr con `claude` real (formulario superpuesto, dos agentes, modo tiles, maximizar). Ver `docs/decisions.md`.
