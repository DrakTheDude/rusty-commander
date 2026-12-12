//! Deterministic Tool Registry + Gate & Claim Engine (Chunk 4).
//!
//! Strictly enforced in Rust outside the LLM:
//! - Every tool is classified as `ReadOnly`, `Gated`, or `Denied` (fail-closed default).
//! - Protected targets (PID 1, self/ancestors, `sshd`/`dbus`/critical units, `/`, `$HOME`,
//!   system dirs) are hard-denied before any approval modal can ever open.
//! - `Gated` tools produce an ephemeral `PendingApproval` carrying a single-use `approval_id`,
//!   normalized target identity, live precondition claims, and a 60s TTL.
//! - Execution re-verifies TTL, single-use token, and target identity, then runs explicit
//!   postcondition verification claims instead of trusting exit codes or model assertions.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::caps::{Caps, output_within};
use crate::provider::sanitize;

pub const MAX_TOOL_ITERATIONS: usize = 6;
pub const APPROVAL_TTL: Duration = Duration::from_secs(60);

const MAX_READ_BYTES: usize = 16_384;
const MAX_READ_LINES: usize = 200;
const MAX_LIST_ENTRIES: usize = 100;
const MAX_WRITE_BYTES: usize = 256 * 1024;

const PROTECTED_UNITS: [&str; 10] = [
    "sshd",
    "ssh",
    "systemd-journald",
    "dbus",
    "systemd-udevd",
    "systemd-logind",
    "init",
    "networkmanager",
    "networking",
    "systemd-networkd",
];

const PROTECTED_DIR_PREFIXES: [&str; 12] = [
    "/etc", "/boot", "/proc", "/sys", "/dev", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/root",
    "/run",
];

const PROTECTED_K8S_NAMESPACES: [&str; 3] = ["kube-system", "kube-public", "kube-node-lease"];

static NEXT_APPROVAL_SEQ: AtomicU64 = AtomicU64::new(1);

/// Snapshot of the active Agent session & local LLM configuration exposed to `get_llm_status`.
#[derive(Clone, Debug, Default)]
pub struct LlmStatusCtx {
    pub url: String,
    pub model: String,
    pub turns: usize,
    pub last_tps: Option<f64>,
    pub avg_tps: Option<f64>,
    pub peak_tps: Option<f64>,
    pub last_prompt_tps: Option<f64>,
    pub last_ttft_ms: Option<u64>,
    pub session_prompt_tokens: usize,
    pub session_completion_tokens: usize,
    pub last_ctx_tokens: usize,
    pub ctx_limit: usize,
    pub tool_readonly: usize,
    pub tool_approved: usize,
    pub tool_denied: usize,
    pub bench_results: Vec<crate::llm::BenchResult>,
}

#[derive(Clone, Debug)]
pub struct WorkspaceCtx {
    pub host: String,
    pub default_dir: PathBuf,
    pub left_summary: String,
    pub right_summary: String,
    pub active_side: usize,
    pub caps: Caps,
    pub llm: LlmStatusCtx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    ReadOnly,
    Gated,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimCheck {
    pub label: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub enum ReadOnlyPlan {
    WorkspaceContext(Box<WorkspaceCtx>),
    ListFiles {
        dir: PathBuf,
        show_hidden: bool,
        limit: usize,
    },
    FindFiles {
        root: PathBuf,
        pattern: String,
        max_results: usize,
    },
    ReadFile {
        path: PathBuf,
        start_line: usize,
        max_lines: usize,
    },
    SystemSummary(Box<WorkspaceCtx>),
    ListProcesses {
        sort_by: String,
        limit: usize,
    },
    ServiceStatus {
        unit: String,
    },
    TailServiceLogs {
        unit: String,
        lines: usize,
    },
    ListContainers {
        all: bool,
    },
    TailContainerLogs {
        container_id: String,
        lines: usize,
    },
    DiskUsage {
        path: PathBuf,
    },
    GpuStatus,
    LlmStatus(Box<WorkspaceCtx>),
    NetworkInterfaces {
        all: bool,
    },
    ListeningPorts,
    K8sWorkloads {
        context: Option<String>,
        namespace: String,
        kind: String,
    },
    TailK8sPodLogs {
        context: Option<String>,
        namespace: String,
        pod: String,
        lines: usize,
        previous: bool,
    },
}

#[derive(Clone, Debug)]
pub enum GatedAction {
    WriteTextFile {
        path: PathBuf,
        content: String,
        overwrite: bool,
        executable: bool,
    },
    EditTextFile {
        path: PathBuf,
        old_text: String,
        new_text: String,
        replace_all: bool,
        diff_preview: String,
    },
    CopyFile {
        source: PathBuf,
        destination: PathBuf,
        overwrite: bool,
    },
    CopyDirectory {
        source: PathBuf,
        destination: PathBuf,
        overwrite: bool,
        expected_files: u64,
        expected_bytes: u64,
    },
    MoveFile {
        source: PathBuf,
        destination: PathBuf,
        overwrite: bool,
    },
    DeletePath {
        path: PathBuf,
        recursive: bool,
        cost: crate::rmtree::Cost,
    },
    Mkdir {
        path: PathBuf,
        parents: bool,
    },
    DiagnosticSnapshot {
        path: PathBuf,
        ctx: Box<WorkspaceCtx>,
    },
    SignalProcess {
        pid: u32,
        start_time: String,
        signal: String,
    },
    RestartService {
        unit: String,
    },
    RestartContainer {
        container_id: String,
    },
    ScaleK8sWorkload {
        context: Option<String>,
        namespace: String,
        kind: String,
        name: String,
        replicas: u32,
    },
    RolloutRestartK8s {
        context: Option<String>,
        namespace: String,
        kind: String,
        name: String,
        before_generation: Option<u64>,
    },
}

#[derive(Clone, Debug)]
pub struct PendingApproval {
    pub approval_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub summary: String,
    pub target_identity: String,
    pub normalized_args: Vec<(String, String)>,
    pub preconditions: Vec<ClaimCheck>,
    pub created_at: Instant,
    pub ttl: Duration,
    pub action: GatedAction,
}

impl PendingApproval {
    pub fn remaining(&self) -> Duration {
        self.ttl.saturating_sub(self.created_at.elapsed())
    }

    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= self.ttl
    }

    /// Start a fresh approval TTL window when the operator explicitly opens the gate modal.
    pub fn reset_ttl(&mut self) {
        self.created_at = Instant::now();
    }

    /// Multi-line preview of the file content or unified diff (bounded to `max_lines`), if applicable.
    pub fn content_preview(&self, max_lines: usize) -> Option<String> {
        match &self.action {
            GatedAction::WriteTextFile { content, .. } => {
                Some(format_content_preview(content, max_lines))
            }
            GatedAction::EditTextFile { diff_preview, .. } => {
                Some(format_content_preview(diff_preview, max_lines))
            }
            _ => None,
        }
    }

    /// Syntax-highlighting hint for `content_preview` (`"diff"` for edits, file path for writes).
    pub fn preview_hint(&self) -> Option<&str> {
        match &self.action {
            GatedAction::WriteTextFile { .. } => Some(self.target_identity.as_str()),
            GatedAction::EditTextFile { .. } => Some("diff"),
            _ => None,
        }
    }
}

/// Build a compact unified diff snippet showing a surgical `old_text` -> `new_text` edit.
pub fn format_unified_diff(
    path: &Path,
    current: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> String {
    let fname = path
        .file_name()
        .map(|n| sanitize(&n.to_string_lossy()))
        .unwrap_or_else(|| sanitize(&path.display().to_string()));
    let matches = current.matches(old_text).count();
    let Some(pos) = current.find(old_text) else {
        return format!("--- a/{fname}\n+++ b/{fname}\n(no match)");
    };
    let prefix = &current[..pos];
    let start_line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;

    // Grab one context line before and after the first match, when present.
    let before_ctx: Option<&str> = prefix
        .rfind('\n')
        .map(|nl| &prefix[..nl])
        .and_then(|prev| prev.rsplit('\n').next())
        .filter(|l| !l.is_empty());
    let after_start = (pos + old_text.len()).min(current.len());
    let after_slice = if current.is_char_boundary(after_start) {
        &current[after_start..]
    } else {
        ""
    };
    let after_ctx: Option<&str> = after_slice
        .find('\n')
        .and_then(|nl| after_slice[nl + 1..].split('\n').next())
        .filter(|l| !l.is_empty());

    let old_lines: Vec<&str> = old_text.split('\n').collect();
    let new_lines: Vec<&str> = new_text.split('\n').collect();
    let extra = if replace_all && matches > 1 {
        format!(" ({matches} occurrences)")
    } else {
        String::new()
    };

    let mut out = vec![
        format!("--- a/{fname}"),
        format!("+++ b/{fname}"),
        format!(
            "@@ -{start_line},{} +{start_line},{} @@{extra}",
            old_lines.len(),
            new_lines.len()
        ),
    ];
    if let Some(b) = before_ctx {
        out.push(format!(" {}", sanitize(b)));
    }
    for l in &old_lines {
        out.push(format!("-{}", sanitize(l)));
    }
    for l in &new_lines {
        out.push(format!("+{}", sanitize(l)));
    }
    if let Some(a) = after_ctx {
        out.push(format!(" {}", sanitize(a)));
    }
    out.join("\n")
}

/// Format a bounded multi-line preview of text file content for chat and approval review.
pub fn format_content_preview(content: &str, max_lines: usize) -> String {
    let max_lines = max_lines.max(1);
    let all_lines: Vec<&str> = content.lines().collect();
    if all_lines.is_empty() {
        return "(empty file)".into();
    }
    let mut out: Vec<String> = all_lines
        .iter()
        .take(max_lines)
        .map(|l| sanitize(l))
        .collect();
    if all_lines.len() > max_lines {
        let more = all_lines.len() - max_lines;
        out.push(format!(
            "… (+{more} more line{})",
            if more == 1 { "" } else { "s" }
        ));
    }
    out.join("\n")
}

#[derive(Clone, Debug)]
pub enum GateDecision {
    AllowReadOnly {
        tool_name: String,
        target_identity: String,
        plan: ReadOnlyPlan,
    },
    RequireApproval(PendingApproval),
    Deny {
        tool_name: String,
        code: &'static str,
        reason: String,
        target_identity: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct ToolExecution {
    pub ok: bool,
    pub mutated: bool,
    pub summary: String,
    pub result_json: String,
    pub postconditions: Vec<ClaimCheck>,
}

/// Cached MCP-shaped JSON tool schemas exposed to the local LLM.
pub fn tool_schemas() -> Vec<Value> {
    tool_schemas_ref().to_vec()
}

/// Borrow the cached tool schemas without reallocating.
pub fn tool_schemas_ref() -> &'static [Value] {
    static SCHEMAS: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();
    SCHEMAS.get_or_init(build_tool_schemas)
}

/// Cached serialized byte size of all tool schemas (for fast token estimation).
pub fn tool_schemas_json_bytes() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| tool_schemas_ref().iter().map(|v| v.to_string().len()).sum())
}

fn build_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "get_workspace_context",
                "description": "Inspect what is currently open in both rusty-commander panels (paths, active panel, host). Read-only.",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "List files and folders in a directory (defaults to the other Files panel's current folder if path is omitted or relative). Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Directory path (absolute or relative to the active Files panel)." },
                        "show_hidden": { "type": "boolean", "description": "Include dot-files (default false)." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "find_files",
                "description": "Recursively search for files and folders by name substring or glob pattern (* and ?, case-insensitive) without following symlinks or crossing filesystems. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Filename substring or glob pattern, e.g. '*.log', 'docker*', or 'config'." },
                        "path": { "type": "string", "description": "Starting directory (defaults to the active Files panel folder)." },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum matches to return (default 50)." }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a UTF-8 text file (up to 200 lines / 16 KiB per call). Relative paths resolve inside the active Files panel folder. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path to read." },
                        "start_line": { "type": "integer", "minimum": 1, "description": "1-based starting line (default 1)." },
                        "max_lines": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum lines to return (default 120)." }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_system_summary",
                "description": "Return host uptime, CPU load averages, RAM/swap usage, and sudo/systemd/docker availability. Read-only.",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_processes",
                "description": "List running Linux processes with pid, start_time, name, rss_mb, and protected flag. Always call this before signal_process to get the verified pid and start_time. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sort_by": { "type": "string", "enum": ["mem", "pid", "name"] },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_service_status",
                "description": "Inspect a systemd unit's active state, substate, main PID, and description. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "unit": { "type": "string", "description": "Systemd unit name, e.g. nginx.service." }
                    },
                    "required": ["unit"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "tail_service_logs",
                "description": "Fetch the most recent journald log lines for a systemd unit (up to 100 lines). Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "unit": { "type": "string" },
                        "lines": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "required": ["unit"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_containers",
                "description": "List Docker containers with id, name, image, and status. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "all": { "type": "boolean", "description": "Include stopped containers (default false)." }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "tail_container_logs",
                "description": "Fetch the most recent log lines for a Docker container (up to 100 lines). Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "container_id": { "type": "string", "description": "Container ID or name." },
                        "lines": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Number of recent log lines (default 40)." }
                    },
                    "required": ["container_id"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_disk_usage",
                "description": "Report filesystem capacity, used space, and free space for a path (defaults to `/`). Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Mount or directory path, e.g. / or /home." }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_gpu_status",
                "description": "Query GPU utilization %, VRAM/GTT used/total MiB, temperature, clock, and power draw (NVIDIA via nvidia-smi and AMD via amdgpu sysfs). Read-only.",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_llm_status",
                "description": "Inspect the active local LLM endpoint, current model, available models on the server, models currently loaded in VRAM, session tok/s, TTFT, token/context usage, tool counts, and any saved F7 Bench leaderboard results across sessions. Read-only.",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_network_interfaces",
                "description": "Inspect live Linux network interfaces (IPv4/IPv6 CIDR, MAC, link state, MTU, speed, default gateway, RX/TX byte counters) and DNS resolvers. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "all": { "type": "boolean", "description": "Include virtual/down interfaces like veth/br-* (default false)." }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_listening_ports",
                "description": "List local TCP/UDP listening sockets with bind address, port, owning process/PID, and established peer count. Read-only.",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_k8s_workloads",
                "description": "List Kubernetes namespaces, Deployments, StatefulSets, DaemonSets, or Pods via kubectl. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "context": { "type": "string", "description": "Optional kubeconfig context name (defaults to current context)." },
                        "namespace": { "type": "string", "description": "Kubernetes namespace (default: 'default'). Ignored when kind='namespaces'." },
                        "kind": { "type": "string", "enum": ["all", "deployments", "statefulsets", "daemonsets", "pods", "namespaces"], "description": "Resource type to list (default: 'all' workloads)." }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "tail_k8s_pod_logs",
                "description": "Fetch the most recent log lines from a Kubernetes pod (up to 100 lines). Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "context": { "type": "string", "description": "Optional kubeconfig context name." },
                        "namespace": { "type": "string", "description": "Pod namespace." },
                        "pod": { "type": "string", "description": "Pod name." },
                        "lines": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Number of recent log lines (default 40)." },
                        "previous": { "type": "boolean", "description": "Fetch logs from the previous terminated container instance (default false)." }
                    },
                    "required": ["namespace", "pod"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_text_file",
                "description": "Propose creating or writing a UTF-8 text file or script. Gated: requires explicit human approval in the TUI before writing. System directories are forbidden.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Target file path (relative paths resolve inside the active Files panel folder)." },
                        "content": { "type": "string", "description": "Text contents to write." },
                        "overwrite": { "type": "boolean", "description": "Must be true to overwrite an existing file (default false)." },
                        "executable": { "type": "boolean", "description": "Set executable mode (0755) for scripts so the user can run them directly (default false)." }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "edit_text_file",
                "description": "Propose a surgical search-and-replace edit inside an existing UTF-8 text file with a unified diff preview. Prefer this over write_text_file when modifying existing files. Gated: requires explicit human approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Existing text file path (relative paths resolve inside the active Files panel folder)." },
                        "old_text": { "type": "string", "description": "Exact existing text to replace (must match uniquely unless replace_all=true)." },
                        "new_text": { "type": "string", "description": "Replacement text." },
                        "replace_all": { "type": "boolean", "description": "Replace every occurrence of old_text instead of requiring a single unique match (default false)." }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "copy_file",
                "description": "Propose copying a regular file to a new destination (use copy_directory for folders). Gated: requires explicit human approval in the TUI. Protected roots and system directories are forbidden.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "source": { "type": "string", "description": "Existing file path to copy." },
                        "destination": { "type": "string", "description": "Destination file or folder path." },
                        "overwrite": { "type": "boolean", "description": "Allow replacing an existing destination file (default false)." }
                    },
                    "required": ["source", "destination"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "copy_directory",
                "description": "Propose recursively copying a directory tree to a destination without following symlinks. Gated: requires explicit human approval in the TUI. Protected roots and system directories are forbidden.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "source": { "type": "string", "description": "Existing source directory path to copy." },
                        "destination": { "type": "string", "description": "Destination folder path (if an existing directory is given with overwrite=false, copies inside it)." },
                        "overwrite": { "type": "boolean", "description": "Allow merging/overwriting into an existing destination folder (default false)." }
                    },
                    "required": ["source", "destination"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "move_file",
                "description": "Propose moving or renaming a file or folder (supports cross-filesystem moves such as between /home and /mnt/*). Gated: requires explicit human approval in the TUI. Protected roots, mount points, and system directories are forbidden.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "source": { "type": "string", "description": "Existing file or folder path to move." },
                        "destination": { "type": "string", "description": "Destination file or folder path." },
                        "overwrite": { "type": "boolean", "description": "Allow replacing an existing destination file (default false)." }
                    },
                    "required": ["source", "destination"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "delete_path",
                "description": "Propose deleting a file, symlink, or directory (set recursive=true for folders). Measures item count and byte size before asking for approval, never follows symlinks, never crosses filesystems, and hard-denies /, $HOME, system directories, top-level folders, and mount points. Gated: requires explicit human approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Target file, symlink, or directory path to delete." },
                        "recursive": { "type": "boolean", "description": "Must be true to delete a directory and its contents (default false)." }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "mkdir",
                "description": "Propose creating a new directory (creates missing parent folders by default). Gated: requires explicit human approval in the TUI. System directories are forbidden.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Directory path to create (relative paths resolve inside the active Files panel folder)." },
                        "parents": { "type": "boolean", "description": "Create missing parent directories automatically like mkdir -p (default true)." }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "diagnostic_snapshot",
                "description": "Propose writing a text diagnostic snapshot (host, RAM, disk, GPU, Docker containers, top processes) to a file in the active folder. Gated: requires human approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Optional output file path (defaults to diag-<timestamp>.txt in the active Files folder)." }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "signal_process",
                "description": "Propose sending SIGTERM, SIGHUP, or SIGKILL to a process. Gated: requires human approval plus exact pid and start_time from list_processes. PID 1, ancestors, and kernel threads are hard-denied.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pid": { "type": "integer", "minimum": 2 },
                        "start_time": { "type": "string", "description": "Exact start_time returned by list_processes." },
                        "signal": { "type": "string", "enum": ["SIGTERM", "SIGHUP", "SIGKILL"] }
                    },
                    "required": ["pid", "start_time", "signal"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "restart_service",
                "description": "Propose restarting a systemd unit. Gated: requires human approval. Protected critical units (sshd, dbus, systemd-journald, etc.) are hard-denied.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "unit": { "type": "string" }
                    },
                    "required": ["unit"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "restart_container",
                "description": "Propose restarting a Docker container by id or name. Gated: requires human approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "container_id": { "type": "string" }
                    },
                    "required": ["container_id"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "scale_k8s_workload",
                "description": "Propose scaling a Kubernetes Deployment or StatefulSet to a new replica count (0..100) and verifying spec.replicas afterwards. Gated: requires human approval. Scaling system namespaces (kube-system/kube-public/kube-node-lease) to 0 is hard-denied.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "context": { "type": "string", "description": "Optional kubeconfig context name." },
                        "namespace": { "type": "string", "description": "Kubernetes namespace." },
                        "kind": { "type": "string", "enum": ["deployment", "statefulset"], "description": "Workload kind (default: 'deployment')." },
                        "name": { "type": "string", "description": "Workload name." },
                        "replicas": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Desired replica count." }
                    },
                    "required": ["namespace", "name", "replicas"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rollout_restart_k8s",
                "description": "Propose triggering a rolling restart (`kubectl rollout restart`) on a Kubernetes Deployment, StatefulSet, or DaemonSet and verifying metadata.generation advances. Gated: requires human approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "context": { "type": "string", "description": "Optional kubeconfig context name." },
                        "namespace": { "type": "string", "description": "Kubernetes namespace." },
                        "kind": { "type": "string", "enum": ["deployment", "statefulset", "daemonset"], "description": "Workload kind (default: 'deployment')." },
                        "name": { "type": "string", "description": "Workload name." }
                    },
                    "required": ["namespace", "name"]
                }
            }
        }),
    ]
}

