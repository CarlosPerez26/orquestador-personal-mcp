# orquestador-personal-mcp

Servidor MCP en **Rust** con **SQLite** embebido para orquestar el desarrollo asistido por IA, pensado como guía práctica para programadores novatos: **el agente gobernado por el orquestador no puede escribir ni editar contenido funcional del proyecto en el host**. Únicamente crea archivos en blanco mediante *scaffolding*, inserta anotaciones `REVIEW:` vinculadas a evidencia verificable, explica qué implementar y por qué, y ejecuta validaciones en contenedores Docker `--rm` y Git, dejando al consumidor la libertad de decidir quién escribe el código y con qué herramienta.

> **Estado:** Contrato **v0** implementado y disponible (16 herramientas MCP y modelo de eventos SQLite *append-only*, sin archivo `.toml`). El **Contrato Objetivo v1 (Coautoría Estricta por Turnos)** está documentado más abajo como especificación de diseño, pendiente de implementación en una rama posterior (`feat/v1-controlled-writing`).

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
- **Anotación de correcciones vinculada a evidencia (`fs_comment_review`):** cuando el agente revisa cambios y detecta discrepancias, puede insertar únicamente comentarios con etiqueta `REVIEW:` en las líneas señaladas (aceptando lotes `comments` aplicados de abajo hacia arriba e impidiendo duplicar una anotación ya presente en la misma ubicación). Cada observación exige respaldo verificable en su contrato (`evidence_type`: `test | documentation | static_analysis | contract`, `evidence_ref` y `reason` indicando qué falla respecto al requisito acordado y qué corregir):
  - Para `test` y `static_analysis`, el servidor comprueba en SQLite que exista una ejecución real en `workflow_runs` para ese `workspace_id` y estado funcional examinado.
  - Para `documentation`, exige fuente, versión y sección identificable (validando su formato e identificabilidad; la interpretación semántica sigue siendo responsabilidad del agente y del consumidor).
  - Para `contract`, exige referencia a un requisito o intención registrada.
  - El servidor fuerza el prefijo de comentario según la extensión, rechaza fragmentos de código dentro del comentario, impide saltos de línea y no modifica ni elimina líneas existentes. Las anotaciones son **inmutables para el agente**: únicamente el consumidor (o quien él designe fuera de la sesión gobernada) las retira al corregir; cuando el servidor detecta su retiro en una revisión posterior, registra un evento `REVIEW_RESOLVED` en SQLite.
- **Lectura y borrado mediante el cliente:** el agente utiliza las herramientas nativas de su cliente para leer archivos y eliminar archivos obsoletos.
- **Alcance real de `.agents/hooks.json` (restricción de cliente y agente, no de SO):** los hooks bloquean las herramientas nativas de escritura y edición conocidas del cliente (y filtros de escritura directa en shell), permitiendo la lectura y el borrado nativos junto con las herramientas de `orquestador-personal-mcp`. Se asume explícitamente que esta barrera delimita **las capacidades de la sesión gobernada** para que el agente conozca sus límites; no constituye un aislamiento de sistema operativo ni impide que procesos externos o invocaciones arbitrarias de bash evadan un filtro.

### 2. Seguridad de Rutas y Límites Estrictos de Salida
- **Frontera del workspace (`--allowed-root`):** el servidor arranca con raíces autorizadas explícitas; toda herramienta valida `workspace_path`, deriva un `workspace_id` estable y rechaza *symlinks* existentes mediante `symlink_metadata()` (la mitigación completa contra carreras TOCTOU y el manejo específico de *reparse points* en Windows quedan como mejoras pendientes). Para `declared_ignored_inputs` en la huella, se permite consultar la existencia y hash de entradas como `.env.local` sin exponer su contenido y manteniendo bloqueado `.git/`, *traversal* y *symlinks*.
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
- **Control sobre cada operación Git y comando:** tras revisar los cambios y dar retroalimentación, el agente consulta si el consumidor está listo para integrar o commitear. Ningún `git_commit`, `git_branch_new`, `git_rebase_main`, `git_merge_ff` o comando sujeto a aprobación (incluido `git init -b main` por bash nativo) se ejecuta sin confirmación explícita; al solicitarla, el agente muestra el **comando exacto** y la aprobación queda vinculada al estado del repositorio (`HEAD`/árbol) sobre el que se pidió.
- **Contexto estructural (`git_dep_graph`):** compara dos referencias especificadas (`base_ref` y `target_ref` o `WORKTREE`) combinando el diff de Git con análisis estático heurístico por lenguaje (imports/módulos), listando archivos padre afectados con los modificados que los impactan, archivos modificados independientes y reportando explícitamente qué relaciones no pudo determinar.

