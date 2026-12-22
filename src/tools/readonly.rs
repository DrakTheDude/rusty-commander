//! Execution of read-only inspection tools (`ReadOnlyPlan`).

use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::caps::output_within;
use crate::provider::sanitize;

use super::policy::*;
use super::{MAX_READ_BYTES, ReadOnlyPlan, ToolExecution};

fn format_system_time(t: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn attach_file_meta(obj: &mut serde_json::Map<String, Value>, meta: &fs::Metadata) {
    if let Ok(m) = meta.modified() {
        obj.insert("modified".into(), json!(format_system_time(m)));
    }
    if let Ok(c) = meta.created() {
        obj.insert("created".into(), json!(format_system_time(c)));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        obj.insert(
            "mode".into(),
            json!(format!("{:04o}", meta.permissions().mode() & 0o7777)),
        );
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
                let path = entry.path();
                if sensitive_read_path_reason(&path).is_some() {
                    continue;
                }
                let meta = fs::symlink_metadata(&path).ok();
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
                rows.push((is_dir, name, kind, size, meta));
            }
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let total = rows.len();
            let truncated = total > limit;
            let entries: Vec<Value> = rows
                .into_iter()
                .take(limit)
                .map(|(_, name, kind, size, meta)| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("name".into(), json!(name));
                    obj.insert("kind".into(), json!(kind));
                    obj.insert("bytes".into(), json!(size));
                    if let Some(m) = &meta {
                        attach_file_meta(&mut obj, m);
                    }
                    Value::Object(obj)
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
                    if sensitive_read_path_reason(&path).is_some() {
                        continue;
                    }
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
                        let mut obj = serde_json::Map::new();
                        obj.insert("path".into(), json!(path.display().to_string()));
                        obj.insert("rel".into(), json!(rel));
                        obj.insert(
                            "kind".into(),
                            json!(if is_link {
                                "link"
                            } else if is_dir {
                                "dir"
                            } else {
                                "file"
                            }),
                        );
                        obj.insert(
                            "bytes".into(),
                            json!(if is_dir || is_link { 0 } else { meta.len() }),
                        );
                        attach_file_meta(&mut obj, &meta);
                        matches.push(Value::Object(obj));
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
        ReadOnlyPlan::SearchFileContent {
            root,
            query,
            glob,
            case_sensitive,
            max_matches,
        } => {
            use std::os::unix::fs::MetadataExt;
            const MAX_FILES: usize = 3_000;
            const MAX_FILE_BYTES: usize = 512 * 1024;
            const MAX_SCAN_TIME: Duration = Duration::from_secs(4);

            let needle = if case_sensitive {
                query.clone()
            } else {
                query.to_lowercase()
            };
            let started = Instant::now();
            let mut matches: Vec<Value> = Vec::new();
            let mut files_scanned = 0usize;
            let mut truncated = false;

            let scan_one = |path: &std::path::Path,
                            matches: &mut Vec<Value>,
                            truncated: &mut bool| {
                let Ok((bytes, _)) = read_bounded_file(path, MAX_FILE_BYTES) else {
                    return;
                };
                let probe = &bytes[..bytes.len().min(4096)];
                if probe.contains(&0) {
                    return; // skip binary files
                }
                let text = String::from_utf8_lossy(&bytes);
                for (lineno, line) in text.lines().enumerate() {
                    let hit = if case_sensitive {
                        line.contains(&needle)
                    } else {
                        line.to_lowercase().contains(&needle)
                    };
                    if hit {
                        let snippet: String = line.trim().chars().take(180).collect();
                        matches.push(json!({
                            "path": path.display().to_string(),
                            "line": lineno + 1,
                            "text": sanitize(&snippet),
                        }));
                        if matches.len() >= max_matches {
                            *truncated = true;
                            break;
                        }
                    }
                }
            };

            match fs::symlink_metadata(&root) {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                    files_scanned = 1;
                    scan_one(&root, &mut matches, &mut truncated);
                }
                Ok(meta) if meta.is_dir() => {
                    let dev = meta.dev();
                    let mut stack = vec![root.clone()];
                    'walk: while let Some(dir) = stack.pop() {
                        if started.elapsed() >= MAX_SCAN_TIME || files_scanned >= MAX_FILES {
                            truncated = true;
                            break;
                        }
                        let Ok(rd) = fs::read_dir(&dir) else {
                            continue;
                        };
                        let mut ents: Vec<_> = rd.flatten().collect();
                        ents.sort_by_key(|e| e.file_name());
                        let mut subdirs = Vec::new();
                        for ent in ents {
                            if started.elapsed() >= MAX_SCAN_TIME || files_scanned >= MAX_FILES {
                                truncated = true;
                                break 'walk;
                            }
                            let name = ent.file_name().to_string_lossy().into_owned();
                            let p = ent.path();
                            if sensitive_read_path_reason(&p).is_some() {
                                continue;
                            }
                            let Ok(m) = fs::symlink_metadata(&p) else {
                                continue;
                            };
                            if m.file_type().is_symlink() || m.dev() != dev {
                                continue;
                            }
                            if m.is_dir() {
                                if !matches!(
                                    name.as_str(),
                                    ".git" | "target" | "node_modules" | ".venv" | "__pycache__"
                                ) {
                                    subdirs.push(p);
                                }
                                continue;
                            }
                            if !m.is_file() {
                                continue;
                            }
                            if let Some(g) = &glob
                                && !crate::provider::find::name_matches(g, &name)
                            {
                                continue;
                            }
                            files_scanned += 1;
                            scan_one(&p, &mut matches, &mut truncated);
                            if matches.len() >= max_matches {
                                truncated = true;
                                break 'walk;
                            }
                        }
                        for sd in subdirs.into_iter().rev() {
                            stack.push(sd);
                        }
                    }
                }
                Ok(_) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("{} is not a regular file or folder", sanitize(&root.display().to_string())),
                        result_json: json!({"status": "error", "error": "unsupported path type"}).to_string(),
                        postconditions: vec![],
                    };
                }
                Err(e) => {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("search failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    };
                }
            }

            let count = matches.len();
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!(
                    "grep `{}` in {} ({count} match{} across {files_scanned} files{})",
                    sanitize(&query),
                    sanitize(&root.display().to_string()),
                    if count == 1 { "" } else { "es" },
                    if truncated { ", truncated" } else { "" }
                ),
                result_json: json!({
                    "status": "ok",
                    "root": root.display().to_string(),
                    "query": query,
                    "files_scanned": files_scanned,
                    "truncated": truncated,
                    "matches": matches,
                })
                .to_string(),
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
            #[cfg(not(target_os = "macos"))]
            let (loadavg, mem_total_mb, mem_avail_mb, swap_total_mb, swap_free_mb) = {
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
                (
                    loadavg,
                    kb("MemTotal:") / 1024,
                    kb("MemAvailable:") / 1024,
                    kb("SwapTotal:") / 1024,
                    kb("SwapFree:") / 1024,
                )
            };
            #[cfg(target_os = "macos")]
            let (loadavg, mem_total_mb, mem_avail_mb, swap_total_mb, swap_free_mb) =
                crate::provider::perf::macos_system_summary();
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
            #[cfg(not(target_os = "macos"))]
            {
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
            #[cfg(target_os = "macos")]
            {
                match crate::provider::services::macos_resolve_target(&unit) {
                    Some((domain, target, props)) => {
                        let state = props
                            .get("state")
                            .cloned()
                            .unwrap_or_else(|| "unknown".into());
                        let pid = props.get("pid").cloned().unwrap_or_else(|| "0".into());
                        let active = if state == "running" || pid != "0" {
                            "active"
                        } else {
                            "inactive"
                        };
                        let mut map = serde_json::Map::new();
                        map.insert("Id".into(), Value::String(unit.clone()));
                        map.insert("Domain".into(), Value::String(domain));
                        map.insert("Target".into(), Value::String(target));
                        map.insert("LoadState".into(), Value::String("loaded".into()));
                        map.insert("ActiveState".into(), Value::String(active.into()));
                        map.insert("SubState".into(), Value::String(state.clone()));
                        map.insert("MainPID".into(), Value::String(pid));
                        for (k, out_k) in [
                            ("type", "Type"),
                            ("path", "FragmentPath"),
                            ("program", "Program"),
                            ("runs", "Runs"),
                            ("last exit code", "LastExitCode"),
                        ] {
                            if let Some(v) = props.get(k) {
                                map.insert(out_k.into(), Value::String(v.clone()));
                            }
                        }
                        let v = json!({
                            "status": "ok",
                            "unit": unit,
                            "protected": is_protected_unit(&unit),
                            "properties": map,
                            "stderr": "",
                        });
                        ToolExecution {
                            ok: true,
                            mutated: false,
                            summary: format!("{} ({state})", sanitize(&unit)),
                            result_json: v.to_string(),
                            postconditions: vec![],
                        }
                    }
                    None => ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("launchd service not found: {}", sanitize(&unit)),
                        result_json: json!({
                            "status": "error",
                            "unit": unit,
                            "protected": is_protected_unit(&unit),
                            "error": format!("service `{}` not found in user or system launchd domain", unit),
                        })
                        .to_string(),
                        postconditions: vec![],
                    },
                }
            }
        }
        ReadOnlyPlan::TailServiceLogs { unit, lines } => {
            #[cfg(not(target_os = "macos"))]
            {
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
            #[cfg(target_os = "macos")]
            {
                let program = crate::provider::services::macos_resolve_target(&unit)
                    .and_then(|(_, _, props)| props.get("program").cloned());
                match crate::provider::services::macos_read_service_logs(
                    &unit,
                    program.as_deref(),
                    lines,
                    "1h",
                ) {
                    Ok(text) => {
                        let clipped: String = text.chars().take(MAX_READ_BYTES).collect();
                        let count = clipped.lines().count();
                        let v = json!({
                            "status": "ok",
                            "unit": unit,
                            "lines": count,
                            "logs": clipped,
                            "stderr": "",
                        });
                        ToolExecution {
                            ok: true,
                            mutated: false,
                            summary: format!("{} ({count} log lines)", sanitize(&unit)),
                            result_json: v.to_string(),
                            postconditions: vec![],
                        }
                    }
                    Err(e) => ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("log show failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    },
                }
            }
        }
        ReadOnlyPlan::ListContainers { all, view } => {
            if view == "images" {
                let mut cmd = Command::new("docker");
                cmd.args([
                    "images",
                    "--format",
                    "{{.Repository}}\t{{.Tag}}\t{{.ID}}\t{{.Size}}\t{{.CreatedSince}}",
                ]);
                return match output_within(&mut cmd, Duration::from_secs(5)) {
                    Ok(o) if o.status.success() => {
                        let imgs = crate::provider::containers::parse_images(
                            &String::from_utf8_lossy(&o.stdout),
                        );
                        let rows: Vec<Value> = imgs
                            .iter()
                            .take(50)
                            .map(|img| {
                                json!({
                                    "repo_tag": img.repo_tag,
                                    "id": img.id,
                                    "size": img.size,
                                    "created": img.created,
                                })
                            })
                            .collect();
                        let n = rows.len();
                        ToolExecution {
                            ok: true,
                            mutated: false,
                            summary: format!("{n} Docker image{}", if n == 1 { "" } else { "s" }),
                            result_json: json!({"status": "ok", "images": rows}).to_string(),
                            postconditions: vec![],
                        }
                    }
                    Ok(o) => {
                        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                        ToolExecution {
                            ok: false,
                            mutated: false,
                            summary: format!("docker images failed: {}", sanitize(&err)),
                            result_json: json!({"status": "error", "error": err}).to_string(),
                            postconditions: vec![],
                        }
                    }
                    Err(e) => ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("docker images failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    },
                };
            }
            if view == "volumes" {
                let mut cmd = Command::new("docker");
                cmd.args([
                    "volume",
                    "ls",
                    "--format",
                    "{{.Name}}\t{{.Driver}}\t{{.Mountpoint}}",
                ]);
                return match output_within(&mut cmd, Duration::from_secs(5)) {
                    Ok(o) if o.status.success() => {
                        let vols = crate::provider::containers::parse_volumes(
                            &String::from_utf8_lossy(&o.stdout),
                        );
                        let rows: Vec<Value> = vols
                            .iter()
                            .take(50)
                            .map(|v| {
                                json!({
                                    "name": v.name,
                                    "driver": v.driver,
                                    "mountpoint": v.mountpoint,
                                })
                            })
                            .collect();
                        let n = rows.len();
                        ToolExecution {
                            ok: true,
                            mutated: false,
                            summary: format!("{n} Docker volume{}", if n == 1 { "" } else { "s" }),
                            result_json: json!({"status": "ok", "volumes": rows}).to_string(),
                            postconditions: vec![],
                        }
                    }
                    Ok(o) => {
                        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                        ToolExecution {
                            ok: false,
                            mutated: false,
                            summary: format!("docker volume ls failed: {}", sanitize(&err)),
                            result_json: json!({"status": "error", "error": err}).to_string(),
                            postconditions: vec![],
                        }
                    }
                    Err(e) => ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("docker volume ls failed: {e}"),
                        result_json: json!({"status": "error", "error": e.to_string()}).to_string(),
                        postconditions: vec![],
                    },
                };
            }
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
            // POSIX `-P -k` works identically on GNU coreutils (Linux) and BSD df (macOS),
            // whereas `-B1` is a GNU extension rejected by macOS df.
            match output_within(
                Command::new("df").args(["-P", "-k", &p_str]),
                Duration::from_secs(3),
            ) {
                Ok(o) if o.status.success() => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    if let Some(df) = parse_df_posix_k(&stdout) {
                        let gb = |b: u64| (b as f64 / 1_073_741_824.0 * 10.0).round() / 10.0;
                        ToolExecution {
                            ok: true,
                            mutated: false,
                            summary: format!(
                                "{}: {} / {} GiB ({}, {} GiB free)",
                                df.mount,
                                gb(df.used_bytes),
                                gb(df.total_bytes),
                                df.used_pct,
                                gb(df.avail_bytes)
                            ),
                            result_json: json!({
                                "status": "ok",
                                "filesystem": df.filesystem,
                                "mount": df.mount,
                                "total_gib": gb(df.total_bytes),
                                "used_gib": gb(df.used_bytes),
                                "avail_gib": gb(df.avail_bytes),
                                "used_pct": df.used_pct,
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
            } else if matches!(
                kind.as_str(),
                "cronjobs" | "services" | "ingresses" | "configmaps"
            ) {
                match kubectl_run(
                    ctx_ref,
                    &["-n", &namespace, "get", &kind, "-o", "json"],
                    Duration::from_secs(5),
                ) {
                    Ok(raw) => {
                        let (cjs, svcs, ings, cms) =
                            crate::provider::kube::parse_secondary_resources_json(&raw);
                        let rows: Vec<Value> = match kind.as_str() {
                            "cronjobs" => cjs
                                .iter()
                                .map(|c| {
                                    json!({
                                        "kind": "cronjob",
                                        "name": c.name,
                                        "schedule": c.schedule,
                                        "suspend": c.suspend,
                                        "active": c.active,
                                        "age": c.age,
                                    })
                                })
                                .collect(),
                            "services" => svcs
                                .iter()
                                .map(|s| {
                                    json!({
                                        "kind": "service",
                                        "name": s.name,
                                        "type": s.svc_type,
                                        "cluster_ip": s.cluster_ip,
                                        "ports": s.ports,
                                        "age": s.age,
                                    })
                                })
                                .collect(),
                            "ingresses" => ings
                                .iter()
                                .map(|i| {
                                    json!({
                                        "kind": "ingress",
                                        "name": i.name,
                                        "class": i.class_name,
                                        "hosts": i.hosts,
                                        "age": i.age,
                                    })
                                })
                                .collect(),
                            _ => cms
                                .iter()
                                .map(|c| {
                                    json!({
                                        "kind": "configmap",
                                        "name": c.name,
                                        "data_keys": c.data_keys,
                                        "age": c.age,
                                    })
                                })
                                .collect(),
                        };
                        let n = rows.len();
                        ToolExecution {
                            ok: true,
                            mutated: false,
                            summary: format!("{}: {n} {kind}", sanitize(&namespace)),
                            result_json: json!({
                                "status": "ok",
                                "namespace": namespace,
                                "kind": kind,
                                "items": rows,
                            })
                            .to_string(),
                            postconditions: vec![],
                        }
                    }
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
                if kind == "all"
                    && let Ok(extra_raw) = kubectl_run(
                        ctx_ref,
                        &[
                            "-n",
                            &namespace,
                            "get",
                            "cronjobs,services,ingresses,configmaps",
                            "-o",
                            "json",
                        ],
                        Duration::from_secs(5),
                    )
                {
                    let (cjs, svcs, ings, cms) =
                        crate::provider::kube::parse_secondary_resources_json(&extra_raw);
                    for c in cjs {
                        rows.push(json!({"kind": "cronjob", "name": c.name, "schedule": c.schedule, "suspend": c.suspend, "age": c.age}));
                    }
                    for s in svcs {
                        rows.push(json!({"kind": "service", "name": s.name, "type": s.svc_type, "ports": s.ports, "age": s.age}));
                    }
                    for i in ings {
                        rows.push(json!({"kind": "ingress", "name": i.name, "hosts": i.hosts, "age": i.age}));
                    }
                    for c in cms {
                        rows.push(json!({"kind": "configmap", "name": c.name, "data_keys": c.data_keys, "age": c.age}));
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
        ReadOnlyPlan::ListDurableJobs { job_id, log_lines } => {
            let dir = crate::durable_jobs::default_dir();
            let jobs = crate::durable_jobs::list_jobs(&dir);
            if let Some(id) = job_id {
                let Some(job) = jobs.iter().find(|j| j.id == id || j.id.starts_with(&id)) else {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("durable job `{}` not found", sanitize(&id)),
                        result_json: json!({"status": "error", "error": "job not found"}).to_string(),
                        postconditions: vec![],
                    };
                };
                let tail = crate::durable_jobs::tail_log(job, log_lines);
                return ToolExecution {
                    ok: true,
                    mutated: false,
                    summary: format!(
                        "job {} ({}, {} log lines)",
                        sanitize(&job.id),
                        job.status.label(),
                        tail.len()
                    ),
                    result_json: json!({
                        "status": "ok",
                        "job": {
                            "id": job.id,
                            "label": job.label,
                            "kind": job.spec.kind(),
                            "state": job.status.label(),
                            "progress": job.progress_summary(),
                            "verdict": job.verdict,
                            "elapsed_secs": job.elapsed_secs(),
                        },
                        "log_tail": tail,
                    })
                    .to_string(),
                    postconditions: vec![],
                };
            }
            let rows: Vec<Value> = jobs
                .iter()
                .take(40)
                .map(|j| {
                    json!({
                        "id": j.id,
                        "label": j.label,
                        "kind": j.spec.kind(),
                        "state": j.status.label(),
                        "progress": j.progress_summary(),
                        "verdict": j.verdict,
                        "elapsed_secs": j.elapsed_secs(),
                    })
                })
                .collect();
            let n = rows.len();
            ToolExecution {
                ok: true,
                mutated: false,
                summary: format!("{n} durable job{}", if n == 1 { "" } else { "s" }),
                result_json: json!({"status": "ok", "jobs": rows}).to_string(),
                postconditions: vec![],
            }
        }
        ReadOnlyPlan::InspectArchive {
            archive_path,
            kind,
            subdir,
            member,
        } => {
            if let Some(mem) = member {
                let entries = match crate::archive::list_entries(&archive_path, kind) {
                    Ok(e) => e,
                    Err(e) => {
                        return ToolExecution {
                            ok: false,
                            mutated: false,
                            summary: format!("inspect archive failed: {e:#}"),
                            result_json: json!({"status": "error", "error": format!("{e:#}")}).to_string(),
                            postconditions: vec![],
                        };
                    }
                };
                let Some((clean, _)) = crate::archive::clean_member_path(&mem) else {
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: "unsafe member path".into(),
                        result_json: json!({"status": "error", "error": "unsafe member path"}).to_string(),
                        postconditions: vec![],
                    };
                };
                let raw = entries
                    .iter()
                    .find(|e| e.path == clean)
                    .map(|e| e.raw_path.clone())
                    .unwrap_or_else(|| mem.clone());
                return match crate::archive::read_member_preview(&archive_path, kind, &raw) {
                    Ok(bytes) => {
                        let is_bin = bytes[..bytes.len().min(4096)].contains(&0);
                        if is_bin {
                            ToolExecution {
                                ok: true,
                                mutated: false,
                                summary: format!("{clean} (binary, {} bytes)", bytes.len()),
                                result_json: json!({
                                    "status": "ok",
                                    "archive": archive_path.display().to_string(),
                                    "member": clean,
                                    "binary": true,
                                    "bytes": bytes.len(),
                                })
                                .to_string(),
                                postconditions: vec![],
                            }
                        } else {
                            let take = bytes.len().min(MAX_READ_BYTES);
                            let text = String::from_utf8_lossy(&bytes[..take]).into_owned();
                            ToolExecution {
                                ok: true,
                                mutated: false,
                                summary: format!("{clean} ({take} bytes)"),
                                result_json: json!({
                                    "status": "ok",
                                    "archive": archive_path.display().to_string(),
                                    "member": clean,
                                    "truncated": bytes.len() > MAX_READ_BYTES,
                                    "content": text,
                                })
                                .to_string(),
                                postconditions: vec![],
                            }
                        }
                    }
                    Err(e) => ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: format!("read member `{clean}` failed: {e:#}"),
                        result_json: json!({"status": "error", "error": format!("{e:#}")}).to_string(),
                        postconditions: vec![],
                    },
                };
            }
            match crate::archive::list_entries(&archive_path, kind) {
                Ok(all) => {
                    // For small/medium archives (<= 100 members) at root, return the full flat
                    // listing in one shot so the model doesn't burn 5+ tool turns stepping down
                    // single-child directories like usr/ -> usr/share/ -> usr/share/doc/.
                    let (rows, mode) = if subdir.is_empty() && all.len() <= 100 {
                        let rows: Vec<Value> = all
                            .iter()
                            .map(|e| {
                                json!({
                                    "path": e.path,
                                    "is_dir": e.is_dir,
                                    "size": e.size,
                                    "mode": e.mode_str,
                                })
                            })
                            .collect();
                        (rows, "flat")
                    } else {
                        let children = crate::archive::children_of(&all, &subdir);
                        let rows: Vec<Value> = children
                            .iter()
                            .take(100)
                            .map(|c| {
                                json!({
                                    "name": c.name,
                                    "path": c.full_path,
                                    "is_dir": c.is_dir,
                                    "size": c.size,
                                    "mode": c.mode_str,
                                })
                            })
                            .collect();
                        (rows, "directory")
                    };
                    let n = rows.len();
                    ToolExecution {
                        ok: true,
                        mutated: false,
                        summary: format!(
                            "{}#/{}: {n} entries ({} total)",
                            sanitize(&archive_path.display().to_string()),
                            sanitize(&subdir),
                            all.len()
                        ),
                        result_json: json!({
                            "status": "ok",
                            "archive": archive_path.display().to_string(),
                            "format": kind.label(),
                            "subdir": subdir,
                            "listing_mode": mode,
                            "total_members": all.len(),
                            "entries": rows,
                        })
                        .to_string(),
                        postconditions: vec![],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("inspect archive failed: {e:#}"),
                    result_json: json!({"status": "error", "error": format!("{e:#}")}).to_string(),
                    postconditions: vec![],
                },
            }
        }
        ReadOnlyPlan::McpCall {
            server,
            tool_name,
            arguments,
            server_cfg,
        } => match crate::mcp::call_tool(&server_cfg, &tool_name, &arguments) {
            Ok(out) => {
                let ok = !out.is_error;
                ToolExecution {
                    ok,
                    mutated: false,
                    summary: if ok {
                        format!("mcp:{}/{} ok", sanitize(&server), sanitize(&tool_name))
                    } else {
                        format!(
                            "mcp:{}/{} returned error",
                            sanitize(&server),
                            sanitize(&tool_name)
                        )
                    },
                    result_json: json!({
                        "status": if ok { "ok" } else { "error" },
                        "server": server,
                        "tool": tool_name,
                        "output": out.text,
                    })
                    .to_string(),
                    postconditions: vec![],
                }
            }
            Err(e) => ToolExecution {
                ok: false,
                mutated: false,
                summary: format!(
                    "mcp:{}/{} failed: {}",
                    sanitize(&server),
                    sanitize(&tool_name),
                    sanitize(&e.to_string())
                ),
                result_json: json!({
                    "status": "error",
                    "server": server,
                    "tool": tool_name,
                    "error": e.to_string(),
                })
                .to_string(),
                postconditions: vec![],
            },
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
struct DfEntry {
    filesystem: String,
    total_bytes: u64,
    used_bytes: u64,
    avail_bytes: u64,
    used_pct: String,
    mount: String,
}

/// Parse POSIX `df -P -k` output (1024-byte blocks), preserving spaces in mount paths
/// (e.g. `/Volumes/My Drive`) and filesystem names (e.g. `map auto_home`).
fn parse_df_posix_k(stdout: &str) -> Option<DfEntry> {
    let data_line = stdout.lines().nth(1)?.trim();
    let cols: Vec<&str> = data_line.split_whitespace().collect();
    if cols.len() < 6 {
        return None;
    }
    // Anchor on the `(1024-blocks, Used, Available, Capacity%)` quartet.
    let anchor = (1..cols.len().saturating_sub(4)).find(|&i| {
        cols[i].parse::<u64>().is_ok()
            && cols[i + 1].parse::<u64>().is_ok()
            && cols[i + 2].parse::<u64>().is_ok()
            && (cols[i + 3].ends_with('%') || cols[i + 3] == "-")
    })?;
    let total_k: u64 = cols[anchor].parse().ok()?;
    let used_k: u64 = cols[anchor + 1].parse().ok()?;
    let avail_k: u64 = cols[anchor + 2].parse().ok()?;
    Some(DfEntry {
        filesystem: cols[..anchor].join(" "),
        total_bytes: total_k.saturating_mul(1024),
        used_bytes: used_k.saturating_mul(1024),
        avail_bytes: avail_k.saturating_mul(1024),
        used_pct: cols[anchor + 3].to_string(),
        mount: cols[anchor + 4..].join(" "),
    })
}

#[cfg(test)]
mod df_tests {
    use super::*;

    #[test]
    fn parses_linux_and_macos_posix_df_k_including_spaces() {
        let mac = "\
Filesystem     1024-blocks     Used Available Capacity  Mounted on
/dev/disk3s1s1   971298980 13400000 904000000     2%    /
";
        let e = parse_df_posix_k(mac).expect("parse macOS df -P -k");
        assert_eq!(e.filesystem, "/dev/disk3s1s1");
        assert_eq!(e.total_bytes, 971_298_980 * 1024);
        assert_eq!(e.used_bytes, 13_400_000 * 1024);
        assert_eq!(e.avail_bytes, 904_000_000 * 1024);
        assert_eq!(e.used_pct, "2%");
        assert_eq!(e.mount, "/");

        let spaced = "\
Filesystem     1024-blocks     Used Available Capacity  Mounted on
map auto_home     1048576   262144    786432    25%    /Volumes/My External Drive
";
        let e2 = parse_df_posix_k(spaced).expect("parse df with spaces");
        assert_eq!(e2.filesystem, "map auto_home");
        assert_eq!(e2.total_bytes, 1024 * 1024 * 1024);
        assert_eq!(e2.used_pct, "25%");
        assert_eq!(e2.mount, "/Volumes/My External Drive");
    }

    #[test]
    fn disk_usage_tool_runs_on_root() {
        let out = execute_read_only(ReadOnlyPlan::DiskUsage {
            path: std::path::PathBuf::from("/"),
        });
        assert!(out.ok, "get_disk_usage failed: {}", out.summary);
        let v: serde_json::Value = serde_json::from_str(&out.result_json).unwrap();
        assert_eq!(v["status"], "ok");
        assert!(v["total_gib"].as_f64().unwrap_or(0.0) > 0.0);
        assert_eq!(v["mount"], "/");
    }
}