pub fn tier_of(name: &str) -> Tier {
    match name {
        "get_workspace_context"
        | "list_files"
        | "find_files"
        | "read_file"
        | "get_system_summary"
        | "list_processes"
        | "get_service_status"
        | "tail_service_logs"
        | "list_containers"
        | "tail_container_logs"
        | "get_disk_usage"
        | "get_gpu_status"
        | "get_llm_status"
        | "get_network_interfaces"
        | "list_listening_ports"
        | "list_k8s_workloads"
        | "tail_k8s_pod_logs" => Tier::ReadOnly,
        "write_text_file"
        | "edit_text_file"
        | "copy_file"
        | "copy_directory"
        | "move_file"
        | "delete_path"
        | "mkdir"
        | "diagnostic_snapshot"
        | "signal_process"
        | "restart_service"
        | "restart_container"
        | "scale_k8s_workload"
        | "rollout_restart_k8s" => Tier::Gated,
        _ => Tier::Denied,
    }
}

fn next_approval_id() -> String {
    let seq = NEXT_APPROVAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = chrono::Utc::now().timestamp_millis();
    format!("gate-{seq}-{ts:x}")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Normalize a path lexically (resolving `.` and `..`) against `base` without requiring existence.
pub fn resolve_path(raw: &str, base: &Path) -> PathBuf {
    let expanded = if raw == "~" {
        home_dir().unwrap_or_else(|| PathBuf::from("/"))
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home_dir().unwrap_or_else(|| PathBuf::from("/")).join(rest)
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() { p } else { base.join(p) }
    };
    normalize_lexical(&expanded)
}

pub fn normalize_lexical_pub(path: &Path) -> PathBuf {
    normalize_lexical(path)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// Canonicalize the deepest existing ancestor (or the path itself) and re-attach remaining
/// non-existent tail components so symlinked ancestors (e.g. `work/etc_link -> /etc`) are caught.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let norm = normalize_lexical(path);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = norm.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut resolved = canon;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return normalize_lexical(&resolved);
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) if parent != cur => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return norm,
        }
    }
}

/// Check if a single normalized path sits on the protected deny list.
fn check_single_protected_path(norm: &Path) -> Option<String> {
    if norm == Path::new("/") {
        return Some("root filesystem `/` is protected".into());
    }
    if let Some(h) = home_dir() {
        let nh = normalize_lexical(&h);
        if norm == nh || fs::canonicalize(&h).ok().is_some_and(|ch| norm == ch) {
            return Some(format!("home directory `{}` is protected", norm.display()));
        }
    }
    for prefix in PROTECTED_DIR_PREFIXES {
        let pp = Path::new(prefix);
        if norm == pp || norm.starts_with(pp) {
            return Some(format!(
                "system path `{}` is on the protected-target deny list",
                norm.display()
            ));
        }
    }
    None
}

fn protected_path_reason(path: &Path) -> Option<String> {
    let norm = normalize_lexical(path);
    if let Some(why) = check_single_protected_path(&norm) {
        return Some(why);
    }
    let real = canonicalize_existing_prefix(&norm);
    if real != norm
        && let Some(why) = check_single_protected_path(&real)
    {
        return Some(format!(
            "{why} (resolved via symlink from `{}`)",
            norm.display()
        ));
    }
    // Also inspect a dangling final symlink's target so writing/copying through it cannot hit `/etc`.
    if let Ok(meta) = fs::symlink_metadata(&norm)
        && meta.file_type().is_symlink()
        && let Ok(target) = fs::read_link(&norm)
    {
        let resolved_target = if target.is_absolute() {
            normalize_lexical(&target)
        } else {
            normalize_lexical(&norm.parent().unwrap_or(Path::new("/")).join(target))
        };
        let real_target = canonicalize_existing_prefix(&resolved_target);
        if let Some(why) = check_single_protected_path(&resolved_target)
            .or_else(|| check_single_protected_path(&real_target))
        {
            return Some(format!("{why} (symlink target of `{}`)", norm.display()));
        }
    }
    None
}

fn is_not_found(res: &std::io::Result<fs::Metadata>) -> bool {
    matches!(res, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    if normalize_lexical(a) == normalize_lexical(b) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b))
            && ma.dev() == mb.dev()
            && ma.ino() == mb.ino()
        {
            return true;
        }
    }
    false
}

/// Read up to `max_bytes` from a regular file (never hangs on FIFOs or OOMs on huge files).
fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<(Vec<u8>, bool), String> {
    use std::io::Read;
    let file =
        fs::File::open(path).map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat `{}`: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes + 1).min(65_536));
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Ok((buf, truncated))
}

/// Write bytes safely: refuses symlinks, uses atomic `create_new` when `!overwrite`.
fn write_file_safely(path: &Path, bytes: &[u8], overwrite: bool) -> std::io::Result<()> {
    use std::io::Write;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::other("refusing to write through a symlink"));
        }
        if meta.is_dir() {
            return Err(std::io::Error::other("target is a directory"));
        }
        if !overwrite {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "target already exists",
            ));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true);
    if overwrite {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(path)?;
    f.write_all(bytes)
}

const MAX_COPY_TREE_ITEMS: u64 = 50_000;

/// Measure a directory tree without following symlinks or crossing mount boundaries.
/// Returns `(files_and_links, dirs, bytes)`. Rejects special files (FIFOs/sockets/devices).
fn measure_copy_tree(root: &Path) -> Result<(u64, u64, u64), String> {
    use std::os::unix::fs::MetadataExt;

    let root_meta = fs::symlink_metadata(root)
        .map_err(|e| format!("cannot inspect `{}`: {e}", root.display()))?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(format!("`{}` is not a regular directory", root.display()));
    }
    let dev = root_meta.dev();
    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        dirs += 1;
        if files + dirs > MAX_COPY_TREE_ITEMS {
            return Err(format!(
                "source directory exceeds safety cap of {MAX_COPY_TREE_ITEMS} items"
            ));
        }
        let rd = fs::read_dir(&dir).map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("read entry in `{}`: {e}", dir.display()))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat `{}`: {e}", path.display()))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                files += 1;
            } else if ft.is_dir() {
                if meta.dev() != dev {
                    return Err(format!(
                        "`{}` crosses into another mounted filesystem",
                        path.display()
                    ));
                }
                stack.push(path);
            } else if ft.is_file() {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            } else {
                return Err(format!(
                    "`{}` is a special file (FIFO/socket/device); refusing recursive copy",
                    path.display()
                ));
            }
        }
    }
    Ok((files, dirs, bytes))
}

/// Recursively copy `src` into `dst` without following symlinks, crossing mounts, or copying FIFOs.
/// Returns `(files_and_links_copied, bytes_copied)`.
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let root_meta = fs::symlink_metadata(src)?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(std::io::Error::other("source is not a regular directory"));
    }
    if let Ok(dm) = fs::symlink_metadata(dst)
        && dm.file_type().is_symlink()
    {
        return Err(std::io::Error::other(
            "refusing to copy into a destination symlink",
        ));
    }
    let dev = root_meta.dev();
    fs::create_dir_all(dst)?;
    let mut files = 0u64;
    let mut dirs = 1u64;
    let mut bytes = 0u64;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((cur_src, cur_dst)) = stack.pop() {
        for entry in fs::read_dir(&cur_src)? {
            let entry = entry?;
            let from = entry.path();
            let to = cur_dst.join(entry.file_name());
            let meta = fs::symlink_metadata(&from)?;
            let ft = meta.file_type();
            if files + dirs >= MAX_COPY_TREE_ITEMS {
                return Err(std::io::Error::other(format!(
                    "copy exceeded safety cap of {MAX_COPY_TREE_ITEMS} items"
                )));
            }
            if ft.is_symlink() {
                let target = fs::read_link(&from)?;
                if fs::symlink_metadata(&to).is_ok() {
                    let _ = fs::remove_file(&to);
                }
                std::os::unix::fs::symlink(target, &to)?;
                files += 1;
            } else if ft.is_dir() {
                if meta.dev() != dev {
                    return Err(std::io::Error::other(format!(
                        "`{}` crosses into another mounted filesystem",
                        from.display()
                    )));
                }
                if let Ok(tm) = fs::symlink_metadata(&to)
                    && tm.file_type().is_symlink()
                {
                    return Err(std::io::Error::other(format!(
                        "refusing to traverse destination symlink `{}`",
                        to.display()
                    )));
                }
                fs::create_dir_all(&to)?;
                dirs += 1;
                stack.push((from, to));
            } else if ft.is_file() {
                if let Ok(tm) = fs::symlink_metadata(&to)
                    && tm.file_type().is_symlink()
                {
                    fs::remove_file(&to)?;
                }
                let copied = fs::copy(&from, &to)?;
                files += 1;
                bytes = bytes.saturating_add(copied);
            } else {
                return Err(std::io::Error::other(format!(
                    "refusing to copy special file `{}`",
                    from.display()
                )));
            }
        }
    }
    Ok((files, bytes))
}

