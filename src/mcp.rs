//! Native Model Context Protocol (MCP) Client & Read-Only Server.
//!
//! Pure Rust, zero async runtime, zero C dependencies:
//! - **Client (`McpRegistry`):** Connects to external MCP servers configured under
//!   `[mcp_servers.<name>]` in `config.toml` over either:
//!     - `stdio` (newline-delimited JSON-RPC 2.0 to a child process with hard timeouts), or
//!     - Streamable `http://` / `https://` (reusing `llm::http_post_json` + pure-Rust `rustls`,
//!       supporting `Authorization: Bearer`, `Mcp-Session-Id`, JSON and `text/event-stream`).
//!
//!   All external tools are namespaced as `mcp__<server>__<tool>` and are **gated by default**
//!   through Rusty's ephemeral 60 s approval modal unless explicitly marked read-only by the user.
//! - **Server (`--mcp-server`):** Speaks MCP JSON-RPC 2.0 over stdin/stdout exposing **only**
//!   Rusty's 20 read-only diagnostic tools (mutating tools are never advertised or runnable
//!   headless without a human TUI approval gate).

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::config::McpServerConfig;
use crate::provider::sanitize;
use crate::tools::{self, GateDecision, Tier, WorkspaceCtx};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MCP_RESULT_BYTES: usize = 16_384;
const MAX_MCP_TOOLS_PER_SERVER: usize = 64;

/// A discovered tool from an external MCP server.
#[derive(Clone, Debug)]
pub struct McpToolDef {
    /// OpenAI-safe qualified name exposed to the LLM: `mcp__<server>__<tool>`.
    pub qualified_name: String,
    /// Server key from `[mcp_servers.<server>]`.
    pub server: String,
    /// Original tool name on the remote MCP server.
    pub tool_name: String,
    /// Sanitized human-readable description.
    pub description: String,
    /// JSON Schema object for the tool's input parameters.
    pub input_schema: Value,
    /// True ONLY if explicitly opted into read-only by the operator in `config.toml`.
    pub read_only: bool,
}

/// Per-server discovery outcome (shown in `get_llm_status` / diagnostics).
#[derive(Clone, Debug)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: String,
    pub tool_count: usize,
    pub read_only: bool,
    pub error: Option<String>,
}

/// Result of executing one MCP `tools/call`.
#[derive(Clone, Debug)]
pub struct McpCallOutcome {
    pub is_error: bool,
    pub text: String,
}

/// Validate a configured MCP server key (`[mcp_servers.<name>]`).
pub fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Build an OpenAI-safe qualified tool name (`mcp__<server>__<tool>`).
pub fn qualified_tool_name(server: &str, tool: &str) -> String {
    let clean_tool: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    format!("mcp__{server}__{clean_tool}")
}

/// Expand `$VAR` references in configured MCP child env values from the current environment.
fn expand_env_value(raw: &str) -> Option<String> {
    if let Some(var) = raw.strip_prefix('$')
        && !var.is_empty()
        && var
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return std::env::var(var).ok().filter(|v| !v.is_empty());
    }
    Some(raw.to_string())
}

