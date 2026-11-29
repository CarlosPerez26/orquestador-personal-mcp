use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use crate::controlled_write::{controlled_edit, controlled_write, EditPatchInput};
use crate::db::EventStore;
use crate::docker_ops::{
    check_clean, inspect_project, resolve_docker_workspace, run_ephemeral, DockerRunRequest,
    SystemDockerRunner,
};
use crate::fs_comment_review::{insert_review_comments, EvidenceType, ReviewCommentInput};
use crate::fs_scaffold::scaffold_empty_files;
use crate::git_ops::{
    git_branch_new, git_commit, git_dep_graph, git_diff, git_merge_ff, git_rebase_main, git_status,
};
use crate::orchestrator::{
    authorize_phase, check_changes, create_checkpoint, project_status, ExpectedFileInput,
};
use crate::workflow_ops::run_checks;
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
            name: "fs_write",
            description: "Escribe o reemplaza contenido en una ruta autorizada dentro de PHASE_AUTHORIZED vigente, validando expected_sha256 (null si no existe, SHA-256 vacío si es 0 bytes) y registrando WRITE_APPLIED en SQLite.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "path": { "type": "string", "minLength": 1 },
                    "content": { "type": "string" },
                    "expected_sha256": { "type": ["string", "null"] }
                },
                "required": ["workspace_path", "path", "content", "expected_sha256"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "fs_edit",
            description: "Aplica reemplazos únicos acotados sobre un archivo existente autorizado en PHASE_AUTHORIZED vigente, validando expected_sha256 y registrando WRITE_APPLIED en SQLite.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "path": { "type": "string", "minLength": 1 },
                    "expected_sha256": { "type": "string", "minLength": 1 },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string", "minLength": 1 },
                                "new_text": { "type": "string" }
                            },
                            "required": ["old_text", "new_text"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["workspace_path", "path", "expected_sha256", "edits"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "orchestrator_authorize_phase",
            description: "Registra PHASE_AUTHORIZED bajo confirmación humana para una fase y archivos/operaciones explícitas, u opcionalmente solo SCOPE_ACCEPTED con accept_changes_event_id y arreglos vacíos.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "phase": {
                        "type": "string",
                        "enum": ["PREPARACION", "ROJO", "VERDE", "REFACTOR", "DOCS"]
                    },
                    "allowed_files": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 }
                    },
                    "allowed_ops": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["write", "edit"] }
                    },
                    "accept_changes_event_id": { "type": "integer", "minimum": 1 }
                },
                "required": ["workspace_path", "phase", "allowed_files", "allowed_ops"],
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
        ToolDefinition {
            name: "orchestrator_checkpoint",
            description: "Registra un evento CHECKPOINT_CREATED en SQLite congelando la intención actual, los archivos esperados y sus hashes físicos SHA-256 al ceder el turno.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "minLength": 1
                    },
                    "intent": {
                        "type": "string",
                        "minLength": 1
                    },
                    "expected_files": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "minLength": 1 },
                                "expected_role": { "type": "string", "minLength": 1 }
                            },
                            "required": ["path", "expected_role"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["workspace_path", "intent", "expected_files"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "orchestrator_check_changes",
            description: "Compara el estado actual en disco contra el último CHECKPOINT_CREATED y registra CHANGES_DETECTED (modified, untouched, deleted, renamed_*, unexpected, untracked).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "minLength": 1
                    }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "orchestrator_status",
            description: "Proyecta la intención vigente, último checkpoint, anotaciones REVIEW abiertas y validez del último check desde el historial SQLite.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "minLength": 1
                    }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "docker_inspect_project",
            description: "Inspecciona .devcontainer/ del proyecto, valida colisiones en .Mounts y puertos en docker ps, o reporta manifiestos raíz si no existe .devcontainer.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "minLength": 1
                    }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "docker_run_ephemeral",
            description: "Ejecuta un comando dentro de un contenedor efímero (--rm) usando exclusivamente la imagen del .devcontainer del proyecto.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "command": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1
                    },
                    "build_if_missing": { "type": "boolean" },
                    "publish_ports": { "type": "boolean" },
                    "use_running_session": { "type": "boolean" },
                    "timeout_seconds": { "type": "integer", "minimum": 5, "maximum": 600 }
                },
                "required": ["workspace_path", "command"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "docker_check_clean",
            description: "Verifica en docker ps -a y puertos declarados que no queden contenedores huérfanos ni colisiones activas.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "minLength": 1
                    }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "workflow_run_checks",
            description: "Ejecuta un comando exacto autorizado por ecosistema dentro del contenedor --rm del proyecto, clasifica result_kind, verifica fingerprint_before == fingerprint_after y registra CHECKS_EXECUTED en SQLite.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "command": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1
                    },
                    "timeout_seconds": { "type": "integer", "minimum": 5, "maximum": 600 }
                },
                "required": ["workspace_path", "command"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_status",
            description: "Consulta la rama activa, árbol limpio/sucio, listas staged/unstaged/untracked y último commit de cada rama local.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_diff",
            description: "Muestra el diff acotado (20..=500 líneas) para cambios unstaged, staged o rango entre referencias.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "mode": { "type": "string", "enum": ["unstaged", "staged", "range"] },
                    "base_ref": { "type": "string", "minLength": 1 },
                    "target_ref": { "type": "string", "minLength": 1 },
                    "path": { "type": "string", "minLength": 1 },
                    "max_lines": { "type": "integer", "minimum": 20, "maximum": 500 }
                },
                "required": ["workspace_path", "mode"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_dep_graph",
            description: "Análisis heurístico por lenguaje entre base_ref y target_ref/WORKTREE listando padres afectados, independientes e indeterminados.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "base_ref": { "type": "string", "minLength": 1 },
                    "target_ref": { "type": "string", "minLength": 1 },
                    "format": { "type": "string", "enum": ["compact", "mermaid", "json"] }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_branch_new",
            description: "Crea y activa una rama desacoplada con árbol limpio (bajo confirmación explícita del consumidor).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "branch_name": { "type": "string", "minLength": 2, "maxLength": 80 }
                },
                "required": ["workspace_path", "branch_name"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_commit",
            description: "Prepara únicamente los archivos explícitos indicados, escanea secretos, valida evidencia PASS vigente y crea un commit local (nunca hace push).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "files": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1
                    },
                    "commit_type": { "type": "string", "enum": ["feat", "fix", "refactor", "test", "docs", "chore"] },
                    "summary": { "type": "string", "minLength": 5, "maxLength": 72 },
                    "why": { "type": "string", "minLength": 5, "maxLength": 200 },
                    "proof": { "type": "string", "minLength": 3, "maxLength": 200 }
                },
                "required": ["workspace_path", "files", "commit_type", "summary", "why", "proof"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_rebase_main",
            description: "Sincroniza la rama desacoplada actual sobre main mediante git rebase con árbol limpio.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_merge_ff",
            description: "Integra una rama desacoplada en main usando --ff-only y borrado seguro opcional (-d).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": { "type": "string", "minLength": 1 },
                    "branch_name": { "type": "string", "minLength": 2 },
                    "delete_branch": { "type": "boolean" }
                },
                "required": ["workspace_path", "branch_name"],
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
        "fs_write" => call_fs_write(args, allowed_roots, store, branch),
        "fs_edit" => call_fs_edit(args, allowed_roots, store, branch),
        "fs_comment_review" => call_fs_comment_review(args, allowed_roots, store, branch),
        "orchestrator_authorize_phase" => {
            call_orchestrator_authorize_phase(args, allowed_roots, store, branch)
        }
        "orchestrator_checkpoint" => {
            call_orchestrator_checkpoint(args, allowed_roots, store, branch)
        }
        "orchestrator_check_changes" => {
            call_orchestrator_check_changes(args, allowed_roots, store, branch)
        }
        "orchestrator_status" => call_orchestrator_status(args, allowed_roots, store, branch),
        "docker_inspect_project" => call_docker_inspect_project(args, allowed_roots),
        "docker_run_ephemeral" => call_docker_run_ephemeral(args, allowed_roots),
        "docker_check_clean" => call_docker_check_clean(args, allowed_roots),
        "workflow_run_checks" => call_workflow_run_checks(args, allowed_roots, store, branch),
        "git_status" => call_git_status(args, allowed_roots),
        "git_diff" => call_git_diff(args, allowed_roots),
        "git_dep_graph" => call_git_dep_graph(args, allowed_roots),
        "git_branch_new" => call_git_branch_new(args, allowed_roots),
        "git_commit" => call_git_commit(args, allowed_roots, store),
        "git_rebase_main" => call_git_rebase_main(args, allowed_roots),
        "git_merge_ff" => call_git_merge_ff(args, allowed_roots),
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