### 5. Guía Pedagógica de Pruebas, Política de Checks y Huellas
- **Clasificación obligatoria antes de implementar:**
  - **Cambios funcionales (requieren pruebas):** modificaciones que introducen, alteran o pueden afectar entradas/salidas/transformaciones, reglas de negocio y validaciones, estados y transiciones, persistencia/consultas/migraciones, manejo de errores y límites, seguridad/permisos/restricciones, integraciones entre componentes o comportamientos existentes afectados por refactorizaciones.
  - **Cambios no funcionales (no requieren necesariamente pruebas nuevas):** formateo, correcciones ortográficas o documentales, comentarios que no alteran instrucciones operativas, renombrados internos sin cambio de interfaz ni comportamiento o cambios sin impacto sobre comportamientos verificables; deben validarse con evidencia pertinente (formato, análisis estático o revisión documental).
- **Criterio de decisión previo:** antes de implementar, el agente explica qué comportamiento puede verse afectado, qué pruebas existentes lo cubren, si requiere pruebas nuevas o ampliadas y por qué. Ante incertidumbre razonable sobre el impacto funcional, debe tratarse como cambio sujeto a pruebas; nunca se omite un test por considerar el cambio pequeño o sencillo.
- **TDD obligatorio cuando corresponda:** para todo cambio sujeto a pruebas se sigue estrictamente:
  1. **Rojo:** escribir primero los tests (detallando condición, resultado esperado, caso límite y alcance fuera del test) y verificar que fallan por la razón esperada, sin implementar aún el comportamiento nuevo.
  2. **Verde:** implementar únicamente lo necesario para satisfacer los tests.
  3. **Refactor:** mejorar la implementación sin cambiar el comportamiento.
  4. **Verificación:** ejecutar las pruebas y comprobaciones pertinentes (`workflow_run_checks`).
  5. **Commit:** registrar el incremento solo con verificaciones en `PASS` y confirmación explícita del usuario.
  - No se permite implementar primero y escribir tests después para simular retrospectivamente una fase Rojo. Si las pruebas existentes ya cubren suficientemente el comportamiento, no es obligatorio duplicarlas, pero sí ejecutar las pertinentes y justificar por qué no hacen falta nuevas.
- **Evidencia en revisiones:** toda revisión o cierre exige respaldo verificable (`test`, `documentation`, `static_analysis` o `contract`).
- **Política de `workflow_run_checks`:** ejecuta comandos y argumentos exactos autorizados por ecosistema en listas blancas integradas (sin argumentos libres ni archivo `.toml` en v0). Se aclara explícitamente que esta lista blanca restringe lo que el agente puede solicitar, pero no constituye un *sandbox* contra scripts o código malicioso dentro del propio proyecto. Distingue `result_kind` (`PASS`, `TEST_FAILURE`, `BUILD_FAILURE`, `INFRASTRUCTURE_FAILURE`, `TIMEOUT`, `UNKNOWN`).
- **Separación de huellas (física vs. funcional):**
  - **Huella física por archivo:** hash SHA-256 completo usado por `orchestrator_checkpoint` y `orchestrator_check_changes` para detectar cualquier cambio en disco (incluido el retiro de anotaciones `REVIEW:`).
  - **Huella funcional del workspace (`functional_fingerprint`):** hash SHA-256 determinista usado por `workflow_run_checks` y validación de evidencia. Se serializa con rutas ordenadas lexicográficamente, separadores `/`, permisos ejecutables/symlinks y distinción explícita entre archivo inexistente y archivo vacío (0 bytes), sobre `HEAD`, *staged*, *unstaged* y *untracked* relevantes (incluyendo existencia/hash de entradas locales ignoradas declaradas como `.env.local` sin almacenar su contenido, y excluyendo líneas con el prefijo exacto de anotación `REVIEW:` y artefactos volátiles de build). Así, insertar o retirar `REVIEW:` no invalida pruebas previas sobre el código funcional, mientras que cualquier cambio real sí las invalida si `fingerprint_before != fingerprint_after` o difiere del estado actual.