fn resolve_server_bearer(cfg: &McpServerConfig) -> Option<String> {
    let var = cfg.api_key_env.as_deref()?.trim();
    if var.is_empty() {
        return None;
    }
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Stdio JSON-RPC 2.0 MCP Client (short-lived session per request/discovery
// with strict timeout & clean child reap so hung servers never leak zombies).
// ---------------------------------------------------------------------------

struct StdioSession {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<String>,
    next_id: u64,
}

impl StdioSession {
    fn spawn(cfg: &McpServerConfig) -> Result<Self> {
        let Some(cmd_bin) = cfg.command.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            bail!("MCP stdio server is missing `command`");
        };
        let mut cmd = Command::new(cmd_bin);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in &cfg.env {
            if let Some(expanded) = expand_env_value(v) {
                cmd.env(k, expanded);
            }
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn MCP server `{}`", sanitize(cmd_bin)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("MCP server stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("MCP server stdout unavailable"))?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES) {
                let trimmed = line.trim();
                if !trimmed.is_empty() && tx.send(trimmed.to_string()).is_err() {
                    break;
                }
            }
        });
        let mut sess = Self {
            child,
            stdin,
            rx,
            next_id: 1,
        };
        sess.initialize()?;
        Ok(sess)
    }

    fn send_json(&mut self, msg: &Value) -> Result<()> {
        let line = serde_json::to_string(msg)?;
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                bail!("MCP server timed out waiting for `{method}`");
            }
            let line = self
                .rx
                .recv_timeout(rem)
                .map_err(|_| anyhow!("MCP server closed stdout or timed out on `{method}`"))?;
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                // Ignore non-JSON log noise if a server printed to stdout.
                continue;
            };
            if v.get("id").and_then(|x| x.as_u64()) != Some(id) {
                continue;
            }
            if let Some(err) = v.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|s| s.as_str())
                    .unwrap_or("MCP JSON-RPC error");
                bail!("MCP error on `{method}`: {}", sanitize(msg));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn initialize(&mut self) -> Result<()> {
        let _ = self.request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "rusty-commander",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            MCP_CALL_TIMEOUT,
        )?;
        let _ = self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        }));
        Ok(())
    }
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Streamable HTTP / HTTPS JSON-RPC 2.0 MCP Client
// ---------------------------------------------------------------------------

struct HttpSession {
    url: String,
    bearer: Option<String>,
    session_id: Option<String>,
    next_id: u64,
}

impl HttpSession {
    fn connect(cfg: &McpServerConfig) -> Result<Self> {
        let Some(url) = cfg.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            bail!("MCP HTTP server is missing `url`");
        };
        let mut sess = Self {
            url: url.to_string(),
            bearer: resolve_server_bearer(cfg),
            session_id: None,
            next_id: 1,
        };
        sess.initialize()?;
        Ok(sess)
    }

    fn post_rpc(&mut self, body: &Value, expect_response: bool) -> Result<Option<Value>> {
        let bytes = serde_json::to_vec(body)?;
        let reply = crate::llm::http_post_json(
            &self.url,
            &bytes,
            self.bearer.as_deref(),
            self.session_id.as_deref(),
            MCP_CALL_TIMEOUT,
        )?;
        if let Some(sid) = reply.mcp_session_id {
            self.session_id = Some(sid);
        }
        if !(200..300).contains(&reply.status) {
            let detail = String::from_utf8_lossy(&reply.body);
            let first = detail.lines().next().unwrap_or("").trim();
            bail!("MCP HTTP {}: {}", reply.status, sanitize(first));
        }
        if !expect_response || reply.status == 202 || reply.body.is_empty() {
            return Ok(None);
        }
        let ct = reply
            .content_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        if ct.contains("text/event-stream") {
            let text = String::from_utf8_lossy(&reply.body);
            let mut last_json = None;
            for line in text.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let trimmed = data.trim();
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        last_json = Some(v);
                    }
                }
            }
            return Ok(last_json);
        }
        let parsed: Value =
            serde_json::from_slice(&reply.body).context("invalid JSON from MCP HTTP endpoint")?;
        Ok(Some(parsed))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let resp = self
            .post_rpc(
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": method,
                    "params": params,
                }),
                true,
            )?
            .ok_or_else(|| anyhow!("MCP HTTP server returned empty body for `{method}`"))?;
        if let Some(err) = resp.get("error") {
            let msg = err
                .get("message")
                .and_then(|s| s.as_str())
                .unwrap_or("MCP JSON-RPC error");
            bail!("MCP error on `{method}`: {}", sanitize(msg));
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    fn initialize(&mut self) -> Result<()> {
        let _ = self.request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "rusty-commander",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )?;
        let _ = self.post_rpc(
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
            }),
            false,
        );
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// High-level discovery & tool execution
// ---------------------------------------------------------------------------

