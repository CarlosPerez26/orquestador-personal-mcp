use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use crate::fs_scaffold::scaffold_empty_files;
use crate::workspace::WorkspaceContext;

/// Strict MCP tool metadata definition.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

/// Error produced when validating or executing an MCP tool call.
#[derive(Debug, Clone)]
pub enum ToolCallError {
    InvalidParams(String),
    Execution(String),
}

/// Returns the list of MCP tools exposed by this server.
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "fs_scaffold",
        description: "Crea archivos estrictamente vacíos (0 bytes) en lote dentro del workspace_path autorizado. Prevalida todas las rutas antes de escribir y rechaza sobrescrituras, rutas protegidas (.git/, .env*) y symlinks.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "workspace_path": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Ruta absoluta del proyecto autorizado"
                },
                "paths": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "minLength": 1
                    },
                    "minItems": 1,
                    "description": "Lista de rutas relativas al workspace_path para crear archivos vacíos"
                }
            },
            "required": ["workspace_path", "paths"],
            "additionalProperties": false
        }),
    }]
}

/// Validates arguments strictly and dispatches a tool invocation.
pub fn call_tool(
    name: &str,
    args: &Value,
    allowed_roots: &[PathBuf],
) -> Result<Value, ToolCallError> {
    match name {
        "fs_scaffold" => call_fs_scaffold(args, allowed_roots),
        _ => Err(ToolCallError::InvalidParams(format!(
            "unknown tool: {name}"
        ))),
    }
}

fn call_fs_scaffold(args: &Value, allowed_roots: &[PathBuf]) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;

    for key in obj.keys() {
        if key != "workspace_path" && key != "paths" {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }

    let workspace_path = obj
        .get("workspace_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ToolCallError::InvalidParams("workspace_path must be a non-empty string".into())
        })?;

    let paths_arr = obj
        .get("paths")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            ToolCallError::InvalidParams("paths must be a non-empty array of strings".into())
        })?;

    let mut paths = Vec::with_capacity(paths_arr.len());
    for item in paths_arr {
        let s = item
            .as_str()
            .ok_or_else(|| ToolCallError::InvalidParams("each path must be a string".into()))?;
        paths.push(s.to_string());
    }

    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    let created =
        scaffold_empty_files(&ctx, &paths).map_err(|e| ToolCallError::Execution(e.to_string()))?;

    let created_json: Vec<Value> = created
        .into_iter()
        .map(|f| {
            json!({
                "path": f.relative_path,
                "bytes": f.bytes
            })
        })
        .collect();

    Ok(json!({
        "workspace_id": ctx.workspace_id(),
        "created": created_json
    }))
}