- **Frontera entre evidencia técnica y juicio semántico:** el sistema demuestra qué se ejecutó, qué cambió y qué evidencia se registró; no demuestra automáticamente que el agente comprendió el problema ni que la solución sea semánticamente correcta.

### 6. Distribución Standalone
- El servidor se compila como binario nativo único con SQLite embebido.
- El paquete comprimido contiene **únicamente** el binario y un archivo `.md` de arranque; un agente externo lee ese `.md` para configurar el servidor MCP localmente (generando `.agents/` con reglas y `hooks.json` en Antigravity CLI, o conectando el servidor en Cursor y OpenCode con reglas y permisos configurados por separado).

---

## Modelo de Eventos SQLite (*Append-Only*) y Checkpoints

SQLite conserva un **historial completo de eventos *append-only* sin almacenar código fuente** (auditoría lógica a nivel de aplicación; la resistencia criptográfica a manipulación directa del `.db` queda fuera de v0). Los registros históricos nunca se sobrescriben ni actualizan; `orchestrator_status` devuelve una proyección del estado vigente construida a partir de los eventos:

| Evento | Información que conserva |
| :--- | :--- |
| `CHECKPOINT_CREATED` | Intención del hito, archivos esperados y su hash físico SHA-256 inicial. |
| `CHANGES_DETECTED` | Clasificación de diferencias respecto al último checkpoint. |
| `REVIEW_ADDED` | Archivo, línea, `evidence_type`, `evidence_ref`, `reason` y huella funcional. |
| `REVIEW_RESOLVED` | Referencia al evento `REVIEW_ADDED` cuya anotación fue retirada tras corregir. |
| `CHECKS_EXECUTED` | Comando autorizado, `result_kind`, `fingerprint_before`/`after` y metadatos de salida. |
| `SCOPE_ACCEPTED` | Cambios fuera del plan aceptados explícitamente por el consumidor. |
| `COMMIT_CREATED` | Rama, hash del commit resultante y archivos incluidos. |

### Flujo de trabajo sobre eventos
1. **Inspección inicial:** `docker_inspect_project`, `git_status` (con último commit por rama local), `orchestrator_status` y lectura nativa de `README.md`. Si falta Git, propone `git init -b main` por bash nativo tras confirmación.
2. **Plan, *scaffolding* y traspaso (`orchestrator_checkpoint`):** crea archivos vacíos con `fs_scaffold` y emite `CHECKPOINT_CREATED` al ceder el turno.
3. **Regreso con cambios (`orchestrator_check_changes`):** compara disco contra el último checkpoint y emite `CHANGES_DETECTED` clasificando:
   - `modified_expected`, `untouched_expected`, `deleted_expected`
   - `renamed_expected`, `renamed_unexpected` (marcados con `rename_inferred: true` al ser inferencia heurística)
   - `unexpected_modified`, `deleted_unexpected`, `untracked_created`
4. **Revisión, resolución y cierre:** el agente lee lo modificado, corre `workflow_run_checks` (`CHECKS_EXECUTED`), registra `REVIEW_ADDED` si hay discrepancias (o `REVIEW_RESOLVED` cuando detecta que una anotación previa fue retirada) y valida limpieza con `docker_check_clean`. Todo cambio inesperado o renombrado requiere decisión del consumidor (`SCOPE_ACCEPTED`) antes de ajustar la intención; al cerrar, pide confirmación explícita con comando exacto para `git_commit` (`COMMIT_CREATED`).

---

## Catálogo de Herramientas MCP (16)