fn parse_tools_list(server: &str, cfg: &McpServerConfig, result: &Value) -> Vec<McpToolDef> {
    let Some(arr) = result.get("tools").and_then(|t| t.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr.iter().take(MAX_MCP_TOOLS_PER_SERVER) {
        let Some(tool_name) = entry.get("name").and_then(|s| s.as_str()) else {
            continue;
        };
        if tool_name.trim().is_empty() {
            continue;
        }
        let desc = entry
            .get("description")
            .and_then(|s| s.as_str())
            .unwrap_or("External MCP tool");
        let schema = entry
            .get("inputSchema")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        // Fail-closed: only treat as read-only when explicitly opted in via config.
        let read_only = cfg.read_only || cfg.read_only_tools.iter().any(|t| t == tool_name);
        out.push(McpToolDef {
            qualified_name: qualified_tool_name(server, tool_name),
            server: server.to_string(),
            tool_name: tool_name.to_string(),
            description: format!("[MCP:{server}] {}", sanitize(desc)),
            input_schema: schema,
            read_only,
        });
    }
    out
}

fn discover_one_server(
    name: &str,
    cfg: &McpServerConfig,
) -> (Vec<McpToolDef>, McpServerStatus) {
    let transport = if cfg.command.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        "stdio".to_string()
    } else if cfg.url.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        "http".to_string()
    } else {
        return (
            Vec::new(),
            McpServerStatus {
                name: name.to_string(),
                transport: "invalid".into(),
                tool_count: 0,
                read_only: cfg.read_only,
                error: Some("neither `command` nor `url` is configured".into()),
            },
        );
    };

    let list_res = if transport == "stdio" {
        StdioSession::spawn(cfg).and_then(|mut s| s.request("tools/list", json!({}), MCP_CALL_TIMEOUT))
    } else {
        HttpSession::connect(cfg).and_then(|mut s| s.request("tools/list", json!({})))
    };

    match list_res {
        Ok(res) => {
            let tools = parse_tools_list(name, cfg, &res);
            let status = McpServerStatus {
                name: name.to_string(),
                transport,
                tool_count: tools.len(),
                read_only: cfg.read_only,
                error: None,
            };
            (tools, status)
        }
        Err(e) => (
            Vec::new(),
            McpServerStatus {
                name: name.to_string(),
                transport,
                tool_count: 0,
                read_only: cfg.read_only,
                error: Some(sanitize(&e.to_string())),
            },
        ),
    }
}

/// Extract text content from an MCP `tools/call` result, capped to `MAX_MCP_RESULT_BYTES`.
fn parse_call_result(res: &Value) -> McpCallOutcome {
    let is_error = res
        .get("isError")
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    let mut parts = Vec::new();
    if let Some(arr) = res.get("content").and_then(|c| c.as_array()) {
        for item in arr {
            if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                parts.push(t.to_string());
            } else if let Some(uri) = item.pointer("/resource/uri").and_then(|s| s.as_str()) {
                let text = item
                    .pointer("/resource/text")
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                if text.is_empty() {
                    parts.push(format!("[resource: {uri}]"));
                } else {
                    parts.push(format!("[resource: {uri}]\n{text}"));
                }
            } else {
                parts.push(item.to_string());
            }
        }
    }
    let mut text = if parts.is_empty() {
        res.to_string()
    } else {
        parts.join("\n")
    };
    if text.len() > MAX_MCP_RESULT_BYTES {
        let mut end = MAX_MCP_RESULT_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n…[truncated at 16 KiB]");
    }
    McpCallOutcome { is_error, text }
}

/// Execute a single MCP tool call against `cfg`.
pub fn call_tool(
    cfg: &McpServerConfig,
    tool_name: &str,
    arguments: &Value,
) -> Result<McpCallOutcome> {
    let params = json!({
        "name": tool_name,
        "arguments": arguments,
    });
    let res = if cfg.command.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        let mut sess = StdioSession::spawn(cfg)?;
        sess.request("tools/call", params, MCP_CALL_TIMEOUT)?
    } else if cfg.url.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        let mut sess = HttpSession::connect(cfg)?;
        sess.request("tools/call", params)?
    } else {
        bail!("MCP server has neither `command` nor `url`");
    };
    Ok(parse_call_result(&res))
}

#[derive(Default)]
struct McpState {
    configs: BTreeMap<String, McpServerConfig>,
    tools: Vec<McpToolDef>,
    statuses: Vec<McpServerStatus>,
}

/// Shared, thread-safe registry of discovered external MCP tools.
#[derive(Clone, Default)]
pub struct McpRegistry {
    inner: Arc<Mutex<McpState>>,
}

