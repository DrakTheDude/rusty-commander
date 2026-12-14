//! Deterministic pre-execution evaluation: validates arguments, enforces fail-closed policy
//! guards, measures destructive scope, and constructs `ReadOnlyPlan` or `PendingApproval`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::provider::sanitize;

use super::policy::*;
use super::schema::tier_of;
use super::{
    APPROVAL_TTL, ClaimCheck, GateDecision, GatedAction, MAX_LIST_ENTRIES, MAX_READ_LINES,
    MAX_WRITE_BYTES, PendingApproval, ReadOnlyPlan, Tier, WorkspaceCtx, format_unified_diff,
};

/// Evaluate a proposed tool call deterministically outside the LLM.
pub fn evaluate(
    tool_call_id: &str,
    tool_name: &str,
    raw_args: &str,
    ctx: &WorkspaceCtx,
) -> GateDecision {
    evaluate_with_mcp(tool_call_id, tool_name, raw_args, ctx, None)
}

/// Evaluate a proposed tool call, including any external MCP tools registered in `mcp`.
/// External MCP tools are fail-closed: unknown names are denied, and registered tools require
/// explicit human approval unless the operator opted them into `read_only` in `config.toml`.
pub fn evaluate_with_mcp(
    tool_call_id: &str,
    tool_name: &str,
    raw_args: &str,
    ctx: &WorkspaceCtx,
    mcp: Option<&crate::mcp::McpRegistry>,
) -> GateDecision {
    if tool_name.starts_with("mcp__") {
        let args: Value = if raw_args.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(raw_args) {
                Ok(v) if v.is_object() => v,
                Ok(_) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.to_string(),
                        code: "INVALID_ARGUMENTS",
                        reason: "MCP tool arguments must be a JSON object".into(),
                        target_identity: None,
                    };
                }
                Err(e) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.to_string(),
                        code: "INVALID_ARGUMENTS",
                        reason: format!("invalid JSON arguments: {e}"),
                        target_identity: None,
                    };
                }
            }
        };
        let Some((def, cfg)) = mcp.and_then(|reg| reg.lookup(tool_name)) else {
            return GateDecision::Deny {
                tool_name: tool_name.to_string(),
                code: "UNKNOWN_TOOL",
                reason: format!(
                    "MCP tool `{}` is not registered (fail-closed)",
                    sanitize(tool_name)
                ),
                target_identity: None,
            };
        };
        let target_identity = format!("mcp:{}/{}", def.server, def.tool_name);
        if def.read_only {
            return GateDecision::AllowReadOnly {
                tool_name: tool_name.to_string(),
                target_identity,
                plan: ReadOnlyPlan::McpCall {
                    server: def.server,
                    tool_name: def.tool_name,
                    arguments: args,
                    server_cfg: cfg,
                },
            };
        }
        let transport = if cfg.command.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            format!("stdio ({})", sanitize(cfg.command.as_deref().unwrap_or("")))
        } else {
            format!("http ({})", sanitize(cfg.url.as_deref().unwrap_or("")))
        };
        let approval_id = next_approval_id();
        return GateDecision::RequireApproval(PendingApproval {
            approval_id,
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            summary: format!(
                "Call external MCP tool `{}` on server `{}`",
                sanitize(&def.tool_name),
                sanitize(&def.server)
            ),
            target_identity,
            normalized_args: vec![
                ("server".into(), def.server.clone()),
                ("tool".into(), def.tool_name.clone()),
                ("transport".into(), transport.clone()),
            ],
            preconditions: vec![ClaimCheck {
                label: "external MCP server configured and enabled".into(),
                passed: cfg.enabled,
                detail: transport,
            }],
            created_at: Instant::now(),
            ttl: APPROVAL_TTL,
            action: GatedAction::McpCall {
                server: def.server,
                tool_name: def.tool_name,
                arguments: args,
                server_cfg: cfg,
            },
        });
    }

    let tier = tier_of(tool_name);
    if tier == Tier::Denied {
        return GateDecision::Deny {
            tool_name: tool_name.to_string(),
            code: "UNKNOWN_TOOL",
            reason: format!(
                "tool `{}` is not registered (fail-closed)",
                sanitize(tool_name)
            ),
            target_identity: None,
        };
    }

    let args: Value = if raw_args.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(raw_args) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                return GateDecision::Deny {
                    tool_name: tool_name.to_string(),
                    code: "INVALID_ARGUMENTS",
                    reason: "tool arguments must be a JSON object".into(),
                    target_identity: None,
                };
            }
            Err(e) => {
                return GateDecision::Deny {
                    tool_name: tool_name.to_string(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid JSON arguments: {e}"),
                    target_identity: None,
                };
            }
        }
    };

    let str_arg = |k: &str| -> Option<String> {
        args.get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let bool_arg = |k: &str, default: bool| -> bool {
        args.get(k).and_then(|v| v.as_bool()).unwrap_or(default)
    };
    let usize_arg = |k: &str, default: usize, min: usize, max: usize| -> usize {
        args.get(k)
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(min, max))
            .unwrap_or(default)
    };

    match tool_name {
        // ---- Read-only tools --------------------------------------------- //
        "get_workspace_context" => GateDecision::AllowReadOnly {
            tool_name: tool_name.into(),
            target_identity: ctx.default_dir.display().to_string(),
            plan: ReadOnlyPlan::WorkspaceContext(Box::new(ctx.clone())),
        },
        "list_files" => {
            let dir = match str_arg("path") {
                Some(p) => resolve_path(&p, &ctx.default_dir),
                None => ctx.default_dir.clone(),
            };
            if let Some(why) = sensitive_read_path_reason(&dir) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(dir.display().to_string()),
                };
            }
            let show_hidden = bool_arg("show_hidden", false);
            let limit = usize_arg("limit", 50, 1, MAX_LIST_ENTRIES);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: dir.display().to_string(),
                plan: ReadOnlyPlan::ListFiles {
                    dir,
                    show_hidden,
                    limit,
                },
            }
        }
        "find_files" => {
            let Some(pattern) = str_arg("pattern") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "find_files requires `pattern`".into(),
                    target_identity: None,
                };
            };
            let root = match str_arg("path") {
                Some(p) => resolve_path(&p, &ctx.default_dir),
                None => ctx.default_dir.clone(),
            };
            if let Some(why) = sensitive_read_path_reason(&root) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(root.display().to_string()),
                };
            }
            let max_results = usize_arg("max_results", 50, 1, MAX_LIST_ENTRIES);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: format!("{} ({})", root.display(), sanitize(&pattern)),
                plan: ReadOnlyPlan::FindFiles {
                    root,
                    pattern,
                    max_results,
                },
            }
        }
        "search_file_content" => {
            let Some(query) = str_arg("query") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "search_file_content requires `query`".into(),
                    target_identity: None,
                };
            };
            let root = match str_arg("path") {
                Some(p) => resolve_path(&p, &ctx.default_dir),
                None => ctx.default_dir.clone(),
            };
            if let Some(why) = sensitive_read_path_reason(&root) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(root.display().to_string()),
                };
            }
            let glob = str_arg("glob");
            let case_sensitive = bool_arg("case_sensitive", false);
            let max_matches = usize_arg("max_matches", 30, 1, 50);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: format!("{} ({})", root.display(), sanitize(&query)),
                plan: ReadOnlyPlan::SearchFileContent {
                    root,
                    query,
                    glob,
                    case_sensitive,
                    max_matches,
                },
            }
        }
        "read_file" => {
            let Some(raw_p) = str_arg("path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "read_file requires `path`".into(),
                    target_identity: None,
                };
            };
            let path = resolve_path(&raw_p, &ctx.default_dir);
            if let Some(why) = sensitive_read_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            let start_line = usize_arg("start_line", 1, 1, 100_000);
            let max_lines = usize_arg("max_lines", 120, 1, MAX_READ_LINES);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: path.display().to_string(),
                plan: ReadOnlyPlan::ReadFile {
                    path,
                    start_line,
                    max_lines,
                },
            }
        }
        "get_system_summary" => GateDecision::AllowReadOnly {
            tool_name: tool_name.into(),
            target_identity: ctx.host.clone(),
            plan: ReadOnlyPlan::SystemSummary(Box::new(ctx.clone())),
        },
        "list_processes" => {
            let sort_by = str_arg("sort_by").unwrap_or_else(|| "mem".into());
            if !matches!(sort_by.as_str(), "mem" | "pid" | "name") {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("sort_by must be mem, pid, or name (got `{sort_by}`)"),
                    target_identity: None,
                };
            }
            let limit = usize_arg("limit", 15, 1, 50);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: format!("proc:{sort_by}:{limit}"),
                plan: ReadOnlyPlan::ListProcesses { sort_by, limit },
            }
        }
        "get_service_status" => {
            let Some(unit) = str_arg("unit") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "get_service_status requires `unit`".into(),
                    target_identity: None,
                };
            };
            if !valid_unit_name(&unit) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid systemd unit name `{}`", sanitize(&unit)),
                    target_identity: Some(unit),
                };
            }
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: unit.clone(),
                plan: ReadOnlyPlan::ServiceStatus { unit },
            }
        }
        "tail_service_logs" => {
            let Some(unit) = str_arg("unit") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "tail_service_logs requires `unit`".into(),
                    target_identity: None,
                };
            };
            if !valid_unit_name(&unit) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid systemd unit name `{}`", sanitize(&unit)),
                    target_identity: Some(unit),
                };
            }
            let lines = usize_arg("lines", 40, 1, 100);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: unit.clone(),
                plan: ReadOnlyPlan::TailServiceLogs { unit, lines },
            }
        }
        "list_containers" => {
            let all = bool_arg("all", false);
            let view = str_arg("view")
                .unwrap_or_else(|| "containers".into())
                .to_ascii_lowercase();
            if !matches!(view.as_str(), "containers" | "images" | "volumes") {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "view must be containers, images, or volumes (got `{}`)",
                        sanitize(&view)
                    ),
                    target_identity: None,
                };
            }
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: format!("docker:{view}:all={all}"),
                plan: ReadOnlyPlan::ListContainers { all, view },
            }
        }
        "tail_container_logs" => {
            let Some(container_id) = str_arg("container_id") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "tail_container_logs requires `container_id`".into(),
                    target_identity: None,
                };
            };
            if !valid_container_id(&container_id) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid container identifier `{}`", sanitize(&container_id)),
                    target_identity: Some(container_id),
                };
            }
            let lines = usize_arg("lines", 40, 1, 100);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: container_id.clone(),
                plan: ReadOnlyPlan::TailContainerLogs {
                    container_id,
                    lines,
                },
            }
        }
        "get_disk_usage" => {
            let path = match str_arg("path") {
                Some(p) => resolve_path(&p, &ctx.default_dir),
                None => PathBuf::from("/"),
            };
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: path.display().to_string(),
                plan: ReadOnlyPlan::DiskUsage { path },
            }
        }
        "get_gpu_status" => GateDecision::AllowReadOnly {
            tool_name: tool_name.into(),
            target_identity: "gpu".into(),
            plan: ReadOnlyPlan::GpuStatus,
        },
        "get_llm_status" => GateDecision::AllowReadOnly {
            tool_name: tool_name.into(),
            target_identity: ctx.llm.model.clone(),
            plan: ReadOnlyPlan::LlmStatus(Box::new(ctx.clone())),
        },
        "get_network_interfaces" => {
            let all = bool_arg("all", false);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: format!("net:all={all}"),
                plan: ReadOnlyPlan::NetworkInterfaces { all },
            }
        }
        "list_listening_ports" => GateDecision::AllowReadOnly {
            tool_name: tool_name.into(),
            target_identity: "net:ports".into(),
            plan: ReadOnlyPlan::ListeningPorts,
        },
        "list_k8s_workloads" => {
            let context = str_arg("context");
            if let Some(c) = &context
                && !valid_k8s_context(c)
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid kubeconfig context `{}`", sanitize(c)),
                    target_identity: Some(c.clone()),
                };
            }
            let namespace = str_arg("namespace").unwrap_or_else(|| "default".into());
            if !valid_k8s_name(&namespace) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid Kubernetes namespace `{}`", sanitize(&namespace)),
                    target_identity: Some(namespace),
                };
            }
            let kind = str_arg("kind")
                .unwrap_or_else(|| "all".into())
                .to_ascii_lowercase();
            if !matches!(
                kind.as_str(),
                "all"
                    | "deployments"
                    | "statefulsets"
                    | "daemonsets"
                    | "cronjobs"
                    | "services"
                    | "ingresses"
                    | "configmaps"
                    | "pods"
                    | "namespaces"
            ) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("unsupported kind `{}`", sanitize(&kind)),
                    target_identity: None,
                };
            }
            let target = if kind == "namespaces" {
                "k8s:namespaces".into()
            } else {
                format!("k8s:{namespace}/{kind}")
            };
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: target,
                plan: ReadOnlyPlan::K8sWorkloads {
                    context,
                    namespace,
                    kind,
                },
            }
        }
        "tail_k8s_pod_logs" => {
            let context = str_arg("context");
            if let Some(c) = &context
                && !valid_k8s_context(c)
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid kubeconfig context `{}`", sanitize(c)),
                    target_identity: Some(c.clone()),
                };
            }
            let Some(namespace) = str_arg("namespace") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "tail_k8s_pod_logs requires `namespace`".into(),
                    target_identity: None,
                };
            };
            let Some(pod) = str_arg("pod") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "tail_k8s_pod_logs requires `pod`".into(),
                    target_identity: Some(namespace),
                };
            };
            if !valid_k8s_name(&namespace) || !valid_k8s_name(&pod) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "invalid Kubernetes identifier `{}/{}`",
                        sanitize(&namespace),
                        sanitize(&pod)
                    ),
                    target_identity: Some(format!("{namespace}/{pod}")),
                };
            }
            let lines = usize_arg("lines", 40, 1, 100);
            let previous = bool_arg("previous", false);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: format!("{namespace}/{pod}"),
                plan: ReadOnlyPlan::TailK8sPodLogs {
                    context,
                    namespace,
                    pod,
                    lines,
                    previous,
                },
            }
        }
        "list_durable_jobs" => {
            let job_id = str_arg("job_id");
            let log_lines = usize_arg("log_lines", 40, 1, 100);
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: job_id
                    .as_deref()
                    .map(|id| format!("job:{}", sanitize(id)))
                    .unwrap_or_else(|| "jobs:all".into()),
                plan: ReadOnlyPlan::ListDurableJobs { job_id, log_lines },
            }
        }
        "inspect_archive" => {
            let Some(raw_p) = str_arg("path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "inspect_archive requires `path`".into(),
                    target_identity: None,
                };
            };
            let archive_path = resolve_path(&raw_p, &ctx.default_dir);
            if let Some(why) = sensitive_read_path_reason(&archive_path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(archive_path.display().to_string()),
                };
            }
            let Some(kind) = crate::archive::detect_archive(&archive_path) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "`{}` is not a supported archive (.tar*, .zip, .deb)",
                        sanitize(&archive_path.display().to_string())
                    ),
                    target_identity: Some(archive_path.display().to_string()),
                };
            };
            let subdir = str_arg("subdir")
                .map(|s| s.trim_matches('/').to_string())
                .unwrap_or_default();
            let member = str_arg("member");
            if let Some(m) = &member
                && crate::archive::clean_member_path(m).is_none()
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("unsafe archive member path `{}`", sanitize(m)),
                    target_identity: Some(archive_path.display().to_string()),
                };
            }
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: archive_path.display().to_string(),
                plan: ReadOnlyPlan::InspectArchive {
                    archive_path,
                    kind,
                    subdir,
                    member,
                },
            }
        }

        // ---- Gated mutating tools ---------------------------------------- //
        "write_text_file" => {
            let Some(raw_p) = str_arg("path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "write_text_file requires `path`".into(),
                    target_identity: None,
                };
            };
            let Some(content) = args
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "write_text_file requires string `content`".into(),
                    target_identity: Some(raw_p),
                };
            };
            if content.len() > MAX_WRITE_BYTES {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("content exceeds {} KiB safety cap", MAX_WRITE_BYTES / 1024),
                    target_identity: Some(raw_p),
                };
            }
            let path = resolve_path(&raw_p, &ctx.default_dir);
            if let Some(why) = protected_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            let overwrite = bool_arg("overwrite", false);
            let executable = bool_arg("executable", false);
            let parent_ok = path.parent().is_some_and(Path::is_dir);
            let sym_meta = fs::symlink_metadata(&path).ok();
            let exists = sym_meta.is_some();
            let is_link = sym_meta
                .as_ref()
                .is_some_and(|m| m.file_type().is_symlink());
            let is_dir = sym_meta.as_ref().is_some_and(|m| m.is_dir() && !is_link);
            if !parent_ok {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "parent folder `{}` does not exist",
                        path.parent()
                            .map_or_else(|| "/".into(), |p| p.display().to_string())
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            if is_link {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "`{}` is a symlink; refusing to write through it",
                        path.display()
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            if is_dir {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!("`{}` is a directory, not a file", path.display()),
                    target_identity: Some(path.display().to_string()),
                };
            }
            if exists && !overwrite {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!("`{}` already exists and overwrite=false", path.display()),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let preconditions = vec![
                ClaimCheck {
                    label: "Parent directory exists".into(),
                    passed: true,
                    detail: path
                        .parent()
                        .map_or_else(|| "/".into(), |p| p.display().to_string()),
                },
                ClaimCheck {
                    label: if exists {
                        "Overwrite explicitly requested"
                    } else {
                        "Target path is free"
                    }
                    .into(),
                    passed: true,
                    detail: if exists {
                        "existing file will be replaced".into()
                    } else {
                        "new file".into()
                    },
                },
            ];
            let mut normalized_args = vec![
                ("path".into(), path.display().to_string()),
                ("bytes".into(), content.len().to_string()),
                ("overwrite".into(), overwrite.to_string()),
            ];
            if executable {
                normalized_args.push(("mode".into(), "0755 (executable)".into()));
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "{} {} ({} bytes{})",
                    if exists { "Overwrite" } else { "Create" },
                    sanitize(&path.display().to_string()),
                    content.len(),
                    if executable { ", executable" } else { "" },
                ),
                target_identity: path.display().to_string(),
                normalized_args,
                preconditions,
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::WriteTextFile {
                    path,
                    content,
                    overwrite,
                    executable,
                },
            })
        }

        "edit_text_file" => {
            let Some(raw_p) = str_arg("path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "edit_text_file requires `path`".into(),
                    target_identity: None,
                };
            };
            let Some(old_text) = args
                .get("old_text")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "edit_text_file requires string `old_text`".into(),
                    target_identity: Some(raw_p),
                };
            };
            let Some(new_text) = args
                .get("new_text")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "edit_text_file requires string `new_text`".into(),
                    target_identity: Some(raw_p),
                };
            };
            if old_text.is_empty() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "edit_text_file `old_text` must not be empty".into(),
                    target_identity: Some(raw_p),
                };
            }
            if old_text == new_text {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "edit_text_file `old_text` and `new_text` are identical".into(),
                    target_identity: Some(raw_p),
                };
            }
            let path = resolve_path(&raw_p, &ctx.default_dir);
            if let Some(why) = protected_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            if let Some(why) = sensitive_read_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            let sym_meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!("`{}` is not an existing regular file", path.display()),
                        target_identity: Some(path.display().to_string()),
                    };
                }
            };
            if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "`{}` is not a regular file (refusing symlinks/special files)",
                        path.display()
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let (raw_bytes, too_big) = match read_bounded_file(&path, MAX_WRITE_BYTES) {
                Ok(b) => b,
                Err(why) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: why,
                        target_identity: Some(path.display().to_string()),
                    };
                }
            };
            if too_big {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "`{}` exceeds {} KiB edit safety cap",
                        path.display(),
                        MAX_WRITE_BYTES / 1024
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let probe_len = raw_bytes.len().min(4096);
            if raw_bytes[..probe_len].contains(&0) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!("`{}` appears to be a binary file", path.display()),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let Ok(current) = String::from_utf8(raw_bytes) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!("`{}` is not valid UTF-8 text", path.display()),
                    target_identity: Some(path.display().to_string()),
                };
            };
            let replace_all = bool_arg("replace_all", false);
            let matches = current.matches(&old_text).count();
            if matches == 0 {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "`old_text` was not found in `{}` (read the file first for exact text)",
                        path.display()
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            if matches > 1 && !replace_all {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "`old_text` matched {matches} times in `{}`; include more surrounding lines or set replace_all=true",
                        path.display()
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let updated = if replace_all {
                current.replace(&old_text, &new_text)
            } else {
                current.replacen(&old_text, &new_text, 1)
            };
            if updated.len() > MAX_WRITE_BYTES {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "edited file exceeds {} KiB safety cap",
                        MAX_WRITE_BYTES / 1024
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let diff_preview =
                format_unified_diff(&path, &current, &old_text, &new_text, replace_all);
            let old_lc = old_text.lines().count();
            let new_lc = new_text.lines().count();
            let mut normalized_args = vec![
                ("path".into(), path.display().to_string()),
                ("matches".into(), matches.to_string()),
                (
                    "delta".into(),
                    format!(
                        "-{old_lc} / +{new_lc} lines ({} -> {} bytes)",
                        current.len(),
                        updated.len()
                    ),
                ),
            ];
            if replace_all {
                normalized_args.push(("replace_all".into(), "true".into()));
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Edit {} (-{old_lc} / +{new_lc} lines{})",
                    sanitize(&path.display().to_string()),
                    if replace_all && matches > 1 {
                        format!(", {matches}x")
                    } else {
                        String::new()
                    },
                ),
                target_identity: path.display().to_string(),
                normalized_args,
                preconditions: vec![
                    ClaimCheck {
                        label: "File exists & is valid UTF-8".into(),
                        passed: true,
                        detail: format!("{} ({} bytes)", path.display(), current.len()),
                    },
                    ClaimCheck {
                        label: if replace_all {
                            "Search target matched"
                        } else {
                            "Unique search target matched"
                        }
                        .into(),
                        passed: true,
                        detail: format!(
                            "{matches} occurrence{}",
                            if matches == 1 { "" } else { "s" }
                        ),
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::EditTextFile {
                    path,
                    old_text,
                    new_text,
                    replace_all,
                    diff_preview,
                },
            })
        }

        "copy_file" => {
            let (Some(raw_src), Some(raw_dst)) = (str_arg("source"), str_arg("destination")) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "copy_file requires `source` and `destination`".into(),
                    target_identity: None,
                };
            };
            let source = resolve_path(&raw_src, &ctx.default_dir);
            let mut destination = resolve_path(&raw_dst, &ctx.default_dir);
            if destination.is_dir()
                && let Some(name) = source.file_name()
            {
                destination = destination.join(name);
            }
            if let Some(why) = protected_path_reason(&destination) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(destination.display().to_string()),
                };
            }
            if let Some(why) = sensitive_read_path_reason(&source) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(source.display().to_string()),
                };
            }
            let overwrite = bool_arg("overwrite", false);
            let src_sym = fs::symlink_metadata(&source).ok();
            if src_sym
                .as_ref()
                .is_some_and(|m| m.file_type().is_symlink())
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "source `{}` is a symlink (refusing symlink source in copy_file)",
                        source.display()
                    ),
                    target_identity: Some(source.display().to_string()),
                };
            }
            if src_sym
                .as_ref()
                .is_some_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "source `{}` is a directory — use `copy_directory` instead",
                        source.display()
                    ),
                    target_identity: Some(source.display().to_string()),
                };
            }
            if !source.is_file() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "source `{}` is not an existing regular file",
                        source.display()
                    ),
                    target_identity: Some(source.display().to_string()),
                };
            }
            if is_same_file(&source, &destination) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "source and destination refer to the same file (`{}`)",
                        destination.display()
                    ),
                    target_identity: Some(destination.display().to_string()),
                };
            }
            if !destination.parent().is_some_and(Path::is_dir) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "destination parent folder `{}` does not exist",
                        destination
                            .parent()
                            .map_or_else(|| "/".into(), |p| p.display().to_string())
                    ),
                    target_identity: Some(destination.display().to_string()),
                };
            }
            if let Ok(dm) = fs::symlink_metadata(&destination) {
                if dm.file_type().is_symlink() {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!(
                            "destination `{}` is a symlink; refusing to overwrite through it",
                            destination.display()
                        ),
                        target_identity: Some(destination.display().to_string()),
                    };
                }
                if !overwrite || dm.is_dir() {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!(
                            "destination `{}` already exists (overwrite={overwrite})",
                            destination.display()
                        ),
                        target_identity: Some(destination.display().to_string()),
                    };
                }
            }
            let size = fs::metadata(&source).map_or(0, |m| m.len());
            let target_identity = format!("{} -> {}", source.display(), destination.display());
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Copy {} -> {} ({size} bytes)",
                    sanitize(&source.display().to_string()),
                    sanitize(&destination.display().to_string())
                ),
                target_identity,
                normalized_args: vec![
                    ("source".into(), source.display().to_string()),
                    ("destination".into(), destination.display().to_string()),
                    ("bytes".into(), size.to_string()),
                    ("overwrite".into(), overwrite.to_string()),
                ],
                preconditions: vec![
                    ClaimCheck {
                        label: "Source file exists".into(),
                        passed: true,
                        detail: format!("{} ({size} bytes)", source.display()),
                    },
                    ClaimCheck {
                        label: "Destination ready".into(),
                        passed: true,
                        detail: destination.display().to_string(),
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::CopyFile {
                    source,
                    destination,
                    overwrite,
                },
            })
        }

        "copy_directory" => {
            let (Some(raw_src), Some(raw_dst)) = (str_arg("source"), str_arg("destination")) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "copy_directory requires `source` and `destination`".into(),
                    target_identity: None,
                };
            };
            let source = resolve_path(&raw_src, &ctx.default_dir);
            if let Some(why) = sensitive_read_path_reason(&source) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(source.display().to_string()),
                };
            }
            let src_meta = match fs::symlink_metadata(&source) {
                Ok(m) => m,
                Err(_) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!("source `{}` does not exist", source.display()),
                        target_identity: Some(source.display().to_string()),
                    };
                }
            };
            if src_meta.file_type().is_symlink() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "source `{}` is a symlink, not a directory",
                        source.display()
                    ),
                    target_identity: Some(source.display().to_string()),
                };
            }
            if !src_meta.is_dir() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "source `{}` is a file — use `copy_file` instead",
                        source.display()
                    ),
                    target_identity: Some(source.display().to_string()),
                };
            }
            let overwrite = bool_arg("overwrite", false);
            let mut destination = resolve_path(&raw_dst, &ctx.default_dir);
            if destination.is_dir()
                && !overwrite
                && let Some(name) = source.file_name()
            {
                destination = destination.join(name);
            }
            if let Some(why) = protected_path_reason(&destination) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(destination.display().to_string()),
                };
            }
            let real_src = canonicalize_existing_prefix(&source);
            let real_dst = canonicalize_existing_prefix(&destination);
            if destination == source
                || destination.starts_with(&source)
                || real_dst == real_src
                || real_dst.starts_with(&real_src)
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "cannot copy directory `{}` into itself (`{}`)",
                        source.display(),
                        destination.display()
                    ),
                    target_identity: Some(destination.display().to_string()),
                };
            }
            if !destination.parent().is_some_and(Path::is_dir) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "destination parent folder `{}` does not exist",
                        destination
                            .parent()
                            .map_or_else(|| "/".into(), |p| p.display().to_string())
                    ),
                    target_identity: Some(destination.display().to_string()),
                };
            }
            if let Ok(dm) = fs::symlink_metadata(&destination) {
                if dm.file_type().is_symlink() {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!(
                            "destination `{}` is a symlink; refusing to copy into it",
                            destination.display()
                        ),
                        target_identity: Some(destination.display().to_string()),
                    };
                }
                if !overwrite {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!(
                            "destination `{}` already exists (overwrite=false)",
                            destination.display()
                        ),
                        target_identity: Some(destination.display().to_string()),
                    };
                }
                if !dm.is_dir() {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!(
                            "destination `{}` is an existing file, not a directory",
                            destination.display()
                        ),
                        target_identity: Some(destination.display().to_string()),
                    };
                }
            }
            let (expected_files, dirs, expected_bytes) = match measure_copy_tree(&source) {
                Ok(m) => m,
                Err(why) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: why,
                        target_identity: Some(source.display().to_string()),
                    };
                }
            };
            let size_str = crate::jobs::human_bytes(expected_bytes);
            let target_identity = format!("{} -> {}", source.display(), destination.display());
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Copy folder {} -> {} ({expected_files} files, {dirs} dirs, {size_str})",
                    sanitize(&source.display().to_string()),
                    sanitize(&destination.display().to_string())
                ),
                target_identity,
                normalized_args: vec![
                    ("source".into(), source.display().to_string()),
                    ("destination".into(), destination.display().to_string()),
                    (
                        "items".into(),
                        format!("{expected_files} files, {dirs} dirs"),
                    ),
                    ("size".into(), size_str.clone()),
                    ("overwrite".into(), overwrite.to_string()),
                ],
                preconditions: vec![
                    ClaimCheck {
                        label: "Source directory measured".into(),
                        passed: true,
                        detail: format!(
                            "{} ({expected_files} files, {dirs} dirs, {size_str})",
                            source.display()
                        ),
                    },
                    ClaimCheck {
                        label: "Destination ready".into(),
                        passed: true,
                        detail: destination.display().to_string(),
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::CopyDirectory {
                    source,
                    destination,
                    overwrite,
                    expected_files,
                    expected_bytes,
                },
            })
        }

        "delete_path" => {
            let Some(raw_p) = str_arg("path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "delete_path requires `path`".into(),
                    target_identity: None,
                };
            };
            let path = resolve_path(&raw_p, &ctx.default_dir);
            if let Some(why) = protected_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            if bool_arg("use_trash", ctx.use_trash)
                && let Some(why) = sensitive_read_path_reason(&path)
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: format!("{why} (refusing Trash relocation of sensitive path)"),
                    target_identity: Some(path.display().to_string()),
                };
            }
            if let Err(err) = crate::rmtree::guard(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: format!("{err:#}"),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!("`{}` does not exist", path.display()),
                        target_identity: Some(path.display().to_string()),
                    };
                }
            };
            let is_link = meta.file_type().is_symlink();
            let is_real_dir = meta.is_dir() && !is_link;
            let recursive = bool_arg("recursive", false);
            if is_real_dir && !recursive {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "`{}` is a directory — set recursive=true to delete a directory",
                        path.display()
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let cost = match crate::rmtree::measure(
                std::slice::from_ref(&path),
                &crate::jobs::JobCtx::detached(None),
            ) {
                Ok(c) => c,
                Err(err) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!("{err:#}"),
                        target_identity: Some(path.display().to_string()),
                    };
                }
            };
            let kind = if is_link {
                "symlink"
            } else if is_real_dir {
                "directory (recursive)"
            } else {
                "file"
            };
            let size_str = crate::jobs::human_bytes(cost.bytes);
            let scope = if cost.links > 0 {
                format!(
                    "{} files ({} links), {} dirs, {size_str}",
                    cost.files, cost.links, cost.dirs
                )
            } else {
                format!("{} files, {} dirs, {size_str}", cost.files, cost.dirs)
            };
            let use_trash = bool_arg("use_trash", ctx.use_trash);
            let mut normalized_args = vec![
                ("path".into(), path.display().to_string()),
                ("kind".into(), kind.into()),
                ("scope".into(), scope.clone()),
                (
                    "mode".into(),
                    if use_trash {
                        "XDG Trash (recoverable)".into()
                    } else {
                        "permanent delete".into()
                    },
                ),
            ];
            if !cost.largest.is_empty() {
                let top = cost
                    .largest
                    .iter()
                    .map(|(n, sz)| format!("{n} ({})", crate::jobs::human_bytes(*sz)))
                    .collect::<Vec<_>>()
                    .join(", ");
                normalized_args.push(("largest".into(), top));
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "{} {} {} ({scope})",
                    if use_trash { "Trash" } else { "Delete" },
                    if is_real_dir { "folder" } else { kind },
                    sanitize(&path.display().to_string())
                ),
                target_identity: path.display().to_string(),
                normalized_args,
                preconditions: vec![
                    ClaimCheck {
                        label: "Target exists & passed safety guards".into(),
                        passed: true,
                        detail: format!("{} ({kind})", path.display()),
                    },
                    ClaimCheck {
                        label: "Measured delete scope (symlinks not followed)".into(),
                        passed: true,
                        detail: scope,
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::DeletePath {
                    path,
                    recursive,
                    use_trash,
                    cost,
                },
            })
        }

        "chmod_path" => {
            let Some(raw_p) = str_arg("path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "chmod_path requires `path`".into(),
                    target_identity: None,
                };
            };
            let Some(mode_spec) = str_arg("mode") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "chmod_path requires `mode`".into(),
                    target_identity: None,
                };
            };
            let path = resolve_path(&raw_p, &ctx.default_dir);
            if let Some(why) = protected_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "NOT_FOUND",
                    reason: format!("path does not exist: {}", path.display()),
                    target_identity: Some(path.display().to_string()),
                };
            };
            if meta.file_type().is_symlink() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: "chmod_path refuses to operate on symlinks directly".into(),
                    target_identity: Some(path.display().to_string()),
                };
            }
            use std::os::unix::fs::PermissionsExt;
            let current_mode = meta.permissions().mode() & 0o7777;
            let target_mode = match crate::provider::files::parse_chmod_spec(&mode_spec, current_mode)
            {
                Ok(m) => m,
                Err(e) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "INVALID_ARGUMENTS",
                        reason: format!("{e:#}"),
                        target_identity: Some(path.display().to_string()),
                    };
                }
            };
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "chmod {:04o} -> {:04o} on {}",
                    current_mode,
                    target_mode,
                    sanitize(&path.display().to_string())
                ),
                target_identity: path.display().to_string(),
                normalized_args: vec![
                    ("path".into(), path.display().to_string()),
                    ("spec".into(), mode_spec.clone()),
                    ("current".into(), format!("{:04o}", current_mode)),
                    ("target".into(), format!("{:04o}", target_mode)),
                ],
                preconditions: vec![ClaimCheck {
                    label: "Target exists, is non-symlink & non-system path".into(),
                    passed: true,
                    detail: format!("current mode {:04o}", current_mode),
                }],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::ChmodPath {
                    path,
                    spec: mode_spec,
                    target_mode,
                },
            })
        }

        "extract_archive" => {
            let Some(raw_arch) = str_arg("archive_path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "extract_archive requires `archive_path`".into(),
                    target_identity: None,
                };
            };
            let Some(member) = str_arg("member") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "extract_archive requires `member`".into(),
                    target_identity: None,
                };
            };
            let Some((clean_member, _)) = crate::archive::clean_member_path(&member) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: format!(
                        "unsafe archive member path `{}` (Zip-Slip blocked)",
                        sanitize(&member)
                    ),
                    target_identity: None,
                };
            };
            let archive_path = resolve_path(&raw_arch, &ctx.default_dir);
            if let Some(why) = sensitive_read_path_reason(&archive_path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(archive_path.display().to_string()),
                };
            }
            let Some(kind) = crate::archive::detect_archive(&archive_path) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "`{}` is not a supported archive (.tar*, .zip, .deb)",
                        sanitize(&archive_path.display().to_string())
                    ),
                    target_identity: Some(archive_path.display().to_string()),
                };
            };
            if !archive_path.is_file() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "NOT_FOUND",
                    reason: format!("archive does not exist: {}", archive_path.display()),
                    target_identity: Some(archive_path.display().to_string()),
                };
            }
            let dest_dir = match str_arg("destination_dir") {
                Some(d) => resolve_path(&d, &ctx.default_dir),
                None => ctx.default_dir.clone(),
            };
            if let Some(why) = protected_path_reason(&dest_dir) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(dest_dir.display().to_string()),
                };
            }
            if !dest_dir.is_dir() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "NOT_FOUND",
                    reason: format!(
                        "destination_dir is not an existing directory: {}",
                        dest_dir.display()
                    ),
                    target_identity: Some(dest_dir.display().to_string()),
                };
            }
            let entries = match crate::archive::list_entries(&archive_path, kind) {
                Ok(e) => e,
                Err(e) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "INVALID_ARGUMENTS",
                        reason: format!("cannot inspect archive: {e:#}"),
                        target_identity: Some(archive_path.display().to_string()),
                    };
                }
            };
            let (raw_member, is_dir) =
                if let Some(exact) = entries.iter().find(|e| e.path == clean_member) {
                    (exact.raw_path.clone(), exact.is_dir)
                } else if entries
                    .iter()
                    .any(|e| e.path.starts_with(&format!("{clean_member}/")))
                {
                    let raw = if entries.iter().any(|e| e.raw_path.starts_with("./")) {
                        format!("./{clean_member}")
                    } else {
                        clean_member.clone()
                    };
                    (raw, true)
                } else {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "NOT_FOUND",
                        reason: format!("member `{}` not found in archive", sanitize(&clean_member)),
                        target_identity: Some(archive_path.display().to_string()),
                    };
                };
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Extract `{}` from {} → {}",
                    sanitize(&clean_member),
                    sanitize(&archive_path.display().to_string()),
                    sanitize(&dest_dir.display().to_string())
                ),
                target_identity: dest_dir.display().to_string(),
                normalized_args: vec![
                    ("archive".into(), archive_path.display().to_string()),
                    ("member".into(), clean_member),
                    (
                        "kind".into(),
                        if is_dir { "folder".into() } else { "file".into() },
                    ),
                    ("dest".into(), dest_dir.display().to_string()),
                ],
                preconditions: vec![ClaimCheck {
                    label: "Archive member verified & Zip-Slip clean".into(),
                    passed: true,
                    detail: format!("{} -> {}", raw_member, dest_dir.display()),
                }],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::ExtractArchive {
                    archive_path,
                    kind,
                    raw_member,
                    is_dir,
                    dest_dir,
                },
            })
        }

        "mkdir" => {
            let Some(raw_p) = str_arg("path") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "mkdir requires `path`".into(),
                    target_identity: None,
                };
            };
            let path = resolve_path(&raw_p, &ctx.default_dir);
            if let Some(why) = protected_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            if fs::symlink_metadata(&path).is_ok() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!("`{}` already exists", path.display()),
                    target_identity: Some(path.display().to_string()),
                };
            }
            let parents = bool_arg("parents", true);
            let parent_exists = path.parent().is_some_and(Path::is_dir);
            if !parents && !parent_exists {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "parent folder `{}` does not exist (set parents=true to create it)",
                        path.parent()
                            .map_or_else(|| "/".into(), |p| p.display().to_string())
                    ),
                    target_identity: Some(path.display().to_string()),
                };
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!("Create folder {}", sanitize(&path.display().to_string())),
                target_identity: path.display().to_string(),
                normalized_args: vec![
                    ("path".into(), path.display().to_string()),
                    ("parents".into(), parents.to_string()),
                ],
                preconditions: vec![
                    ClaimCheck {
                        label: if parent_exists {
                            "Parent folder exists"
                        } else {
                            "Missing parent folders will be created"
                        }
                        .into(),
                        passed: true,
                        detail: path
                            .parent()
                            .map_or_else(|| "/".into(), |p| p.display().to_string()),
                    },
                    ClaimCheck {
                        label: "Target path is free".into(),
                        passed: true,
                        detail: path.display().to_string(),
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::Mkdir { path, parents },
            })
        }

        "diagnostic_snapshot" => {
            let default_name = format!("diag-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S"));
            let path = match str_arg("path") {
                Some(p) => resolve_path(&p, &ctx.default_dir),
                None => ctx.default_dir.join(default_name),
            };
            if let Some(why) = protected_path_reason(&path) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(path.display().to_string()),
                };
            }
            if !path.parent().is_some_and(Path::is_dir) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: "snapshot parent folder does not exist".into(),
                    target_identity: Some(path.display().to_string()),
                };
            }
            if fs::symlink_metadata(&path).is_ok() {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!("`{}` already exists", path.display()),
                    target_identity: Some(path.display().to_string()),
                };
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Write diagnostic snapshot to {}",
                    sanitize(&path.display().to_string())
                ),
                target_identity: path.display().to_string(),
                normalized_args: vec![("path".into(), path.display().to_string())],
                preconditions: vec![ClaimCheck {
                    label: "Target path is free".into(),
                    passed: true,
                    detail: path.display().to_string(),
                }],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::DiagnosticSnapshot {
                    path,
                    ctx: Box::new(ctx.clone()),
                },
            })
        }

        "move_file" => {
            let (Some(raw_src), Some(raw_dst)) = (str_arg("source"), str_arg("destination")) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "move_file requires `source` and `destination`".into(),
                    target_identity: None,
                };
            };
            let source = resolve_path(&raw_src, &ctx.default_dir);
            let mut destination = resolve_path(&raw_dst, &ctx.default_dir);
            if destination.is_dir()
                && let Some(name) = source.file_name()
            {
                destination = destination.join(name);
            }
            for p in [&source, &destination] {
                if let Some(why) = protected_path_reason(p) {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PROTECTED_TARGET",
                        reason: why,
                        target_identity: Some(p.display().to_string()),
                    };
                }
            }
            if let Some(why) = sensitive_read_path_reason(&source) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "SENSITIVE_PATH",
                    reason: why,
                    target_identity: Some(source.display().to_string()),
                };
            }
            let overwrite = bool_arg("overwrite", false);
            let src_meta = match fs::symlink_metadata(&source) {
                Ok(m) => m,
                Err(_) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!("source `{}` does not exist", source.display()),
                        target_identity: Some(source.display().to_string()),
                    };
                }
            };
            let src_is_dir = src_meta.is_dir() && !src_meta.file_type().is_symlink();
            if src_is_dir && let Err(err) = crate::rmtree::guard(&source) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: format!("{err:#}"),
                    target_identity: Some(source.display().to_string()),
                };
            }
            let real_src = canonicalize_existing_prefix(&source);
            let real_dst = canonicalize_existing_prefix(&destination);
            if destination == source
                || (src_is_dir
                    && (destination.starts_with(&source) || real_dst.starts_with(&real_src)))
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "cannot move `{}` into itself (`{}`)",
                        source.display(),
                        destination.display()
                    ),
                    target_identity: Some(destination.display().to_string()),
                };
            }
            if !destination.parent().is_some_and(Path::is_dir) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "destination parent folder `{}` does not exist",
                        destination
                            .parent()
                            .map_or_else(|| "/".into(), |p| p.display().to_string())
                    ),
                    target_identity: Some(destination.display().to_string()),
                };
            }
            if let Ok(dm) = fs::symlink_metadata(&destination) {
                let dst_is_dir = dm.is_dir() && !dm.file_type().is_symlink();
                if src_is_dir || dst_is_dir || !overwrite {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!(
                            "destination `{}` already exists (overwrite={overwrite})",
                            destination.display()
                        ),
                        target_identity: Some(destination.display().to_string()),
                    };
                }
            }
            let target_identity = format!("{} -> {}", source.display(), destination.display());
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Move {} -> {}",
                    sanitize(&source.display().to_string()),
                    sanitize(&destination.display().to_string())
                ),
                target_identity,
                normalized_args: vec![
                    ("source".into(), source.display().to_string()),
                    ("destination".into(), destination.display().to_string()),
                    ("overwrite".into(), overwrite.to_string()),
                ],
                preconditions: vec![
                    ClaimCheck {
                        label: "Source exists".into(),
                        passed: true,
                        detail: source.display().to_string(),
                    },
                    ClaimCheck {
                        label: "Destination ready".into(),
                        passed: true,
                        detail: destination.display().to_string(),
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::MoveFile {
                    source,
                    destination,
                    overwrite,
                },
            })
        }

        "signal_process" => {
            let pid = match args.get("pid").and_then(|v| v.as_u64()) {
                Some(n) if n <= u32::MAX as u64 => n as u32,
                _ => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "INVALID_ARGUMENTS",
                        reason: "signal_process requires integer `pid`".into(),
                        target_identity: None,
                    };
                }
            };
            let Some(start_time) = str_arg("start_time") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "signal_process requires exact `start_time` from list_processes".into(),
                    target_identity: Some(format!("pid={pid}")),
                };
            };
            let Some(signal) = str_arg("signal").map(|s| s.to_ascii_uppercase()) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "signal_process requires `signal` (SIGTERM, SIGHUP, SIGKILL)".into(),
                    target_identity: Some(format!("pid={pid}")),
                };
            };
            if !matches!(signal.as_str(), "SIGTERM" | "SIGHUP" | "SIGKILL") {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("unsupported signal `{signal}`"),
                    target_identity: Some(format!("pid={pid}")),
                };
            }
            if let Some(why) = protected_pid_reason(pid) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: why,
                    target_identity: Some(format!("pid={pid}")),
                };
            }
            let Some(live) = read_proc_identity(pid) else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!("process pid={pid} is not running"),
                    target_identity: Some(format!("pid={pid}")),
                };
            };
            if live.start_time != start_time {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PRECONDITION_FAILED",
                    reason: format!(
                        "PID identity mismatch: expected start_time `{start_time}`, live process has `{}`",
                        live.start_time
                    ),
                    target_identity: Some(format!("pid={pid} start_time={}", live.start_time)),
                };
            }
            let target_identity = format!("pid={pid} start_time={start_time} ({})", live.name);
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!("Send {signal} to pid {pid} ({})", sanitize(&live.name)),
                target_identity: target_identity.clone(),
                normalized_args: vec![
                    ("pid".into(), pid.to_string()),
                    ("start_time".into(), start_time.clone()),
                    ("name".into(), sanitize(&live.name)),
                    ("signal".into(), signal.clone()),
                ],
                preconditions: vec![
                    ClaimCheck {
                        label: "Process identity verified".into(),
                        passed: true,
                        detail: target_identity,
                    },
                    ClaimCheck {
                        label: "Not protected (init/self/ancestor)".into(),
                        passed: true,
                        detail: "checked against live /proc tree".into(),
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::SignalProcess {
                    pid,
                    start_time,
                    signal,
                },
            })
        }

        "restart_service" => {
            let Some(unit) = str_arg("unit") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "restart_service requires `unit`".into(),
                    target_identity: None,
                };
            };
            if !valid_unit_name(&unit) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid systemd unit name `{}`", sanitize(&unit)),
                    target_identity: Some(unit),
                };
            }
            if is_protected_unit(&unit) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: format!(
                        "`{}` is on the protected-target deny list and cannot be restarted by the agent",
                        sanitize(&unit)
                    ),
                    target_identity: Some(unit),
                };
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!("Restart systemd unit {}", sanitize(&unit)),
                target_identity: unit.clone(),
                normalized_args: vec![("unit".into(), unit.clone())],
                preconditions: vec![ClaimCheck {
                    label: "Unit not on protected deny list".into(),
                    passed: true,
                    detail: sanitize(&unit),
                }],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::RestartService { unit },
            })
        }

        "restart_container" => {
            let Some(container_id) = str_arg("container_id") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "restart_container requires `container_id`".into(),
                    target_identity: None,
                };
            };
            if !valid_container_id(&container_id) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid container identifier `{}`", sanitize(&container_id)),
                    target_identity: Some(container_id),
                };
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!("Restart Docker container {}", sanitize(&container_id)),
                target_identity: container_id.clone(),
                normalized_args: vec![("container_id".into(), container_id.clone())],
                preconditions: vec![ClaimCheck {
                    label: "Container identifier validated".into(),
                    passed: true,
                    detail: sanitize(&container_id),
                }],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::RestartContainer { container_id },
            })
        }

        "scale_k8s_workload" => {
            let context = str_arg("context");
            if let Some(c) = &context
                && !valid_k8s_context(c)
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid kubeconfig context `{}`", sanitize(c)),
                    target_identity: Some(c.clone()),
                };
            }
            let Some(namespace) = str_arg("namespace") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "scale_k8s_workload requires `namespace`".into(),
                    target_identity: None,
                };
            };
            let Some(name) = str_arg("name") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "scale_k8s_workload requires `name`".into(),
                    target_identity: Some(namespace),
                };
            };
            let kind = str_arg("kind")
                .unwrap_or_else(|| "deployment".into())
                .to_ascii_lowercase();
            if !matches!(kind.as_str(), "deployment" | "statefulset") {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("kind must be deployment or statefulset (got `{kind}`)"),
                    target_identity: Some(format!("{namespace}/{name}")),
                };
            }
            if !valid_k8s_name(&namespace) || !valid_k8s_name(&name) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "invalid Kubernetes identifier `{}/{}`",
                        sanitize(&namespace),
                        sanitize(&name)
                    ),
                    target_identity: Some(format!("{namespace}/{name}")),
                };
            }
            let Some(replicas) = args
                .get("replicas")
                .and_then(|v| v.as_u64())
                .filter(|&n| n <= 100)
                .map(|n| n as u32)
            else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "scale_k8s_workload requires integer `replicas` in 0..=100".into(),
                    target_identity: Some(format!("{namespace}/{kind}/{name}")),
                };
            };
            let target_identity = format!("{namespace}/{kind}/{name}");
            if replicas == 0 && is_protected_k8s_namespace(&namespace) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "PROTECTED_TARGET",
                    reason: format!(
                        "scaling workloads in protected system namespace `{}` to 0 is forbidden",
                        sanitize(&namespace)
                    ),
                    target_identity: Some(target_identity),
                };
            }
            let target = format!("{kind}/{name}");
            let cur_replicas = match kubectl_run(
                context.as_deref(),
                &["-n", &namespace, "get", &target, "-o", "json"],
                Duration::from_secs(5),
            ) {
                Ok(raw) => serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|v| v.pointer("/spec/replicas").and_then(|x| x.as_u64()))
                    .unwrap_or(1),
                Err(err) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!("cannot inspect `{target_identity}`: {err}"),
                        target_identity: Some(target_identity),
                    };
                }
            };
            let mut normalized_args = vec![
                ("namespace".into(), namespace.clone()),
                ("workload".into(), target.clone()),
                ("replicas".into(), format!("{cur_replicas} -> {replicas}")),
            ];
            if let Some(c) = &context {
                normalized_args.insert(0, ("context".into(), c.clone()));
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Scale {} in {} from {cur_replicas} to {replicas}",
                    sanitize(&target),
                    sanitize(&namespace),
                ),
                target_identity: target_identity.clone(),
                normalized_args,
                preconditions: vec![
                    ClaimCheck {
                        label: "Workload exists".into(),
                        passed: true,
                        detail: format!("{target_identity} (current replicas={cur_replicas})"),
                    },
                    ClaimCheck {
                        label: "Not scaling protected system namespace to 0".into(),
                        passed: true,
                        detail: format!("namespace={namespace}, desired={replicas}"),
                    },
                ],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::ScaleK8sWorkload {
                    context,
                    namespace,
                    kind,
                    name,
                    replicas,
                },
            })
        }

        "rollout_restart_k8s" => {
            let context = str_arg("context");
            if let Some(c) = &context
                && !valid_k8s_context(c)
            {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!("invalid kubeconfig context `{}`", sanitize(c)),
                    target_identity: Some(c.clone()),
                };
            }
            let Some(namespace) = str_arg("namespace") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "rollout_restart_k8s requires `namespace`".into(),
                    target_identity: None,
                };
            };
            let Some(name) = str_arg("name") else {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: "rollout_restart_k8s requires `name`".into(),
                    target_identity: Some(namespace),
                };
            };
            let kind = str_arg("kind")
                .unwrap_or_else(|| "deployment".into())
                .to_ascii_lowercase();
            if !matches!(kind.as_str(), "deployment" | "statefulset" | "daemonset") {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "kind must be deployment, statefulset, or daemonset (got `{kind}`)"
                    ),
                    target_identity: Some(format!("{namespace}/{name}")),
                };
            }
            if !valid_k8s_name(&namespace) || !valid_k8s_name(&name) {
                return GateDecision::Deny {
                    tool_name: tool_name.into(),
                    code: "INVALID_ARGUMENTS",
                    reason: format!(
                        "invalid Kubernetes identifier `{}/{}`",
                        sanitize(&namespace),
                        sanitize(&name)
                    ),
                    target_identity: Some(format!("{namespace}/{name}")),
                };
            }
            let target_identity = format!("{namespace}/{kind}/{name}");
            let target = format!("{kind}/{name}");
            let before_generation = match kubectl_run(
                context.as_deref(),
                &["-n", &namespace, "get", &target, "-o", "json"],
                Duration::from_secs(5),
            ) {
                Ok(raw) => serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|v| v.pointer("/metadata/generation").and_then(|x| x.as_u64())),
                Err(err) => {
                    return GateDecision::Deny {
                        tool_name: tool_name.into(),
                        code: "PRECONDITION_FAILED",
                        reason: format!("cannot inspect `{target_identity}`: {err}"),
                        target_identity: Some(target_identity),
                    };
                }
            };
            let gen_label = before_generation.map_or_else(|| "unknown".into(), |g| g.to_string());
            let mut normalized_args = vec![
                ("namespace".into(), namespace.clone()),
                ("workload".into(), target.clone()),
                ("generation".into(), gen_label.clone()),
            ];
            if let Some(c) = &context {
                normalized_args.insert(0, ("context".into(), c.clone()));
            }
            GateDecision::RequireApproval(PendingApproval {
                approval_id: next_approval_id(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.into(),
                summary: format!(
                    "Rollout restart {} in {}",
                    sanitize(&target),
                    sanitize(&namespace),
                ),
                target_identity: target_identity.clone(),
                normalized_args,
                preconditions: vec![ClaimCheck {
                    label: "Workload exists".into(),
                    passed: true,
                    detail: format!("{target_identity} (generation={gen_label})"),
                }],
                created_at: Instant::now(),
                ttl: APPROVAL_TTL,
                action: GatedAction::RolloutRestartK8s {
                    context,
                    namespace,
                    kind,
                    name,
                    before_generation,
                },
            })
        }

        _ => GateDecision::Deny {
            tool_name: tool_name.into(),
            code: "UNKNOWN_TOOL",
            reason: "unhandled tool (fail-closed)".into(),
            target_identity: None,
        },
    }
}