| Categoría | Herramienta | Nivel | Propósito |
| :--- | :--- | :--- | :--- |
| Archivos | `fs_scaffold` | L2 | Crea archivos vacíos (0 bytes) en lote (`paths`) dentro del workspace autorizado. |
| Archivos | `fs_comment_review` | L2 | Inserta en lote comentarios `REVIEW:` sin duplicados ni código, validando `evidence_ref` en servidor. |
| Docker | `docker_inspect_project` | L0 | Inspecciona `.devcontainer/`, `.Mounts` y puertos en `docker ps`. |
| Docker | `docker_run_ephemeral` | L1/L2 | Ejecuta comandos aislados en `--rm` usando la imagen del proyecto (`build_if_missing` opcional). |
| Docker | `docker_check_clean` | L0 | Verifica ausencia de contenedores `dev-<proyecto>` huérfanos y colisiones de puertos. |
| Git | `git_status` | L0 | Rama activa, árbol de trabajo y resumen del último commit por cada rama local. |
| Git | `git_diff` | L0 | Diff acotado (`max_lines`) para `unstaged`, `staged` o rango entre referencias. |
| Git | `git_dep_graph` | L0 | Análisis heurístico por lenguaje entre `base_ref` y `target_ref`/`WORKTREE` (incluyendo indeterminados). |
| Git | `git_branch_new` | L2 | Crea rama desacoplada con árbol limpio (bajo confirmación explícita vinculada al estado). |
| Git | `git_commit` | L2 | Staging explícito, bloqueo de secretos y commit convencional (bajo confirmación explícita vinculada al estado). |
| Git | `git_rebase_main` | L2 | Sincroniza la rama actual sobre `main` con árbol limpio (bajo confirmación explícita). |
| Git | `git_merge_ff` | L2 | Integra rama desacoplada en `main` con `--ff-only` y borrado seguro opcional (bajo confirmación explícita). |
| Orquestación | `orchestrator_status` | L0 | Proyecta intención vigente, último checkpoint, revisiones abiertas y estado de checks desde SQLite. |
| Orquestación | `orchestrator_checkpoint` | L2 | Emite `CHECKPOINT_CREATED` con intención, archivos esperados y hashes físicos SHA-256. |
| Orquestación | `orchestrator_check_changes` | L0 | Compara disco vs. último checkpoint (`modified`, `untouched`, `deleted`, `renamed_*`, `unexpected`, `untracked`). |
| Verificación | `workflow_run_checks` | L1/L2 | Ejecuta comandos/argumentos exactos autorizados por ecosistema en `--rm` y registra `functional_fingerprint`. |

---

## Contrato Objetivo v1: Coautoría Estricta por Turnos *(Diseño / Pendiente de Implementación)*

> **Alcance de esta sección:** define el contrato objetivo para **v1**, aún **no implementado** en el binario actual (v0). Su implementación se realizará en una rama dedicada (`feat/v1-controlled-writing`) conservando intactos Rust + SQLite *append-only*, Docker `--rm`, `functional_fingerprint`, huella física por archivo y Git lineal.

### 1. Filosofía de operación, único modo y denegación por defecto
- **Un único modo de operación:** no se separa entre modo estudiante y modo coautor. El agente mantiene autonomía para inspeccionar, preparar estructura vacía, revisar y verificar, pero toda modificación de contenido funcional queda sujeta a autorización humana por fase y pausas obligatorias entre turnos.
- **Regla de denegación por defecto (*default-deny*):** al iniciar el servidor o abrir una sesión, **no existe ninguna fase autorizada** y `fs_write` / `fs_edit` rechazan cualquier escritura. Crear un checkpoint (`orchestrator_checkpoint`) o archivos vacíos (`fs_scaffold`) **no** concede permisos de escritura; una autorización nunca nace de la iniciativa autónoma del agente, sino de una solicitud concreta del usuario seguida de confirmación verificable.
- **Doble barrera complementaria:**
  - *Barrera conversacional:* el usuario solicita un cambio, el agente inspecciona/prepara y presenta su propuesta (archivos, operaciones, fase y resultado esperado) sin escribir todavía, y espera el visto bueno del usuario antes de solicitar `orchestrator_authorize_phase`.
  - *Barrera técnica:* Antigravity exige confirmación con `force_ask` (mostrando fase y archivos concretos) y el servidor Rust rechaza cualquier `fs_write`/`fs_edit` sin autorización válida para esa ruta, operación y fase.
- **Objetivo:** eliminar la fricción de copiar/pegar manualmente código, `Dockerfile`, configuraciones y documentación sin ceder el control de los cambios ni saltar el ciclo TDD.

### 2. Clasificación de herramientas y permisos (`.agents/hooks.json`)
Se elimina cualquier regla general tipo wildcard (`.*orq.*`) que autoapruebe todas las herramientas MCP. Cada operación se clasifica explícitamente:

