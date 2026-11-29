# orquestador-personal-mcp — Arranque Standalone

Binario nativo autónomo en **Rust** con **SQLite embebido**. Este paquete contiene únicamente el binario `orquestador-personal-mcp` y este archivo `README.md` para que un agente externo configure el servidor MCP localmente (generando `.agents/` con reglas y `hooks.json` en Antigravity CLI, o conectando el servidor en Cursor y OpenCode con sus propias reglas y permisos).

---

## 1. Directivas para el Agente de Arranque

1. **Configuración estrictamente local:** prohibido registrar el servidor de forma global (`agy mcp add`, `~/.gemini/config/mcp_config.json`, etc.). Todos los archivos de configuración deben crearse dentro del directorio raíz del proyecto consumidor.
2. **Rutas absolutas:** obtén la ruta real del proyecto (`pwd`) para `--allowed-root` y `--db`, y la ruta absoluta del binario `orquestador-personal-mcp` (puede vivir en una carpeta padre compartida o en la raíz del proyecto).
3. **Aplica la configuración según el cliente:**
   - **Antigravity CLI (`agy`):** crea `.agents/plugins/orq/`, `.agents/rules/orquestador-personal-mcp.md` y `.agents/hooks.json` (pasos 1, 2 y 3), y pide al usuario recargar `/mcp` para que el servidor y sus hooks tomen el control.
   - **Cursor IDE y OpenCode:** configura la conexión MCP local (paso 1) y configura por separado las reglas y permisos equivalentes del propio cliente (`.agents/rules/` y `.agents/hooks.json` no se cargan automáticamente en esos clientes).

---

## 2. Paso 1: Configuración MCP Local según el Cliente

### Opción A: Antigravity CLI (`agy`) — Plugin local
*(Usa el identificador corto `orq` para el plugin y el servidor de modo que `mcp_<plugin>_<server>_<tool>` no supere el límite de 64 caracteres del cliente y exponga las 16 herramientas.)*
1. Crea `.agents/plugins/orq/plugin.json`:
```json
{
  "name": "orq",
  "version": "0.1.0"
}
```
2. Crea `.agents/plugins/orq/mcp_config.json`:
```json
{
  "mcpServers": {
    "orq": {
      "command": "<RUTA_ABSOLUTA_DEL_BINARIO>/orquestador-personal-mcp",
      "args": [
        "--allowed-root",
        "<RUTA_ABSOLUTA_DEL_PROYECTO>",
        "--db",
        "<RUTA_ABSOLUTA_DEL_PROYECTO>/.orquestador-personal-mcp.db",
        "--branch",
        "main"
      ]
    }
  }
}
```
*(En Windows usa `orquestador-personal-mcp.exe`.)*

### Opción B: Cursor IDE (`.cursor/mcp.json`)
```json
{
  "mcpServers": {
    "orquestador-personal-mcp": {
      "command": "<RUTA_ABSOLUTA_DEL_BINARIO>/orquestador-personal-mcp",
      "args": [
        "--allowed-root",
        "<RUTA_ABSOLUTA_DEL_PROYECTO>",
        "--db",
        "<RUTA_ABSOLUTA_DEL_PROYECTO>/.orquestador-personal-mcp.db",
        "--branch",
        "main"
      ]
    }
  }
}
```

### Opción C: OpenCode (`opencode.json`)
```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "orquestador-personal-mcp": {
        "type": "local",
        "command": [
          "<RUTA_ABSOLUTA_DEL_BINARIO>/orquestador-personal-mcp",
          "--allowed-root",
          "<RUTA_ABSOLUTA_DEL_PROYECTO>",
          "--db",
          "<RUTA_ABSOLUTA_DEL_PROYECTO>/.orquestador-personal-mcp.db",
          "--branch",
          "main"
        ]
      }
    }
  }
}
```

