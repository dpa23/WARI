# Registro de decisiones

Formato: fecha · decisión · motivo · alternativas descartadas.

## 2026-10-17 · Sistema operativo objetivo
- **Decisión:** Linux y macOS en el primer ciclo; Windows después.
- **Motivo:** desarrollo en Linux; Windows es el destino final porque ahí el consumo de recursos es más crítico, pero su manejo de procesos (Job Objects, sin `SIGSTOP`) necesita trabajo propio.
- **Descartado:** Windows desde el inicio (retrasa la fase 1); solo Linux (macOS comparte casi todo el código Unix).

## 2026-10-17 · Paquete `internal/proc`
- **Decisión:** el manejo de grupos de procesos vive en `internal/proc` (no previsto en la estructura original) detrás de una interfaz. Implementación `//go:build unix` con `Setpgid` y señales al grupo; stub Windows que compila y devuelve "no soportado" hasta implementar Job Objects.
- **Motivo:** lo usan tanto los adaptadores (`agent`) como el supervisor (`orch`); aislarlo permite cambiar la plataforma sin tocar a ninguno.
- **Pendiente:** la pausa en Windows requiere `NtSuspendProcess` (no documentado oficialmente); validar antes de prometerla.
- **Descartado:** código de procesos dentro de cada adaptador (duplicación); dentro de `orch` (los adaptadores no deben importar `orch`).

## 2026-10-17 · Adaptadores de CLI
- **Decisión:** primer adaptador `claude`; segundo `agy` (Antigravity CLI ≥ 1.4.0). `codex`, `gemini` y otros quedan para la comunidad.
- **Motivo:** son las CLIs que el autor tiene con suscripción. La CLI `gemini` no está instalada; `agy` da acceso a modelos Gemini.
- **Hechos verificados de `agy` 1.4.0:** el prompt va pegado al flag (`-p="..."`); `--output-format stream-json` emite `init` (con `conversation_id`), `step_update` (con `text_delta` y `usage`) y `result` (con `status`, `usage`, `num_turns`); se reanuda con `--conversation <id>`; en modo print los permisos se auto-deniegan y la corrida termina sin salida; `--mode plan` se ignora junto con `--disable-slash-commands`.
- **Descartado:** `codex` como adaptador del núcleo.

## 2026-10-17 · Nombre
- **Decisión:** WARI. Módulo `github.com/dpa23/wari`, binario `wari`, configuración en `~/.config/wari/` y `.wari/`.
- **Descartado:** Virú, Vicús.

## 2026-10-17 · Sin OAuth ni APIs directas
- **Decisión:** WARI solo lanza las CLIs oficiales como subprocesos headless con salida JSON en streaming.
- **Motivo:** términos de uso de los proveedores y robustez. A diferencia de multiplexores como herdr, que manejan TUIs interactivas leyendo la pantalla, WARI consume eventos estructurados.
- **Descartado:** extraer tokens OAuth de suscripciones para llamar APIs; manejar las CLIs por PTY y lectura de pantalla.

## 2026-10-17 · Árbitro determinista: staticcheck
- **Decisión:** `gofmt -l`, `go vet`, `go test -race` y `staticcheck` antes de cada commit (`scripts/check.sh`).
- **Motivo:** staticcheck es un binario instalado con `go install`, no entra a `go.mod` y es ligero en máquinas de 2 núcleos.
- **Descartado:** golangci-lint (más pesado y con más configuración, poco valor extra para este stack).

## 2026-10-17 · Skills y plugins externos (entorno del autor, no del repo)
- **Decisión:** a nivel usuario, skills `samber/cc-skills-golang` (golang-testing, golang-concurrency, golang-error-handling, golang-safety) y `mattpocock/skills@tdd`; plugin oficial `gopls-lsp` con gopls v0.23.0 (la v0.24 exige Go 1.27; Fedora trae 1.26 con `GOTOOLCHAIN=local`). Se revisó su contenido antes de usarlos: solo markdown y evals.
- **Regla:** las sugerencias de los skills no anulan la regla de dependencias mínimas; testify y goleak no se usan sin aprobación.
- **Descartado:** skills de bubbletea/TUI (poca reputación: menos de 1.2K instalaciones, repos con 37 estrellas o menos); plugins LSP de Java, Kotlin y C# (no ayudan a construir WARI). `github/awesome-copilot@java-springboot` se reevalúa en las fases 9–10.

## 2026-10-17 · CI
- **Decisión:** GitHub Actions: `go test -race`, `go vet` y `staticcheck` en ubuntu y macos; `go build` y `go vet` para Windows.
- **Motivo:** el autor no tiene Mac, y el stub de Windows debe seguir compilando.

## 2026-10-17 · Contrato de agentes (fase 1)
- **Evento `Started`** (extiende la lista de PLAN §6.2): trae el ID de sesión antes que cualquier otro evento, para poder reanudar aunque el turno se cancele (aceptación de la fase 2).
- **`Task.Permissions`**: el valor cero pide aprobación. Nunca se hereda el modo del usuario. Verificado: con la configuración del autor la CLI arrancó en `permissionMode: auto` y el agente escribió un archivo con Bash sin preguntar.
- **Estados con prefijo `Status`** (`StatusIdle`, …): `Done` y `Error` chocaban con los nombres de los eventos.
- **Un canal de eventos por agente**, vivo durante todos sus turnos; se cierra en `Kill`. `Send` lanza un turno nuevo con `--resume`.
- **Cada turno termina con exactamente un `Done`**, emitido cuando el proceso ya salió y el estado ya es Idle o Error, para que quien lo recibe pueda llamar a `Send` en el acto. Si la CLI no reporta resultado, el adaptador sintetiza `Done{IsError: true}` precedido de un `Error` con el stderr. Un turno interrumpido por `Kill` no emite `Done`; las llamadas concurrentes a `Kill` esperan a la primera.
- **Fixtures sin huella del entorno**: los eventos `system` (init, commands_changed) se graban con skills, plugins, conectores MCP, comandos y rutas de sockets vaciados; el parser no los usa.

## 2026-10-17 · Diseño de `internal/proc`
- **Pipe propio para stdout** (no `StdoutPipe`): `Wait` corre en cuanto el líder sale, sin esperar al lector; `Close` desbloquea a un lector cuyo pipe sigue abierto.
- **Sin `exec.CommandContext`**: su hook `Cancel` se ejecuta dentro del ciclo de `Wait`, y un `Kill` que espera a `Wait` se bloquearía. Una goroutine propia vigila el contexto.
- **Kill**: SIGTERM + SIGCONT al grupo (un grupo pausado no atiende SIGTERM sin continuar); si el líder no sale en el plazo de gracia (2 s), SIGKILL al grupo.
- **Restos al salir el líder**: lo que quede del grupo (procesos en segundo plano, servidores auxiliares) recibe SIGTERM y, si sigue vivo al vencer el plazo, SIGKILL. Sin restos no se envía ninguna señal. Así ningún turno deja huérfanos ni retiene stdout.
- **Sin señales tras `Done`**: una vez recogido el líder y limpiado el grupo, `Pause`, `Resume` y `Kill` no envían señales, para no alcanzar a un grupo ajeno que reutilice el PGID.
- **stderr por pipe propio** (no un `io.Writer`): `Wait` no espera a restos que retengan el pipe; se drena hasta 1 s.
- **Límite conocido**: un descendiente que llama a `setsid`/`setpgid` escapa del grupo. Si aparece en la práctica: cgroups o `PR_SET_CHILD_SUBREAPER` en Linux. `Kill` igual desbloquea la lectura cerrando los pipes.

## 2026-10-17 · Adaptador `claude` (2.1.302)
- **Flags verificados con `--help`**: `-p`, `--output-format stream-json`, `--verbose`, `--include-partial-messages`, `--resume`, `--model`, `--permission-mode manual|acceptEdits|plan`, `--permission-prompts none`. No existe `--max-turns`; los presupuestos los aplicará WARI (fase 5).
- **El prompt va después de `--`**: verificado que la CLI lo acepta; impide que un prompt como `--dangerously-skip-permissions` se interprete como flag.
- **Stdin en `/dev/null`**: sin eso la CLI espera 3 s por datos.
- **`is_error` manda**: con un modelo inexistente la CLI responde `subtype: success`, `is_error: true` y sale con código 1.
- **Fixtures** con `scripts/record-claude-fixtures.sh` en un directorio fijo y neutro (`/tmp/wari-fixture`): el texto llega en deltas y una ruta con el nombre del usuario partida entre dos deltas no se puede sanitizar después (pasó en la primera grabación).

## 2026-10-17 · Charm v2 para el TUI (fase 2)
- **Decisión:** `charm.land/bubbletea/v2` v2.1.0, `charm.land/bubbles/v2` v2.2.1, `charm.land/lipgloss/v2` v2.0.6: las versiones vigentes de las dependencias aprobadas (la v1 ya no es la línea principal). bubbletea v2.1.0 exige Go 1.26.0.
- **Transitiva nueva:** `github.com/atotto/clipboard` (la importa `bubbles/v2/textarea`); no es una dependencia directa.
- **Descartado:** bubbletea v1 (API anterior, sin `tea.View` ni cursor real).