- **Autoaprobación explícita (`"allow"`, lista cerrada):**
  - MCP: `docker_inspect_project`, `docker_check_clean`, `git_status`, `git_diff`, `git_dep_graph`, `orchestrator_status`, `orchestrator_checkpoint`, `orchestrator_check_changes`, `fs_scaffold`, `fs_comment_review`, `workflow_run_checks`.
  - Nativas: lectura de archivos (`read_file` / `Read`) y comandos `run_command` / `Bash` de solo inspección/lectura.
- **Confirmación humana obligatoria (`"force_ask"`):**
  - MCP: `orchestrator_authorize_phase` (autorización humana de fase y archivos), `git_branch_new`, `git_commit`, `git_rebase_main`, `git_merge_ff`, `docker_run_ephemeral`.
  - Nativas: eliminación de archivos y comandos de inicialización Git (`git init -b main`).
- **Bloqueadas (`"deny"`):**
  - Nativas: `write_file`, `edit_file`, `replace_file_content`, `multi_replace_file_content`, `Write`, `Edit`, `MultiEdit`.
  - `Bash`: redirecciones/escrituras directas (`>`, `>>`, `tee`, `sed -i`), `mkdir` y generadores de proyecto (`npm create/init`, `npx create-`, `pnpm/yarn/bun create`, `cargo init/new`).

> **Dependencia de `force_ask`:** en Antigravity CLI, `"force_ask"` en `PreToolUse` ignora la caché *"Always Allow"* y exige confirmación en cada invocación. Sin embargo, depende del cliente: deja de aplicar si `agy` se ejecuta con `--dangerously-skip-permissions` o en clientes que no cargan `.agents/hooks.json` (como Cursor IDE u OpenCode, que requieren configurar políticas equivalentes propias).

### 3. Flujo de trabajo por fases y relación con TDD
1. **PREPARACIÓN:** inspección obligatoria (`docker_inspect_project`, `git_status`, `orchestrator_status`, `README.md`), clasificación previa (**funcional** vs. **no funcional**; duda razonable = funcional), `fs_scaffold` para archivos nuevos vacíos y `orchestrator_checkpoint`. Sin escritura de contenido funcional.
2. **TDD ROJO** *(solo cambios funcionales)*: tras autorización humana (`PHASE_AUTHORIZED`), el agente escribe/edita únicamente tests y stubs mínimos necesarios para compilar y demostrar el fallo. Ejecuta `workflow_run_checks` y confirma `TEST_FAILURE` identificando el test que falló y por qué corresponde al comportamiento esperado (un `BUILD_FAILURE` genérico no basta para demostrar Rojo). **Pausa obligatoria.**
3. **REVISIÓN DEL USUARIO:** el usuario revisa o edita manualmente. Al regresar, el agente ejecuta obligatoriamente `orchestrator_check_changes` antes de continuar.
4. **TDD VERDE** *(cambios funcionales)*: tras nueva autorización humana para `VERDE`, el agente implementa únicamente lo necesario en los archivos de implementación autorizados (sin alterar tests para ocultar un fallo) y verifica `PASS` con `workflow_run_checks`. **Pausa obligatoria.**
5. **REFACTOR / DOCS:** cuando corresponda refactorizar conservando comportamiento (bajo nueva autorización de fase y re-verificación `PASS`), o aplicar cambios **no funcionales** validados con formato, análisis estático o revisión documental.
6. **CIERRE:** verificación final, revisión del usuario y `git_commit` tras confirmación explícita con comando exacto.

### 4. Escritura controlada y responsabilidades (`fs_write`, `fs_edit`, `fs_comment_review`)
- **`fs_write` (nueva en v1):** crea contenido en un archivo nuevo o reemplaza el contenido completo de un archivo autorizado.
- **`fs_edit` (nueva en v1):** aplica ediciones acotadas sobre un archivo existente (coincidencia única del fragmento base), sin reescribir archivos completos innecesariamente.
- **`fs_comment_review` (conservada de v0):** señala discrepancias o hallazgos mediante anotaciones `REVIEW:` vinculadas a evidencia verificable sin modificar unilateralmente el código funcional (especialmente útil sobre código editado por el usuario o fuera del alcance autorizado de la fase).
- **Protección de rutas y huellas:** ambas herramientas nuevas reutilizan `WorkspaceContext` (`--allowed-root`, rutas relativas, bloqueo de `.git/` y `.env*`, rechazo de *symlinks* mediante `symlink_metadata()`), escriben mediante archivo temporal en el mismo directorio y reemplazo tras reverificar la huella.
- **Distinción en `expected_sha256`:**
  - **Archivo inexistente:** exige `expected_sha256: null` (falla si el archivo ya existe en disco).
  - **Archivo existente vacío (`0` bytes, p. ej. tras `fs_scaffold`):** exige el SHA-256 explícito del contenido vacío (`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`), distinto de `null`.
  - **Archivo existente con contenido:** exige el SHA-256 actual leído antes de editar; si cambió en disco tras la lectura (p. ej. por edición manual del usuario), rechaza la operación.