fn call_orchestrator_checkpoint(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;

    for key in obj.keys() {
        if key != "workspace_path" && key != "intent" && key != "expected_files" {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }

    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let intent = require_non_empty_str(obj.get("intent"), "intent")?;
    let expected_arr = obj
        .get("expected_files")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolCallError::InvalidParams("expected_files must be an array".into()))?;

    let mut expected_files = Vec::with_capacity(expected_arr.len());
    for item in expected_arr {
        let item_obj = item.as_object().ok_or_else(|| {
            ToolCallError::InvalidParams("each expected_file must be a JSON object".into())
        })?;
        for key in item_obj.keys() {
            if key != "path" && key != "expected_role" {
                return Err(ToolCallError::InvalidParams(format!(
                    "unknown expected_file argument: {key}"
                )));
            }
        }
        let path = require_non_empty_str(item_obj.get("path"), "path")?.to_string();
        let expected_role =
            require_non_empty_str(item_obj.get("expected_role"), "expected_role")?.to_string();
        expected_files.push(ExpectedFileInput {
            path,
            expected_role,
        });
    }

    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let res = create_checkpoint(&ctx, store, branch, intent, &expected_files)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    serde_json::to_value(res).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_orchestrator_check_changes(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let workspace_path = parse_workspace_only_arg(args)?;
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let report =
        check_changes(&ctx, store, branch).map_err(|e| ToolCallError::Execution(e.to_string()))?;

    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_orchestrator_status(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let workspace_path = parse_workspace_only_arg(args)?;
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let status =
        project_status(&ctx, store, branch).map_err(|e| ToolCallError::Execution(e.to_string()))?;

    serde_json::to_value(status).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_docker_inspect_project(
    args: &Value,
    allowed_roots: &[PathBuf],
) -> Result<Value, ToolCallError> {
    let workspace_path = parse_workspace_only_arg(args)?;
    let ctx = resolve_docker_workspace(workspace_path, allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let report = inspect_project(&ctx, &SystemDockerRunner)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_docker_check_clean(
    args: &Value,
    allowed_roots: &[PathBuf],
) -> Result<Value, ToolCallError> {
    let workspace_path = parse_workspace_only_arg(args)?;
    let ctx = resolve_docker_workspace(workspace_path, allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let report = check_clean(&ctx, &SystemDockerRunner)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_docker_run_ephemeral(
    args: &Value,
    allowed_roots: &[PathBuf],
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;

    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "workspace_path"
                | "command"
                | "build_if_missing"
                | "publish_ports"
                | "use_running_session"
                | "timeout_seconds"
        ) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }

    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let cmd_arr = obj
        .get("command")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            ToolCallError::InvalidParams("command must be a non-empty array of strings".into())
        })?;

    let mut command = Vec::with_capacity(cmd_arr.len());
    for item in cmd_arr {
        let s = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
            ToolCallError::InvalidParams("each command item must be a non-empty string".into())
        })?;
        command.push(s.to_string());
    }

    let build_if_missing = optional_bool(obj.get("build_if_missing"), "build_if_missing", false)?;
    let publish_ports = optional_bool(obj.get("publish_ports"), "publish_ports", false)?;
    let use_running_session =
        optional_bool(obj.get("use_running_session"), "use_running_session", false)?;
    let timeout_seconds = match obj.get("timeout_seconds") {
        None => 120,
        Some(v) => v
            .as_u64()
            .filter(|n| (5..=600).contains(n))
            .ok_or_else(|| {
                ToolCallError::InvalidParams("timeout_seconds must be an integer 5..=600".into())
            })?,
    };

    let ctx = resolve_docker_workspace(workspace_path, allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    let report = run_ephemeral(
        &ctx,
        &SystemDockerRunner,
        &DockerRunRequest {
            command,
            build_if_missing,
            publish_ports,
            use_running_session,
            timeout_seconds,
        },
    )
    .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_workflow_run_checks(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;

    for key in obj.keys() {
        if key != "workspace_path" && key != "command" && key != "timeout_seconds" {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }

    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let cmd_arr = obj
        .get("command")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            ToolCallError::InvalidParams("command must be a non-empty array of strings".into())
        })?;

    let mut command = Vec::with_capacity(cmd_arr.len());
    for item in cmd_arr {
        let s = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
            ToolCallError::InvalidParams("each command item must be a non-empty string".into())
        })?;
        command.push(s.to_string());
    }

    let timeout_seconds = match obj.get("timeout_seconds") {
        None => 120,
        Some(v) => v
            .as_u64()
            .filter(|n| (5..=600).contains(n))
            .ok_or_else(|| {
                ToolCallError::InvalidParams("timeout_seconds must be an integer 5..=600".into())
            })?,
    };

    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    let report = run_checks(
        &ctx,
        store,
        &SystemDockerRunner,
        branch,
        &command,
        timeout_seconds,
    )
    .map_err(|e| ToolCallError::Execution(e.to_string()))?;

    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_git_status(args: &Value, allowed_roots: &[PathBuf]) -> Result<Value, ToolCallError> {
    let workspace_path = parse_workspace_only_arg(args)?;
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let report = git_status(&ctx).map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_git_diff(args: &Value, allowed_roots: &[PathBuf]) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "workspace_path" | "mode" | "base_ref" | "target_ref" | "path" | "max_lines"
        ) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let mode = require_non_empty_str(obj.get("mode"), "mode")?;
    let base_ref = optional_str(obj.get("base_ref"), "base_ref")?;
    let target_ref = optional_str(obj.get("target_ref"), "target_ref")?;
    let path = optional_str(obj.get("path"), "path")?;
    let max_lines = match obj.get("max_lines") {
        None => 250,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (20..=500).contains(n))
            .ok_or_else(|| {
                ToolCallError::InvalidParams("max_lines must be an integer 20..=500".into())
            })?,
    };
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let report = git_diff(&ctx, mode, base_ref, target_ref, path, max_lines)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_git_dep_graph(args: &Value, allowed_roots: &[PathBuf]) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "workspace_path" | "base_ref" | "target_ref" | "format"
        ) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let base_ref = optional_str(obj.get("base_ref"), "base_ref")?.unwrap_or("HEAD~1");
    let target_ref = optional_str(obj.get("target_ref"), "target_ref")?.unwrap_or("WORKTREE");
    let format = optional_str(obj.get("format"), "format")?.unwrap_or("compact");
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let report = git_dep_graph(&ctx, base_ref, target_ref, format)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_git_branch_new(args: &Value, allowed_roots: &[PathBuf]) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if key != "workspace_path" && key != "branch_name" {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let branch_name = require_non_empty_str(obj.get("branch_name"), "branch_name")?;
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let created =
        git_branch_new(&ctx, branch_name).map_err(|e| ToolCallError::Execution(e.to_string()))?;
    Ok(json!({ "branch": created }))
}

