use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::db::EventStore;
use crate::mcp::tools::{call_tool, tool_definitions, ToolCallError};

const PROTOCOL_VERSION: &str = "2024-11-05";

const SERVER_INSTRUCTIONS: &str = "\
orquestador-personal-mcp (v1) es un orquestador guiado de coautoría estricta por turnos:
1. Inspección inicial obligatoria: incluso al crear una carpeta o discutir una idea inicial, lee README.md si existe y ejecuta docker_inspect_project, git_status y orchestrator_status. No uses Bash para inspeccionar ni mkdir para crear carpetas. Si falta Git o .devcontainer/, interprétalo como estado inicial esperado e inclúyelo brevemente recomendando inicializar Git (main) y .devcontainer/ aislado (sin imponerlos).
2. Denegación por defecto y preparación detallada: al iniciar no hay fase autorizada; fs_write y fs_edit rechazan escrituras sin PHASE_AUTHORIZED vigente. Antes de crear o editar, presenta por cada archivo: ruta, responsabilidad, contenido o elementos esperados, si requiere fs_scaffold y qué comportamiento o pruebas se relacionan con él. Para preparar estructura nueva, crea archivos vacíos (0 bytes) con fs_scaffold y registra orchestrator_checkpoint (ninguno de los dos concede permiso de escritura). Nunca ejecutes generadores (npm create, npx create-*, cargo init/new, etc.) ni uses write_file/edit_file nativos. Solicita orchestrator_authorize_phase solo tras instrucción del usuario.
3. Enseñar progresivamente por etapa (sin volcar toda la arquitectura ni un plan completo de golpe): en exploración, compara alternativas; en decisión arquitectónica, explica consecuencias sin generar documentación prematura; en preparación, acuerda la estructura mínima; en implementación, guía paso a paso explicando componentes, entradas/salidas, conceptos y documentación.
4. Clasificación, TDD y pausas de control por fase: antes de implementar, clasifica el cambio como funcional (entradas/salidas, reglas/validaciones, estados, persistencia, errores/límites, seguridad, integraciones o refactorizaciones; duda razonable = funcional; nunca omitas tests por tamaño) o no funcional (formateo, ortografía/documentación, comentarios sin impacto operativo o renombrados internos sin cambio de comportamiento). En cambios funcionales sigue el flujo por turnos (Rojo -> Verde -> Refactor -> Cierre con confirmación): (a) tras preparar y presentar el alcance, espera instrucción del usuario para escribir manualmente o autorizar ROJO/VERDE/REFACTOR mediante orchestrator_authorize_phase; realiza únicamente los cambios autorizados y DETENTE de inmediato tras escribir, cediendo el turno al usuario para que inspeccione o edite sin ejecutar todavía orchestrator_check_changes ni crear el checkpoint de cierre; (b) solo cuando el usuario indique expresamente que puede revisar (revisión conjunta), ejecuta orchestrator_check_changes contra el checkpoint anterior (sin distinguir quién escribió cada cambio), ejecuta workflow_run_checks sobre el estado completo (TEST_FAILURE en ROJO; PASS en VERDE/REFACTOR), resuelve cualquier cambio inesperado o renombrado inferido aplicando la política de aceptación (detente a pedir decisión humana si corresponde, o registra SCOPE_ACCEPTED con orchestrator_authorize_phase usando accept_changes_event_id y arreglos de escritura vacíos), crea el orchestrator_checkpoint de cierre y presenta archivos modificados, resumen general sin atribuir autoría, resultado de pruebas, checkpoints y estado de Git, esperando la decisión del usuario; (c) si el usuario edita posteriormente durante la pausa de decisión, al regresar vuelve a ejecutar orchestrator_check_changes contra ese checkpoint de cierre, acepta cambios si corresponde (orchestrator_authorize_phase con accept_changes_event_id y arreglos vacíos si no autorizas escritura) y crea el siguiente checkpoint antes de autorizar la fase siguiente; (d) en el cierre confirma con orchestrator_status que el PASS sigue vigente sin duplicar comprobaciones si no hubo cambios posteriores, pide confirmación explícita con comando exacto para git_commit y explica al usuario cómo proceder con git push (el servidor MCP no tiene herramienta de push y las reglas prohíben ejecutarlo). Usa docker_run_ephemeral para operaciones Docker del flujo, docker_check_clean para comprobar limpieza y fs_comment_review para anotaciones REVIEW: sin modificar código.
5. Reconocer límites: si una herramienta no está disponible o aparece diferida en el cliente, verifica/actívala o informa el límite real sin improvisar escrituras fuera del contrato.";