### 5. Autorización por fase y nuevos eventos SQLite
- **`PHASE_AUTHORIZED`:** registra `{ auth_id, checkpoint_event_id, phase, allowed_files, allowed_ops }`.
  - **Sin `max_writes`:** no se añade un contador numérico artificial; el alcance queda acotado por `(checkpoint_event_id, phase, allowed_files, allowed_ops)`.
  - **Estado de pausa estricta (`AWAITING_USER_REVIEW`):** al finalizar las ediciones (y verificaciones) de la fase autorizada y ceder el turno, el flujo pasa a `AWAITING_USER_REVIEW`. Mientras este estado esté activo, el servidor **rechaza** iniciar otra fase o conceder nuevas autorizaciones (`orchestrator_authorize_phase` y nuevas escrituras quedan bloqueadas; las lecturas siguen disponibles). La pausa solo se levanta cuando el usuario regresa con nuevas instrucciones y el agente ejecuta `orchestrator_check_changes`.
  - **Consumo, invalidación y renovación:** una autorización permite operar sobre todos los archivos listados en `allowed_files` dentro de esa fase sin pedir confirmación por cada archivo individual. Se **invalida** automáticamente al entrar en `AWAITING_USER_REVIEW`, al registrarse un nuevo `CHECKPOINT_CREATED`, al emitirse otra `PHASE_AUTHORIZED` o al detectarse cambios externos en `orchestrator_check_changes`; una autorización de `ROJO` nunca habilita escribir en `VERDE`. Solo se **renueva** mediante una nueva solicitud y autorización humana explícita.
- **`WRITE_APPLIED`:** registra `{ auth_id, phase, op, path, sha256_before, sha256_after }`.
  - **Fallo entre disco y SQLite (sin atomicidad distribuida):** no existe transacción atómica compartida entre el sistema de archivos y SQLite. Si falla la escritura física, no se registra `WRITE_APPLIED`. Si la escritura física tiene éxito pero falla la inserción de `WRITE_APPLIED` en SQLite, el servidor intenta restaurar el estado previo en disco (*best-effort*, análogo a `fs_comment_review`) y devuelve error explícito informando si la restauración tuvo éxito o si el disco quedó modificado sin evento registrado; nunca reporta éxito silencioso.

### 6. Garantías técnicas vs. garantías dependientes del cliente o disciplina operativa

| Garantía | Mecanismo responsable | Naturaleza |
| :--- | :--- | :--- |
| Frontera `--allowed-root`, bloqueo `.git/`/`.env*` y *symlinks* | `WorkspaceContext` en servidor Rust | **Técnica** (independiente del cliente) |
| Protección contra sobrescritura de cambios manuales (`expected_sha256`) | Verificación SHA-256 antes de escribir en `fs_write`/`fs_edit` | **Técnica** (en servidor) |
| Límite de archivos/operaciones por fase (`PHASE_AUTHORIZED` -> `WRITE_APPLIED`) | Proyección SQLite *append-only* | **Técnica** (en servidor) |
| Evidencia `PASS` vigente para `git_commit` y `workflow_run_checks` | `functional_fingerprint` + `workflow_runs` | **Técnica** (en servidor) |
| Bloqueo de `write_file`/`edit_file` nativas y `Bash` | `.agents/hooks.json` en Antigravity | **Dependiente de cliente/configuración** |
| Autenticidad humana de `PHASE_AUTHORIZED` | `"force_ask"` en `PreToolUse` sobre `orchestrator_authorize_phase` | **Dependiente de cliente/configuración** (excluido `--dangerously-skip-permissions`) |
| Respeto estricto a pausar entre turnos y no encadenar fases sin confirmación | Reglas + `SERVER_INSTRUCTIONS` + `force_ask` | **Mixta** (cliente con `force_ask`; operativa si se omiten hooks) |