fn call_git_commit(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "workspace_path" | "files" | "commit_type" | "summary" | "why" | "proof"
        ) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let files_arr = obj
        .get("files")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            ToolCallError::InvalidParams("files must be a non-empty array of strings".into())
        })?;
    let mut files = Vec::with_capacity(files_arr.len());
    for item in files_arr {
        let s = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
            ToolCallError::InvalidParams("each file must be a non-empty string".into())
        })?;
        files.push(s.to_string());
    }
    let commit_type = require_non_empty_str(obj.get("commit_type"), "commit_type")?;
    let summary = require_non_empty_str(obj.get("summary"), "summary")?;
    let why = require_non_empty_str(obj.get("why"), "why")?;
    let proof = require_non_empty_str(obj.get("proof"), "proof")?;
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let report = git_commit(&ctx, store, &files, commit_type, summary, why, proof)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(report).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_git_rebase_main(args: &Value, allowed_roots: &[PathBuf]) -> Result<Value, ToolCallError> {
    let workspace_path = parse_workspace_only_arg(args)?;
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let msg = git_rebase_main(&ctx).map_err(|e| ToolCallError::Execution(e.to_string()))?;
    Ok(json!({ "status": msg }))
}

fn call_git_merge_ff(args: &Value, allowed_roots: &[PathBuf]) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if key != "workspace_path" && key != "branch_name" && key != "delete_branch" {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let branch_name = require_non_empty_str(obj.get("branch_name"), "branch_name")?;
    let delete_branch = optional_bool(obj.get("delete_branch"), "delete_branch", false)?;
    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let msg = git_merge_ff(&ctx, branch_name, delete_branch)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    Ok(json!({ "status": msg }))
}

