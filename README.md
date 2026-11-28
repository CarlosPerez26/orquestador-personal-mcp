# orquestador-personal-mcp

Servidor MCP en **Rust** con **SQLite** embebido para orquestar el desarrollo asistido por IA, pensado como guía práctica para programadores novatos: **el agente gobernado por el orquestador no tiene capacidad de escribir ni editar contenido del proyecto en el host**. Únicamente crea archivos en blanco mediante *scaffolding*, explica qué implementar y por qué, anota correcciones `REVIEW:` respaldadas por evidencia verificable y ejecuta validaciones en contenedores Docker `--rm` y Git, dejando al consumidor la libertad de decidir quién escribe el código y con qué herramienta.

> **Estado:** Contrato v0 y catálogo de 16 herramientas definidos (pendiente definir dónde residen los `checks` autorizados: `.toml` o SQLite).

---

## Contrato del Proyecto (v0)

### 1. Frontera de Capacidades de la Sesión (MCP + Hooks)
> **Principio:** El agente gobernado por el orquestador no puede escribir ni editar contenido funcional del proyecto en el host. Sus únicas operaciones de escritura autorizadas son crear archivos vacíos mediante `fs_scaffold` e insertar anotaciones `REVIEW:` mediante `fs_comment_review`. El consumidor conserva la libertad de decidir quién escribe el código y mediante qué herramienta o sesión.

- **Separación explícita de responsabilidades:**
  - Crear archivos vacíos -> **MCP** (`fs_scaffold`).
  - Insertar anotaciones `REVIEW:` inmutables -> **MCP** (`fs_comment_review`).
  - Explicar qué debe implementarse y por qué -> **Agente**.
  - Escribir, modificar código y retirar anotaciones `REVIEW:` al corregir -> **Fuera de las capacidades del MCP** (decidido por el consumidor).
  - Revisar y verificar cambios -> **Agente + MCP**.
- **Creación exclusiva de archivos vacíos (`fs_scaffold`):** crea archivos estrictamente vacíos (0 bytes, aceptando lotes `paths`, sin sobrescribir existentes y bloqueando rutas protegidas como `.git/` o `.env`).
- **Anotación de correcciones vinculada a evidencia (`fs_comment_review`):** cuando el agente revisa cambios y detecta discrepancias, puede insertar únicamente comentarios con etiqueta `REVIEW:` en las líneas señaladas (aceptando lotes `comments` aplicados de abajo hacia arriba). Cada observación exige respaldo verificable en su contrato (`evidence_type`: `test | documentation | static_analysis | contract`, `evidence_ref` y `reason` indicando qué falla respecto al requisito acordado y qué corregir). El servidor valida `evidence_ref` antes de escribir: para `test` y `static_analysis` comprueba en SQLite que exista una ejecución real en `workflow_runs` para ese `workspace_id` y estado examinado; para `documentation` exige fuente y versión/sección identificable; y para `contract` exige referencia a un requisito o intención registrada. Además, fuerza el prefijo de comentario según la extensión, rechaza fragmentos de código dentro del comentario, impide saltos de línea y no modifica ni elimina líneas existentes. Las anotaciones son **inmutables para el agente**: únicamente el consumidor (o quien él designe fuera de la sesión gobernada) las retira al aplicar la corrección.
- **Lectura y borrado mediante el cliente:** el agente utiliza las herramientas nativas de su cliente para leer archivos y eliminar archivos obsoletos.
- **Alcance real de `.agents/hooks.json` (restricción de cliente y agente, no de SO):** los hooks bloquean las herramientas nativas de escritura y edición conocidas del cliente (y filtros de escritura directa en shell), permitiendo la lectura y el borrado nativos junto con las herramientas de `orquestador-personal-mcp`. Se asume explícitamente que esta barrera delimita **las capacidades de la sesión gobernada** para que el agente conozca sus límites; no constituye un aislamiento de sistema operativo ni impide que procesos externos o invocaciones arbitrarias de bash evadan un filtro.

### 2. Seguridad de Rutas y Límites Estrictos de Salida
- **Frontera del workspace (`--allowed-root`):** el servidor arranca con raíces autorizadas explícitas; toda herramienta valida `workspace_path`, deriva un `workspace_id`/`worktree_id` estable y rechaza *symlinks* o *reparse points* externos (mitigando carreras TOCTOU).
- **Límites en salidas de comandos:** ninguna herramienta (`docker_*`, `git_*`, `workflow_*`) puede devolver salidas ilimitadas al contexto del agente. `stdout` y `stderr` tienen límites independientes por líneas y bytes totales, capturados en streaming con `head` fijo y buffer circular `tail`.
- **Esquemas estrictos:** todas las herramientas siguen `ToolDefinition { name, description, input_schema }` con `"additionalProperties": false`.