impl McpRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Discover all enabled MCP servers in parallel and replace the registry snapshot.
    pub fn discover_sync(&self, servers: &BTreeMap<String, McpServerConfig>) {
        let enabled: Vec<(String, McpServerConfig)> = servers
            .iter()
            .filter(|(name, cfg)| cfg.enabled && valid_server_name(name))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if enabled.is_empty() {
            if let Ok(mut st) = self.inner.lock() {
                st.configs.clear();
                st.tools.clear();
                st.statuses.clear();
            }
            return;
        }
        let results: Vec<(Vec<McpToolDef>, McpServerStatus)> = std::thread::scope(|s| {
            let handles: Vec<_> = enabled
                .iter()
                .map(|(name, cfg)| s.spawn(move || discover_one_server(name, cfg)))
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect()
        });
        let mut all_tools = Vec::new();
        let mut all_statuses = Vec::new();
        for (tools, status) in results {
            all_tools.extend(tools);
            all_statuses.push(status);
        }
        all_statuses.sort_by(|a, b| a.name.cmp(&b.name));
        if let Ok(mut st) = self.inner.lock() {
            st.configs = enabled.into_iter().collect();
            st.tools = all_tools;
            st.statuses = all_statuses;
        }
    }

    /// Spawn non-blocking background discovery so opening `Agent` never stalls the TUI.
    pub fn discover_in_background(&self, servers: BTreeMap<String, McpServerConfig>) {
        let reg = self.clone();
        std::thread::spawn(move || {
            reg.discover_sync(&servers);
        });
    }

    /// Convert all discovered external MCP tools into OpenAI function-calling schemas.
    pub fn openai_tool_schemas(&self) -> Vec<Value> {
        let Ok(st) = self.inner.lock() else {
            return Vec::new();
        };
        st.tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.qualified_name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                })
            })
            .collect()
    }

    /// Look up a qualified external MCP tool (`mcp__<server>__<tool>`).
    pub fn lookup(&self, qualified_name: &str) -> Option<(McpToolDef, McpServerConfig)> {
        let st = self.inner.lock().ok()?;
        let def = st
            .tools
            .iter()
            .find(|t| t.qualified_name == qualified_name)?
            .clone();
        let cfg = st.configs.get(&def.server)?.clone();
        Some((def, cfg))
    }

    /// Snapshot of connected/failed MCP servers for diagnostics and status lines.
    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.inner
            .lock()
            .map(|st| st.statuses.clone())
            .unwrap_or_default()
    }

    pub fn tool_count(&self) -> usize {
        self.inner.lock().map(|st| st.tools.len()).unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Read-Only MCP Server (`rusty-commander --mcp-server`)
// ---------------------------------------------------------------------------

/// Build MCP `tools/list` entries for ONLY Rusty's 20 read-only diagnostic tools.
pub fn readonly_mcp_tool_list() -> Vec<Value> {
    tools::tool_schemas_ref()
        .iter()
        .filter_map(|entry| {
            let func = entry.get("function")?;
            let name = func.get("name")?.as_str()?;
            if tools::tier_of_tool(name) != Tier::ReadOnly {
                return None;
            }
            let desc = func
                .get("description")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let input_schema = func
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(json!({
                "name": name,
                "description": desc,
                "inputSchema": input_schema,
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false,
                }
            }))
        })
        .collect()
}