fn is_protected_unit(unit: &str) -> bool {
    let lower = unit.trim().to_ascii_lowercase();
    let without_type = [
        ".service", ".socket", ".target", ".timer", ".path", ".mount", ".scope", ".slice",
    ]
    .iter()
    .find_map(|ext| lower.strip_suffix(ext))
    .unwrap_or(lower.as_str());
    let base = without_type
        .split_once('@')
        .map_or(without_type, |(prefix, _)| prefix);
    PROTECTED_UNITS.contains(&base)
}

fn valid_unit_name(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 128
        && !unit.starts_with('-')
        && unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
}

fn valid_container_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_k8s_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn valid_k8s_context(ctx: &str) -> bool {
    !ctx.is_empty()
        && ctx.len() <= 253
        && !ctx.starts_with('-')
        && !ctx.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn is_protected_k8s_namespace(ns: &str) -> bool {
    let lower = ns.trim().to_ascii_lowercase();
    PROTECTED_K8S_NAMESPACES.iter().any(|p| *p == lower)
}

fn kubectl_run(context: Option<&str>, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = Command::new("kubectl");
    if let Some(c) = context {
        cmd.args(["--context", c]);
    }
    cmd.args(args);
    match output_within(&mut cmd, timeout) {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            Err(if !err.is_empty() {
                err
            } else if !out.is_empty() {
                out
            } else {
                format!("kubectl exited with {}", o.status)
            })
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Evaluate a proposed tool call deterministically outside the LLM.
pub fn evaluate(
    tool_call_id: &str,
    tool_name: &str,
    raw_args: &str,
    ctx: &WorkspaceCtx,
) -> GateDecision {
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
            GateDecision::AllowReadOnly {
                tool_name: tool_name.into(),
                target_identity: format!("docker:all={all}"),
                plan: ReadOnlyPlan::ListContainers { all },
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
                "all" | "deployments" | "statefulsets" | "daemonsets" | "pods" | "namespaces"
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
            let overwrite = bool_arg("overwrite", false);
            let src_sym = fs::symlink_metadata(&source).ok();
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
            let mut normalized_args = vec![
                ("path".into(), path.display().to_string()),
                ("kind".into(), kind.into()),
                ("scope".into(), scope.clone()),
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
                    "Delete {} {} ({scope})",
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
                    cost,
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

/// Execute an approved read-only plan (safe to run on a background thread).
pub fn execute_read_only(plan: ReadOnlyPlan) -> ToolExecution {
    match plan {
        ReadOnlyPlan::WorkspaceContext(ctx) => {
            let v = json!({
                "status": "ok",
                "host": ctx.host,
                "default_dir": ctx.default_dir.display().to_string(),
                "left_panel": ctx.left_summary,
                "right_panel": ctx.right_summary,
                "active_side": if ctx.active_side == 0 { "left" } else { "right" },
            });
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "workspace @ {}",
                    sanitize(&ctx.default_dir.display().to_string())
                ),
                result_json: v.to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::ListFiles {
            dir,
            show_hidden,
            limit,
        } => {
            let rd = match fs::read_dir(&dir) {
                Ok(r) => r,
                Err(e) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("list_files failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    };
                }
            };
            let mut rows = Vec::new();
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !show_hidden && name.starts_with('.') {
                    continue;
                }
                let meta = fs::symlink_metadata(entry.path()).ok();
                let is_link = meta.as_ref().is_some_and(|m| m.file_type().is_symlink());
                let is_dir = !is_link && meta.as_ref().is_some_and(|m| m.is_dir());
                let size = if is_dir || is_link {
                    0
                } else {
                    meta.as_ref().map_or(0, |m| m.len())
                };
                let kind = if is_link {
                    "link"
                } else if is_dir {
                    "dir"
                } else {
                    "file"
                };
                rows.push((is_dir, name, kind, size));
            }
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let total = rows.len();
            let truncated = total > limit;
            let entries: Vec<Value> = rows
                .into_iter()
                .take(limit)
                .map(|(_, name, kind, size)| {
                    json!({
                        "name": name,
                        "kind": kind,
                        "bytes": size,
                    })
                })
                .collect();
            let v = json!({
                "status": "ok",
                "dir": dir.display().to_string(),
                "total": total,
                "truncated": truncated,
                "entries": entries,
            });
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!("{} ({} items)", sanitize(&dir.display().to_string()), total),
                result_json: v.to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::FindFiles {
            root,
            pattern,
            max_results,
        } => {
            use std::os::unix::fs::MetadataExt;
            const MAX_SCAN_ENTRIES: usize = 25_000;
            const MAX_SCAN_TIME: Duration = Duration::from_secs(3);

            let root_meta = match fs::metadata(&root) {
                Ok(m) if m.is_dir() => m,
                Ok(_) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!(
                            "`{}` is not a directory",
                            sanitize(&root.display().to_string())
                        ),
                        result_json: json!({
                            "status": "error",
                            "path": root.display().to_string(),
                            "error": "root path is not a directory"
                        })
                        .to_string(),
                        postconditions: vec![],
                    };
                }
                Err(e) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("find_files failed: {e}"),
                        result_json: json!({
                            "status": "error",
                            "path": root.display().to_string(),
                            "error": e.to_string()
                        })
                        .to_string(),
                        postconditions: vec![],
                    };
                }
            };
            let dev = root_meta.dev();
            let started = Instant::now();
            let mut stack = vec![root.clone()];
            let mut matches: Vec<Value> = Vec::new();
            let mut scanned = 0usize;
            let mut truncated = false;

            'walk: while let Some(dir) = stack.pop() {
                if started.elapsed() >= MAX_SCAN_TIME || scanned >= MAX_SCAN_ENTRIES {
                    truncated = true;
                    break;
                }
                let Ok(rd) = fs::read_dir(&dir) else {
                    continue;
                };
                let remaining_budget = MAX_SCAN_ENTRIES.saturating_sub(scanned);
                let mut entries = Vec::new();
                for ent in rd.flatten() {
                    if entries.len() > remaining_budget || started.elapsed() >= MAX_SCAN_TIME {
                        truncated = true;
                        break;
                    }
                    entries.push(ent);
                }
                entries.sort_by_key(|e| e.file_name());
                let mut subdirs = Vec::new();
                for entry in entries {
                    scanned += 1;
                    if scanned > MAX_SCAN_ENTRIES || started.elapsed() >= MAX_SCAN_TIME {
                        truncated = true;
                        break 'walk;
                    }
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    let is_link = meta.file_type().is_symlink();
                    let is_dir = !is_link && meta.is_dir();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if crate::provider::find::name_matches(&pattern, &name) {
                        if matches.len() >= max_results {
                            truncated = true;
                            break 'walk;
                        }
                        let rel = path
                            .strip_prefix(&root)
                            .unwrap_or(&path)
                            .display()
                            .to_string();
                        matches.push(json!({
                            "path": path.display().to_string(),
                            "rel": rel,
                            "kind": if is_link { "link" } else if is_dir { "dir" } else { "file" },
                            "bytes": if is_dir || is_link { 0 } else { meta.len() },
                        }));
                    }
                    if is_dir && meta.dev() == dev {
                        subdirs.push(path);
                    }
                }
                for sub in subdirs.into_iter().rev() {
                    stack.push(sub);
                }
            }
            let count = matches.len();
            let v = json!({
                "status": "ok",
                "root": root.display().to_string(),
                "pattern": pattern,
                "count": count,
                "scanned": scanned,
                "truncated": truncated,
                "matches": matches,
            });
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "find `{}` in {} ({count} match{}{})",
                    sanitize(&pattern),
                    sanitize(&root.display().to_string()),
                    if count == 1 { "" } else { "es" },
                    if truncated { ", truncated" } else { "" }
                ),
                result_json: v.to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::ReadFile {
            path,
            start_line,
            max_lines,
        } => {
            // Bounded read (2 MiB max) so huge files, FIFOs, or /proc/kcore can never OOM or hang.
            const MAX_READ_FILE_SCAN: usize = 2 * 1024 * 1024;
            let (bytes, file_truncated) = match read_bounded_file(&path, MAX_READ_FILE_SCAN) {
                Ok(b) => b,
                Err(why) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("read_file failed: {}", sanitize(&why)),
                        result_json: json!({"status": "error", "path": path.display().to_string(), "error": why}).to_string(),
                        postconditions: vec![],
                    };
                }
            };
            let probe_len = bytes.len().min(4096);
            if bytes[..probe_len].contains(&0) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "binary file refused".into(),
                    result_json: json!({"status": "error", "path": path.display().to_string(), "error": "file appears to be binary"}).to_string(),
                    postconditions: vec![],
                };
            }
            let text = String::from_utf8_lossy(&bytes);
            let all_lines: Vec<&str> = text.lines().collect();
            let total_lines = all_lines.len();
            let start_idx = start_line.saturating_sub(1).min(total_lines);
            let mut out = String::new();
            let mut shown = 0usize;
            let mut line_clipped = false;
            for line in all_lines.iter().skip(start_idx).take(max_lines) {
                if out.len() + line.len() + 1 > MAX_READ_BYTES {
                    if shown == 0 {
                        // Single line longer than MAX_READ_BYTES (e.g. minified JSON): return prefix.
                        let mut end = MAX_READ_BYTES.min(line.len());
                        while end > 0 && !line.is_char_boundary(end) {
                            end -= 1;
                        }
                        out.push_str(&line[..end]);
                        shown = 1;
                        line_clipped = true;
                    }
                    break;
                }
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(line);
                shown += 1;
            }
            let truncated = file_truncated || line_clipped || start_idx + shown < total_lines;
            let v = json!({
                "status": "ok",
                "path": path.display().to_string(),
                "start_line": start_line,
                "lines_returned": shown,
                "total_lines": total_lines,
                "truncated": truncated,
                "content": out,
            });
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "{} ({shown}/{total_lines} lines)",
                    sanitize(&path.file_name().map_or_else(
                        || path.display().to_string(),
                        |n| n.to_string_lossy().into_owned()
                    ))
                ),
                result_json: v.to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::SystemSummary(ctx) => {
            let loadavg = fs::read_to_string("/proc/loadavg")
                .unwrap_or_default()
                .split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ");
            let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
            let kb = |key: &str| -> u64 {
                meminfo
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix(key)
                            .and_then(|rest| rest.split_whitespace().next())
                            .and_then(|n| n.parse::<u64>().ok())
                    })
                    .unwrap_or(0)
            };
            let mem_total_mb = kb("MemTotal:") / 1024;
            let mem_avail_mb = kb("MemAvailable:") / 1024;
            let swap_total_mb = kb("SwapTotal:") / 1024;
            let swap_free_mb = kb("SwapFree:") / 1024;
            let uptime_s = crate::ticker::uptime().map(|d| d.as_secs());
            let v = json!({
                "status": "ok",
                "host": ctx.host,
                "uptime_s": uptime_s,
                "loadavg": loadavg,
                "mem_used_mb": mem_total_mb.saturating_sub(mem_avail_mb),
                "mem_total_mb": mem_total_mb,
                "swap_used_mb": swap_total_mb.saturating_sub(swap_free_mb),
                "swap_total_mb": swap_total_mb,
                "capabilities": {
                    "sudo": ctx.caps.sudo.why(),
                    "systemd": ctx.caps.systemd.why(),
                    "docker": ctx.caps.docker.why(),
                }
            });
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "load {loadavg} · RAM {}/{mem_total_mb} MiB",
                    mem_total_mb.saturating_sub(mem_avail_mb)
                ),
                result_json: v.to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::ListProcesses { sort_by, limit } => {
            let mut procs = list_proc_entries();
            match sort_by.as_str() {
                "pid" => procs.sort_by_key(|p| p.pid),
                "name" => procs.sort_by(|a, b| a.name.cmp(&b.name)),
                _ => procs.sort_by(|a, b| b.rss_mb.cmp(&a.rss_mb).then_with(|| a.pid.cmp(&b.pid))),
            }
            let total = procs.len();
            let rows: Vec<Value> = procs
                .into_iter()
                .take(limit)
                .map(|p| {
                    json!({
                        "pid": p.pid,
                        "start_time": p.start_time,
                        "name": p.name,
                        "rss_mb": p.rss_mb,
                        "protected": protected_pid_reason(p.pid).is_some(),
                    })
                })
                .collect();
            let v = json!({
                "status": "ok",
                "total": total,
                "sort_by": sort_by,
                "processes": rows,
            });
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!("{} processes (top {})", total, limit.min(total)),
                result_json: v.to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::ServiceStatus { unit } => {
            let out = output_within(
                Command::new("systemctl").args([
                    "show",
                    &unit,
                    "--property=Id,LoadState,ActiveState,SubState,MainPID,Description",
                    "--no-pager",
                ]),
                Duration::from_secs(5),
            );
            match out {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout).to_string();
                    let mut map = serde_json::Map::new();
                    for line in stdout.lines() {
                        if let Some((k, val)) = line.split_once('=') {
                            map.insert(k.to_string(), Value::String(val.to_string()));
                        }
                    }
                    let active = map
                        .get("ActiveState")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let v = json!({
                        "status": if o.status.success() { "ok" } else { "error" },
                        "unit": unit,
                        "protected": is_protected_unit(&unit),
                        "properties": map,
                        "stderr": String::from_utf8_lossy(&o.stderr).trim(),
                    });
                    ToolExecution {
                        ok: o.status.success(),
                        mutated: false,
                        summary: format!("{} ({active})", sanitize(&unit)),
                        result_json: v.to_string(),
                        postconditions: vec![],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("systemctl failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                },
            }
        }
        ReadOnlyPlan::TailServiceLogs { unit, lines } => {
            let n = lines.to_string();
            let out = output_within(
                Command::new("journalctl").args(["-u", &unit, "-n", &n, "--no-pager"]),
                Duration::from_secs(5),
            );
            match out {
                Ok(o) => {
                    let text = String::from_utf8_lossy(&o.stdout);
                    let clipped: String = text.chars().take(MAX_READ_BYTES).collect();
                    let count = clipped.lines().count();
                    let v = json!({
                        "status": if o.status.success() { "ok" } else { "error" },
                        "unit": unit,
                        "lines": count,
                        "logs": clipped,
                        "stderr": String::from_utf8_lossy(&o.stderr).trim(),
                    });
                    ToolExecution {
                        ok: o.status.success(),
                        mutated: false,
                        summary: format!("{} ({count} log lines)", sanitize(&unit)),
                        result_json: v.to_string(),
                        postconditions: vec![],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("journalctl failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                },
            }
        }
        ReadOnlyPlan::ListContainers { all } => {
            let mut cmd = Command::new("docker");
            cmd.arg("ps");
            if all {
                cmd.arg("-a");
            }
            cmd.args(["--format", "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}"]);
            match output_within(&mut cmd, Duration::from_secs(5)) {
                Ok(o) if o.status.success() => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let rows: Vec<Value> = stdout
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .take(50)
                        .map(|l| {
                            let parts: Vec<&str> = l.split('\t').collect();
                            json!({
                                "id": parts.first().copied().unwrap_or(""),
                                "name": parts.get(1).copied().unwrap_or(""),
                                "image": parts.get(2).copied().unwrap_or(""),
                                "status": parts.get(3).copied().unwrap_or(""),
                            })
                        })
                        .collect();
                    let n = rows.len();
                    ToolExecution {
                        ok: true,
                        mutated: false,
                        summary: format!("{n} container{}", if n == 1 { "" } else { "s" }),
                        result_json: json!({"status": "ok", "containers": rows}).to_string(),
                        postconditions: vec![],
                    }
                }
                Ok(o) => {
                    let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("docker ps failed: {}", sanitize(&err)),
                        result_json: json!({"status": "error", "error": err}).to_string(),
                        postconditions: vec![],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("docker ps failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                },
            }
        }
        ReadOnlyPlan::TailContainerLogs {
            container_id,
            lines,
        } => {
            let n = lines.to_string();
            match output_within(
                Command::new("docker").args(["logs", "--tail", &n, &container_id]),
                Duration::from_secs(5),
            ) {
                Ok(o) if o.status.success() => {
                    let mut combined = String::from_utf8_lossy(&o.stdout).into_owned();
                    let err = String::from_utf8_lossy(&o.stderr);
                    if !err.trim().is_empty() {
                        if !combined.is_empty() {
                            combined.push('\n');
                        }
                        combined.push_str(&err);
                    }
                    let clipped: String = combined.chars().take(MAX_READ_BYTES).collect();
                    let count = clipped.lines().count();
                    ToolExecution {
                        ok: true,
                        mutated: false,
                        summary: format!("{} ({count} log lines)", sanitize(&container_id)),
                        result_json: json!({
                            "status": "ok",
                            "container_id": container_id,
                            "lines": count,
                            "logs": clipped,
                        })
                        .to_string(),
                        postconditions: vec![],
                    }
                }
                Ok(o) => {
                    let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("docker logs failed: {}", sanitize(&err)),
                        result_json: json!({"status": "error", "error": err}).to_string(),
                        postconditions: vec![],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("docker logs failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                },
            }
        }
        ReadOnlyPlan::DiskUsage { path } => {
            let p_str = path.display().to_string();
            match output_within(
                Command::new("df").args(["-P", "-B1", &p_str]),
                Duration::from_secs(3),
            ) {
                Ok(o) if o.status.success() => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let data_line = stdout.lines().nth(1).unwrap_or("");
                    let cols: Vec<&str> = data_line.split_whitespace().collect();
                    if cols.len() >= 6 {
                        let total: u64 = cols[1].parse().unwrap_or(0);
                        let used: u64 = cols[2].parse().unwrap_or(0);
                        let avail: u64 = cols[3].parse().unwrap_or(0);
                        let pct = cols[4];
                        let mount = cols[5];
                        let gb = |b: u64| (b as f64 / 1_073_741_824.0 * 10.0).round() / 10.0;
                        ToolExecution {
                            ok: true,
                            mutated: false,
                            summary: format!(
                                "{mount}: {} / {} GiB ({pct}, {} GiB free)",
                                gb(used),
                                gb(total),
                                gb(avail)
                            ),
                            result_json: json!({
                                "status": "ok",
                                "filesystem": cols[0],
                                "mount": mount,
                                "total_gib": gb(total),
                                "used_gib": gb(used),
                                "avail_gib": gb(avail),
                                "used_pct": pct,
                            })
                            .to_string(),
                            postconditions: vec![],
                        }
                    } else {
                        ToolExecution {
                            ok: false,
                            mutated: false,
                            summary: "unexpected df output".into(),
                            result_json: json!({"status": "error", "error": stdout.trim()})
                                .to_string(),
                            postconditions: vec![],
                        }
                    }
                }
                Ok(o) => {
                    let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("df failed: {}", sanitize(&err)),
                        result_json: json!({"status": "error", "error": err}).to_string(),
                        postconditions: vec![],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("df failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                },
            }
        }
        ReadOnlyPlan::GpuStatus => {
            let readings = crate::provider::perf::query_gpus_now();
            if readings.is_empty() {
                ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "no NVIDIA or AMD GPU telemetry available".into(),
                    result_json: json!({"status": "error", "error": "no GPU telemetry available"})
                        .to_string(),
                    postconditions: vec![],
                }
            } else {
                let gpus: Vec<Value> = readings
                    .iter()
                    .map(|g| {
                        json!({
                            "name": g.name,
                            "source": g.source,
                            "memory_pool": g.mem_label,
                            "util_pct": g.util_pct,
                            "vram_used_mib": g.vram_used / (1024 * 1024),
                            "vram_total_mib": g.vram_total / (1024 * 1024),
                            "temp_c": g.temp_c,
                            "power_w": g.power_w.map(|w| (w * 10.0).round() / 10.0),
                            "clock_mhz": g.clock_mhz,
                        })
                    })
                    .collect();
                let summary = readings
                    .first()
                    .map(|g| {
                        let used_m = g.vram_used / (1024 * 1024);
                        let tot_m = g.vram_total / (1024 * 1024);
                        let mut s = format!(
                            "{} · {:.0}% · {} {}/{} MiB",
                            g.name, g.util_pct, g.mem_label, used_m, tot_m
                        );
                        if let Some(t) = g.temp_c {
                            s.push_str(&format!(" · {t}°C"));
                        }
                        if let Some(w) = g.power_w {
                            s.push_str(&format!(" · {w:.1}W"));
                        }
                        s
                    })
                    .unwrap_or_else(|| "no GPUs reported".into());
                ToolExecution {
                    ok: true,
                    mutated: false,
                    summary,
                    result_json: json!({"status": "ok", "gpus": gpus}).to_string(),
                    postconditions: vec![],
                }
            }
        }
        ReadOnlyPlan::LlmStatus(ctx) => {
            let l = &ctx.llm;
            let available_models = if l.url.trim().is_empty() {
                Vec::new()
            } else {
                crate::llm::list_models(&l.url, Duration::from_secs(2)).unwrap_or_default()
            };
            let loaded_models = if l.url.trim().is_empty() {
                Vec::new()
            } else {
                crate::llm::loaded_models(&l.url, Duration::from_secs(1))
            };
            let benches: Vec<Value> = l
                .bench_results
                .iter()
                .map(|b| {
                    json!({
                        "model": b.model,
                        "decode_tps": b.decode_tps,
                        "prompt_tps": b.prompt_tps,
                        "ttft_ms": b.ttft_ms,
                        "tool_score": format!("{}/{}", b.tool_passed, b.tool_total),
                        "reasoning_passed": b.reasoning_passed,
                        "vram_used_mib": b.vram_used_mib,
                        "measured_at": b.measured_at,
                        "error": b.error,
                    })
                })
                .collect();
            let payload = json!({
                "status": "ok",
                "endpoint": l.url,
                "active_model": l.model,
                "loaded_in_vram": loaded_models,
                "available_models": available_models,
                "session": {
                    "turns": l.turns,
                    "last_tps": l.last_tps,
                    "avg_tps": l.avg_tps,
                    "peak_tps": l.peak_tps,
                    "last_prompt_tps": l.last_prompt_tps,
                    "last_ttft_ms": l.last_ttft_ms,
                    "prompt_tokens": l.session_prompt_tokens,
                    "completion_tokens": l.session_completion_tokens,
                    "context_tokens": l.last_ctx_tokens,
                    "context_limit": l.ctx_limit,
                    "tools": {
                        "read_only": l.tool_readonly,
                        "approved": l.tool_approved,
                        "denied": l.tool_denied,
                    }
                },
                "benchmarks": benches,
            });
            let tps_tag = l
                .last_tps
                .map_or_else(String::new, |t| format!(", {t:.0} tok/s"));
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "{} @ {} ({} available{})",
                    sanitize(&l.model),
                    sanitize(&l.url),
                    available_models.len(),
                    tps_tag
                ),
                result_json: payload.to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::NetworkInterfaces { all } => {
            let mut ifaces = crate::net::read_interfaces();
            if !all {
                let filtered: Vec<_> = ifaces
                    .iter()
                    .filter(|i| !i.is_virtual_noise())
                    .cloned()
                    .collect();
                if !filtered.is_empty() {
                    ifaces = filtered;
                }
            }
            let dns = crate::net::read_dns_servers();
            let rows: Vec<Value> = ifaces
                .iter()
                .map(|i| {
                    json!({
                        "name": i.name,
                        "state": i.state,
                        "ipv4": i.ipv4,
                        "ipv6": i.ipv6,
                        "mac": i.mac,
                        "mtu": i.mtu,
                        "speed_mbps": i.speed_mbps,
                        "gateway": i.gateway,
                        "rx_bytes": i.counters.rx_bytes,
                        "tx_bytes": i.counters.tx_bytes,
                        "rx_errs": i.counters.rx_errs,
                        "tx_errs": i.counters.tx_errs,
                    })
                })
                .collect();
            let n = rows.len();
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "{n} interface{} · {} DNS",
                    if n == 1 { "" } else { "s" },
                    dns.len()
                ),
                result_json: json!({
                    "status": "ok",
                    "interfaces": rows,
                    "dns_servers": dns,
                })
                .to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::ListeningPorts => {
            let ports = crate::net::read_listening_ports();
            let total = ports.len();
            let rows: Vec<Value> = ports
                .into_iter()
                .take(80)
                .map(|p| {
                    json!({
                        "proto": p.proto,
                        "bind": p.bind,
                        "port": p.port,
                        "pid": p.pid,
                        "process": p.process,
                        "established": p.established,
                    })
                })
                .collect();
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "{total} listening port{}",
                    if total == 1 { "" } else { "s" }
                ),
                result_json: json!({
                    "status": "ok",
                    "total": total,
                    "ports": rows,
                })
                .to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::K8sWorkloads {
            context,
            namespace,
            kind,
        } => {
            use crate::provider::kube::{
                WorkloadKind, parse_namespaces_json, parse_pods_json, parse_workloads_json,
            };
            let ctx_ref = context.as_deref();
            if kind == "namespaces" {
                match kubectl_run(
                    ctx_ref,
                    &["get", "namespaces", "-o", "json"],
                    Duration::from_secs(5),
                ) {
                    Ok(raw) => match parse_namespaces_json(&raw) {
                        Ok(nss) => {
                            let rows: Vec<Value> = nss
                                .iter()
                                .map(|ns| {
                                    json!({
                                        "name": ns.name,
                                        "status": ns.status,
                                        "age": ns.age,
                                    })
                                })
                                .collect();
                            let n = rows.len();
                            ToolExecution {
                                ok: true,
                                mutated: false,
                                summary: format!("{n} namespace{}", if n == 1 { "" } else { "s" }),
                                result_json: json!({"status": "ok", "namespaces": rows})
                                    .to_string(),
                                postconditions: vec![],
                            }
                        }
                        Err(e) => ToolExecution {
                            ok: false,
                            mutated: false,
                            summary: format!("parse namespaces failed: {e}"),
                            result_json: json!({"status": "error", "error": e.to_string()})
                                .to_string(),
                            postconditions: vec![],
                        },
                    },
                    Err(e) => ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("kubectl failed: {}", sanitize(&e)),
                        result_json: json!({"status": "error", "error": e}).to_string(),
                        postconditions: vec![],
                    },
                }
            } else if kind == "pods" {
                match kubectl_run(
                    ctx_ref,
                    &["-n", &namespace, "get", "pods", "-o", "json"],
                    Duration::from_secs(5),
                ) {
                    Ok(raw) => match parse_pods_json(&raw) {
                        Ok(pods) => {
                            let rows: Vec<Value> = pods
                                .iter()
                                .map(|p| {
                                    json!({
                                        "name": p.name,
                                        "ready": format!("{}/{}", p.ready, p.total),
                                        "status": p.status,
                                        "restarts": p.restarts,
                                        "node": p.node,
                                        "pod_ip": p.pod_ip,
                                        "age": p.age,
                                    })
                                })
                                .collect();
                            let n = rows.len();
                            ToolExecution {
                                ok: true,
                                mutated: false,
                                summary: format!(
                                    "{}: {n} pod{}",
                                    sanitize(&namespace),
                                    if n == 1 { "" } else { "s" }
                                ),
                                result_json: json!({
                                    "status": "ok",
                                    "namespace": namespace,
                                    "pods": rows,
                                })
                                .to_string(),
                                postconditions: vec![],
                            }
                        }
                        Err(e) => ToolExecution {
                            ok: false,
                            mutated: false,
                            summary: format!("parse pods failed: {e}"),
                            result_json: json!({"status": "error", "error": e.to_string()})
                                .to_string(),
                            postconditions: vec![],
                        },
                    },
                    Err(e) => ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("kubectl failed: {}", sanitize(&e)),
                        result_json: json!({"status": "error", "error": e}).to_string(),
                        postconditions: vec![],
                    },
                }
            } else {
                let targets: &[(&str, WorkloadKind)] = match kind.as_str() {
                    "deployments" => &[("deployments", WorkloadKind::Deployment)],
                    "statefulsets" => &[("statefulsets", WorkloadKind::StatefulSet)],
                    "daemonsets" => &[("daemonsets", WorkloadKind::DaemonSet)],
                    _ => &[
                        ("deployments", WorkloadKind::Deployment),
                        ("statefulsets", WorkloadKind::StatefulSet),
                        ("daemonsets", WorkloadKind::DaemonSet),
                    ],
                };
                let mut rows = Vec::new();
                let mut first_err: Option<String> = None;
                for (res, wk) in targets {
                    match kubectl_run(
                        ctx_ref,
                        &["-n", &namespace, "get", res, "-o", "json"],
                        Duration::from_secs(5),
                    ) {
                        Ok(raw) => {
                            if let Ok(list) = parse_workloads_json(&raw, *wk) {
                                for w in list {
                                    rows.push(json!({
                                        "kind": w.kind.kubectl_resource(),
                                        "name": w.name,
                                        "namespace": w.namespace,
                                        "ready": w.ready,
                                        "desired": w.desired,
                                        "updated": w.updated,
                                        "available": w.available,
                                        "generation": w.generation,
                                        "images": w.images,
                                        "age": w.age,
                                    }));
                                }
                            }
                        }
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                }
                if rows.is_empty()
                    && let Some(err) = first_err
                {
                    ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("kubectl failed: {}", sanitize(&err)),
                        result_json: json!({"status": "error", "error": err}).to_string(),
                        postconditions: vec![],
                    }
                } else {
                    let n = rows.len();
                    ToolExecution {
                        ok: true,
                        mutated: false,
                        summary: format!(
                            "{}: {n} workload{}",
                            sanitize(&namespace),
                            if n == 1 { "" } else { "s" }
                        ),
                        result_json: json!({
                            "status": "ok",
                            "namespace": namespace,
                            "workloads": rows,
                        })
                        .to_string(),
                        postconditions: vec![],
                    }
                }
            }
        }
        ReadOnlyPlan::TailK8sPodLogs {
            context,
            namespace,
            pod,
            lines,
            previous,
        } => {
            let tail = format!("--tail={lines}");
            let mut args = vec!["-n", namespace.as_str(), "logs", tail.as_str()];
            if previous {
                args.push("--previous");
            }
            args.push(pod.as_str());
            match kubectl_run(context.as_deref(), &args, Duration::from_secs(5)) {
                Ok(text) => {
                    let clipped: String = text.chars().take(MAX_READ_BYTES).collect();
                    let count = clipped.lines().count();
                    ToolExecution {
                        ok: true,
                        mutated: false,
                        summary: format!(
                            "{}/{} ({count} log lines{})",
                            sanitize(&namespace),
                            sanitize(&pod),
                            if previous { ", previous" } else { "" }
                        ),
                        result_json: json!({
                            "status": "ok",
                            "namespace": namespace,
                            "pod": pod,
                            "previous": previous,
                            "lines": count,
                            "logs": clipped,
                        })
                        .to_string(),
                        postconditions: vec![],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("kubectl logs failed: {}", sanitize(&e)),
                    result_json: json!({"status": "error", "error": e}).to_string(),
                    postconditions: vec![],
                },
            }
        }
    }
}

/// Execute an explicitly human-approved `Gated` action after verifying TTL, single-use
/// token, and target identity, then run post-action verification claims.
pub fn execute_approved(
    used_tokens: &mut HashSet<String>,
    approval: &PendingApproval,
) -> ToolExecution {
    if approval.is_expired() {
        return ToolExecution {
            ok: false,
            mutated: false,
            summary: "approval expired (TTL elapsed)".into(),
            result_json: json!({
                "status": "denied",
                "code": "APPROVAL_EXPIRED",
                "reason": "ephemeral approval TTL elapsed before execution"
            })
            .to_string(),
            postconditions: vec![],
        };
    }
    if !used_tokens.insert(approval.approval_id.clone()) {
        return ToolExecution {
            ok: false,
            mutated: false,
            summary: "approval token already consumed".into(),
            result_json: json!({
                "status": "denied",
                "code": "TOKEN_ALREADY_USED",
                "reason": "single-use approval token cannot be replayed"
            })
            .to_string(),
            postconditions: vec![],
        };
    }

    match &approval.action {
        GatedAction::WriteTextFile {
            path,
            content,
            overwrite,
            executable,
        } => {
            if let Some(why) = protected_path_reason(path) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if fs::symlink_metadata(path).is_ok() && !*overwrite {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "file appeared before write (overwrite=false)".into(),
                    result_json:
                        json!({"status": "error", "error": "target appeared before write"})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if let Err(e) = write_file_safely(path, content.as_bytes(), *overwrite) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("write failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                };
            }
            #[cfg(unix)]
            if *executable {
                use std::os::unix::fs::PermissionsExt;
                if let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(0o755)) {
                    return ToolExecution {
                        ok: false,
                        mutated: true,
                        summary: format!("file written, but chmod 0755 failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    };
                }
            }
            // Postcondition verification: read metadata & verify exact byte count (and mode if executable).
            let meta = fs::metadata(path).ok();
            let actual_len = meta.as_ref().map(|m| m.len() as usize);
            let bytes_ok = actual_len == Some(content.len());
            let mut postconditions = vec![ClaimCheck {
                label: "File written with expected byte size".into(),
                passed: bytes_ok,
                detail: format!(
                    "expected {} bytes, on disk: {:?}",
                    content.len(),
                    actual_len
                ),
            }];
            let mut verified = bytes_ok;
            #[cfg(unix)]
            if *executable {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.as_ref().map(|m| m.permissions().mode() & 0o777);
                let exec_ok = mode.is_some_and(|m| m & 0o111 != 0);
                verified = verified && exec_ok;
                postconditions.push(ClaimCheck {
                    label: "Executable permission set".into(),
                    passed: exec_ok,
                    detail: match mode {
                        Some(m) => format!("mode {m:04o}"),
                        None => "could not read mode".into(),
                    },
                });
            }
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: if verified {
                    format!(
                        "wrote {} ({} bytes{}, verified)",
                        sanitize(&path.display().to_string()),
                        content.len(),
                        if *executable { ", executable" } else { "" },
                    )
                } else {
                    "write postcondition check failed".into()
                },
                result_json: json!({
                    "status": if verified { "ok" } else { "verification_failed" },
                    "path": path.display().to_string(),
                    "bytes_written": content.len(),
                    "executable": *executable,
                    "verified": verified,
                })
                .to_string(),
                postconditions,
            }
        }

        GatedAction::EditTextFile {
            path,
            old_text,
            new_text,
            replace_all,
            ..
        } => {
            if let Some(why) = protected_path_reason(path) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            let sym_ok = fs::symlink_metadata(path)
                .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink());
            if !sym_ok {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "target is not a regular file (or became a symlink); aborted".into(),
                    result_json: json!({"status": "denied", "code": "IDENTITY_CHANGED", "reason": "target is not a regular file"}).to_string(),
                    postconditions: vec![],
                };
            }
            let current = match read_bounded_file(path, MAX_WRITE_BYTES) {
                Ok((bytes, false)) => match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(_) => {
                        return ToolExecution {
                            ok: false,
                            mutated: false,
                            summary: "file is no longer valid UTF-8; aborted".into(),
                            result_json: json!({"status": "error", "error": "not valid UTF-8"})
                                .to_string(),
                            postconditions: vec![],
                        };
                    }
                },
                Ok((_, true)) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!(
                            "file grew past {} KiB safety cap; aborted",
                            MAX_WRITE_BYTES / 1024
                        ),
                        result_json:
                            json!({"status": "error", "error": "file exceeds edit safety cap"})
                                .to_string(),
                        postconditions: vec![],
                    };
                }
                Err(why) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("read failed before edit: {why}"),
                        result_json: json!({"status": "error", "error": why}).to_string(),
                        postconditions: vec![],
                    };
                }
            };
            // TOCTOU re-check: verify old_text still matches as expected before writing.
            let matches = current.matches(old_text.as_str()).count();
            if matches == 0 || (!*replace_all && matches != 1) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!(
                        "file changed before edit (found {matches} matches for old_text); aborted"
                    ),
                    result_json: json!({
                        "status": "denied",
                        "code": "IDENTITY_CHANGED",
                        "reason": format!("old_text match count changed to {matches} before apply"),
                    })
                    .to_string(),
                    postconditions: vec![],
                };
            }
            let updated = if *replace_all {
                current.replace(old_text.as_str(), new_text.as_str())
            } else {
                current.replacen(old_text.as_str(), new_text.as_str(), 1)
            };
            if updated.len() > MAX_WRITE_BYTES {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!(
                        "edited file exceeds {} KiB safety cap",
                        MAX_WRITE_BYTES / 1024
                    ),
                    result_json:
                        json!({"status": "error", "error": "edited file exceeds safety cap"})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if let Err(e) = write_file_safely(path, updated.as_bytes(), true) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("edit write failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                };
            }
            // Postcondition verification: re-read from disk and confirm exact content equality.
            let on_disk = fs::read_to_string(path).ok();
            let bytes_ok = on_disk.as_ref().map(String::len) == Some(updated.len());
            let content_ok = on_disk.as_deref() == Some(updated.as_str());
            let verified = bytes_ok && content_ok;
            let claims = vec![
                ClaimCheck {
                    label: "Edited file written with expected byte size".into(),
                    passed: bytes_ok,
                    detail: format!(
                        "expected {} bytes, on disk: {:?}",
                        updated.len(),
                        on_disk.as_ref().map(String::len)
                    ),
                },
                ClaimCheck {
                    label: "Replacement text verified on disk".into(),
                    passed: content_ok,
                    detail: format!(
                        "{matches} replacement{} applied",
                        if matches == 1 { "" } else { "s" }
                    ),
                },
            ];
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: if verified {
                    format!(
                        "edited {} ({matches} replacement{}, {} bytes, verified)",
                        sanitize(&path.display().to_string()),
                        if matches == 1 { "" } else { "s" },
                        updated.len(),
                    )
                } else {
                    "edit postcondition check failed".into()
                },
                result_json: json!({
                    "status": if verified { "ok" } else { "verification_failed" },
                    "path": path.display().to_string(),
                    "replacements": matches,
                    "bytes_written": updated.len(),
                    "verified": verified,
                })
                .to_string(),
                postconditions: claims,
            }
        }

        GatedAction::CopyFile {
            source,
            destination,
            overwrite,
        } => {
            if let Some(why) = protected_path_reason(destination) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if !source.is_file() {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "source vanished before copy".into(),
                    result_json: json!({"status": "error", "error": "source no longer exists"})
                        .to_string(),
                    postconditions: vec![],
                };
            }
            if is_same_file(source, destination) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "refused copying file onto itself".into(),
                    result_json: json!({"status": "error", "error": "source and destination are the same file"})
                        .to_string(),
                    postconditions: vec![],
                };
            }
            if let Ok(dm) = fs::symlink_metadata(destination)
                && (dm.file_type().is_symlink() || dm.is_dir() || !*overwrite)
            {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "destination appeared (or is symlink/dir) before copy".into(),
                    result_json: json!({"status": "error", "error": "destination already exists or is not a regular file"})
                        .to_string(),
                    postconditions: vec![],
                };
            }
            let expected = fs::metadata(source).map(|m| m.len()).unwrap_or(0);
            if let Err(e) = fs::copy(source, destination) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("copy failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                };
            }
            let actual = fs::metadata(destination).map(|m| m.len()).ok();
            let verified = actual == Some(expected) && source.exists();
            let claim = ClaimCheck {
                label: "Copied bytes verified and source intact".into(),
                passed: verified,
                detail: format!("expected {expected}, destination: {actual:?}"),
            };
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: format!(
                    "copied -> {} ({expected} bytes, verified={verified})",
                    sanitize(&destination.display().to_string())
                ),
                result_json: json!({
                    "status": if verified { "ok" } else { "verification_failed" },
                    "source": source.display().to_string(),
                    "destination": destination.display().to_string(),
                    "bytes_copied": expected,
                    "verified": verified,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }

        GatedAction::CopyDirectory {
            source,
            destination,
            overwrite,
            expected_files,
            expected_bytes,
        } => {
            if let Some(why) = protected_path_reason(destination) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            let src_ok = fs::symlink_metadata(source)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
            if !src_ok {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "source folder vanished (or became symlink) before copy".into(),
                    result_json:
                        json!({"status": "error", "error": "source directory no longer exists"})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            let real_src = canonicalize_existing_prefix(source);
            let real_dst = canonicalize_existing_prefix(destination);
            if destination == source
                || destination.starts_with(source)
                || real_dst == real_src
                || real_dst.starts_with(&real_src)
            {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "refused copying directory into itself".into(),
                    result_json:
                        json!({"status": "error", "error": "cannot copy directory into itself"})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if let Ok(dm) = fs::symlink_metadata(destination)
                && (dm.file_type().is_symlink() || !*overwrite || !dm.is_dir())
            {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "destination appeared (or is not a directory) before copy".into(),
                    result_json: json!({"status": "error", "error": "destination already exists"})
                        .to_string(),
                    postconditions: vec![],
                };
            }
            let (files_copied, bytes_copied) = match copy_dir_recursive(source, destination) {
                Ok(res) => res,
                Err(e) => {
                    return ToolExecution {
                        ok: false,
                        mutated: true,
                        summary: format!("copy_directory failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    };
                }
            };
            let dst_ok = destination.is_dir();
            let count_ok = files_copied >= *expected_files;
            let verified = dst_ok && count_ok && source.is_dir();
            let claims = vec![
                ClaimCheck {
                    label: "Destination directory exists".into(),
                    passed: dst_ok,
                    detail: destination.display().to_string(),
                },
                ClaimCheck {
                    label: "Copied file count verified".into(),
                    passed: count_ok,
                    detail: format!(
                        "{files_copied} files ({}, expected >= {expected_files} files / {})",
                        crate::jobs::human_bytes(bytes_copied),
                        crate::jobs::human_bytes(*expected_bytes),
                    ),
                },
            ];
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: format!(
                    "copied folder -> {} ({files_copied} files, {}, verified={verified})",
                    sanitize(&destination.display().to_string()),
                    crate::jobs::human_bytes(bytes_copied),
                ),
                result_json: json!({
                    "status": if verified { "ok" } else { "verification_failed" },
                    "source": source.display().to_string(),
                    "destination": destination.display().to_string(),
                    "files_copied": files_copied,
                    "bytes_copied": bytes_copied,
                    "verified": verified,
                })
                .to_string(),
                postconditions: claims,
            }
        }

        GatedAction::DeletePath {
            path,
            recursive,
            cost,
        } => {
            if let Some(why) = protected_path_reason(path) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if let Err(err) = crate::rmtree::guard(path) {
                let why = format!("{err:#}");
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            let Ok(meta) = fs::symlink_metadata(path) else {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "target vanished before delete".into(),
                    result_json: json!({"status": "error", "error": "target no longer exists"})
                        .to_string(),
                    postconditions: vec![],
                };
            };
            let is_real_dir = meta.is_dir() && !meta.file_type().is_symlink();
            if is_real_dir && !*recursive {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "target became a directory before delete (recursive=false); aborted"
                        .into(),
                    result_json: json!({
                        "status": "denied",
                        "code": "IDENTITY_CHANGED",
                        "reason": "target became a directory while recursive=false"
                    })
                    .to_string(),
                    postconditions: vec![],
                };
            }
            let del_res = if !*recursive {
                fs::remove_file(path)
                    .map(|()| format!("Deleted {}", sanitize(&path.display().to_string())))
                    .map_err(anyhow::Error::from)
            } else {
                let plan = crate::rmtree::Plan {
                    side: 0,
                    keys: vec![],
                    roots: vec![path.clone()],
                    cost: cost.clone(),
                };
                crate::rmtree::delete(&plan, &crate::jobs::JobCtx::detached(None))
            };
            match del_res {
                Ok(msg) => {
                    let absent = is_not_found(&fs::symlink_metadata(path));
                    let claim = ClaimCheck {
                        label: "Target verified absent on disk".into(),
                        passed: absent,
                        detail: path.display().to_string(),
                    };
                    ToolExecution {
                        ok: absent,
                        mutated: true,
                        summary: format!("{msg} (verified={absent})"),
                        result_json: json!({
                            "status": if absent { "ok" } else { "verification_failed" },
                            "path": path.display().to_string(),
                            "files_deleted": cost.files,
                            "dirs_deleted": cost.dirs,
                            "bytes_freed": cost.bytes,
                            "verified": absent,
                        })
                        .to_string(),
                        postconditions: vec![claim],
                    }
                }
                Err(err) => ToolExecution {
                    ok: false,
                    mutated: true,
                    summary: format!("delete failed: {err:#}"),
                    result_json: json!({
                        "status": "error",
                        "path": path.display().to_string(),
                        "error": format!("{err:#}"),
                    })
                    .to_string(),
                    postconditions: vec![ClaimCheck {
                        label: "Target verified absent on disk".into(),
                        passed: is_not_found(&fs::symlink_metadata(path)),
                        detail: path.display().to_string(),
                    }],
                },
            }
        }

        GatedAction::Mkdir { path, parents } => {
            if let Some(why) = protected_path_reason(path) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if fs::symlink_metadata(path).is_ok() {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "target appeared before mkdir".into(),
                    result_json: json!({"status": "error", "error": "path already exists"})
                        .to_string(),
                    postconditions: vec![],
                };
            }
            let res = if *parents {
                fs::create_dir_all(path)
            } else {
                fs::create_dir(path)
            };
            if let Err(e) = res {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("mkdir failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                };
            }
            let verified =
                fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
            let claim = ClaimCheck {
                label: "Directory exists on disk".into(),
                passed: verified,
                detail: path.display().to_string(),
            };
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: format!(
                    "created folder {} (verified={verified})",
                    sanitize(&path.display().to_string())
                ),
                result_json: json!({
                    "status": if verified { "ok" } else { "verification_failed" },
                    "path": path.display().to_string(),
                    "parents": *parents,
                    "verified": verified,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }

        GatedAction::DiagnosticSnapshot { path, ctx } => {
            if let Some(why) = protected_path_reason(path) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if fs::symlink_metadata(path).is_ok() {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "snapshot target appeared before write".into(),
                    result_json: json!({"status": "error", "error": "target already exists"})
                        .to_string(),
                    postconditions: vec![],
                };
            }
            let sys = execute_read_only(ReadOnlyPlan::SystemSummary(ctx.clone()));
            let disk = execute_read_only(ReadOnlyPlan::DiskUsage {
                path: PathBuf::from("/"),
            });
            let gpu = execute_read_only(ReadOnlyPlan::GpuStatus);
            let containers = execute_read_only(ReadOnlyPlan::ListContainers { all: true });
            let procs = execute_read_only(ReadOnlyPlan::ListProcesses {
                sort_by: "mem".into(),
                limit: 10,
            });
            let report = format!(
                "# rusty-commander diagnostic snapshot\n\
                 timestamp: {}\n\
                 host: {}\n\n\
                 ## System\n{}\n\n\
                 ## Disk (/)\n{}\n\n\
                 ## GPU\n{}\n\n\
                 ## Containers\n{}\n\n\
                 ## Top Processes (mem)\n{}\n",
                chrono::Utc::now().to_rfc3339(),
                ctx.host,
                sys.result_json,
                disk.result_json,
                gpu.result_json,
                containers.result_json,
                procs.result_json,
            );
            if let Err(e) = write_file_safely(path, report.as_bytes(), false) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("snapshot write failed: {e}"),
                    result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                    postconditions: vec![],
                };
            }
            let actual = fs::metadata(path).map(|m| m.len() as usize).ok();
            let verified = actual == Some(report.len());
            let claim = ClaimCheck {
                label: "Snapshot written with verified byte length".into(),
                passed: verified,
                detail: format!("expected {}, on disk: {actual:?}", report.len()),
            };
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: format!(
                    "wrote snapshot {} ({} bytes, verified={verified})",
                    sanitize(&path.display().to_string()),
                    report.len()
                ),
                result_json: json!({
                    "status": if verified { "ok" } else { "verification_failed" },
                    "path": path.display().to_string(),
                    "bytes_written": report.len(),
                    "verified": verified,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }

        GatedAction::MoveFile {
            source,
            destination,
            overwrite,
        } => {
            for p in [source, destination] {
                if let Some(why) = protected_path_reason(p) {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: why.clone(),
                        result_json:
                            json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                                .to_string(),
                        postconditions: vec![],
                    };
                }
            }
            let Ok(src_meta) = fs::symlink_metadata(source) else {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "source vanished before move".into(),
                    result_json: json!({"status": "error", "error": "source no longer exists"})
                        .to_string(),
                    postconditions: vec![],
                };
            };
            let src_is_link = src_meta.file_type().is_symlink();
            let src_is_dir = src_meta.is_dir() && !src_is_link;
            if src_is_dir && let Err(err) = crate::rmtree::guard(source) {
                let why = format!("{err:#}");
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            if let Ok(dm) = fs::symlink_metadata(destination) {
                let dst_is_dir = dm.is_dir() && !dm.file_type().is_symlink();
                if src_is_dir || dst_is_dir || !*overwrite {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: "destination appeared before move".into(),
                        result_json:
                            json!({"status": "error", "error": "destination already exists"})
                                .to_string(),
                        postconditions: vec![],
                    };
                }
            }
            let mut cross_device = false;
            if let Err(e) = fs::rename(source, destination) {
                if e.raw_os_error() == Some(libc::EXDEV) {
                    cross_device = true;
                    let xdev_res: Result<(), String> = (|| {
                        if src_is_link {
                            let target = fs::read_link(source).map_err(|err| err.to_string())?;
                            if fs::symlink_metadata(destination).is_ok() {
                                let _ = fs::remove_file(destination);
                            }
                            std::os::unix::fs::symlink(target, destination)
                                .map_err(|err| err.to_string())?;
                            fs::remove_file(source).map_err(|err| err.to_string())?;
                        } else if src_is_dir {
                            let (files_copied, _) = copy_dir_recursive(source, destination)
                                .map_err(|err| format!("cross-device copy failed: {err}"))?;
                            if !destination.is_dir() {
                                return Err(
                                    "cross-device copy did not produce destination directory"
                                        .into(),
                                );
                            }
                            let ctx = crate::jobs::JobCtx::detached(None);
                            let cost =
                                crate::rmtree::measure(std::slice::from_ref(source), &ctx)
                                    .map_err(|err| format!("measure source after copy: {err:#}"))?;
                            if files_copied < cost.files {
                                return Err(format!(
                                    "source changed during cross-device copy ({files_copied} < {} files); source kept",
                                    cost.files
                                ));
                            }
                            let plan = crate::rmtree::Plan {
                                side: 0,
                                keys: vec![],
                                roots: vec![source.clone()],
                                cost,
                            };
                            crate::rmtree::delete(&plan, &ctx).map_err(|err| {
                                format!(
                                    "copied to destination, but failed removing source: {err:#}"
                                )
                            })?;
                        } else if src_meta.file_type().is_file() {
                            let expected = src_meta.len();
                            if let Ok(dm) = fs::symlink_metadata(destination)
                                && dm.file_type().is_symlink()
                            {
                                fs::remove_file(destination).map_err(|err| err.to_string())?;
                            }
                            let tmp_dst = destination
                                .with_extension(format!("rusty-mv-{}.tmp", std::process::id()));
                            fs::copy(source, &tmp_dst)
                                .map_err(|err| format!("cross-device copy failed: {err}"))?;
                            let copied = fs::metadata(&tmp_dst)
                                .map(|m| m.len())
                                .map_err(|err| err.to_string())?;
                            if copied != expected {
                                let _ = fs::remove_file(&tmp_dst);
                                return Err(format!(
                                    "cross-device copy size mismatch ({copied} != {expected}); source kept"
                                ));
                            }
                            fs::rename(&tmp_dst, destination).map_err(|err| {
                                let _ = fs::remove_file(&tmp_dst);
                                format!("cross-device finalize failed: {err}")
                            })?;
                            fs::remove_file(source).map_err(|err| {
                                format!("copied to destination, but failed removing source: {err}")
                            })?;
                        } else {
                            return Err(format!(
                                "refusing cross-device move of special file `{}`",
                                source.display()
                            ));
                        }
                        Ok(())
                    })();
                    if let Err(why) = xdev_res {
                        return ToolExecution {
                            ok: false,
                            mutated: true,
                            summary: format!("cross-device move failed: {why}"),
                            result_json: json!({"status": "error", "error": why}).to_string(),
                            postconditions: vec![],
                        };
                    }
                } else {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("move failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    };
                }
            }
            let dst_ok = fs::symlink_metadata(destination).is_ok();
            let src_gone = is_not_found(&fs::symlink_metadata(source));
            let verified = dst_ok && src_gone;
            let claims = vec![
                ClaimCheck {
                    label: "Destination exists".into(),
                    passed: dst_ok,
                    detail: destination.display().to_string(),
                },
                ClaimCheck {
                    label: "Source removed".into(),
                    passed: src_gone,
                    detail: source.display().to_string(),
                },
            ];
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: format!(
                    "moved -> {} ({}verified={verified})",
                    sanitize(&destination.display().to_string()),
                    if cross_device { "cross-device, " } else { "" },
                ),
                result_json: json!({
                    "status": if verified { "ok" } else { "verification_failed" },
                    "source": source.display().to_string(),
                    "destination": destination.display().to_string(),
                    "cross_device": cross_device,
                    "verified": verified,
                })
                .to_string(),
                postconditions: claims,
            }
        }

        GatedAction::SignalProcess {
            pid,
            start_time,
            signal,
        } => {
            if let Some(why) = protected_pid_reason(*pid) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            // TOCTOU re-check: verify PID + start_time still match right before signaling.
            let Some(live) = read_proc_identity(*pid) else {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("pid {pid} already exited before signal"),
                    result_json: json!({"status": "error", "error": "process already exited"})
                        .to_string(),
                    postconditions: vec![],
                };
            };
            if live.start_time != *start_time {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("PID {pid} was reused before signal; aborted"),
                    result_json: json!({"status": "denied", "code": "IDENTITY_CHANGED", "reason": "PID start_time changed before signaling"}).to_string(),
                    postconditions: vec![],
                };
            }
            let sig = match signal.as_str() {
                "SIGTERM" => libc::SIGTERM,
                "SIGHUP" => libc::SIGHUP,
                "SIGKILL" => libc::SIGKILL,
                _ => libc::SIGTERM,
            };
            // SAFETY: pid verified non-init, non-self, non-ancestor, and start_time matched.
            let rc = unsafe { libc::kill(*pid as libc::pid_t, sig) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("kill({pid}, {signal}) failed: {err}"),
                    result_json: json!({"status": "error", "error": err.to_string()}).to_string(),
                    postconditions: vec![],
                };
            }
            // Postcondition verification: check whether the process exited (for TERM/KILL).
            // Zombies ('Z'/'X') have already exited and are awaiting parent reap.
            std::thread::sleep(Duration::from_millis(150));
            let still_same = read_proc_identity(*pid)
                .is_some_and(|p| p.start_time == *start_time && !matches!(p.state, 'Z' | 'X'));
            let claim = ClaimCheck {
                label: if signal == "SIGHUP" {
                    "SIGHUP delivered"
                } else {
                    "Target process exited"
                }
                .into(),
                passed: if signal == "SIGHUP" {
                    true
                } else {
                    !still_same
                },
                detail: if still_same {
                    format!("pid {pid} is still running after {signal}")
                } else {
                    format!("pid {pid} is gone")
                },
            };
            let ok = claim.passed;
            ToolExecution {
                ok,
                mutated: true,
                summary: format!("sent {signal} to pid {pid} ({})", claim.detail),
                result_json: json!({
                    "status": if ok { "ok" } else { "verification_failed" },
                    "pid": pid,
                    "signal": signal,
                    "still_running": still_same,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }

        GatedAction::RestartService { unit } => {
            if is_protected_unit(unit) {
                let why = format!(
                    "protected critical unit `{}` cannot be restarted",
                    sanitize(unit)
                );
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "PROTECTED_TARGET", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            let res = output_within(
                Command::new("systemctl").args(["restart", unit]),
                Duration::from_secs(15),
            );
            let err_msg = match &res {
                Ok(o) if o.status.success() => None,
                Ok(o) => Some(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(e) => Some(e.to_string()),
            };
            // Postcondition verification: query live active state rather than trusting exit code.
            let active = output_within(
                Command::new("systemctl").args(["is-active", unit]),
                Duration::from_secs(5),
            )
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "unknown".into());
            let verified = err_msg.is_none() && active == "active";
            let claim = ClaimCheck {
                label: "Unit is active after restart".into(),
                passed: verified,
                detail: format!("ActiveState={active}"),
            };
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: format!("restart {} -> {active}", sanitize(unit)),
                result_json: json!({
                    "status": if verified { "ok" } else { "error" },
                    "unit": unit,
                    "active_state": active,
                    "verified": verified,
                    "error": err_msg,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }

        GatedAction::RestartContainer { container_id } => {
            let res = output_within(
                Command::new("docker").args(["restart", container_id]),
                Duration::from_secs(20),
            );
            let err_msg = match &res {
                Ok(o) if o.status.success() => None,
                Ok(o) => Some(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(e) => Some(e.to_string()),
            };
            let running = output_within(
                Command::new("docker").args([
                    "inspect",
                    "--format",
                    "{{.State.Running}}",
                    container_id,
                ]),
                Duration::from_secs(5),
            )
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
            .unwrap_or(false);
            let verified = err_msg.is_none() && running;
            let claim = ClaimCheck {
                label: "Container is running after restart".into(),
                passed: verified,
                detail: format!("State.Running={running}"),
            };
            ToolExecution {
                ok: verified,
                mutated: true,
                summary: format!(
                    "restart container {} (running={running})",
                    sanitize(container_id)
                ),
                result_json: json!({
                    "status": if verified { "ok" } else { "error" },
                    "container_id": container_id,
                    "running": running,
                    "verified": verified,
                    "error": err_msg,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }

        GatedAction::ScaleK8sWorkload {
            context,
            namespace,
            kind,
            name,
            replicas,
        } => {
            if *replicas == 0 && is_protected_k8s_namespace(namespace) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "scaling protected system namespace to 0 is forbidden".into(),
                    result_json: json!({
                        "status": "denied",
                        "code": "PROTECTED_TARGET",
                        "reason": "protected system namespace",
                    })
                    .to_string(),
                    postconditions: vec![],
                };
            }
            let target = format!("{kind}/{name}");
            let rep_arg = format!("--replicas={replicas}");
            let scale_res = kubectl_run(
                context.as_deref(),
                &["-n", namespace, "scale", &target, &rep_arg],
                Duration::from_secs(10),
            );
            let err_msg = scale_res.err();
            // Postcondition verification: inspect live spec.replicas instead of trusting exit code.
            let (spec_rep, ready_rep) = match kubectl_run(
                context.as_deref(),
                &["-n", namespace, "get", &target, "-o", "json"],
                Duration::from_secs(5),
            ) {
                Ok(raw) => serde_json::from_str::<Value>(&raw)
                    .ok()
                    .map(|v| {
                        (
                            v.pointer("/spec/replicas").and_then(|x| x.as_u64()),
                            v.pointer("/status/readyReplicas")
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0),
                        )
                    })
                    .unwrap_or((None, 0)),
                Err(_) => (None, 0),
            };
            let verified = err_msg.is_none() && spec_rep == Some(u64::from(*replicas));
            let claim = ClaimCheck {
                label: "spec.replicas verified on cluster".into(),
                passed: verified,
                detail: format!(
                    "expected {replicas}, cluster spec.replicas={spec_rep:?} ({ready_rep} ready)"
                ),
            };
            ToolExecution {
                ok: verified,
                mutated: err_msg.is_none(),
                summary: if verified {
                    format!(
                        "scaled {}/{} to {replicas} ({ready_rep}/{replicas} ready, verified)",
                        sanitize(namespace),
                        sanitize(&target)
                    )
                } else {
                    format!(
                        "scale {}/{} failed: {}",
                        sanitize(namespace),
                        sanitize(&target),
                        err_msg.as_deref().unwrap_or("spec.replicas mismatch")
                    )
                },
                result_json: json!({
                    "status": if verified { "ok" } else { "error" },
                    "namespace": namespace,
                    "workload": target,
                    "desired_replicas": replicas,
                    "spec_replicas": spec_rep,
                    "ready_replicas": ready_rep,
                    "verified": verified,
                    "error": err_msg,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }

        GatedAction::RolloutRestartK8s {
            context,
            namespace,
            kind,
            name,
            before_generation,
        } => {
            let target = format!("{kind}/{name}");
            let res = kubectl_run(
                context.as_deref(),
                &["-n", namespace, "rollout", "restart", &target],
                Duration::from_secs(10),
            );
            let err_msg = res.err();
            // Postcondition verification: confirm metadata.generation advanced.
            let after_gen = match kubectl_run(
                context.as_deref(),
                &["-n", namespace, "get", &target, "-o", "json"],
                Duration::from_secs(5),
            ) {
                Ok(raw) => serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|v| v.pointer("/metadata/generation").and_then(|x| x.as_u64())),
                Err(_) => None,
            };
            let advanced = match (*before_generation, after_gen) {
                (Some(before), Some(after)) => after > before,
                (None, Some(_)) => true,
                _ => false,
            };
            let verified = err_msg.is_none() && advanced;
            let before_s = before_generation.map_or_else(|| "?".into(), |g| g.to_string());
            let after_s = after_gen.map_or_else(|| "?".into(), |g| g.to_string());
            let claim = ClaimCheck {
                label: "metadata.generation advanced after rollout restart".into(),
                passed: verified,
                detail: format!("generation {before_s} -> {after_s}"),
            };
            ToolExecution {
                ok: verified,
                mutated: err_msg.is_none(),
                summary: if verified {
                    format!(
                        "rollout restart {}/{} (gen {before_s} -> {after_s}, verified)",
                        sanitize(namespace),
                        sanitize(&target)
                    )
                } else {
                    format!(
                        "rollout restart {}/{} failed: {}",
                        sanitize(namespace),
                        sanitize(&target),
                        err_msg.as_deref().unwrap_or("generation did not advance")
                    )
                },
                result_json: json!({
                    "status": if verified { "ok" } else { "error" },
                    "namespace": namespace,
                    "workload": target,
                    "before_generation": before_generation,
                    "after_generation": after_gen,
                    "verified": verified,
                    "error": err_msg,
                })
                .to_string(),
                postconditions: vec![claim],
            }
        }
    }
}

// --------------------------------------------------------------------------- //
// Lightweight /proc helpers for verified PID + start_time & ancestor protection
// --------------------------------------------------------------------------- //

#[derive(Clone, Debug)]
struct ProcEntry {
    pid: u32,
    ppid: u32,
    state: char,
    start_time: String,
    name: String,
    rss_mb: u64,
}

fn read_proc_identity(pid: u32) -> Option<ProcEntry> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat[open + 1..close].to_string();
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    // fields[0]=state, [1]=ppid, [19]=starttime (22nd field overall), [21]=rss pages (24th)
    let state = fields.first()?.chars().next().unwrap_or('?');
    let ppid: u32 = fields.get(1)?.parse().ok()?;
    let start_time = (*fields.get(19)?).to_string();
    let rss_pages: u64 = fields.get(21).and_then(|s| s.parse().ok()).unwrap_or(0);
    let rss_mb = (rss_pages * 4096) / (1024 * 1024);
    Some(ProcEntry {
        pid,
        ppid,
        state,
        start_time,
        name,
        rss_mb,
    })
}

fn list_proc_entries() -> Vec<ProcEntry> {
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(read_proc_identity)
        .collect()
}

fn protected_pid_reason(pid: u32) -> Option<String> {
    if pid <= 1 {
        return Some(format!(
            "PID {pid} (init) is protected and cannot be signaled"
        ));
    }
    if pid == 2 {
        return Some("PID 2 (kthreadd kernel thread) is protected and cannot be signaled".into());
    }
    if let Some(target) = read_proc_identity(pid)
        && target.ppid == 2
    {
        return Some(format!(
            "PID {pid} ({}) is a kernel thread and cannot be signaled",
            sanitize(&target.name)
        ));
    }
    let me = std::process::id();
    if pid == me {
        return Some(format!("PID {pid} (rusty-commander itself) is protected"));
    }
    // Walk our own ancestor chain up to PID 1.
    let mut cur = me;
    for _ in 0..64 {
        let Some(entry) = read_proc_identity(cur) else {
            break;
        };
        if entry.ppid == pid {
            return Some(format!(
                "PID {pid} is an ancestor of rusty-commander and is protected"
            ));
        }
        if entry.ppid <= 1 || entry.ppid == cur {
            break;
        }
        cur = entry.ppid;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Cap;

    fn test_ctx(dir: &Path) -> WorkspaceCtx {
        WorkspaceCtx {
            host: "testbox".into(),
            default_dir: dir.to_path_buf(),
            left_summary: format!("Files at {}", dir.display()),
            right_summary: "Agent".into(),
            active_side: 1,
            caps: Caps {
                sudo: Cap::Ok("test".into()),
                systemd: Cap::Ok("test".into()),
                docker: Cap::Ok("test".into()),
                llm: Cap::Ok("test".into()),
                k8s: Cap::Missing("kubectl is not installed".into()),
            },
            llm: LlmStatusCtx::default(),
        }
    }

    #[test]
    fn unknown_tool_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let dec = evaluate(
            "c1",
            "run_arbitrary_shell",
            r#"{"cmd":"rm -rf /"}"#,
            &test_ctx(dir.path()),
        );
        assert!(matches!(
            dec,
            GateDecision::Deny {
                code: "UNKNOWN_TOOL",
                ..
            }
        ));
    }

    #[test]
    fn protected_targets_are_hard_denied() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());

        let d1 = evaluate(
            "c1",
            "signal_process",
            r#"{"pid":1,"start_time":"0","signal":"SIGKILL"}"#,
            &ctx,
        );
        assert!(
            matches!(
                d1,
                GateDecision::Deny {
                    code: "PROTECTED_TARGET",
                    ..
                }
            ),
            "{d1:?}"
        );

        let me = std::process::id();
        let d2 = evaluate(
            "c2",
            "signal_process",
            &format!(r#"{{"pid":{me},"start_time":"0","signal":"SIGTERM"}}"#),
            &ctx,
        );
        assert!(
            matches!(
                d2,
                GateDecision::Deny {
                    code: "PROTECTED_TARGET",
                    ..
                }
            ),
            "{d2:?}"
        );

        let d3 = evaluate("c3", "restart_service", r#"{"unit":"sshd.service"}"#, &ctx);
        assert!(
            matches!(
                d3,
                GateDecision::Deny {
                    code: "PROTECTED_TARGET",
                    ..
                }
            ),
            "{d3:?}"
        );

        let d4 = evaluate(
            "c4",
            "write_text_file",
            r#"{"path":"/etc/hosts","content":"evil","overwrite":true}"#,
            &ctx,
        );
        assert!(
            matches!(
                d4,
                GateDecision::Deny {
                    code: "PROTECTED_TARGET",
                    ..
                }
            ),
            "{d4:?}"
        );
    }

    #[test]
    fn read_file_and_list_files_resolve_relative_to_workspace_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ROADMAP.md"), "# Roadmap\nline 2\n").unwrap();
        let ctx = test_ctx(dir.path());

        let GateDecision::AllowReadOnly { plan, .. } =
            evaluate("c1", "read_file", r#"{"path":"ROADMAP.md"}"#, &ctx)
        else {
            panic!("expected AllowReadOnly");
        };
        let exec = execute_read_only(plan);
        assert!(exec.ok);
        assert!(exec.result_json.contains("# Roadmap"));

        let GateDecision::AllowReadOnly {
            plan: list_plan, ..
        } = evaluate("c2", "list_files", "{}", &ctx)
        else {
            panic!("expected AllowReadOnly");
        };
        let list_exec = execute_read_only(list_plan);
        assert!(list_exec.ok);
        assert!(list_exec.result_json.contains("ROADMAP.md"));
    }

    #[test]
    fn write_and_move_require_approval_verify_postconditions_and_reject_replay_and_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());

        // Propose creating notes.txt -> requires approval.
        let GateDecision::RequireApproval(mut approval) = evaluate(
            "c1",
            "write_text_file",
            r#"{"path":"notes.txt","content":"hello commander\n"}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval");
        };
        let mut used = HashSet::new();
        let exec = execute_approved(&mut used, &approval);
        assert!(exec.ok && exec.mutated);
        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "hello commander\n"
        );

        // Replay of the same approval token must be refused.
        let replay = execute_approved(&mut used, &approval);
        assert!(!replay.ok && replay.result_json.contains("TOKEN_ALREADY_USED"));

        // Executable script write sets mode 0755, verifies executable claim, and renders preview.
        let GateDecision::RequireApproval(exec_app) = evaluate(
            "c1b",
            "write_text_file",
            r##"{"path":"check.sh","content":"#!/usr/bin/env bash\necho ok\n","executable":true}"##,
            &ctx,
        ) else {
            panic!("expected RequireApproval for executable script");
        };
        assert!(exec_app.summary.contains("executable"));
        let prev = exec_app.content_preview(8).expect("preview");
        assert!(prev.contains("#!/usr/bin/env bash"));
        let script_exec = execute_approved(&mut used, &exec_app);
        assert!(script_exec.ok && script_exec.mutated);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join("check.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0, "script must be executable");
        }

        // Expired TTL must be refused.
        approval.approval_id = "fresh-expired".into();
        approval.ttl = Duration::from_secs(0);
        let expired = execute_approved(&mut used, &approval);
        assert!(!expired.ok && expired.result_json.contains("APPROVAL_EXPIRED"));

        // Move notes.txt -> archive.txt via approval gate.
        let GateDecision::RequireApproval(move_app) = evaluate(
            "c2",
            "move_file",
            r#"{"source":"notes.txt","destination":"archive.txt"}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval for move_file");
        };
        let mv_exec = execute_approved(&mut used, &move_app);
        assert!(mv_exec.ok && mv_exec.mutated);
        assert!(!dir.path().join("notes.txt").exists());
        assert!(dir.path().join("archive.txt").exists());

        // Copy archive.txt -> copy.txt via approval gate (verifies bytes & keeps source).
        let GateDecision::RequireApproval(copy_app) = evaluate(
            "c3",
            "copy_file",
            r#"{"source":"archive.txt","destination":"copy.txt"}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval for copy_file");
        };
        let cp_exec = execute_approved(&mut used, &copy_app);
        assert!(cp_exec.ok && cp_exec.mutated);
        assert!(dir.path().join("archive.txt").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("copy.txt")).unwrap(),
            "hello commander\n"
        );

        // Mkdir via approval gate.
        let GateDecision::RequireApproval(mk_app) =
            evaluate("c4", "mkdir", r#"{"path":"sub-new"}"#, &ctx)
        else {
            panic!("expected RequireApproval for mkdir");
        };
        let mk_exec = execute_approved(&mut used, &mk_app);
        assert!(mk_exec.ok && mk_exec.mutated);
        assert!(dir.path().join("sub-new").is_dir());

        // Diagnostic snapshot via approval gate.
        let GateDecision::RequireApproval(diag_app) =
            evaluate("c5", "diagnostic_snapshot", r#"{"path":"diag.txt"}"#, &ctx)
        else {
            panic!("expected RequireApproval for diagnostic_snapshot");
        };
        let diag_exec = execute_approved(&mut used, &diag_app);
        assert!(diag_exec.ok && diag_exec.mutated);
        let snap = fs::read_to_string(dir.path().join("diag.txt")).unwrap();
        assert!(snap.contains("rusty-commander diagnostic snapshot"));
    }

    #[test]
    fn get_llm_status_reports_active_model_and_live_server_models() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.contains("GET /v1/models") {
                        r#"{"data":[{"id":"gemma-4-26b-a4b-nothink"},{"id":"qwen3.6-35b-a3b-nothink"}]}"#
                    } else {
                        r#"{"running":[{"model":"qwen3.6-35b-a3b-nothink"}]}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(dir.path());
        ctx.llm = LlmStatusCtx {
            url: format!("http://{addr}/v1"),
            model: "qwen3.6-35b-a3b-nothink".into(),
            turns: 2,
            last_tps: Some(175.4),
            avg_tps: Some(170.0),
            peak_tps: Some(180.2),
            ctx_limit: 32_768,
            ..Default::default()
        };

        let GateDecision::AllowReadOnly { plan, .. } =
            evaluate("c_llm", "get_llm_status", "{}", &ctx)
        else {
            panic!("expected AllowReadOnly for get_llm_status");
        };
        let exec = execute_read_only(plan);
        assert!(exec.ok && !exec.mutated);
        assert!(exec.result_json.contains("qwen3.6-35b-a3b-nothink"));
        assert!(exec.result_json.contains("gemma-4-26b-a4b-nothink"));
        assert!(
            exec.result_json
                .contains("\"loaded_in_vram\":[\"qwen3.6-35b-a3b-nothink\"]")
        );
        assert!(exec.result_json.contains("175.4"));
    }

    #[test]
    fn tool_registry_exposes_all_30_tools_with_matching_tiers() {
        let schemas = tool_schemas();
        assert_eq!(schemas.len(), 30);
        for s in &schemas {
            let name = s
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .expect("tool name");
            assert_ne!(tier_of(name), Tier::Denied, "tool {name} missing tier");
        }
    }

    #[test]
    fn find_files_matches_glob_recursively_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("alpha/beta");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("app.log"), "err\n").unwrap();
        fs::write(dir.path().join("README.md"), "hi\n").unwrap();
        #[cfg(unix)]
        {
            // Symlink cycle back to root must not loop.
            std::os::unix::fs::symlink(dir.path(), nested.join("loop_link")).unwrap();
        }
        let ctx = test_ctx(dir.path());

        let GateDecision::AllowReadOnly { plan, .. } =
            evaluate("f1", "find_files", r#"{"pattern":"*.log"}"#, &ctx)
        else {
            panic!("expected AllowReadOnly for find_files");
        };
        let exec = execute_read_only(plan);
        assert!(exec.ok && !exec.mutated, "{exec:?}");
        assert!(exec.result_json.contains("app.log"), "{}", exec.result_json);
        assert!(
            !exec.result_json.contains("README.md"),
            "{}",
            exec.result_json
        );
    }

    #[test]
    fn copy_directory_copies_tree_blocks_copy_into_self_and_hints_from_copy_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("project");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), "hello").unwrap();
        fs::write(src.join("sub/b.txt"), "world!").unwrap();
        let ctx = test_ctx(dir.path());

        // Calling copy_file on a folder denies with a clear hint to use copy_directory.
        let hint = evaluate(
            "cd0",
            "copy_file",
            r#"{"source":"project","destination":"project_copy"}"#,
            &ctx,
        );
        match hint {
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                reason,
                ..
            } => assert!(reason.contains("copy_directory"), "{reason}"),
            other => panic!("expected PRECONDITION_FAILED hint, got {other:?}"),
        }

        // Copying a directory into itself is denied.
        let into_self = evaluate(
            "cd1",
            "copy_directory",
            r#"{"source":"project","destination":"project/sub/inner"}"#,
            &ctx,
        );
        assert!(matches!(
            into_self,
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                ..
            }
        ));

        // Valid recursive copy requires approval and verifies copied files on disk.
        let GateDecision::RequireApproval(app) = evaluate(
            "cd2",
            "copy_directory",
            r#"{"source":"project","destination":"project_copy"}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval for copy_directory");
        };
        let mut used = HashSet::new();
        let exec = execute_approved(&mut used, &app);
        assert!(exec.ok && exec.mutated, "{exec:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join("project_copy/a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("project_copy/sub/b.txt")).unwrap(),
            "world!"
        );
        // Source remains intact.
        assert!(src.join("a.txt").exists());
    }

    #[test]
    fn delete_path_measures_deletes_files_and_dirs_and_blocks_protected_roots() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("junk.tmp");
        fs::write(&file, "temp data").unwrap();
        let folder = dir.path().join("old_dir");
        fs::create_dir_all(folder.join("nested")).unwrap();
        fs::write(folder.join("nested/data.bin"), "1234567890").unwrap();
        let ctx = test_ctx(dir.path());

        // Protected roots & top-level folders are hard-denied.
        for bad in ["/", "/etc", "/home", "/mnt"] {
            let dec = evaluate(
                "d0",
                "delete_path",
                &format!(r#"{{"path":"{bad}","recursive":true}}"#),
                &ctx,
            );
            assert!(
                matches!(
                    dec,
                    GateDecision::Deny {
                        code: "PROTECTED_TARGET",
                        ..
                    }
                ),
                "expected PROTECTED_TARGET for {bad}, got {dec:?}"
            );
        }

        // Directory without recursive=true is refused with clear guidance.
        let need_rec = evaluate("d1", "delete_path", r#"{"path":"old_dir"}"#, &ctx);
        assert!(matches!(
            need_rec,
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                ..
            }
        ));

        // Single file delete works without recursive=true.
        let mut used = HashSet::new();
        let GateDecision::RequireApproval(file_app) =
            evaluate("d2", "delete_path", r#"{"path":"junk.tmp"}"#, &ctx)
        else {
            panic!("expected RequireApproval for file delete");
        };
        let del_file = execute_approved(&mut used, &file_app);
        assert!(del_file.ok && del_file.mutated, "{del_file:?}");
        assert!(!file.exists());

        // Recursive directory delete measures scope and verifies absence.
        let GateDecision::RequireApproval(dir_app) = evaluate(
            "d3",
            "delete_path",
            r#"{"path":"old_dir","recursive":true}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval for dir delete");
        };
        assert!(dir_app.summary.contains("1 files"), "{}", dir_app.summary);
        let del_dir = execute_approved(&mut used, &dir_app);
        assert!(del_dir.ok && del_dir.mutated, "{del_dir:?}");
        assert!(!folder.exists());
    }

    #[test]
    fn mkdir_creates_nested_parents_and_move_file_blocks_move_into_self() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());
        let mut used = HashSet::new();

        // mkdir with default parents=true creates nested paths in one call.
        let GateDecision::RequireApproval(mk_app) =
            evaluate("m1", "mkdir", r#"{"path":"a/b/c"}"#, &ctx)
        else {
            panic!("expected RequireApproval for nested mkdir");
        };
        let mk_exec = execute_approved(&mut used, &mk_app);
        assert!(mk_exec.ok && mk_exec.mutated, "{mk_exec:?}");
        assert!(dir.path().join("a/b/c").is_dir());

        // mkdir with parents=false denies when parent doesn't exist.
        let denied = evaluate(
            "m2",
            "mkdir",
            r#"{"path":"missing/child","parents":false}"#,
            &ctx,
        );
        assert!(matches!(
            denied,
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                ..
            }
        ));

        // move_file blocks moving a directory into itself.
        let mv_self = evaluate(
            "m3",
            "move_file",
            r#"{"source":"a","destination":"a/b/moved"}"#,
            &ctx,
        );
        assert!(matches!(
            mv_self,
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                ..
            }
        ));
    }

    #[test]
    fn edit_text_file_diff_preview_approval_toctou_and_policy_guards() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.conf");
        fs::write(&file, "host = 127.0.0.1\nport = 8080\nmode = dev\n").unwrap();
        let ctx = test_ctx(dir.path());

        // Protected path hard-denied.
        let d_prot = evaluate(
            "e0",
            "edit_text_file",
            r#"{"path":"/etc/hosts","old_text":"localhost","new_text":"evil"}"#,
            &ctx,
        );
        assert!(matches!(
            d_prot,
            GateDecision::Deny {
                code: "PROTECTED_TARGET",
                ..
            }
        ));

        // Missing match denied.
        let d_miss = evaluate(
            "e1",
            "edit_text_file",
            r#"{"path":"app.conf","old_text":"not_here","new_text":"x"}"#,
            &ctx,
        );
        assert!(matches!(
            d_miss,
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                ..
            }
        ));

        // Unique match -> RequireApproval with unified diff preview & "diff" hint.
        let GateDecision::RequireApproval(app) = evaluate(
            "e2",
            "edit_text_file",
            r#"{"path":"app.conf","old_text":"port = 8080","new_text":"port = 9090"}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval for edit_text_file");
        };
        assert_eq!(app.preview_hint(), Some("diff"));
        let diff = app.content_preview(16).expect("diff preview");
        assert!(diff.contains("--- a/app.conf"), "{diff}");
        assert!(diff.contains("+++ b/app.conf"), "{diff}");
        assert!(diff.contains("-port = 8080"), "{diff}");
        assert!(diff.contains("+port = 9090"), "{diff}");

        let mut used = HashSet::new();
        let exec = execute_approved(&mut used, &app);
        assert!(exec.ok && exec.mutated);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "host = 127.0.0.1\nport = 9090\nmode = dev\n"
        );

        // TOCTOU check: propose edit, mutate file out-of-band, then approve -> aborted!
        let GateDecision::RequireApproval(toctou_app) = evaluate(
            "e3",
            "edit_text_file",
            r#"{"path":"app.conf","old_text":"mode = dev","new_text":"mode = prod"}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval");
        };
        fs::write(&file, "host = 127.0.0.1\nport = 9090\nmode = staging\n").unwrap();
        let aborted = execute_approved(&mut used, &toctou_app);
        assert!(!aborted.ok && !aborted.mutated);
        assert!(aborted.result_json.contains("IDENTITY_CHANGED"));

        // Ambiguous match denied when replace_all=false, allowed when replace_all=true.
        let dup = dir.path().join("dup.txt");
        fs::write(&dup, "foo\nbar\nfoo\n").unwrap();
        let d_amb = evaluate(
            "e4",
            "edit_text_file",
            r#"{"path":"dup.txt","old_text":"foo","new_text":"baz"}"#,
            &ctx,
        );
        assert!(matches!(
            d_amb,
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                ..
            }
        ));
        let GateDecision::RequireApproval(all_app) = evaluate(
            "e5",
            "edit_text_file",
            r#"{"path":"dup.txt","old_text":"foo","new_text":"baz","replace_all":true}"#,
            &ctx,
        ) else {
            panic!("expected RequireApproval with replace_all=true");
        };
        let all_exec = execute_approved(&mut used, &all_app);
        assert!(all_exec.ok && all_exec.mutated);
        assert_eq!(fs::read_to_string(&dup).unwrap(), "baz\nbar\nbaz\n");
    }

    #[test]
    fn network_tools_return_live_interfaces_and_listening_ports() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());

        let GateDecision::AllowReadOnly {
            plan: iface_plan, ..
        } = evaluate("n1", "get_network_interfaces", r#"{"all":true}"#, &ctx)
        else {
            panic!("expected AllowReadOnly");
        };
        let iface_exec = execute_read_only(iface_plan);
        assert!(iface_exec.ok && !iface_exec.mutated);
        assert!(iface_exec.result_json.contains("\"interfaces\""));
        assert!(iface_exec.result_json.contains("\"dns_servers\""));

        let GateDecision::AllowReadOnly {
            plan: port_plan, ..
        } = evaluate("n2", "list_listening_ports", "{}", &ctx)
        else {
            panic!("expected AllowReadOnly");
        };
        let port_exec = execute_read_only(port_plan);
        assert!(port_exec.ok && !port_exec.mutated);
        assert!(port_exec.result_json.contains("\"ports\""));
    }

    #[test]
    fn k8s_tools_hard_deny_scaling_protected_system_namespaces_to_zero() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());

        for ns in ["kube-system", "kube-public", "kube-node-lease"] {
            let dec = evaluate(
                "k1",
                "scale_k8s_workload",
                &format!(r#"{{"namespace":"{ns}","name":"coredns","replicas":0}}"#),
                &ctx,
            );
            assert!(
                matches!(
                    dec,
                    GateDecision::Deny {
                        code: "PROTECTED_TARGET",
                        ..
                    }
                ),
                "expected PROTECTED_TARGET for {ns}, got {dec:?}"
            );
        }

        // Out-of-range replicas denied.
        let bad_rep = evaluate(
            "k2",
            "scale_k8s_workload",
            r#"{"namespace":"demo","name":"web","replicas":500}"#,
            &ctx,
        );
        assert!(matches!(
            bad_rep,
            GateDecision::Deny {
                code: "INVALID_ARGUMENTS",
                ..
            }
        ));

        // Invalid pod/namespace characters denied on tail_k8s_pod_logs.
        let bad_pod = evaluate(
            "k3",
            "tail_k8s_pod_logs",
            r#"{"namespace":"demo","pod":"--exec=evil"}"#,
            &ctx,
        );
        assert!(matches!(
            bad_pod,
            GateDecision::Deny {
                code: "INVALID_ARGUMENTS",
                ..
            }
        ));
    }

    #[test]
    fn symlink_traversal_self_copy_delete_toctou_and_unit_socket_guards() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());

        #[cfg(unix)]
        {
            // Ancestor symlink into /etc must be hard-denied as PROTECTED_TARGET.
            let etc_link = dir.path().join("etc_link");
            std::os::unix::fs::symlink("/etc", &etc_link).unwrap();
            let d_sym = evaluate(
                "s1",
                "write_text_file",
                r#"{"path":"etc_link/evil.conf","content":"nope"}"#,
                &ctx,
            );
            assert!(
                matches!(
                    d_sym,
                    GateDecision::Deny {
                        code: "PROTECTED_TARGET",
                        ..
                    }
                ),
                "expected PROTECTED_TARGET via symlinked ancestor, got {d_sym:?}"
            );

            // Dangling symlink pointing into /etc must also be hard-denied.
            let dang = dir.path().join("dangling");
            std::os::unix::fs::symlink("/etc/rusty_nonexistent_target", &dang).unwrap();
            let d_dang = evaluate(
                "s2",
                "write_text_file",
                r#"{"path":"dangling","content":"nope"}"#,
                &ctx,
            );
            assert!(
                matches!(
                    d_dang,
                    GateDecision::Deny {
                        code: "PROTECTED_TARGET",
                        ..
                    }
                ),
                "expected PROTECTED_TARGET via dangling symlink, got {d_dang:?}"
            );
        }

        // copy_file with overwrite=true onto itself must refuse instead of truncating to 0 bytes.
        let f = dir.path().join("keep.txt");
        fs::write(&f, "precious").unwrap();
        let self_cp = evaluate(
            "s3",
            "copy_file",
            r#"{"source":"keep.txt","destination":".","overwrite":true}"#,
            &ctx,
        );
        assert!(matches!(
            self_cp,
            GateDecision::Deny {
                code: "PRECONDITION_FAILED",
                ..
            }
        ));
        assert_eq!(fs::read_to_string(&f).unwrap(), "precious");

        // delete_path TOCTOU: approve file delete (recursive=false), swap with a dir -> must abort!
        let target = dir.path().join("swap_me");
        fs::write(&target, "hi").unwrap();
        let GateDecision::RequireApproval(del_app) =
            evaluate("s4", "delete_path", r#"{"path":"swap_me"}"#, &ctx)
        else {
            panic!("expected RequireApproval");
        };
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("nested.txt"), "keep").unwrap();
        let mut used = HashSet::new();
        let aborted = execute_approved(&mut used, &del_app);
        assert!(!aborted.ok && !aborted.mutated, "{aborted:?}");
        assert!(aborted.result_json.contains("IDENTITY_CHANGED"));
        assert!(target.join("nested.txt").exists());

        // Socket / template protected units and PID 2 kernel thread must be hard-denied.
        for unit in ["ssh.socket", "dbus.socket", "sshd@1.service"] {
            assert!(is_protected_unit(unit), "{unit} must be protected");
        }
        assert!(
            protected_pid_reason(2).is_some(),
            "PID 2 (kthreadd) must be protected"
        );
    }
}