### 3. Aislamiento Docker Efímero (`--rm`)
- **Configuración guiada:** `.devcontainer/Dockerfile` y `devcontainer.json` se crean en blanco con `fs_scaffold`. El agente indica qué dependencias y puertos investigar/configurar, el consumidor redacta o aporta la configuración y el agente valida que sea apta para el objetivo antes de ejecutar contenedores.
- **Ejecución efímera por defecto:** compilaciones, pruebas y linters corren dentro de contenedores `--rm` que se autodestruyen al terminar, sin dejar residuos en `docker ps -a`.
- **Imagen dedicada por proyecto:** cada proyecto usa su propia imagen (`devcontainer-<proyecto>:latest`) con dependencias mínimas según su dominio y cachés montadas por volumen.
- **Sin ejecución directa en el host (efectos persistentes controlados):** si existe `.devcontainer/`, no se instalan dependencias ni se ejecutan compilaciones o pruebas directamente en el entorno anfitrión. Se reconoce explícitamente que `--rm` elimina el contenedor al finalizar pero mantiene efectos persistentes en el workspace montado, volúmenes, cachés e imágenes; el endurecimiento estricto de seguridad Docker (red, sockets, montajes y límites de recursos) queda diferido para una etapa posterior.
- **Detección de colisiones:** se valida `.Mounts` y `forwardPorts` antes de reutilizar sesiones o publicar puertos.

### 4. Git Lineal bajo Confirmación del Consumidor
- **Base estable y ramas desacopladas:** `main` conserva el núcleo estable; las ramas nuevas trabajan de forma desacoplada y se sincronizan con `git rebase main` + `git merge --ff-only`.
- **Árbol limpio y staging explícito:** se bloquean cambios de rama, `rebase` o `merge` con cambios sin commitear; `git_commit` exige lista explícita de archivos (prohibido `git add .` o `-A`), inspecciona el *staged diff* para bloquear secretos o `.env`, y **nunca ejecuta `git push`**.
- **Control sobre cada commit y comando:** tras revisar los cambios y dar retroalimentación, el agente consulta si el consumidor está listo para commitear. Ningún `git_commit`, `git_branch_new` o comando sujeto a aprobación (incluido `git init -b main` por bash nativo) se ejecuta sin confirmación explícita, y al solicitarla el agente debe mostrar el **comando exacto de terminal** que ejecutará.
- **Contexto estructural (`git_dep_graph`):** compara cambios entre dos referencias (o contra `WORKTREE`) listando primero los archivos padre afectados con los modificados que los impactan, y aparte los archivos modificados independientes.

### 5. Guía Pedagógica de Pruebas, Evidencia y Huella de Workspace
- **Pruebas primero como guía (no obligación universal):** por defecto, el agente recomienda y explica los tests antes de implementar nueva lógica, detallando:
  1. Qué condición verifica el test.
  2. Por qué se espera ese resultado.
  3. Qué caso límite contempla.
  4. Qué comportamiento queda fuera de esa prueba.
- **Flexibilidad basada en evidencia pertinente:** cuando un cambio no amerita un test nuevo (configuración, dependencias, documentación o hallazgos de análisis estático), se permite avanzar exigiendo que toda revisión o cierre esté respaldado por evidencia pertinente (`test`, `documentation`, `static_analysis` o `contract`).
- **Clasificación de fallos y definición formal de huella (`fingerprint`):** `workflow_run_checks` corre en `--rm` y distingue el tipo de resultado (`PASS`, `TEST_FAILURE`, `BUILD_FAILURE`, `INFRASTRUCTURE_FAILURE`, `TIMEOUT`, `UNKNOWN`) para no confundir errores de entorno con funcionalidad pendiente. La huella es un hash SHA-256 determinista calculado sobre `HEAD`, cambios *staged*, *unstaged* y archivos *untracked* no ignorados por Git (excluyendo artefactos volátiles como `/target`, `node_modules/`, `*.db*` y cachés de compilación); si `fingerprint_before != fingerprint_after` o la huella actual cambia respecto a `current_fingerprint`, la evidencia queda automáticamente invalidada.

### 6. Distribución Standalone
- El servidor se compila como binario nativo único con SQLite embebido.
- El paquete comprimido contiene **únicamente** el binario y un archivo `.md` de arranque; un agente externo lee ese `.md` para generar la carpeta `.agents/` completa (configuración MCP local, reglas y `hooks.json`) y, tras recargar el servidor, queda gobernado por el MCP y sus hooks.

---

## Ciclo de Orquestación por Checkpoints y Memoria SQLite