/// Handle one JSON-RPC 2.0 line for `rusty-commander --mcp-server`.
/// Returns `None` for valid notifications (no response required).
pub fn handle_server_request(line: &str, ctx: &WorkspaceCtx) -> Option<String> {
    let err_resp = |id: Value, code: i64, msg: String| -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        })
        .to_string()
    };
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(err_resp(Value::Null, -32700, format!("Parse error: {e}"))),
    };
    // JSON-RPC 2.0 requires a JSON object (`[]`, scalars, or `null` are Invalid Request).
    let Some(obj) = req.as_object() else {
        return Some(err_resp(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON-RPC 2.0 request object".into(),
        ));
    };
    let resp_id = match obj.get("id") {
        Some(v) if v.is_string() || v.is_number() || v.is_null() => v.clone(),
        Some(_) => {
            return Some(err_resp(
                Value::Null,
                -32600,
                "Invalid Request: `id` must be string, number, or null".into(),
            ));
        }
        None => Value::Null,
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(err_resp(
            resp_id,
            -32600,
            "Invalid Request: `jsonrpc` must be \"2.0\"".into(),
        ));
    }
    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    else {
        return Some(err_resp(
            resp_id,
            -32600,
            "Invalid Request: `method` must be a non-empty string".into(),
        ));
    };
    let params = match obj.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return Some(err_resp(
                resp_id,
                -32602,
                "Invalid params: `params` must be an object".into(),
            ));
        }
    };

    // Valid JSON-RPC 2.0 notifications (no `id` member) expect no response.
    let id = obj.get("id")?.clone();

    let resp = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "rusty-commander",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        }),
        "ping" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": readonly_mcp_tool_list()
            }
        }),
        "tools/call" => {
            let Some(tool_name) = params
                .get("name")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
            else {
                return Some(err_resp(
                    id,
                    -32602,
                    "Invalid params: `tools/call` requires a non-empty string `name`".into(),
                ));
            };
            let args_val = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    return Some(err_resp(
                        id,
                        -32602,
                        "Invalid params: `arguments` must be an object".into(),
                    ));
                }
            };
            let raw_args = args_val.to_string();
            let result = match tools::evaluate("mcp-srv", tool_name, &raw_args, ctx) {
                GateDecision::AllowReadOnly { plan, .. } => {
                    let exec = tools::execute_read_only(plan);
                    json!({
                        "content": [{ "type": "text", "text": exec.result_json }],
                        "isError": !exec.ok,
                    })
                }
                GateDecision::RequireApproval(_) => json!({
                    "content": [{
                        "type": "text",
                        "text": format!("fail-closed: `{}` is a mutating tool and is disabled in headless --mcp-server mode", sanitize(tool_name))
                    }],
                    "isError": true,
                }),
                GateDecision::Deny { code, reason, .. } => json!({
                    "content": [{ "type": "text", "text": format!("{code}: {reason}") }],
                    "isError": true,
                }),
            };
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            })
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {}", sanitize(other))
            }
        }),
    };
    Some(resp.to_string())
}

/// Hard cap on one stdio JSON-RPC line so a misbehaving MCP peer cannot OOM the process.
const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    use std::io::Read;
    let mut raw = Vec::new();
    let n = reader.take((max_bytes + 1) as u64).read_until(b'\n', &mut raw)?;
    if n == 0 {
        return Ok(None);
    }
    if raw.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("JSON-RPC line exceeded {max_bytes} byte safety cap"),
        ));
    }
    Ok(Some(String::from_utf8_lossy(&raw).into_owned()))
}