/// Minimal line-delimited JSON-RPC 2.0 MCP server over stdio.
pub struct McpServer {
    allowed_roots: Vec<PathBuf>,
    store: EventStore,
    branch: String,
    initialize_received: bool,
    initialized: bool,
}

impl McpServer {
    pub fn new(allowed_roots: Vec<PathBuf>) -> Self {
        let store = EventStore::open_in_memory().expect("in-memory sqlite initialization");
        Self::with_store(allowed_roots, store, "main".to_string())
    }

    pub fn with_store(allowed_roots: Vec<PathBuf>, store: EventStore, branch: String) -> Self {
        Self {
            allowed_roots,
            store,
            branch,
            initialize_received: false,
            initialized: false,
        }
    }

    /// Processes JSON-RPC requests line-by-line until EOF.
    pub fn serve_stdio(&mut self, reader: impl BufRead, mut writer: impl Write) -> io::Result<()> {
        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let req: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let resp = json_rpc_error(Value::Null, -32700, &format!("parse error: {e}"));
                    write_line(&mut writer, &resp)?;
                    continue;
                }
            };

            if let Some(resp) = self.handle_message(&req) {
                write_line(&mut writer, &resp)?;
            }
        }
        Ok(())
    }

    /// Handles a single parsed JSON-RPC message; returns `None` for notifications.
    pub fn handle_message(&mut self, msg: &Value) -> Option<Value> {
        if !msg.is_object() {
            return Some(json_rpc_error(
                Value::Null,
                -32600,
                "invalid request: expected JSON object",
            ));
        }

        let id = msg.get("id").cloned();
        if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(json_rpc_error(
                id.unwrap_or(Value::Null),
                -32600,
                "invalid request: jsonrpc must be \"2.0\"",
            ));
        }

        let Some(method) = msg
            .get("method")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        else {
            return Some(json_rpc_error(
                id.unwrap_or(Value::Null),
                -32600,
                "invalid request: missing method",
            ));
        };

        // Notifications have no `id` and expect no response.
        if id.is_none() {
            if method == "notifications/initialized" && self.initialize_received {
                self.initialized = true;
            }
            return None;
        }
        let id = id.unwrap();

        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let response = match method {
            "initialize" => {
                if self.initialize_received {
                    json_rpc_error(id, -32600, "invalid request: server already initialized")
                } else {
                    self.initialize_received = true;
                    json_rpc_result(
                        id,
                        json!({
                            "protocolVersion": PROTOCOL_VERSION,
                            "capabilities": {
                                "tools": {}
                            },
                            "serverInfo": {
                                "name": env!("CARGO_PKG_NAME"),
                                "version": env!("CARGO_PKG_VERSION")
                            },
                            "instructions": SERVER_INSTRUCTIONS
                        }),
                    )
                }
            }
            "ping" => {
                if !self.initialized {
                    json_rpc_error(id, -32002, "server not initialized")
                } else {
                    json_rpc_result(id, json!({}))
                }
            }
            "tools/list" => {
                if !self.initialized {
                    json_rpc_error(id, -32002, "server not initialized")
                } else {
                    json_rpc_result(
                        id,
                        json!({
                            "tools": tool_definitions()
                        }),
                    )
                }
            }
            "tools/call" => {
                if !self.initialized {
                    json_rpc_error(id, -32002, "server not initialized")
                } else {
                    self.handle_tools_call(id, &params)
                }
            }
            _ => json_rpc_error(id, -32601, &format!("method not found: {method}")),
        };

        Some(response)
    }

    fn handle_tools_call(&mut self, id: Value, params: &Value) -> Value {
        let Some(obj) = params.as_object() else {
            return json_rpc_error(id, -32602, "invalid params: expected object");
        };

        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            return json_rpc_error(id, -32602, "invalid params: missing tool name");
        };

        let args = obj.get("arguments").cloned().unwrap_or_else(|| json!({}));

        match call_tool(
            name,
            &args,
            &self.allowed_roots,
            &mut self.store,
            &self.branch,
        ) {
            Ok(result) => json_rpc_result(
                id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string(&result).unwrap_or_default()
                    }],
                    "isError": false
                }),
            ),
            Err(ToolCallError::InvalidParams(msg)) => json_rpc_error(id, -32602, &msg),
            Err(ToolCallError::Execution(msg)) => json_rpc_result(
                id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": msg
                    }],
                    "isError": true
                }),
            ),
        }
    }
}

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn write_line(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    let encoded = serde_json::to_string(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    writeln!(writer, "{encoded}")?;
    writer.flush()
}
