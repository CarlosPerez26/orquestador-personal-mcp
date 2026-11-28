# orquestador-personal-mcp

Servidor MCP en **Rust** con **SQLite** embebido para orquestar el desarrollo asistido por IA bajo un paradigma *human-in-the-loop*, pensado como guía práctica para programadores novatos: el agente **no puede escribir ni editar contenido** (únicamente crea archivos en blanco mediante *scaffolding*, explica qué implementar y por qué, revisa los cambios del usuario y ejecuta validaciones en contenedores Docker `--rm` y Git), manteniendo al humano como autor del código.

> **Estado:** Definición del contrato inicial (ciclo de orquestación y esquema SQLite pendientes de diseño).

---

## Contrato del Proyecto (v0)

### 1. Principio de Autoría Humana (MCP + Hooks)
- **Creación exclusiva de archivos vacíos (`fs_scaffold`):** el servidor no expone herramientas para escribir código o contenido libre en archivos. Únicamente ofrece `fs_scaffold` para crear archivos estrictamente vacíos (0 bytes, sin sobrescribir existentes y bloqueando rutas protegidas como `.git/` o `.env`).
- **Anotación de correcciones solo con comentarios (`fs_comment_review`):** cuando el agente revisa cambios del humano y detecta correcciones necesarias, puede insertar únicamente comentarios con etiqueta `REVIEW:` en las líneas señaladas indicando **qué está mal** y **qué debería corregirse**. El servidor fuerza el prefijo de comentario según la extensión del archivo, rechaza bloques o fragmentos de código dentro del comentario, impide saltos de línea y no permite modificar ni eliminar líneas existentes.
- **Lectura y borrado mediante el cliente:** el agente utiliza las herramientas nativas de su cliente para leer los archivos escritos por el humano y para eliminar archivos obsoletos.
- **Bloqueo mediante `.agents/hooks.json`:** los hooks del cliente bloquean las herramientas nativas de escritura y edición de contenido (y comandos de shell que escriban o editen archivos en el host), permitiendo la lectura y el borrado nativos junto con las herramientas de `orquestador-personal-mcp`.

### 2. Regla Transversal: Límites Estrictos de Salida
- Ninguna herramienta del MCP (`docker_*`, `git_*`, `workflow_*`) puede devolver salidas ilimitadas al contexto del agente.
- `stdout` y `stderr` tienen límites independientes acotados por líneas y bytes totales, capturados en streaming con `head` fijo y buffer circular `tail`.
- Todas las definiciones de herramientas siguen el contrato estricto `ToolDefinition { name, description, input_schema }` con `"additionalProperties": false`.

### 3. Aislamiento Docker Efímero (`--rm`)
- **Ejecución efímera por defecto:** compilaciones, pruebas y linters corren dentro de contenedores `--rm` que se autodestruyen al terminar, sin dejar residuos en `docker ps -a`.
- **Imagen dedicada por proyecto:** cada proyecto usa su propia imagen (`devcontainer-<proyecto>:latest`) con dependencias mínimas según su dominio y cachés montadas por volumen.
- **Cero contaminación del host:** si existe `.devcontainer/`, está prohibido instalar dependencias o ejecutar builds/tests en la máquina anfitriona.
- **Detección de colisiones:** se valida `.Mounts` y `forwardPorts` antes de reutilizar sesiones o publicar puertos.

### 4. Git Lineal bajo Confirmación Humana
- **Base estable y ramas desacopladas:** `main` conserva el núcleo estable; las ramas nuevas trabajan de forma desacoplada y se sincronizan con `git rebase main` + `git merge --ff-only`.
- **Árbol limpio y staging explícito:** se bloquean cambios de rama, `rebase` o `merge` con cambios sin commitear; `git_commit` exige lista explícita de archivos (prohibido `git add .` o `-A`), inspecciona el *staged diff* para bloquear secretos o `.env`, y **nunca ejecuta `git push`**.
- **Control del humano sobre cada commit y comando:** tras revisar los cambios del usuario y dar retroalimentación, el agente consulta si está listo para commitear. Ningún `git_commit`, `git_branch_new` o comando sujeto a aprobación se ejecuta sin confirmación explícita del humano, y al solicitarla el agente debe mostrar el **comando exacto de terminal** que ejecutará.

### 5. Verificación y Huella de Workspace
- Las pruebas y *quality gates* se ejecutan vía `workflow_run_checks` dentro del contenedor `--rm` del proyecto.
- Cada ejecución registra y valida la huella del workspace (`fingerprint_before == fingerprint_after == current_fingerprint`) para asegurar que toda evidencia de pruebas corresponda al estado actual exacto en disco.

---

## Pendiente de Diseño
- **Ciclo de orquestación y memoria SQLite:** la estructura de estados/pasos flexibles y las tablas livianas de SQLite se definirán en la siguiente etapa de diseño antes de iniciar la implementación en Rust.