/// Entry point for `rusty-commander --mcp-server`: serve read-only tools over stdio JSON-RPC 2.0.
pub fn run_mcp_server() -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let host = crate::ticker::hostname();
    let ctx = WorkspaceCtx {
        host,
        default_dir: cwd.clone(),
        left_summary: format!("Files ({})", cwd.display()),
        right_summary: "headless --mcp-server".into(),
        active_side: 0,
        use_trash: false,
        caps: crate::caps::Caps::default(),
        llm: tools::LlmStatusCtx::default(),
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut out = stdout.lock();
    while let Some(line) = read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES)? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(reply) = handle_server_request(trimmed, &ctx) {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_ctx(dir: &std::path::Path) -> WorkspaceCtx {
        WorkspaceCtx {
            host: "test-host".into(),
            default_dir: dir.to_path_buf(),
            left_summary: "Files".into(),
            right_summary: "Agent".into(),
            active_side: 0,
            use_trash: false,
            caps: crate::caps::Caps::default(),
            llm: tools::LlmStatusCtx::default(),
        }
    }

    #[test]
    fn mcp_server_exposes_only_readonly_tools_and_blocks_mutations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "hello from mcp\n").unwrap();
        let ctx = test_ctx(dir.path());

        // 1. initialize
        let init_raw = handle_server_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &ctx,
        )
        .unwrap();
        let init: Value = serde_json::from_str(&init_raw).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "rusty-commander");
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        // 2. notification produces no response
        assert!(
            handle_server_request(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &ctx
            )
            .is_none()
        );

        // 3. tools/list returns ONLY the 20 read-only tools — never mutating tools
        let list_raw = handle_server_request(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            &ctx,
        )
        .unwrap();
        let list: Value = serde_json::from_str(&list_raw).unwrap();
        let tools_arr = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools_arr.len(), 20);
        let listed_names: HashSet<&str> = tools_arr
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        let expected_names: HashSet<&str> = [
            "get_workspace_context",
            "list_files",
            "find_files",
            "search_file_content",
            "read_file",
            "get_system_summary",
            "list_processes",
            "get_disk_usage",
            "get_service_status",
            "tail_service_logs",
            "list_containers",
            "tail_container_logs",
            "get_gpu_status",
            "get_llm_status",
            "get_network_interfaces",
            "list_listening_ports",
            "list_k8s_workloads",
            "tail_k8s_pod_logs",
            "list_durable_jobs",
            "inspect_archive",
        ]
        .into_iter()
        .collect();
        assert_eq!(listed_names, expected_names);
        for t in tools_arr {
            let name = t["name"].as_str().unwrap();
            assert_eq!(
                tools::tier_of_tool(name),
                Tier::ReadOnly,
                "mutating tool leaked into --mcp-server: {name}"
            );
            assert_eq!(t["annotations"]["readOnlyHint"], true);
        }

        // 3b. JSON-RPC 2.0 conformance (-32600 Invalid Request & -32602 Invalid params)
        for bad in [
            "[]",
            "42",
            "\"hello\"",
            "null",
            r#"{"jsonrpc":"1.0","id":10,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":11}"#,
            r#"{"jsonrpc":"2.0","id":12,"method":123}"#,
            r#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#,
        ] {
            let raw = handle_server_request(bad, &ctx).expect("must reply with -32600");
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["error"]["code"], -32600, "for {bad}: {v}");
        }
        for bad_params in [
            r#"{"jsonrpc":"2.0","id":20,"method":"tools/list","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"read_file","arguments":"bad"}}"#,
        ] {
            let raw = handle_server_request(bad_params, &ctx).expect("must reply with -32602");
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["error"]["code"], -32602, "for {bad_params}: {v}");
        }

        // 4. tools/call on read_file works cleanly
        let read_raw = handle_server_request(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"hello.txt"}}}"#,
            &ctx,
        )
        .unwrap();
        let read_v: Value = serde_json::from_str(&read_raw).unwrap();
        assert_eq!(read_v["result"]["isError"], false);
        let text = read_v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("hello from mcp"), "{text}");

        // 5. tools/call on delete_path fails closed
        let del_raw = handle_server_request(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"delete_path","arguments":{"path":"hello.txt"}}}"#,
            &ctx,
        )
        .unwrap();
        let del_v: Value = serde_json::from_str(&del_raw).unwrap();
        assert_eq!(del_v["result"]["isError"], true);
        let err_txt = del_v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(err_txt.contains("fail-closed"), "{err_txt}");
        assert!(dir.path().join("hello.txt").exists(), "file must remain untouched");
    }

    #[test]
    fn mcp_stdio_client_discovers_gates_and_executes_tools() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock_mcp.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1"}}}\n'
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ping","description":"Check health","inputSchema":{"type":"object","properties":{}}},{"name":"deploy","description":"Deploy release","inputSchema":{"type":"object","properties":{"env":{"type":"string"}}}}]}}\n'
      ;;
    *'"method":"tools/call"'*'"name":"ping"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"pong-ok"}],"isError":false}}\n'
      ;;
    *'"method":"tools/call"'*'"name":"deploy"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"deployed-staging"}],"isError":false}}\n'
      ;;
  esac