fn optional_str<'a>(val: Option<&'a Value>, field: &str) -> Result<Option<&'a str>, ToolCallError> {
    match val {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Some)
            .ok_or_else(|| {
                ToolCallError::InvalidParams(format!("{field} must be a non-empty string"))
            }),
    }
}

fn optional_bool(val: Option<&Value>, field: &str, default: bool) -> Result<bool, ToolCallError> {
    match val {
        None => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| ToolCallError::InvalidParams(format!("{field} must be a boolean"))),
    }
}

fn parse_workspace_only_arg(args: &Value) -> Result<&str, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if key != "workspace_path" {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    require_non_empty_str(obj.get("workspace_path"), "workspace_path")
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

fn call_fs_write(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "workspace_path" | "path" | "content" | "expected_sha256"
        ) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let path = require_non_empty_str(obj.get("path"), "path")?;
    let content = obj
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolCallError::InvalidParams("content must be a string".into()))?;
    let expected_sha256 = match obj.get("expected_sha256") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(ToolCallError::InvalidParams(
                    "expected_sha256 cannot be empty string; use null for missing file".into(),
                ));
            }
            Some(trimmed)
        }
        _ => {
            return Err(ToolCallError::InvalidParams(
                "expected_sha256 must be a string or null".into(),
            ));
        }
    };

    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let res = controlled_write(&ctx, store, branch, path, content, expected_sha256)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(res).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_fs_edit(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "workspace_path" | "path" | "expected_sha256" | "edits"
        ) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let path = require_non_empty_str(obj.get("path"), "path")?;
    let expected_sha256 = require_non_empty_str(obj.get("expected_sha256"), "expected_sha256")?;
    let edits_val = obj
        .get("edits")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| ToolCallError::InvalidParams("edits must be a non-empty array".into()))?;
    let mut edits = Vec::with_capacity(edits_val.len());
    for item in edits_val {
        let eobj = item.as_object().ok_or_else(|| {
            ToolCallError::InvalidParams("each edit entry must be an object".into())
        })?;
        for key in eobj.keys() {
            if !matches!(key.as_str(), "old_text" | "new_text") {
                return Err(ToolCallError::InvalidParams(format!(
                    "unknown argument in edits: {key}"
                )));
            }
        }
        let old_text = eobj
            .get("old_text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolCallError::InvalidParams("old_text must be a non-empty string".into())
            })?
            .to_string();
        let new_text = eobj
            .get("new_text")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolCallError::InvalidParams("new_text must be a string".into()))?
            .to_string();
        edits.push(EditPatchInput { old_text, new_text });
    }

    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let res = controlled_edit(&ctx, store, branch, path, expected_sha256, &edits)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(res).map_err(|e| ToolCallError::Execution(e.to_string()))
}