En lugar de imponer un orden rígido de fases, la memoria liviana en SQLite (sin almacenar código fuente) gira alrededor del traspaso de turno entre la sesión gobernada y el consumidor:

1. **Inspección inicial (proyecto nuevo o avanzado):**
   - El agente ejecuta `docker_inspect_project`, `git_status` (con resumen del último commit por cada rama local) y `orchestrator_status`, además de leer `README.md` de forma nativa.
   - Si no existe Git, propone inicializarlo mostrando `git init -b main` para ejecutarlo por bash nativo tras confirmación.
2. **Plan, *scaffolding* y cierre de turno (`orchestrator_checkpoint`):**
   - Tras acordar el plan, el agente crea los archivos vacíos con `fs_scaffold`.
   - Justo antes de decir *"indícame cuando realices los cambios"*, `orchestrator_checkpoint` guarda en SQLite la intención del hito, qué se espera en cada archivo y el **hash SHA-256** exacto de esos archivos (y huella del workspace) en ese instante.
3. **Regreso con cambios (`orchestrator_check_changes`):**
   - Cuando el consumidor avisa que realizó cambios, `orchestrator_check_changes` compara el estado actual en disco contra el último checkpoint y devuelve:
     - `modified_expected`: archivos asignados que fueron modificados.
     - `untouched_expected`: archivos asignados que siguen sin cambios o vacíos.
     - `unexpected_modified`: archivos existentes fuera del plan que también cambiaron.
     - `untracked_created`: archivos nuevos creados fuera del plan.
4. **Revisión con evidencia, verificación y ajuste de alcance:**
   - El agente lee lo modificado, ejecuta `workflow_run_checks` en `--rm` cuando corresponda, deja anotaciones `REVIEW:` vinculadas a evidencia con `fs_comment_review` si detecta discrepancias y verifica ausencia de residuos con `docker_check_clean`.
   - Si hubo `unexpected_modified` o `untracked_created`, pregunta la intención del consumidor para rectificar el plan en SQLite; si todo está validado, consulta si desea commitear mostrando el comando exacto.

---

## Catálogo de Herramientas MCP (16)

| Categoría | Herramienta | Nivel | Propósito |
| :--- | :--- | :--- | :--- |
| Archivos | `fs_scaffold` | L2 | Crea archivos vacíos (0 bytes) en lote (`paths`) dentro del workspace autorizado. |
| Archivos | `fs_comment_review` | L2 | Inserta en lote comentarios `REVIEW:` vinculados a evidencia (`evidence_type`, `evidence_ref`, `reason`), sin código ni saltos de línea, de abajo hacia arriba. |
| Docker | `docker_inspect_project` | L0 | Inspecciona `.devcontainer/`, `.Mounts` y puertos en `docker ps`. |
| Docker | `docker_run_ephemeral` | L1/L2 | Ejecuta comandos aislados en `--rm` usando la imagen del proyecto (`build_if_missing` opcional). |
| Docker | `docker_check_clean` | L0 | Verifica ausencia de contenedores `dev-<proyecto>` huérfanos y colisiones de puertos. |
| Git | `git_status` | L0 | Rama activa, árbol de trabajo y resumen del último commit por cada rama local. |
| Git | `git_diff` | L0 | Diff acotado (`max_lines`) para `unstaged`, `staged` o rango entre referencias. |
| Git | `git_dep_graph` | L0 | Mapa causal de archivos padre afectados, dependientes e independientes. |
| Git | `git_branch_new` | L2 | Crea rama desacoplada con árbol limpio (bajo confirmación explícita). |
| Git | `git_commit` | L2 | Staging explícito, bloqueo de secretos y commit convencional (bajo confirmación explícita). |
| Git | `git_rebase_main` | L2 | Sincroniza la rama actual sobre `main` con árbol limpio. |
| Git | `git_merge_ff` | L2 | Integra rama desacoplada en `main` con `--ff-only` y borrado seguro opcional. |
| Orquestación | `orchestrator_status` | L0 | Consulta intención, último checkpoint y estado vigente de pruebas en SQLite. |
| Orquestación | `orchestrator_checkpoint` | L2 | Congela intención, archivos esperados y hashes SHA-256 al ceder el turno. |
| Orquestación | `orchestrator_check_changes` | L0 | Compara disco contra el último checkpoint (`expected`, `untouched`, `unexpected`, `untracked`). |
| Verificación | `workflow_run_checks` | L1/L2 | Ejecuta pruebas/linters en `--rm`, trunca salidas y registra `fingerprint` y `result_kind`. |

---

## Pendiente de Diseño
- **Configuración de `checks` autorizados (`.toml` vs. SQLite):** definir dónde se declara la lista de comandos de prueba y *quality gates* permitidos para `workflow_run_checks` en cada proyecto consumidor.