## 2026-10-17 · Cancelar y reanudar en el panel de chat
- **Decisión:** cancelar (Esc) mata al agente con `Kill`, que es definitivo; el siguiente mensaje crea un agente nuevo con `Task.SessionID` = la sesión anterior. Continuar y reanudar son el mismo camino (`Start` con `SessionID` explícito). Una generación por agente descarta los eventos del agente cancelado.
- **Verificado con la CLI:** la sesión se puede reanudar tras matar un turno a mitad de respuesta y conserva los mensajes del usuario, pero **la CLI no guarda la respuesta parcial** del turno cancelado: el agente no la recuerda aunque el panel la muestre.
- **Pendiente (idea):** reinyectar el texto parcial cancelado en el siguiente mensaje si se quiere que el agente lo recuerde.
- **Descartado:** agregar un `Cancel()` al contrato `Agent`; no hace falta mientras cada turno sea un proceso.

## 2026-10-17 · Salida del TUI sin huérfanos
- **Registro de agentes en `main`**: todo agente creado se registra y se mata con `defer` al salir, por cualquier vía. No depende del modelo final de `Program.Run`, que es nil tras un pánico.
- **SIGHUP**: Bubble Tea solo atrapa SIGINT/SIGTERM; al cerrarse la terminal, `wari` mata el programa y el registro mata a los agentes (sus grupos no reciben el SIGHUP de la terminal). Verificado cerrando el pane de herdr a mitad de un turno.
- **`agent.ErrSessionNotFound`**: el adaptador lo emite cuando reanudar falla sin que llegue `Started` (verificado: claude 2.1.302 responde un `result` con `error_during_execution`, `num_turns: 0` y "No conversation found with session ID" en stderr). El TUI solo revisa el tipo y sugiere ctrl+n.

## 2026-10-17 · Refactor pendiente: ejecutor de turnos genérico y Cancel/Close
- **Hallazgo de `/simplify`** (altitud): `Kill` sirve a la vez para cancelar un turno y terminar el agente, lo que obliga al TUI a recrear agentes (generaciones, `dying`) y a `main` a llevar un registro. Además, la maquinaria de turnos (serialización, `Done` retenido, síntesis de `Done`, Kill/Pause) es genérica pero vive en el adaptador de claude.
- **Hecho (inicio de la fase 5):** `internal/agent/turn.Runner` implementa `agent.Agent` para CLIs de un proceso por turno; el adaptador solo aporta un `Driver` (`Spec`, `Parse`, `Name`). El contrato tiene `Cancel()` (corta el turno, el agente sigue Idle, sin Done ni eventos posteriores) y `Close()` (definitivo). El TUI usa un único agente: se eliminaron generaciones, recreación de agentes y el registro de `main` (ahora `defer ag.Close()`).

## 2026-10-17 · Editor núcleo (fase 3)
- **Buffer `[][]rune`** como pide el PLAN: con el `.java` de 5000 líneas, abrir tarda ~1,4 ms y 100 ediciones ~0,2 ms; no hace falta rope ni gap buffer.
- **Reloj inyectable para agrupar el undo**: cada llamada pública lee el reloj una sola vez; leerlo por primitiva partía una edición en varios grupos (bug detectado por el test de aceptación).
- **Implementación orquestada**: Antigravity (Claude Sonnet 4.6, `accept-edits`, limitado a `internal/editor/`) implementó; Haiku generó el fixture con `scripts/gen-java-fixture.sh`; Gemini 3.8 revisó; staticcheck encontró un bug de undo en DeleteForward. Al agotarse la cuota de Claude en Antigravity, la verificación pasó a Sonnet (respaldo previsto).

## 2026-10-17 · Editor propio, no embebido (PLAN §10.4, cerrada)
- **Decisión:** se mantiene `internal/editor`. El autor pidió el que mejor sirva para que las IAs trabajen por debajo mientras se ve o edita (referencias: herdr, orca.dev, Cursor) y delegó la elección.
- **Motivo:** WARI es dueño del buffer: puede recargar en vivo lo que edita un agente, mostrar diffs contra checkpoints y bloquear o avisar sobre archivos reclamados (fases 6 y 7) sin integraciones frágiles; no suma un proceso por editor (clave en máquinas modestas y Windows); rinde de sobra (abrir 5000 líneas en ~1,4 ms).
- **Descartado:** Helix o Neovim en un PTY: más funciones de inmediato, pero el buffer vive en otro proceso, más RAM y la coordinación con los agentes pasa por la terminal.

## 2026-10-17 · Seguridad de cambios (fase 6)
- **Checkpoint al llegar `FileEditProposed`**, antes de reenviar el evento; claves `<fecha>-a<ID>/<turno>` en `.wari/checkpoints` (los IDs se reinician por ejecución). Implementado: `checkpoint` por Gemini vía herdr; watcher, propiedad e integración por Sonnet.
- **Choques**: si un agente propone editar un archivo reclamado por otro activo, se pausa antes de editar y se avisa; reanudarlo le cede el archivo.
- **Límites conocidos**: con `-accept-edits` la CLI puede ejecutar la edición antes de que termine el checkpoint (con el modo por defecto, que pregunta, se deniega); las ediciones por shell no tienen checkpoint (se ven y atribuyen, no se revierten); revertir un turno pisa ediciones posteriores de otro agente en el mismo archivo; nada limpia `.wari/checkpoints` todavía.
- **E2e con la CLI real**: edición con checkpoint, diff y reversión del turno con SHA256 idéntico al original.

## 2026-10-17 · Gates, pipeline y bucles (fase 7)
- **Pipeline** (`internal/orch/pipeline`, `.wari/pipeline.json`): pasos Manual, Semi o Auto; Auto exige presupuesto propio y no reutiliza agentes existentes. Lo lanza el usuario; un paso Manual tras un gate espera otro Run; no hay gate tras el último paso.
- **Gate**: estado `WaitingApproval` con resultado, archivos editados y su diff contra el checkpoint; aprobar, rechazar o editar el prompt siguiente.
- **Bucles** (cualquier agente): misma herramienta con los mismos argumentos 3 veces seguidas en un turno → pausa inmediata; 3 turnos seguidos sin cambios de archivo (solo con `-accept-edits`) → el turno siguiente arranca pausado. Límite: las ediciones por shell no atribuidas no cuentan como cambio.

## 2026-10-17 · Adaptador agy (fase 8, agy 1.4.2)
- **Driver** en `internal/agent/agy` sobre `turn.Runner`, sin cambios al contrato: el segundo adaptador no obligó a tocar nada fuera de su carpeta salvo el registro de fábricas en `main` (`-agent claude|agy`).
- **Sin modo de solo lectura**: `--mode plan` solo agrega un comando `/plan`; si se le pide escribir con `write_to_file`, escribe en el proyecto (verificado). `PermissionAsk`/`Plan` → `--mode=plan` como mejor esfuerzo; la protección real con agy son los checkpoints de WARI (fase 6). Los comandos de shell sí se deniegan solos en modo print, y llegan en `result.denied_actions` sin ID ni argumentos.
- **`--conversation` con ID inexistente no falla**: abre otra conversación; el adaptador emite `ErrSessionNotFound` si `Started` trae otro ID.
- **Planes de agy** (`write_to_file` a `~/.gemini/antigravity-cli/brain/`) no cuentan como edición del proyecto (filtro por ruta, frágil si agy la cambia).
- **Aceptación**: pipeline mixto claude → agy con `{{prev}}` (test sobre CLIs falsas) y corridas reales de `wari -agent agy -prompt` sin huérfanos.