fn call_orchestrator_authorize_phase(
    args: &Value,
    allowed_roots: &[PathBuf],
    store: &mut EventStore,
    branch: &str,
) -> Result<Value, ToolCallError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolCallError::InvalidParams("arguments must be a JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "workspace_path"
                | "phase"
                | "allowed_files"
                | "allowed_ops"
                | "accept_changes_event_id"
        ) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument: {key}"
            )));
        }
    }
    let workspace_path = require_non_empty_str(obj.get("workspace_path"), "workspace_path")?;
    let phase = require_non_empty_str(obj.get("phase"), "phase")?;
    let files_arr = obj
        .get("allowed_files")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolCallError::InvalidParams("allowed_files must be an array".into()))?;
    let mut allowed_files = Vec::with_capacity(files_arr.len());
    for v in files_arr {
        let s = v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolCallError::InvalidParams(
                    "allowed_files entries must be non-empty strings".into(),
                )
            })?;
        allowed_files.push(s.to_string());
    }
    let ops_arr = obj
        .get("allowed_ops")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolCallError::InvalidParams("allowed_ops must be an array".into()))?;
    let mut allowed_ops = Vec::with_capacity(ops_arr.len());
    for v in ops_arr {
        let s = v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolCallError::InvalidParams("allowed_ops entries must be non-empty strings".into())
            })?;
        allowed_ops.push(s.to_string());
    }
    let accept_changes_event_id = match obj.get("accept_changes_event_id") {
        None => None,
        Some(v) => Some(v.as_i64().filter(|n| *n >= 1).ok_or_else(|| {
            ToolCallError::InvalidParams(
                "accept_changes_event_id must be a positive integer".into(),
            )
        })?),
    };

    let ctx = WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
        .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    let res = authorize_phase(
        &ctx,
        store,
        branch,
        phase,
        &allowed_files,
        &allowed_ops,
        accept_changes_event_id,
    )
    .map_err(|e| ToolCallError::Execution(e.to_string()))?;
    serde_json::to_value(res).map_err(|e| ToolCallError::Execution(e.to_string()))
}