---

## Estado de Implementación (Alcanzado vs. Pendiente)

### Alcanzado en el núcleo actual
- **`src/workspace.rs`:** validación de `--allowed-root`, `workspace_id` determinista y rechazo de *traversal*, rutas protegidas (`.git/`, `.env*`) y *symlinks* existentes mediante `symlink_metadata()` (con excepción acotada para entradas declaradas como `.env.local`: lee internamente sus bytes para calcular SHA-256, registra existencia y hash en la huella, y no devuelve ni persiste su contenido; los errores de `symlink_metadata()` en componentes intermedios quedan pendientes de propagación explícita en una pasada futura).
- **`src/fs_scaffold.rs`:** creación de archivos vacíos (0 bytes) en lote con prevalidación atómica y rollback *best-effort* de archivos y directorios nuevos creados.
- **`src/fingerprint.rs`:** huella determinista del filesystem actual (excluyendo líneas `REVIEW:` y artefactos volátiles) con propagación de errores de E/S distintos de `NotFound` en `declared_ignored_inputs` (al recorrer el filesystem directamente, aún no filtra por `.gitignore`, por lo que `.env.local` también entra en el recorrido general hasta integrar Git).
- **`src/db.rs`:** persistencia *append-only* de eventos en SQLite (`WAL`).
- **`src/mcp/` y `src/main.rs`:** servidor MCP JSON-RPC 2.0 sobre `stdio` (mensajes delimitados por líneas, con validación de inicialización `initialize` + `notifications/initialized`) que expone **las 16 herramientas del catálogo contractual**, validadas con pruebas de integración y subproceso stdio real.
- **`src/fs_comment_review.rs`:** inserción en lote (de abajo hacia arriba) de comentarios `REVIEW:` inmutables vinculados a evidencia verificable contra `EventStore`, rechazando saltos de línea, fragmentos de código y duplicados.
- **`src/orchestrator.rs`:** creación de checkpoints con hashes físicos y huella funcional, detección de cambios (`modified`, `untouched`, `deleted`, `renamed_*` heurístico, `unexpected`, `untracked`) y proyección de estado desde eventos *append-only*.
- **`src/output.rs` y `src/docker_ops.rs`:** captura acotada en streaming (`head` + `tail` circular) e inspección/ejecución aislada `--rm` por proyecto con detección de colisiones en `.Mounts` y puertos.
- **`src/workflow_ops.rs`:** ejecución de comandos exactos autorizados por ecosistema en `--rm`, clasificación determinista de `result_kind`, verificación `fingerprint_before == fingerprint_after` y registro `CHECKS_EXECUTED` en SQLite.
- **`src/git_ops.rs`:** `git_status`, `git_diff`, `git_dep_graph` (heurístico por lenguaje), `git_branch_new`, `git_commit` (staging explícito 1:1, detector de secretos y evidencia `PASS`), `git_rebase_main` y `git_merge_ff`.
- **`README-STANDALONE.md` y `scripts/package-standalone.sh`:** guía de arranque para que un agente externo cree `.agents/` (configuración MCP local, reglas y `hooks.json`) y script de empaquetado standalone (solo binario + `README.md` en `.tar.gz` + `SHA256SUMS`).

### Pendiente (próximos incrementos)
- **Integración Git en `fingerprint.rs`:** lectura de `HEAD`, índice *staged* y reglas de `.gitignore`.
- **Validación end-to-end con cliente MCP real:** probar el paquete standalone en un proyecto consumidor externo.
- **Endurecimiento multiplataforma y de concurrencia:** mitigación completa contra TOCTOU, soporte específico de *reparse points* en Windows y endurecimiento estricto de Docker.

---

## Alcance Diferido (Futuras Versiones)
- **Endurecimiento estricto de Docker:** restricciones de red por defecto, límites de recursos, montajes `:ro` y políticas avanzadas de seguridad sobre contenedores.
- **Archivo declarativo `.toml`:** omitido en v0; `workflow_run_checks` opera con listas blancas de comandos exactos por ecosistema integradas en el servidor.
- **Resistencia criptográfica a manipulación en SQLite:** encadenamiento de hashes entre eventos y controles de acceso al archivo `.db`.