## 2026-10-17 · Índice de símbolos sin tree-sitter (fase 11)
- **Decisión:** indexador en Go puro (patrones de declaraciones de Java, Kotlin y C#, consciente de comentarios y cadenas) por defecto, más universal-ctags si está instalado.
- **Motivo:** tree-sitter exige CGO y compilación nativa pesada en máquinas de 2 núcleos; el PLAN pide un tier 2 opcional y liviano.
- **Descartado por ahora:** tree-sitter detrás de un build tag (queda como opción futura).

## 2026-10-18 · Sandbox de ejecución (PLAN §10.5, cerrada)
- **Decisión del autor:** solo Podman/Docker para aislar la ejecución y depuración (fase 13): proyecto montado en solo lectura con capa de escritura efímera, detrás de una interfaz `Sandbox`.
- **Descartado:** bubblewrap (más liviano, pero el autor prefiere contenedores reproducibles).

## 2026-10-18 · Adaptadores de codex y opencode (rama newclis)
- **opencode 2.0.18** (fixtures reales): `opencode run` **escribe sin pedir permiso** si no se le indica nada; `--agent plan` no escribió en nuestras pruebas, así que Ask y Plan usan `--agent plan` y solo `-accept-edits` lo quita. Nunca `--auto`. Sin evento final: `turn.Finisher` (nuevo, opcional) cierra el turno con la salida del proceso. `Session not found` y los errores de modelo salen como evento `error`.
- **codex 0.163.0**: `-s read-only` por defecto y `workspace-write` con `-accept-edits`; nunca los flags de bypass. Esquema leído del código fuente (`docs/codex-events.md`); solo `thread.started`, `turn.started`, `error` y `turn.failed` están grabados con la CLI real (sin sesión iniciada). El resto de fixtures son sintéticos y están declarados en `testdata/codex/SYNTHETIC.md`; `scripts/record-codex-fixtures.sh` graba los reales tras `codex login`. Reanudar una sesión inexistente falla con `no rollout found for thread id` sin `thread.started`, así que el ejecutor ya lo traduce a `ErrSessionNotFound`.
- **Edición ya ejecutada**: con codex y opencode el evento de la herramienta llega cuando la edición ya ocurrió. WARI no emite `FileEditProposed` para ellos: ni checkpoint previo ni detección de choques antes de editar (el watcher la ve después).
- **Autenticación**: WARI no maneja credenciales con ninguna CLI; cada una usa su propia sesión.

## 2026-10-20 · Atajos por SO, iconos por omisión, instalación y uso
- **macOS sin alt ni win**: `config.DefaultFor(goos)` añade la acción `leader` (`ctrl+e`). Tras la líder, la tecla siguiente se despacha como si llevara alt (`layout.handleKey`); no depende de la terminal ni de la distribución del teclado (descartado: mapear los caracteres que Option escribe, que varían por layout y tienen teclas muertas). En macOS la ayuda y la barra muestran `ctrl+e f` en vez de `alt+f` (`Keymap.Label`/`KeyLabel`) y prefieren una tecla sin alt ni F. En Linux y Windows no cambia nada. Se pierde `ctrl+e` en la entrada del chat (fin de línea).
- **Iconos**: `-icons` pasa de bool apagado a `auto|nerd|emoji|off`, con `auto` por omisión: Nerd Font solo si la terminal la trae (kitty, WezTerm, Ghostty) o `WARI_NERD_FONT=1`; si no, emoji, que no piden fuente. Antes salía apagado y el árbol parecía no tener iconos.
- **Instalación**: `scripts/install.sh` deja `wari` en `~/.local/bin` (o `$GOBIN`); no se versiona ni se usa `./wari`.
- **Uso antes que dinero**: el panel y la línea de estado muestran tokens (abreviados: 12.3k) por agente; el costo en US$ solo aparece si la CLI lo reporta (con suscripción es 0).
- **LSP**: no hay jdtls, kotlin-language-server ni csharp-ls en esta máquina. El cliente se verificó contra gopls real (`internal/lsp/real_test.go`, se omite sin gopls): initialize, completar y definición. Además `TestRealServers` (se omite con `-short` o sin el servidor): jdtls real pasa (completar `length` y definición) y en el TUI con `wari -lsp` abre "Completar (LSP)" con candidatos de jdtls; kotlin-language-server 1.3.x pasa con JDK 21 y no arranca con JDK 25.0.4.1 (muere en `JavaVersion.parse`); csharp-ls 0.28.0 pasa con el SDK de .NET 10 (instalado con dotnet-install en `~/.dotnet`); jdtls pasa con JDK 25 y no arranca con JDK 21. Los tres servidores quedan verificados contra binarios reales; cada uno pide su JDK (ver README).
- **Chat** (feedback de Codex y Grok): los resúmenes de herramientas muestran el comando o la ruta decodificados (sin `\u0026`); la línea de estado suelta ayuda, sesión y modelo antes de cortar el uso; el cuadro de reversión del diff tiene texto corto en ancho estrecho. Además: con el diff abierto la confirmación de reversión la dibuja solo el editor (antes salían el cuadro del diff, otro en el panel, el aviso de la línea de estado y otro en el historial); las rutas dentro del proyecto se muestran relativas en el chat; los enlaces Markdown a archivos locales se reducen a su texto (el destino se partía a mitad de ruta en columnas estrechas); las llamadas idénticas consecutivas a una herramienta se colapsan en una línea con `×N`; el cursor ya no tapa la "E" del placeholder; los resúmenes de herramientas admiten 240 runas. `^[[?1;2c` suelto al iniciar: causa hallada, `lipgloss/compat` consultaba el color de fondo en `init` (antes de `main`, en modo normal) y una respuesta tardía de la terminal salía como eco. Se reemplazó por `internal/tui/theme`: WARI nunca consulta por su cuenta; sin `WARI_THEME` ni `COLORFGBG` asume oscuro y el layout pide el color con `tea.RequestBackgroundColor` (bubbletea lo hace con la terminal en modo crudo) y lo aplica al llegar `BackgroundColorMsg`. Los colores adaptativos siguen igual y el artefacto desaparece. Probado en herdr con `-agent agy`; revisión del cambio por agy en un pane de herdr (modo plan), sin hallazgos. WARI no toca el tema de la terminal (solo colores adaptativos de primer plano).

## 2026-10-20 · Giro: el panel de agentes aloja la CLI real en un terminal
- **Problema**: el chat propio sobre la salida sin pantalla (JSON) de cada CLI deja fuera lo que la CLI ofrece (`/goal`, `/usage`, skills, su diálogo de permisos, su modelo) y obliga a reprogramar cada capacidad; además cada CLI tiene permisos distintos (agy niega `run_command` sin pantalla). El autor lo pidió así: correr la CLI real dentro de cada agente y, si se puede, llevarle cosas del harness de WARI.
- **Decisión**: cada agente es la CLI interactiva de verdad en un PTY (`internal/proc` con `Spec.PTY`, que conserva el grupo de procesos propio: la sesión nueva del PTY da PGID = PID) y `internal/term` mantiene su pantalla con el emulador `charmbracelet/x/vt`. WARI pone alrededor lo suyo: estado, uso, pausa y parada del grupo, choques y diff por watcher, orquestación (mandar texto al terminal de otro agente) y el formulario, que solo arma la línea de lanzamiento (CLI, modelo, modo). Los adaptadores sin pantalla se quedan para `-prompt` y los pipelines.
- **Dependencias aprobadas por el autor ("lo que sea mejor")**: `github.com/creack/pty` v1.1.24 (ya prevista en AGENTS.md) y `github.com/charmbracelet/x/vt` v0.1.0 (MIT, etiquetada el 2026-10-12, del mismo grupo que bubbletea; trae `x/exp/ordered`). `termview` y `bubbleterm` se descartaron: ambos dependen de `x/vt`, así que no evitan la dependencia y suman otra. Riesgo conocido: `x/vt` v0.1.0 tiene una carrera en `Emulator.Close` frente a `Read`; `term.Pane.Close` la evita cerrando la tubería de entrada.
- **Llevar el harness a las CLIs** (por hacer, verificado con `--help`): `claude` acepta `--mcp-config`, `--settings` y `--append-system-prompt` por arranque; `agy` y `opencode` tienen el subcomando `mcp` (configuración global: pedir permiso). Un servidor MCP de WARI daría herramientas (reclamar archivos, ver uso, avisar estado, mandar mensaje a otro agente) y un hook de `claude` antes de editar devolvería el checkpoint previo y el aviso de choque anticipado, solo en claude. `opencode acp` queda como alternativa estructurada por evaluar. `codex` no está instalado y no se pudo verificar.
- **Pendiente de confirmar por el autor**: la decisión del 2026-10-17 eligió el modo sin pantalla "por términos de uso de los proveedores y robustez"; alojar la CLI oficial en un PTY no extrae tokens ni usa una API directa, pero conviene que lo confirme.
- **Fase 1 hecha y verificada en herdr**: `claude` real corre dentro del panel (banner, modelo, esfuerzo) y `/usage` muestra su pantalla de uso propia. Teclas con un terminal en foco: todo va a la CLI salvo `alt+1/2/3`, la tecla líder, `alt+↑/↓` y `ctrl+t`; para salir de WARI se pasa el foco a otro panel. `opencode` se lanza con `--standalone` (sin él se conecta a su servicio de fondo, fuera del grupo de procesos de WARI) y su TUI no tiene flag de modelo ni de planear. Se quedaron paneles de prueba sin cerrar: ahora se verifica `herdr pane list` y `pgrep` al terminar.
- **Fases**: 1 panel con terminal real (hecha), 2 formulario que arma la línea de lanzamiento, 3 estado por salida y título, 4 uso leído de los registros de sesión de cada CLI (por verificar), 5 MCP y hooks, 6 orquestación entre paneles.

## 2026-10-20 · Formulario de agente nuevo y rol de orquestador
- **Problema**: las CLIs recuerdan el último modelo usado y WARI no mandaba `--model` si estaba vacío, así que un "hola" podía lanzar un modelo caro sin que nadie lo eligiera.
- **Decisión**: siempre preguntar. Al enviar el primer mensaje de un agente sin configurar, o con `ctrl+t`, se abre un formulario (CLI, modelo obligatorio, potencia, permisos, rol) y el modelo se manda siempre explícito. `-model` en la línea de comandos salta la pregunta solo para el primer agente. `agent.Task.Effort` es nuevo; `claude` lo pasa con `--effort` y `agy` con `--effort=` (ambos de `--help`); `codex` y `opencode` lo ignoran porque no hay un flag verificado (codex no está instalado en la máquina de desarrollo). Cada adaptador publica su `Info()` (modelos sugeridos y esfuerzos) y `cmd/wari` las reúne en `agentInfos`.
- **Orquestador**: es un rol por agente en el formulario. Corre en modo planear (solo lee) y su primer mensaje lleva una instrucción para seguir `.agents/skills/wari-orquestador/SKILL.md`, que entrega un plan de reparto con un prompt por trabajador. WARI no reparte solo: el usuario crea los trabajadores con sus prompts. `.agents/` es de los agentes y no mezcla la configuración de Claude Code (`.claude/`).
- **Modelos detectados, no escritos en el código**: `agent.Info.Discover` pregunta a la CLI qué modelos tiene (`agy models` da `id<TAB>nombre`; `opencode models` da `proveedor/modelo`) con `turn.Lines`, que usa `internal/proc` y un plazo de 15 s. El resultado se guarda por CLI y las listas fijas de cada adaptador quedan solo como respaldo (y las notas de potencia/cuota por id conocido). `claude` y `codex` no tienen comando que liste modelos: `claude models` no existe y la CLI lo toma como un prompt (gasta un turno), así que no se prueban subcomandos desconocidos. Un error en el cableado (opencode quedó sin `Discover` la primera vez) lo caza `TestAgentInfosDiscoverWiring`.
- **Panel**: bajo el agente seleccionado hay una fila de detalle (CLI, modelo, potencia, permisos, rol). Comandos del chat: `/config`, `/usage`, `/help`.

## 2026-10-20 · Ajustes de tema y teclas, y revisión de las propuestas de agy
- **settings.json** (usuario y `.wari/` del proyecto): `theme` (auto|dark|light) e `icons`. Prioridad del tema: `WARI_THEME` > proyecto > usuario > `COLORFGBG` > consulta a la terminal. `/theme` en el chat lo cambia y lo guarda. Las teclas siguen en `keys.json` (`wari -keys`, `wari -keys-init`, `/keys`).
- **Propuestas de agy verificadas**: alt+1/2/3, el diff en el panel central y las marcas ✎ del árbol ya existían (la propuesta estaba desactualizada). Eran ciertas y se hicieron: historial de prompts con ↑/↓, aviso de CLI no instalada (stderr y ✓/✗ en el formulario) y notas de garantías en el formulario (agy no impide escribir en modo planear; codex y opencode editan antes de que WARI lo vea), que además corrigió una afirmación mía ("solo lee") que no era cierta para agy. **Pendiente**: comprobar programáticamente la versión mínima de cada CLI (hoy solo está en comentarios) y plegar a demanda los bloques de herramientas.

## 2026-10-20 · Segunda pasada sobre el feedback de Codex y Grok
- **Diff sin checkpoint**: `ctrl+r` sobre un agente cuyas ediciones no tienen checkpoint (codex, opencode, comandos de shell) muestra el archivo contra git HEAD (`Supervisor.GitDiff`, `git show` por `internal/proc` con `LC_ALL=C`, lectura acotada con `os.Root`). Solo se ve; no se puede revertir.
- **Barra inferior**: con un choque, la información de agentes se abrevia entera (`act 0/2 · cola 0`) en vez de cortarse a mitad de palabra.
- **Comandos de herramientas**: el resumen admite 600 runas (antes 80).
- **Chips de estado**: mismo vocabulario en mayúsculas en la fila ancha y la angosta; IDLE con colores adaptativos que contrastan (subagente Sonnet).
- **Desplazamiento con ↑ en 202×49**: no se reprodujo; dos pruebas (layout y chat con texto ancho y largo) confirman que la vista nunca excede filas ni columnas. Si ocurre en Terminal.app, es de la terminal y no de la vista.
- **Aviso de turno caro**: un turno de 100 mil tokens o más deja una línea en el chat ("este turno gastó 226.3k tokens…"); el gasto alto de codex es su contexto inicial.
- **Choque simultáneo**: `TestSimultaneousProposalsOnSameFileYieldOneOwnerAndOneConflict` lanza dos propuestas sobre el mismo archivo desde dos goroutines (20 rondas, con `-race`): siempre un dueño y un solo aviso de choque.
- **Configurador de atajos**: `wari -keys` muestra los vigentes y `wari -keys-init` escribe un `keys.json` con los predeterminados del sistema sin sobrescribir. No hay editor interactivo.

## 2026-10-18 · Lo que reveló el CI de macOS
- El CI de `main` falló solo en macOS. Los logs exigen sesión, pero las anotaciones son públicas: el CI ahora vuelca los fallos como anotaciones.
- **proc**: en macOS, señalar un grupo con solo zombis da `EPERM` (no `ESRCH`); `Kill` y `Cancel` devolvían error. **owner.Rel** y el test del sandbox: el directorio temporal vive bajo `/var → /private/var`. **watch**: kqueue entrega algún evento tarde. Corregidos en `newclis`.
- **SIGPIPE** (modo `-prompt`): `wari -prompt x | head -1` mataba a wari sin limpiar y dejaba al agente huérfano; ahora termina su grupo.

## 2026-10-17 · Orquestación del desarrollo
- **Decisión:** Claude Code (Opus) lidera y es el único que hace commit; subagentes Sonnet implementan y Haiku hace tareas mecánicas; Antigravity (Gemini 3.8 Flash) revisa los diffs con otra familia de modelos y genera los datos del tier 1. Máximo 2 agentes activos a la vez. Commits locales; push solo a pedido del autor. Detalle en `AGENTS.md` y `CLAUDE.md`.
- **Motivo:** máquina de 2 núcleos y 5,6 GB; la diversidad de modelos encuentra errores distintos, pero todo hallazgo se verifica (Antigravity adivinó mal flags y nombres de eventos de su propia CLI).
- **Descartado:** git worktrees por agente (PLAN §3); usar Claude dentro de Antigravity salvo como respaldo de cuota; gpt-oss.

## 2026-10-22 · Refactor del panel de agentes: ancho, pestañas, estado e iconos
- **Problema** (visto en herdr): la CLI real vivía en una columna de ~40 celdas, la lista de 6 filas le quitaba altura, el estado era solo RUNNING/EXITED, reabrir el panel con `ctrl+g` no le daba el foco y el formulario no marcaba el campo activo sin color.
- **Ancho**: `zoom_agents` (`alt+z`, también en la paleta) recorre lateral → ancho (60 %) → completo (solo agentes). Pasa aunque la CLI tenga el foco; `alt+1`/`alt+2` salen del modo completo. `geom.showEd` es falso en completo.
- **Pestañas**: con un agente en terminal la lista se reemplaza por una fila (`1 ● nombre  2 ◐ otro  +`); el terminal recupera las filas. Los estilos no se anidan (lipgloss estropeaba el ANSI de un texto ya coloreado al subrayarlo).
- **Estado por título y silencio** (`term.Pane.Activity`): título con spinner braille → trabaja; `✳` → espera; si no, escribió hace menos de 1,2 s → trabaja. Es una pista, no una garantía; un tick de 700 ms repinta las pestañas.
- **Iconos** (`internal/tui/icons`): una tabla Nerd/emoji/ASCII verificada contra la fuente. La fuente (JetBrainsMono Nerd Font Regular y Bold, OFL) viene en `assets/fonts/` y se instala sin red con `scripts/install-font.sh`; no se incrusta en el binario.
- **Pendiente**: ratón (clic en pestañas), cambio de agente por número, ediciones de agentes en terminal (ctrl+r vacío: no pasan por `orch`), partir `panel.go` (1950 líneas) en vista de lista, chat, terminal y diff. La revisión pesada con `agy` no se hizo: `agy` pide iniciar sesión (Google OAuth) y eso es del autor.

## 2026-10-22 · Tiling libre: los agentes son tiles, no un panel
- **Problema**: el "panel de agentes" era una columna fija (lista + chat + terminal) que ahogaba a la CLI real. El autor pidió que los agentes corran y se muevan como quieran. Debate con `agy` (Gemini, en herdr) sobre la UI con herdr de inspiración; el motor de tiles lo escribió un subagente Sonnet y el cableado, el líder.
- **Motor** (`internal/tui/tile`, puro, sin dependencias): árbol de divisiones binarias con hojas libres. Dividir, cerrar, intercambiar, mover a un borde, foco por dirección, redimensionar, maximizar, ratón (acierto y arrastre de divisores) y JSON validado. Con poco sitio se ocultan **hoja a hoja las de menor prioridad** (chat < árbol < agentes < editor); el editor nunca. Los mínimos por tipo son 14×4 (árbol), 36×8 (chat), 50×10 (agente).
- **Agentes fuera del panel**: `tui.TermAgent` (`termagent.go`) es una CLI en terminal sin panel; el formulario emite `LaunchTerminalMsg` y el layout la coloca en un tile nuevo (`layout/tiles.go`). El panel de chat sigue existiendo para los agentes sin pantalla y el pipeline, y **está oculto por omisión** (`ctrl+g`). El formulario es un cuadro superpuesto, aunque el panel esté oculto.
- **Teclas** (con una CLI en foco solo estas son de WARI): `alt+←↑↓→` foco entre tiles, `alt+z` maximizar/restaurar, `alt+h` modo tiles (`hjkl` foco, `HJKL` mover, flechas tamaño, `v`/`s` partir con agente nuevo, `n` nuevo, `z` zoom, `x` cerrar —pide repetir si la CLI sigue viva—, `esc` salir), `ctrl+t` agente nuevo, `alt+1/2/3` paneles. `agent_next/prev` pasan a `alt+]`/`alt+[` (eran `alt+↓/↑`).
- **Ratón** (nuevo): clic enfoca el tile, arrastrar un divisor lo mueve, la rueda llega a la CLI solo si ella pidió el ratón. Seleccionar texto en la terminal exige Shift.
- **Pantalla pequeña**: un agente nuevo que no cabe se maximiza solo; por omisión va junto al editor (a lo ancho desde 150 columnas, debajo si no).
- **Pendiente**: persistir el layout (el motor ya serializa), worktree por agente (+ montar el worktree en el sandbox para sus tests; la CLI sigue en el anfitrión), diff y ✎ de los agentes en terminal (`ctrl+r` sigue vacío para ellos), cinta de atención con `done`/`idle` al estilo herdr, modo triage, MCP/hooks para `claude` y ACP para `opencode`/`codex`. `go.mod` sin cambios.

## 2026-10-22 · Worktree por agente, opcional (el proyecto en vivo es lo normal)
- **Por qué opcional**: si cada agente trabajara siempre en su rama aparte, un servidor de desarrollo con recarga en caliente (`run dev`) no vería nada de lo que hacen. Por omisión el agente edita **el proyecto**; el campo "Espacio" del formulario elige "Worktree aislado" cuando se prefiere aislamiento (agentes en paralelo sobre los mismos archivos, experimentos).
- **`internal/workspace/worktree`** (git real en las pruebas): `Create` parte del HEAD, rama `wari/<nombre>`, carpeta `.wari/worktrees/<nombre>` (excluida en `.git/info/exclude`, no en el `.gitignore` del autor) y copia los archivos ignorados que lista `.wari/worktree-include` (por omisión `.env`, `.env.*` y `application-*.yml|yaml|properties`, en la raíz y en `src/main/resources/`; sin enlaces simbólicos, 1 MiB y 200 archivos como tope; lo copiado no entra al commit ni al parche). `Changes`, `Diff` y `Patch` son contra la base (incluyen lo no confirmado y lo nuevo). `Merge` confirma y hace `git merge --no-ff` en el árbol principal; con conflictos, árbol sucio que choca o una fusión del autor sin concluir, no toca nada. `Advance` mueve la base tras fusionar. `Remove` borra worktree y rama.
- **Seguridad**: argv siempre como lista, nunca shell; toda ruta se valida bajo `.wari/worktrees/`; nunca `--force`, `reset --hard` ni `checkout` sobre el árbol principal. Mínimo 512 MiB libres (cada worktree duplica `target/`, `bin/`, `obj/` al compilar).
- **Limpieza**: cada worktree guarda el PID de su WARI. Salir con normalidad borra los que no tienen cambios; si la terminal se cierra de golpe (herdr mata el panel) queda el worktree, y el siguiente agente aislado lo recoge con `Prune` solo si su dueño ya no existe y no hay nada que perder (árbol limpio y sin commits propios). Los que tienen trabajo se conservan siempre (`git worktree list`).
- **En el layout** (modo tiles): `d` escribe el parche en el directorio temporal y lo abre en el editor, `m` fusiona (pide repetir), `r` descarta y mata la CLI (pide repetir). Cerrar un tile con cambios sin fusionar se niega y dice qué hacer. El título muestra `⎇ wari/<nombre>`. El worktree se crea de forma síncrona (unos cientos de ms).
- **Pendiente**: montar el worktree en el sandbox para correr sus tests; sin git no hay worktree (el agente aislado se rechaza con un aviso, no se degrada a escondidas).

## 2026-10-22 · Revisión multi-IA y qué se corrigió
- **Revisores**: `agy` (Gemini 3.8 Flash, plan, en herdr) verificó cada hallazgo del informe de GPT (`informe_revision_WARI_main_4fbb51e.md`) y de Codex/Grok contra el código de hoy; una sesión de Claude Sonnet (plan, en herdr) revisó adversarialmente el código nuevo (tiles, worktree, termagent). Cada afirmación se comprobó leyendo el código antes de tocarlo (agy citaba un `terminal.go` que ya no existe).
- **Del informe de GPT, corregido**: H02 (RunID con 4 bytes aleatorios), H03 (con `-accept-edits`, sin checkpoints WARI no arranca), H07 (un resultado exitoso seguido de una salida con error ya es error), H12 (el supervisor cierra el almacén), H01 (aviso explícito en `-prompt -accept-edits`; no hay checkpoints en ese modo). **Del feedback de Codex/Grok**: los 9 problemas visuales y los 4 hallazgos ya estaban corregidos antes (costo oculto si es 0, diff contra git HEAD, aviso de turno caro, prueba de choque simultáneo).
- **Siguen abiertos y documentados como límites** (no son defectos de esta ronda): H04 (la copia previa es mejor esfuerzo: el evento llega con la CLI ya ejecutando), H05 (revertir no compara el contenido actual con el esperado), H08 (la limpieza del grupo ignora errores de señal), H09 (el watcher puede quedar parcial sin aviso), H10 (los checkpoints no llevan firma ni hash), H11 (sin límite de retención del historial). Los agentes en terminal **no pasan por checkpoints ni por la detección de choques de `orch`**: lo que hay es `d` en el modo tiles (diff del proyecto o del worktree contra HEAD) y el aislamiento opcional por worktree.
- **Del revisor Claude, corregido**: cerrar un tile con worktree ya no borra nada si no se puede comprobar el estado (alto); el nombre del worktree se reserva con `Mkdir` atómico y el rollback ya no borra una rama ajena; un agente sin sitio es alcanzable con el foco (se maximiza); el tick de estados se vuelve a armar; la fusión se niega con cambios en el índice; un proyecto en subcarpeta de un repo se rechaza; `Prune` no toca ramas desacopladas; los errores de `Remove` se muestran; el ratón no cambia el foco con un formulario abierto, desarma las confirmaciones y no manda coordenadas negativas a la CLI. Sin corregir: crear el worktree bloquea la interfaz unos cientos de ms (bajo) y `opencode --prompt <texto>` (no se inventan flags: pendiente de verificar `--prompt=`).
- **Tercera lectura (agy sobre el diff de los arreglos)**: confirmó dos regresiones reales, ya corregidas: `moveFocus` con un zoom activo lo apagaba al llamar a `Zoom` tras `SetFocus` (con zoom, el foco arrastra el zoom), y `rollbackAdd` ya no dejaba la rama huérfana (git se niega a borrar una rama en uso por otro worktree, así que no pisa a otra instancia). Además: el supervisor deja `Store=nil` antes de cerrarlo y `Available` compara rutas sin distinguir mayúsculas en Windows y macOS. Descartado: nada de lo que citó era falso, pero su "bucle de zoom" se reducía al primer punto.

## 2026-10-23 · Iconos: Nerd Font por omisión
- `auto` pasa a elegir **Nerd Font** siempre (antes solo en kitty, WezTerm y Ghostty, y el autor, con alacritty, veía emoji aunque tiene la fuente). La fuente oficial viene en `assets/fonts` y `scripts/install-font.sh` la instala sin red; hay que elegirla en la terminal. Cae a emoji con `WARI_NERD_FONT=0` o en una consola `TERM=linux`/`dumb`. Mismo criterio en el árbol (`filetree.ParseIconMode`) y en los agentes (`icons.ParseMode`).
- **Logos oficiales con su color y la fuente dentro del binario** (misma fecha): el árbol dibuja el logo de cada lenguaje y herramienta (óvalo de PHP, taza de Java, Kotlin, C#, Go, Python, Rust, Docker, Git, Gradle, Maven, Spring, npm, Node, HTML, CSS, JS, TS, SQL…) con su color de marca, solo con Nerd Font y no en la fila seleccionada. Los codepoints salen de devicons y Material Design de la fuente incluida y se comprobaron dibujándolos con ella. `pom.xml`, `application*.yml|properties`, `.env*`, `build.gradle*` y `package.json` tienen icono propio.
- **El repo maneja la fuente**: `assets` embebe JetBrainsMono Nerd Font Regular (+OFL) y `internal/fontinstall` la deja en `~/.local/share/fonts` (Linux) o `~/Library/Fonts` (macOS) la primera vez que arranca el TUI con iconos Nerd y no hay ninguna Nerd Font (archivo, `/usr/share/fonts` o `fc-list` con el glifo U+E73D), y refresca fontconfig. Las terminales dibujan los glifos que su fuente principal no tiene con otra fuente instalada, así que no hay que tocar la configuración de la terminal (si ve cuadros, reiniciarla). Sin red. Se desactiva con `WARI_NO_FONT_INSTALL=1`. En Windows no se instala sola (usa `scripts/install-font.sh` equivalente a mano).
- **Pendiente**: logos de las CLIs de agentes (claude, agy, codex, opencode) en los títulos de los tiles: hoy usan glifos genéricos de `internal/tui/icons`.

## 2026-12-09 · Giro: orquestador ACP en Rust (rama `rust-acp`)
- **Decisión:** WARI pasa a ser `wari acp`, un agente ACP que Zed lanza y que supervisa agentes ACP hijos (`opencode acp`, `agy acp`, `claude-agent-acp`, `codex-acp`). El TUI en Go queda congelado en el tag `v0-go-tui` (nada se borró del historial). Plan: `docs/PLAN-RUST.md`.
- **Motivo:** Zed ya es el editor. El valor de WARI está en la supervisión: procesos, cupos, presupuestos, propiedad de archivos, checkpoints y gates. ACP deja interceptar escrituras y permisos de forma síncrona.
- **Descartado:** seguir con el editor propio; una extensión de Zed (no puede supervisar procesos ni interceptar a otros agentes).

## 2026-12-09 · SDK y forma del protocolo
- `agent-client-protocol` 5.7 (esquema 1.23) con las features `stdio` y `unstable_end_turn_token_usage`, constructores `Agent.v1()`/`Client.v1()`. Las versiones 3.x que citaba el borrador eran antiguas.
- **Hacia Zed:** capacidades por omisión (prompts de texto), `agentInfo` `wari`.
- **Hacia los hijos:** se anuncian `fs.readTextFile` y `fs.writeTextFile`, pero no `terminal`. Los hijos ejecutan comandos por su cuenta (opencode y agy lo hacen) y las lecturas quedan dentro del proyecto (ruta canónica bajo la raíz).
- **Verificado con agentes reales** (`testdata/acp/`, saneado):
  - **opencode 2.0.18** escribe el archivo y después llama a `fs/write_text_file` con el mismo contenido. Sus `tool_call` de edición llegan sin `locations`; la ruta aparece en el diff final.
  - **agy 1.5.27** nunca llama a `fs/*`: lee y escribe por su cuenta, e informa la ruta en las `locations` de su `tool_call` (`kind: edit`).
  - Ninguno de los dos pidió permiso por ACP para editar con la configuración del autor.
  - De ahí las instantáneas git (abajo): sin ellas, la copia "previa" de opencode era ya la editada, y la de agy no existía.
- **Dependencias fuera de la lista del plan.** `tokio-util` (feature `compat`) adapta la entrada y salida de tokio a los traits de `futures-io` que pide el transporte del SDK. `futures` (`join_all` al cerrar) y `hex` ya estaban en el árbol, por el SDK y por `serde_with`: como directas no añaden crates.

## 2026-12-09 · Procesos (`proc`)
- **Grupo propio por hijo.** Cada hijo es líder de su propio grupo. `pause`/`resume` envían SIGSTOP/SIGCONT al grupo. El cierre es SIGTERM+SIGCONT, 2 s de gracia y SIGKILL.
- **PGID reservado.** El líder se observa con `waitid(WNOWAIT)` y se recolecta al final: mientras es un zombi, su PGID no se reutiliza, así que ninguna señal alcanza a un grupo ajeno. Hay una sola escalada por proceso, compartida por `kill()` y por la salida del líder.
- **Guardián `wari __guard`.** Es el hijo directo y el líder del grupo. Tiene `PDEATHSIG=SIGCONT`, que lo despierta aunque el grupo esté pausado, y sondea `getppid()` cada 100 ms. Si WARI muere de golpe, termina el grupo entero.
- **Límites conocidos:**
  - Un descendiente que llama a `setsid` escapa del grupo.
  - Fuera de Linux, nix no ofrece `waitid` (macOS): el líder se recolecta antes de limpiar el grupo. Queda una ventana mínima de reutilización del PGID, que exige que los PID den la vuelta en microsegundos. No se escribe código `unsafe` para macOS sin poder probarlo.
  - En Windows `proc` es un stub que solo compila (la CI lo comprueba). `nix` es dependencia solo de Unix.

## 2026-12-09 · Supervisor (`orch`)
- **Actor.** Una sola tarea es dueña del estado; se le habla por `mpsc` + `oneshot` y emite `broadcast` (capacidad 4096). No conoce ACP ni procesos: usa `Driver` y `Launcher`.
  - Soltar la última `Handle` cierra el supervisor como `shutdown()`: mata a los agentes. Las puertas de escritura no cuentan, porque viven dentro de los drivers que posee el propio supervisor.
- **`Driver::prompt` envía al llamarlo**, no al primer `poll`. Así una cancelación posterior, incluida la que llega mientras se toma la instantánea, llega siempre detrás del turno al que apunta.
- **Lanzamiento.** El arranque más el handshake tienen un tope de 90 s. Cancelar durante el lanzamiento lo aborta (el proceso muere con el futuro) y suelta el cupo en el acto. Un número de lanzamiento descarta los resultados viejos.
- **Parar.** Parar a un agente con un turno en vuelo no suelta sus archivos en el acto: el proceso puede escribir hasta morir. Se sueltan al terminar ese turno, junto con el sellado.
  - Muerto el proceso, el supervisor da el turno por terminado aunque el driver no lo cierre (un descendiente fuera del grupo puede retener la salida del agente). `turn_done` ignora un segundo final del mismo turno.
  - Revertir a ese agente espera a que el turno se cierre.
- **Presupuestos y bucles.** Hay presupuestos de turnos, tokens y tiempo activo. Los bucles se detectan como la misma herramienta con los mismos argumentos N veces, o N turnos sin cambiar archivos. Ambos casos avisan y pausan al agente.
  - Un presupuesto agotado avisa y cancela una vez por turno, y un choque avisa una vez por archivo y turno: los eventos que siguen llegando no lo repiten.
  - `max_active` debe ser al menos 1: con 0 ningún turno empezaría, y la configuración se rechaza.
- **Tokens por turno.** Se suma el crecimiento de `usage_update.used` (el tamaño del contexto) durante el turno. Al terminar se añade lo que falte hasta `PromptResponse.usage.totalTokens`, tomado como total del turno.
  - El esquema es ambiguo: el campo dice "de este turno" y los totales, "de la sesión".
  - Con esta regla nunca se cuenta de menos: si el agente diera el acumulado de la sesión, el presupuesto se agotaría antes, no después.
  - opencode da en `totalTokens` la suma de entrada, salida, caché leída y pensamiento.

## 2026-12-09 · Checkpoints e instantáneas git
- **Antes de tocar un archivo.** Cuando un agente toca un archivo, por `fs/write_text_file` o informado en una herramienta, se reclama en `OwnerTable` y se guarda su contenido previo en `.wari/checkpoints/<ejecución>/<agente>/<turno>/`, con un manifiesto SHA-256.
  - Un choque con otro dueño pausa y avisa.
  - Al terminar el turno se sella lo que quedó en cada archivo, para que `revert` detecte los cambios de terceros (`--force` los ignora).
- **Instantánea por turno.** Al empezar cada turno se toma una instantánea git del árbol de trabajo (`git add -A` + `write-tree`).
  - Usa un índice temporal propio (`.wari/git-index-<pid>-<n>`), sembrado con una copia del del usuario y borrado junto con su cerrojo: el índice, las ramas y el stash del usuario no cambian, y dos WARI sobre el mismo repositorio no se pisan.
  - Si la semilla falla (por ejemplo, conflictos sin resolver fuera del proyecto), se repite desde un índice vacío; tras un tope vencido, no.
  - git corre en su propio grupo de procesos: al vencer el tope se matan también sus filtros. Los topes son 60 s para tomar y 10 s para leer, porque la lectura corre dentro del actor. Valen también para sus salidas: si un nieto las mantiene abiertas cuando git ya salió, se da por vencido (sin señalar a un grupo cuyo líder ya se recolectó).
  - Se usa la CLI de git, sin `git2` ni `gix`, por la regla de dependencias mínimas. `.wari/.gitignore` oculta los checkpoints y los índices.
  - Fuera de git, o con `"snapshots": false`, se usa el disco.
- **Contenido previo.**
  - Por `fs/write_text_file` es el disco, salvo que el disco ya tenga el contenido pedido (el agente escribió por su cuenta).
  - En ese caso, y para lo que se informa en herramientas, es lo que otro agente dejó al terminar su turno durante este o, si no, la instantánea del inicio del turno.
  - Revertir a un agente no borra lo que otro escribió mientras tanto. Un revert también actualiza el contenido previo de los demás.
  - Revertir no toca archivos que otro agente tiene reclamados en un turno en curso, ni con `--force` (que solo omite la comprobación de cambios de terceros).
  - Lo anotado de otros agentes lleva una generación. La instantánea marca la suya justo antes de que git lea el disco; lo anotado antes ya está en ella, que es más reciente, y se descarta.
- **Lecturas sin bloquear.** El supervisor abre los archivos del proyecto sin seguir enlaces y con `O_NONBLOCK`, y comprueba el tipo sobre lo abierto: una FIFO no lo congela y no cabe cambiar el archivo entre la comprobación y la lectura. Para saber si el agente ya escribió lo pedido se lee como mucho ese tamaño más uno.
- **Rutas bajo un archivo.** Guardar o escribir bajo un archivo se rechaza. Sellar, comparar y revertir tratan esa ruta como ausente; revertir falla sin tocar nada si restaurar pidiera una carpeta donde ahora hay un archivo.
- **Límites conocidos:**
  - Lo que un agente cambia por shell sin informarlo no entra en el checkpoint ni se revierte.
  - Los archivos ignorados por git usan el disco.
  - Si el autor cambia un archivo en pleno turno y el agente lo reescribe por su cuenta, revertir vuelve al estado del inicio del turno.
  - El watcher (`notify`) de R2 existe y tiene pruebas, pero no está conectado: las instantáneas cubren lo informado.

## 2026-12-09 · Cara norte (`acp_north`)
- **Comandos.** `/wari status|agents|pause|resume|stop|diff|revert|pipeline` y `@agente texto`; sin `@`, el texto va al último agente.
  - Los nombres de agente son `perfil.N` (N es la sesión de Zed) y únicos.
  - Los ids de las llamadas a herramientas se reescriben (`a<id>-<orig>`) para que dos agentes no choquen en el chat.
  - Los nombres se sanean para propiedad y checkpoints: ASCII `[A-Za-z0-9._-]`, el resto pasa a `_`, y como mucho 80 bytes. Un perfil como `revisor-código` vale.
  - `session/cancel` deja la cancelación en la cola del supervisor sin esperar respuesta: el bucle de despacho no se detiene si el supervisor está ocupado (por ejemplo, leyendo una instantánea).
- **Permisos de los hijos y frontera de confianza de la configuración.** `forward` (se preguntan en Zed, reescribiendo sesión e id), `allow` o `deny`. La configuración de usuario (`~/.config/wari/config.json` o `$WARI_CONFIG`) es de confianza y admite todos los campos, incluidos `agents` y `permissions: "allow"`. La del proyecto (`.wari/config.json`, que puede venir en un repositorio clonado) solo elige `default_agent` y endurece lo demás: bajar `max_active` y los topes de `budget`, `permissions: "deny"`, `snapshots: true`. Si trae `agents`, intenta relajar `permissions` o quita las instantáneas (`snapshots: false`), se ignoran con un aviso en el primer mensaje de la sesión. Un cupo o un tope mayor queda en el vigente, sin aviso. El `budget` de un paso de pipeline (también del proyecto) solo endurece los topes de la configuración: antes los reemplazaba, y `"budget": {}` los quitaba.
- **Pausas.** Una pausa de 400 ms o más se pregunta en Zed como permiso (`reanudar`/`cancelar`): Zed no tiene interfaz para un agente pausado y el turno quedaría mudo.
  - Si no hay respuesta (cancelada o con error), se cancela el turno.
  - Si se perdieron eventos, se mira el estado: pausado, se pregunta igual; corriendo, se cierra el diálogo pendiente; terminado, el final del último turno (`Snapshot.last_end`) dice si fue bien.
- **Pipelines** (`.wari/pipeline.json` o `.wari/pipelines/<nombre>.json`).
  - Los gates son `session/request_permission` con tres opciones: seguir, revertir y parar.
  - `{{prev}}` e `{{input}}` se sustituyen en una sola pasada: lo que trae el paso anterior no se vuelve a sustituir.
  - `session/cancel` despierta un gate pendiente.
- **Registro en Zed.** `agent_servers` con `"type": "custom"`, ruta absoluta del binario y `"args": ["acp"]`. Un proceso supervisa una sola carpeta: la de su lanzamiento, que Zed hace en la raíz del proyecto. Si `session/new` trae otro `cwd` (por ejemplo, otra raíz de una ventana con varias), se avisa en el primer mensaje de esa sesión, en vez de abrir un supervisor por carpeta. El binario de Rust se instala en `~/.cargo/bin/wari` y el `wari` en Go de `~/.local/bin` sigue siendo el primero en el PATH.

## 2026-12-10 · R8: el harness de cada agente
El autor probó R0–R7 en Zed: un supervisor con `@` manual no era lo que buscaba. Pidió el harness entero de cada agente (`@claude /usage`, sus herramientas y opciones), que los agentes se hablen por debajo y un modo auto (R8–R10 en `docs/PLAN-RUST.md`).
- **Canal lateral `acp_south::harness::Hub`.** Comandos, opciones de sesión, modos y capacidades de cada hijo son cosas de ACP; `orch` no las conoce (no sabe de ACP). El `Hub` lo comparten el lanzador y el norte, con un `Mutex` que nunca cruza un `.await`, y avisa de cada cambio por `broadcast`. Las órdenes `set_config_option`/`set_mode` viajan por el mismo canal que los prompts del hijo, así que el bucle de su sesión las atiende también dentro de un turno.
- **Selector «Agente» con categoría `mode`.** Va primero y Zed lo muestra donde muestra el modo. Así un agente no puede taparlo con su propia opción de modo: según la especificación, a igual categoría gana la primera. Las opciones del hijo pasan tal cual, sin renombrar categorías. Los `modes` de la sesión repiten el selector para clientes que no leen opciones. Zed ignora `modes` si lee opciones.
- **Comandos `/` en vez de `@`.** El menú de menciones de Zed convierte `@claude` en un enlace a `CLAUDE.md`. Se anuncia un `/<perfil>` por agente instalado. `@perfil` sigue valiendo si llega como texto. Un `@x` que no es un agente instalado es texto para el agente actual (una ruta, un correo): antes lanzaba un error. Las menciones de archivo (`resource_link`) llegan al hijo como enlace Markdown.
- **El agente actual se lanza al abrir la sesión** (`Handle::start`: sin turno ni cupo), para conocer sus comandos y opciones antes del primer mensaje. Su primer turno aprovecha ese lanzamiento.
- **Registro de agentes de Zed** (`~/.local/share/zed/external_agents/registry`). Se usan los agentes que Zed ya descargó, como claude-agent-acp, que no está en el PATH. `WARI_ZED_REGISTRY` fija otra carpeta o, vacía, ninguna; las pruebas la vacían para no lanzar agentes reales de la máquina.
- **Servidores MCP de la sesión.** Los que Zed pasa en `session/new` llegan a cada hijo. Los `http`/`sse` se quitan si el hijo no los admite; `stdio` lo admiten todos.
- **Instrucciones.** Van como `systemPrompt` (modo `append`) si el hijo lo admite (claude-agent-acp). Si no, delante de su primer mensaje que no sea un comando `/`.
- Probado con claude-agent-acp 0.116.0 real: `/claude /usage` devuelve su informe de uso a través de WARI.

## 2026-12-10 · R9 y R10: agentes que se hablan y modo auto
- **MCP por stdio con un puente.** Todos los agentes ACP admiten servidores MCP `stdio`; `http` no siempre (agy y opencode, sí; otros, no se sabe), y el transporte `acp` de claude-agent-acp es inestable y solo suyo. WARI pasa a cada hijo `wari mcp` (el mismo ejecutable) con `WARI_MCP_ADDR` y `WARI_MCP_TOKEN` en su entorno. El puente es un relé de bytes hacia el servidor del norte, en `127.0.0.1` con un puerto libre. El token (128 bits, de `RandomState`, que se siembra del sistema) dice qué agente llama y en qué sesión de Zed. El puente vive en el grupo de procesos del hijo y muere con él.
- **Sin la feature `net` de tokio.** Añadiría `socket2`. El servidor usa `std::net`: un hilo acepta y cada conexión lleva dos hilos (lector y escritor). Hay una conexión por agente hijo, así que son pocos.
- **Lo escribió agy.** El servidor, el puente y el cliente MCP del eco los escribió agy (Gemini 4 Carbon, en herdr, en modo auto) con una especificación de Claude, mientras Claude no tenía cuota. Claude lo revisó antes de integrarlo.
- **`ask` espera la respuesta.** No hay `wait`: Claude Code lanza varias llamadas a la vez, y las llamadas largas mandan progreso. El encargo es un turno de la instancia del agente en esa sesión de Zed, la misma con la que habla el autor. Si está ocupada, el encargo espera hasta 10 minutos; si murió, se relanza una vez.
- **Supervisor (`Handle::delegate`).**
  - Quien espera cede su cupo: si no, con `max_active` 1 el encargo no correría nunca. El encargo pasa delante en la cola porque es parte de un turno que ya corre.
  - El reloj de presupuesto de quien espera no corre.
  - Al acabar el turno encargado, el supervisor cierra el encargo antes de repartir cupos, y quien esperaba recupera el suyo aunque se pase un momento de `max_active`: esperar dejaría al agente colgado a mitad de turno.
  - El encargado puede editar los archivos de quien lo espera, directa o indirectamente: la propiedad pasa a él y vuelve a su dueño al acabar su turno. Sin esto, el caso típico («escribe esto, que agy lo revise y lo arregle») chocaría.
  - Un ciclo o más de 3 niveles es un error, no una espera, porque quedaría bloqueado para siempre.
- **Tarjetas.** Un encargo se ve en Zed como `ToolCall` de tipo `other`, titulado «claude → opencode: <primera línea>». Su contenido es el encargo y el texto del encargado, que se refresca cada 300 ms: el texto de dos encargos a la vez no se mezcla en el chat. Las herramientas del encargado, sus permisos y sus pausas se ven y se preguntan como las de cualquier agente.
- **Cancelar.** `session/cancel` cancela al agente del chat y a los encargados en vuelo de la sesión. Si el cliente MCP cancela la llamada o se desconecta, el futuro de `ask` se suelta y su guarda cancela el turno encargado y cierra el encargo.
- **Modo auto (R10).** El principal recibe instrucciones con los demás agentes, su descripción y cuándo usar `ask`. Van como prompt de sistema si el hijo lo admite y, si no, delante de su primer mensaje que no sea un comando. Las `instructions` del servidor MCP explican `ask` a todos.
- **Prueba real:** en modo auto, claude-agent-acp 0.116.0 encontró `wari: ask` (con su `ToolSearch`), se lo encargó a opencode y contestó con su resultado. Zed mostró la tarjeta «claude → opencode: Calcula 17*23…». Al cerrar no quedó ningún proceso.
- **Tras las revisiones** (`/code-review` y agy):
  - **Esperar a un agente ocupado también cede el cupo** (`Handle::park`, un encargo sin turno). Si no, con todos los cupos esperando, el agente en cola no arrancaba nunca. Los ciclos cuentan también estas esperas.
  - **Un encargo sin nadie que lo espere se deshace:** si quien encargó termina su turno, si su `ask` se suelta a mitad (el supervisor o el asa, según quién llegó antes) o si Zed cancela antes de que el encargo esté anotado.
  - **Lo prestado vuelve a quien lo prestó.** Si el del medio de una cadena acaba antes, el préstamo pasa a debérsele al anterior. Al parar a un encargado vuelve ya, sin esperar a que muera su proceso, porque un agente que se para no reclama nada más.
  - **Lo que Zed recibe tras cancelar:** ACP pide que las actualizaciones lleguen antes de la respuesta al turno. Tras una cancelación, la respuesta espera hasta 5 s a que se cierren las tarjetas de los encargos en vuelo. Un `ask` soltado cierra la suya como fallida.
  - **Cancelar el turno en cola de la instancia de una sesión** ya no aborta su arranque: queda en reposo con su sesión abierta.
  - **El harness de cada sesión va en su propia entrada del hub** (`Seat`): la de un lanzamiento abortado no borra la del siguiente.

## 2026-12-09 · Revisiones cruzadas y CI
- Siete revisiones de agy (Gemini 4 en herdr; las seis primeras en modo plan). Cada hallazgo se verificó en el código antes de aplicarlo.
  - **Tercera ronda:** ruta degradada de `proc`, cancelación en gates y durante el lanzamiento, tokens por turno, carpetas nuevas en `fs/write_text_file`.
  - **Cuarta ronda:** contenido previo con escrituras concurrentes, índice git propio y huérfano, rutas bajo archivos y carpetas, enlaces al escribir, diálogo de pausa sin respuesta, git dentro del actor.
  - **Quinta ronda (6 hallazgos, todos aplicados con pruebas que fallan sin el arreglo):** FIFO y archivos enormes en la puerta, parar en pleno turno, generación de lo anotado frente a la instantánea, rutas bajo archivos en sellado y revert, diálogo de pausa tras perder eventos, topes de git.
  - **Sexta ronda (3, aplicados):** un turno que el driver no cierra al morir, la reanudación perdida entre eventos, revertir a un agente que aún termina su turno.
  - **Séptima ronda (Gemini 4 Carbon, sobre `587d19f` y `e7c9983`; 3 hallazgos):**
    - Aplicados: el proyecto subía `max_active` y apagaba `snapshots` sin aviso; y `GIT_GLOB_PATHSPECS`, `GIT_NOGLOB_PATHSPECS` y `GIT_ICASE_PATHSPECS` en el entorno hacían salir con 128 a `check-ignore` y `ls-tree`, y las instantáneas caían al disco en silencio.
    - Documentado como límite: un pipeline de N pasos `auto` gasta hasta N veces el tope por agente. Un presupuesto acumulado cambiaría la semántica (los topes son por agente), y el pipeline lo lanza el usuario, que ve «paso i/N» y puede pararlo.
- **`/code-review` (high) sobre la rama:** 10 hallazgos, 9 aplicados con pruebas: la última asa cierra, revert espera el sellado y respeta la propiedad ajena, avisos únicos, nombres saneados, final del turno tras perder eventos, sustitución en una pasada, `max_active` 0 y dependencias documentadas.
  - El restante, git dentro del actor, sigue como límite (arriba). Se le quitó la consecuencia más visible: la cancelación ya no lo espera.
  - Lo de macOS quedó como límite documentado (arriba).
- **`/security-review` sobre la rama.** Claude encontró los dos hallazgos de la configuración del proyecto (`agents` ejecutaba comandos del repositorio; `permissions: "allow"` aprobaba sin preguntar). agy (Gemini 4 Carbon, por encargo del autor mientras Claude no tenía cuota) los cerró junto con dos endurecimientos en `39ad457`, y Claude lo revisó después: faltaba que un paso de pipeline no pudiera ampliar el presupuesto (corregido, con prueba). Los cuatro cambios de agy:
  - Separación de confianza entre configuración de usuario (`~/.config/wari/config.json` / `$WARI_CONFIG`) y de proyecto (`.wari/config.json`), impidiendo que un repositorio clonado inyecte comandos en `agents` o relaje `permissions` a `"allow"` (avisa en el chat).
  - Endurecimiento frente a enlaces simbólicos en `.wari` y `.wari/.gitignore` (creación paso a paso sin seguir enlaces en checkpoints e instantáneas, y `create_new` atómico para `.gitignore` y la semilla del índice).
  - `open_regular` y tope de lectura en `fs/read_text_file` (16 MiB), `Config::load` y `Pipeline::load` (1 MiB), evitando agotar el pool bloqueante con FIFOs o la RAM con archivos enormes.
  - `--literal-pathspecs` en `git ls-tree`. El motivo que dio agy (corchetes y comodines) no aplica: `ls-tree` ya los toma literalmente. Sí hace falta para los nombres que empiezan por `:`, que git lee como magia de pathspec: `ls-tree -- :a.txt` buscaba `a.txt`; si no existía, `:a.txt` contaba como ausente y revertir lo borraba. El contenido no se veía afectado: sale de `cat-file <árbol>::a.txt`, que sí es literal. Claude añadió el mismo arreglo en `check-ignore` (con `./` delante, porque rechaza `--literal-pathspecs`) y una prueba que falla sin cada uno.
- **CI en GitHub Actions** sobre `main` y `rust-acp`:
  - Linux y macOS corren `scripts/check.sh`.
  - Windows corre `cargo build` y `clippy`.
  - Sin acciones de terceros: la toolchain se instala con `rustup`.
  - Primera ejecución (2026-12-10): en Linux falló una prueba de pausa que esperaba el estado `T` de un `sh` con un bucle de `sleep`. En Ubuntu `sh` es dash, que lanza los comandos en primer plano con `vfork`: un `SIGSTOP` antes del `exec` deja al hijo detenido y al padre en `D`, esperándolo, sin llegar a `T`. Para el producto da igual (el agente tampoco avanza, y `resume` o `kill` lo sacan); la prueba ahora espera con `wait` a un hijo en segundo plano. En macOS, `check.sh` salía con 1 sin escribir nada. Allí `cargo` viene del rustup de Homebrew y no existe `~/.cargo/env`, y un `source` fallido termina el bash 3.2 aunque lleve `|| true`; ahora se comprueba antes de cargarlo. Si el script vuelve a fallar sin salida, el paso lo repite con `bash -x` y anota el final de la traza. Después falló el watcher: FSEvents arrastra «creado» en los eventos siguientes de un archivo recién creado, y una modificación salía como creación. Ahora recuerda de qué archivos ya avisó. El watcher todavía no está conectado al producto. Por último, dos pruebas miraban `/proc` para saber si un proceso vivía; fuera de Linux usan la señal 0. Con eso, la quinta ejecución pasó en los tres sistemas.