done
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut servers = BTreeMap::new();
        servers.insert(
            "demo".into(),
            McpServerConfig {
                enabled: true,
                command: Some(script.display().to_string()),
                args: vec![],
                env: BTreeMap::new(),
                url: None,
                api_key_env: None,
                read_only: false,
                read_only_tools: vec!["ping".into()],
            },
        );

        let reg = McpRegistry::new();
        reg.discover_sync(&servers);
        assert_eq!(reg.tool_count(), 2);
        let schemas = reg.openai_tool_schemas();
        assert_eq!(schemas.len(), 2);

        let ctx = test_ctx(dir.path());

        // Unknown MCP tool fails closed.
        assert!(matches!(
            tools::evaluate_with_mcp("c0", "mcp__demo__unknown", "{}", &ctx, Some(&reg)),
            GateDecision::Deny {
                code: "UNKNOWN_TOOL",
                ..
            }
        ));

        // Allowlisted read-only tool runs without gating.
        let GateDecision::AllowReadOnly { plan, .. } =
            tools::evaluate_with_mcp("c1", "mcp__demo__ping", "{}", &ctx, Some(&reg))
        else {
            panic!("expected AllowReadOnly for allowlisted mcp__demo__ping");
        };
        let ro_exec = tools::execute_read_only(plan);
        assert!(ro_exec.ok, "{}", ro_exec.summary);
        assert!(ro_exec.result_json.contains("pong-ok"), "{}", ro_exec.result_json);

        // Non-allowlisted tool MUST open approval gate with JSON args preview.
        let GateDecision::RequireApproval(approval) = tools::evaluate_with_mcp(
            "c2",
            "mcp__demo__deploy",
            r#"{"env":"staging"}"#,
            &ctx,
            Some(&reg),
        ) else {
            panic!("expected RequireApproval for gated mcp__demo__deploy");
        };
        assert!(
            approval
                .content_preview(10)
                .unwrap_or_default()
                .contains("staging")
        );
        let mut used = HashSet::new();
        let gated_exec = tools::execute_approved(&mut used, &approval);
        assert!(gated_exec.ok, "{}", gated_exec.summary);
        assert!(
            gated_exec.result_json.contains("deployed-staging"),
            "{}",
            gated_exec.result_json
        );
    }

    #[test]
    fn mcp_http_client_handles_session_id_json_and_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_thread = std::thread::spawn(move || {
            // Expect 6 requests:
            // discover: initialize, notifications/initialized, tools/list
            // call_tool: initialize, notifications/initialized, tools/call (SSE response)
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if expected_total.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                    if let Some(tot) = expected_total
                        && raw.len() >= tot
                    {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                let resp = if req.contains("\"method\":\"initialize\"") {
                    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else if req.contains("notifications/initialized") {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else if req.contains("\"method\":\"tools/list\"") {
                    assert!(req.contains("Mcp-Session-Id: sess-42"), "missing session header: {req}");
                    let body = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"query_prom","description":"Run PromQL","inputSchema":{"type":"object","properties":{"q":{"type":"string"}}}}]}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    assert!(req.contains("Mcp-Session-Id: sess-42"), "missing session header: {req}");
                    let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"up=1\"}],\"isError\":false}}\n\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let cfg = McpServerConfig {
            enabled: true,
            command: None,
            args: vec![],
            env: BTreeMap::new(),
            url: Some(format!("http://{addr}/mcp")),
            api_key_env: None,
            read_only: true,
            read_only_tools: vec![],
        };
        let mut servers = BTreeMap::new();
        servers.insert("prom".into(), cfg.clone());

        let reg = McpRegistry::new();
        reg.discover_sync(&servers);
        assert_eq!(reg.tool_count(), 1);
        let (def, _) = reg.lookup("mcp__prom__query_prom").unwrap();
        assert!(def.read_only);

        let out = call_tool(&cfg, "query_prom", &json!({"q": "up"})).unwrap();
        assert!(!out.is_error);
        assert_eq!(out.text, "up=1");

        server_thread.join().unwrap();
    }

    #[test]
    fn mcp_config_round_trips_through_toml_and_stays_omitted_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Empty mcp_servers does not clutter config.toml
        let def_cfg = crate::config::Config::default();
        let store = crate::config::Store {
            path: path.clone(),
            broken: None,
        };
        store.save(&def_cfg).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("mcp_servers"), "empty mcp_servers should be omitted");

        // Configured stdio + HTTP servers round-trip faithfully
        let mut cfg = crate::config::Config::default();
        cfg.mcp_servers.insert(
            "prom".into(),
            McpServerConfig {
                enabled: true,
                url: Some("https://mcp.example.internal/mcp".into()),
                api_key_env: Some("PROM_MCP_TOKEN".into()),
                read_only: true,
                ..Default::default()
            },
        );
        store.save(&cfg).unwrap();
        let (loaded, st) = crate::config::Store::load(path);
        assert!(st.broken.is_none());
        assert_eq!(loaded.mcp_servers, cfg.mcp_servers);
    }
}