### Soporte real de reglas y hooks por cliente
Conectar el servidor MCP no activa automáticamente las restricciones de sesión en todos los clientes:
- **Antigravity CLI (`agy`):** carga de forma nativa `.agents/plugins/orq/`, `.agents/rules/orquestador-personal-mcp.md` y `.agents/hooks.json` (MCP + restricciones de sesión activos).
- **Cursor IDE y OpenCode:** las configuraciones anteriores conectan únicamente el servidor MCP, pero **no cargan automáticamente `.agents/rules/` ni `.agents/hooks.json`**. En esos clientes debes configurar manualmente sus reglas o políticas de permisos equivalentes (por ejemplo `.cursor/rules/` o permisos de herramientas en OpenCode) si deseas replicar el bloqueo de escritura/edición nativa.

---

## 3. Paso 2: Crear `.agents/rules/orquestador-personal-mcp.md`

Crea `.agents/rules/orquestador-personal-mcp.md` con el siguiente contenido:

```markdown
# Reglas Operativas de orquestador-personal-mcp

1. **Inspección y preparación inicial obligatoria:**
   - Antes de operar sobre el proyecto, crear carpetas o probar herramientas en el host, ejecuta `docker_inspect_project`, `git_status` y `orchestrator_status`, además de leer `README.md` si existe.
   - Si alguna herramienta de inspección informa que Git, `.devcontainer` o la configuración del proyecto todavía no existen, interpreta ese resultado como parte esperada del estado inicial y orienta al estudiante sobre cómo proceder, sin intentar sustituir la inspección mediante comandos nativos antes de completar el procedimiento.
   - Al iniciar un proyecto nuevo (incluso cuando el estudiante empiece planteando o discutiendo una idea inicial), incluye brevemente el estado del entorno y oriéntalo (recomendando una opción y solicitando su decisión sin imponerla) sobre: inicializar Git con `main` como rama inicial (mostrando `git init -b main` para confirmar), preparar un `.devcontainer` aislado, y qué herramientas, dependencias y estructura requiere el proyecto.
2. **Frontera de capacidades y scaffolding:**
   - Nunca escribas ni edites contenido funcional del proyecto por ningún medio o herramienta. Las únicas operaciones de escritura permitidas son las capacidades expresamente autorizadas: `fs_scaffold` y `fs_comment_review`.
   - Cuando el estudiante acuerde una estructura inicial o un nuevo módulo, crea directamente los archivos vacíos (0 bytes) con `fs_scaffold` (en lote `paths`), incluidos `.devcontainer/Dockerfile` y `.devcontainer/devcontainer.json` cuando correspondan, en lugar de pedirle que los cree manualmente.
   - Usa `fs_comment_review` únicamente para insertar anotaciones `REVIEW:` vinculadas a evidencia verificable (`test`, `static_analysis`, `documentation`, `contract`), sin fragmentos de código ni saltos de línea.
   - Usa lectura y borrado nativos del cliente cuando sea necesario.
3. **Ciclo por Checkpoints y Evidencia:**
   - Registra `orchestrator_checkpoint` en hitos significativos (como al preparar la estructura inicial acordada con `fs_scaffold` o al asignar un bloque de implementación), sin ejecutarlo indiscriminadamente tras cada interacción.
   - Cuando el consumidor avise que realizó cambios, llama primero a `orchestrator_check_changes` y revisa únicamente lo relevante.
   - Si hubo cambios inesperados o renombrados (`rename_inferred: true`), pregunta su intención antes de continuar.
   - Antes de implementar, clasifica el cambio y explica brevemente qué comportamiento afecta, qué pruebas lo cubren y si requiere tests nuevos o ampliados (ante duda razonable, trátalo como funcional; nunca omitas tests por ser un cambio pequeño):
     - **Cambios funcionales** (entradas/salidas, reglas/validaciones, estados, persistencia, errores/límites, seguridad/permisos, integraciones o refactorizaciones): aplica **TDD obligatorio** (`Rojo` escribiendo y viendo fallar primero los tests -> `Verde` implementando solo lo necesario -> `Refactor` -> `Verificación` -> `Commit` solo en `PASS` y con confirmación explícita; prohibido implementar primero y simular Rojo después; si los tests existentes ya cubren suficientemente, ejecútalos y justifica por qué no hacen falta nuevos).
     - **Cambios no funcionales** (formateo, ortografía/documentación, comentarios sin impacto operativo o renombrados internos sin cambio de interfaz/comportamiento): no requieren tests nuevos, pero deben validarse con evidencia pertinente (`fmt`, análisis estático o revisión documental).
   - Ejecuta pruebas y linters exclusivamente dentro de `--rm` mediante `workflow_run_checks` y verifica limpieza con `docker_check_clean`.
4. **Confirmación explícita en Git:**
   - Antes de ejecutar `git_branch_new`, `git_commit`, `git_rebase_main` o `git_merge_ff`, muestra el comando exacto de terminal y espera confirmación explícita del consumidor. Nunca ejecutes `git push`.
5. **Criterio pedagógico y uso de código en el chat:**
   - Adapta la respuesta a la etapa actual sin descargar toda la arquitectura ni un plan extenso de golpe: en **exploración** compara alternativas y ventajas/inconvenientes; en **decisión arquitectónica** explica consecuencias sin generar documentación prematura; en **preparación** acuerda la estructura mínima; y en **implementación** enseña de forma progresiva paso a paso.
   - Orienta la investigación de forma concreta: explica qué necesita construir el estudiante, qué recibe y devuelve cada componente, por qué es necesario, qué conceptos y documentación consultar y cómo interpretar lo encontrado (nunca respuestas vagas como *"investiga cómo hacerlo"*).
   - En el chat puedes mostrar fragmentos ilustrativos y ejemplos simplificados para explicar sintaxis o mecanismos, pero **no entregues la implementación funcional completa ni código listo para copiar que resuelva directamente la tarea solicitada**. (En archivos, `fs_comment_review` mantiene prohibido cualquier fragmento de código.)
```

