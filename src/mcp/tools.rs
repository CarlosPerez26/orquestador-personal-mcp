use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use crate::db::EventStore;
use crate::fs_comment_review::{insert_review_comments, EvidenceType, ReviewCommentInput};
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
    vec![
        ToolDefinition {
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
        },
        ToolDefinition {
            name: "fs_comment_review",
            description: "Inserta comentarios REVIEW: vinculados a evidencia verificable en líneas específicas de un archivo existente (de abajo hacia arriba), sin modificar ni borrar líneas ni incluir fragmentos de código.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Ruta absoluta del proyecto autorizado"
                    },
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Ruta relativa del archivo existente a anotar"
                    },
                    "comments": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "line": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "description": "Número de línea (1-indexed) donde insertar la anotación arriba"
                                },
                                "evidence_type": {
                                    "type": "string",
                                    "enum": ["test", "documentation", "static_analysis", "contract"]
                                },
                                "evidence_ref": {
                                    "type": "string",
                                    "minLength": 1
                                },
                                "reason": {
                                    "type": "string",
                                    "minLength": 8
                                }
                            },
                            "required": ["line", "evidence_type", "evidence_ref", "reason"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["workspace_path", "path", "comments"],
                "additionalProperties": false
            }),
        },
    ]
}

/// Validates arguments strictly and dispatches a tool invocation.
pub fn call_tool(
    name: &str,
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    match name {
        "fs_scaffold" => call_fs_scaffold(args, allowed_roots),
        "fs_comment_review" => call_fs_comment_review(args, allowed_roots, store, branch),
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

    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;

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

fn call_fs_comment_review(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;

    for key in obj.keys() {
        if key != "workspace_path" && key != "path" && key != "comments" {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }

    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let rel_path = require_non_empty_str(obj.get("path"), "path")?;

    let comments_arr = obj
        .get("comments")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| ToolCallError::InvalidParams("comments must be a non-empty array".into()))?;

    let mut comments = Vec::with_capacity(comments_arr.len());
    for item in comments_arr {
        let item_obj = item.as_object().ok_or_else(|| {
            ToolCallError::InvalidParams("each comment must be a JSON object".into())
        })?;
        for key in item_obj.keys() {
            if !matches!(
                key.as_str(),
                "line" | "evidence_type" | "evidence_ref" | "reason"
            ) {
                return Err(ToolCallError::InvalidParams(format!(
                    "unknown comment argument: {key}"
                )));
            }
        }

        let line = item_obj
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n >= 1)
            .ok_or_else(|| ToolCallError::InvalidParams("line must be an integer >= 1".into()))?;

        let ev_type_str = require_non_empty_str(item_obj.get("evidence_type"), "evidence_type")?;
        let evidence_type = match ev_type_str {
            "test" => EvidenceType::Test,
            "documentation" => EvidenceType::Documentation,
            "static_analysis" => EvidenceType::StaticAnalysis,
            "contract" => EvidenceType::Contract,
            _ => {
                return Err(ToolCallError::InvalidParams(format!(
                    "invalid evidence_type: {ev_type_str}"
                )))
            }
        };

        let evidence_ref =
            require_non_empty_str(item_obj.get("evidence_ref"), "evidence_ref")?.to_string();
        let reason = require_non_empty_str(item_obj.get("reason"), "reason")?.to_string();

        comments.push(ReviewCommentInput {
            line,
            evidence_type,
            evidence_ref,
            reason,
        });
    }

    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    let inserted = insert_review_comments(&ctx, store, branch, rel_path, &comments)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    Ok(json!({
        "workspace_id": ctx.workspace_id(),
        "path": rel_path,
        "inserted": inserted
    }))
}

fn require_non_empty_str<'a>(
    val: Option<&'a Value>,
    field: &str,
) -> Result<&'a str, ToolCallError> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolCallError::InvalidParams(format!("{field} must be a non-empty string")))
}
