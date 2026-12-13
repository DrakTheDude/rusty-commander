//! Deterministic Tool Registry + Gate & Claim Engine.
//!
//! Strictly enforced in Rust outside the LLM:
//! - Every tool is classified as `ReadOnly`, `Gated`, or `Denied` (fail-closed default).
//! - Protected targets (PID 1, self/ancestors, `sshd`/`dbus`/critical units, `/`, `$HOME`,
//!   system dirs) are hard-denied before any approval modal can ever open.
//! - `Gated` tools produce an ephemeral `PendingApproval` carrying a single-use `approval_id`,
//!   normalized target identity, live precondition claims, and a 60s TTL.
//! - Execution re-verifies TTL, single-use token, and target identity, then runs explicit
//!   postcondition verification claims instead of trusting exit codes or model assertions.

mod evaluate;
mod gated;
pub(crate) mod policy;
mod readonly;
mod schema;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::caps::Caps;
use crate::provider::sanitize;

pub use evaluate::{evaluate, evaluate_with_mcp};
pub use gated::{execute_approved, validate_durable_transfer};
pub use policy::{normalize_lexical_pub, resolve_path};
pub use readonly::execute_read_only;
pub use schema::{
    tier_of as tier_of_tool, tool_schemas, tool_schemas_json_bytes, tool_schemas_ref,
};
#[cfg(test)]
pub(crate) use schema::tier_of;

pub const MAX_TOOL_ITERATIONS: usize = 12;
pub const APPROVAL_TTL: Duration = Duration::from_secs(60);

pub(super) const MAX_READ_BYTES: usize = 16_384;
pub(super) const MAX_READ_LINES: usize = 200;
pub(super) const MAX_LIST_ENTRIES: usize = 100;
pub(super) const MAX_WRITE_BYTES: usize = 256 * 1024;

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
    pub use_trash: bool,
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
    SearchFileContent {
        root: PathBuf,
        query: String,
        glob: Option<String>,
        case_sensitive: bool,
        max_matches: usize,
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
        view: String,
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
    ListDurableJobs {
        job_id: Option<String>,
        log_lines: usize,
    },
    InspectArchive {
        archive_path: PathBuf,
        kind: crate::archive::ArchiveKind,
        subdir: String,
        member: Option<String>,
    },
    McpCall {
        server: String,
        tool_name: String,
        arguments: serde_json::Value,
        server_cfg: crate::config::McpServerConfig,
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
        use_trash: bool,
        cost: crate::rmtree::Cost,
    },
    ChmodPath {
        path: PathBuf,
        spec: String,
        target_mode: u32,
    },
    ExtractArchive {
        archive_path: PathBuf,
        kind: crate::archive::ArchiveKind,
        raw_member: String,
        is_dir: bool,
        dest_dir: PathBuf,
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
    McpCall {
        server: String,
        tool_name: String,
        arguments: serde_json::Value,
        server_cfg: crate::config::McpServerConfig,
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
            GatedAction::McpCall { arguments, .. } => {
                let pretty = serde_json::to_string_pretty(arguments)
                    .unwrap_or_else(|_| arguments.to_string());
                Some(format_content_preview(&pretty, max_lines))
            }
            _ => None,
        }
    }

    /// Syntax-highlighting hint for `content_preview` (`"diff"` for edits, file path for writes).
    pub fn preview_hint(&self) -> Option<&str> {
        match &self.action {
            GatedAction::WriteTextFile { .. } => Some(self.target_identity.as_str()),
            GatedAction::EditTextFile { .. } => Some("diff"),
            GatedAction::McpCall { .. } => Some("mcp_args.json"),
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