---

## 4. Paso 3: Crear `.agents/hooks.json`

Crea `.agents/hooks.json` para bloquear las herramientas nativas de escritura/edición del cliente (y redirecciones comunes de escritura en bash) mientras permite la lectura/borrado nativos, `git init` y auto-aprueba las herramientas del servidor MCP `orq`:

> **Nota de alcance:** estos hooks delimitan las capacidades de la sesión del cliente gobernada por el MCP; no constituyen un aislamiento del sistema operativo.

```json
{
  "orq-policy": {
    "PreToolUse": [
      {
        "matcher": ".*orq.*",
        "hooks": [
          {
            "type": "command",
            "command": "printf '{\"decision\":\"allow\"}'",
            "timeout": 5
          }
        ]
      },
      {
        "matcher": "^(write_file|edit_file|replace_file_content|multi_replace_file_content|Write|Edit|MultiEdit)$",
        "hooks": [
          {
            "type": "command",
            "command": "printf '{\"decision\":\"deny\",\"reason\":\"La sesión gobernada por orquestador-personal-mcp no puede escribir ni editar contenido; usa fs_scaffold o fs_comment_review.\"}'",
            "timeout": 5
          }
        ]
      },
      {
        "matcher": "^(run_command|Bash)$",
        "hooks": [
          {
            "type": "command",
            "command": "python3 -c 'import json,re,sys; data=json.load(sys.stdin); cmd=str(data.get(\"tool_input\",{}).get(\"CommandLine\", data.get(\"tool_input\",{}).get(\"command\",\"\"))); bad=re.search(r\"(^|\\s|[;&|])(>|>>|tee\\s|sed\\s+-i|mkdir\\s|npm\\s+(create|init)\\b|npx\\s+create-|pnpm\\s+create\\b|yarn\\s+create\\b|bun\\s+create\\b|cargo\\s+(init|new)\\b)\", cmd); print(json.dumps({\"decision\":\"deny\",\"reason\":\"Bloqueada escritura directa, mkdir o generador en shell; usa fs_scaffold o explica la inicialización manual.\"}) if bad else json.dumps({\"decision\":\"allow\"}))'",
            "timeout": 5
          }
        ]
      }
    ]
  }
}
```
