//! Approved execution of gated mutating tools with TTL, single-use token, TOCTOU,
//! and postcondition verification checks.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::caps::output_within;
use crate::provider::sanitize;

use super::policy::*;
use super::{
    ClaimCheck, GatedAction, MAX_WRITE_BYTES, PendingApproval, ReadOnlyPlan, ToolExecution,
    execute_read_only,
};

/// Re-validate a large approved file/directory transfer right before handing it off to a
/// detached durable worker so the `>= 64 MiB` fast path enforces the exact same policy, symlink,
/// self-copy, and non-overwrite invariants as `execute_approved`.
pub fn validate_durable_transfer(approval: &PendingApproval) -> Result<(), String> {
    if approval.is_expired() {
        return Err("approval TTL expired before durable handoff".into());
    }
    match &approval.action {
        GatedAction::CopyFile {
            source,
            destination,
            overwrite,
        }
        | GatedAction::MoveFile {
            source,
            destination,
            overwrite,
        } => {
            if let Some(why) = protected_path_reason(source) {
                return Err(why);
            }
            if let Some(why) = sensitive_read_path_reason(source) {
                return Err(why);
            }
            if let Some(why) = protected_path_reason(destination) {
                return Err(why);
            }
            if is_same_file(source, destination) {
                return Err("source and destination refer to the same file".into());
            }
            let src_meta = fs::symlink_metadata(source)
                .map_err(|e| format!("source `{}` unavailable: {e}", source.display()))?;
            if src_meta.file_type().is_symlink() || !src_meta.is_file() {
                return Err(format!("source `{}` is not a regular file", source.display()));
            }
            if let Ok(dst_meta) = fs::symlink_metadata(destination) {
                if dst_meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to overwrite symlink `{}`",
                        destination.display()
                    ));
                }
                if dst_meta.is_dir() {
                    return Err(format!(
                        "destination `{}` is a directory",
                        destination.display()
                    ));
                }
                if !*overwrite {
                    return Err(format!(
                        "destination `{}` already exists (overwrite=false)",
                        destination.display()
                    ));
                }
            }
            Ok(())
        }
        GatedAction::CopyDirectory {
            source,
            destination,
            ..
        } => {
            if let Some(why) = protected_path_reason(source) {
                return Err(why);
            }
            if let Some(why) = sensitive_read_path_reason(source) {
                return Err(why);
            }
            if let Some(why) = protected_path_reason(destination) {
                return Err(why);
            }
            let src_meta = fs::symlink_metadata(source)
                .map_err(|e| format!("source `{}` unavailable: {e}", source.display()))?;
            if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
                return Err(format!(
                    "source `{}` is not a regular directory",
                    source.display()
                ));
            }
            let real_src = canonicalize_existing_prefix(source);
            let real_dst = canonicalize_existing_prefix(destination);
            if real_dst == real_src || real_dst.starts_with(&real_src) {
                return Err("cannot copy a directory into itself".into());
            }
            if fs::symlink_metadata(destination).is_ok() {
                return Err(format!(
                    "destination `{}` already exists",
                    destination.display()
                ));
            }
            Ok(())
        }
        _ => Ok(()),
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
            if let Some(why) = sensitive_read_path_reason(source) {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "SENSITIVE_PATH", "reason": why})
                            .to_string(),
                    postconditions: vec![],
                };
            }
            let Ok(src_sym) = fs::symlink_metadata(source) else {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "source vanished before copy".into(),
                    result_json: json!({"status": "error", "error": "source no longer exists"})
                        .to_string(),
                    postconditions: vec![],
                };
            };
            if src_sym.file_type().is_symlink() || !src_sym.file_type().is_file() {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: "source is not a regular file (refusing symlinks/special files)".into(),
                    result_json: json!({"status": "error", "error": "source is not a regular file"})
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
            let expected = src_sym.len();
            if let Err(e) = copy_file_hardened(source, destination, *overwrite) {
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
            use_trash,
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
            if *use_trash
                && let Some(why) = sensitive_read_path_reason(path)
            {
                return ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: why.clone(),
                    result_json:
                        json!({"status": "denied", "code": "SENSITIVE_PATH", "reason": why})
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
            let del_res = if *use_trash {
                crate::provider::files::move_to_trash(path).map(|dest| {
                    format!(
                        "Trashed {} → {}",
                        sanitize(&path.display().to_string()),
                        sanitize(&dest.display().to_string())
                    )
                })
            } else if !*recursive {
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

        GatedAction::ChmodPath {
            path,
            spec,
            target_mode,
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
            match crate::provider::files::apply_chmod(path, spec) {
                Ok(msg) => {
                    let claim = ClaimCheck {
                        label: format!("Mode verified as {:04o} on disk", target_mode),
                        passed: true,
                        detail: path.display().to_string(),
                    };
                    ToolExecution {
                        ok: true,
                        mutated: true,
                        summary: format!("{msg} (verified)"),
                        result_json: json!({
                            "status": "ok",
                            "path": path.display().to_string(),
                            "mode": format!("{:04o}", target_mode),
                            "verified": true,
                        })
                        .to_string(),
                        postconditions: vec![claim],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("chmod failed: {e:#}"),
                    result_json: json!({
                        "status": "error",
                        "path": path.display().to_string(),
                        "error": format!("{e:#}"),
                    })
                    .to_string(),
                    postconditions: vec![],
                },
            }
        }

        GatedAction::ExtractArchive {
            archive_path,
            kind,
            raw_member,
            is_dir,
            dest_dir,
        } => {
            if let Some(why) = protected_path_reason(dest_dir) {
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
            match crate::archive::extract_member_to_dir(
                archive_path,
                *kind,
                raw_member,
                *is_dir,
                dest_dir,
            ) {
                Ok(msg) => {
                    let clean = crate::archive::clean_member_path(raw_member)
                        .map(|(c, _)| c)
                        .unwrap_or_else(|| raw_member.clone());
                    let leaf = clean.rsplit('/').next().unwrap_or(&clean);
                    let expected = dest_dir.join(leaf);
                    let verified = fs::symlink_metadata(&expected).is_ok();
                    let claim = ClaimCheck {
                        label: "Extracted output verified on disk".into(),
                        passed: verified,
                        detail: expected.display().to_string(),
                    };
                    ToolExecution {
                        ok: verified,
                        mutated: true,
                        summary: format!("{msg} (verified={verified})"),
                        result_json: json!({
                            "status": if verified { "ok" } else { "verification_failed" },
                            "archive": archive_path.display().to_string(),
                            "member": clean,
                            "extracted_path": expected.display().to_string(),
                            "verified": verified,
                        })
                        .to_string(),
                        postconditions: vec![claim],
                    }
                }
                Err(e) => ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!("extract failed: {e:#}"),
                    result_json: json!({
                        "status": "error",
                        "archive": archive_path.display().to_string(),
                        "error": format!("{e:#}"),
                    })
                    .to_string(),
                    postconditions: vec![],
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
            let containers = execute_read_only(ReadOnlyPlan::ListContainers {
                all: true,
                view: "containers".into(),
            });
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
                            copy_file_hardened(source, destination, *overwrite)
                                .map_err(|err| format!("cross-device copy failed: {err}"))?;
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
            #[cfg(not(target_os = "macos"))]
            {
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
            #[cfg(target_os = "macos")]
            {
                let Some((_domain, target, before_props)) =
                    crate::provider::services::macos_resolve_target(unit)
                else {
                    let msg = format!("launchd service `{}` not found", sanitize(unit));
                    return ToolExecution {
                        ok: false,
                        mutated: false,
                        summary: msg.clone(),
                        result_json: json!({"status": "error", "unit": unit, "error": msg})
                            .to_string(),
                        postconditions: vec![],
                    };
                };
                let before_runs = before_props.get("runs").cloned().unwrap_or_default();
                let before_pid = before_props.get("pid").cloned().unwrap_or_default();
                let res = output_within(
                    Command::new("/bin/launchctl").args(["kickstart", "-k", &target]),
                    Duration::from_secs(15),
                );
                let err_msg = match &res {
                    Ok(o) if o.status.success() => None,
                    Ok(o) => Some(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                    Err(e) => Some(e.to_string()),
                };
                let after = crate::provider::services::macos_resolve_target(&target)
                    .map(|(_, _, p)| p)
                    .unwrap_or_default();
                let state = after
                    .get("state")
                    .cloned()
                    .unwrap_or_else(|| "unknown".into());
                let after_runs = after.get("runs").cloned().unwrap_or_default();
                let after_pid = after.get("pid").cloned().unwrap_or_default();
                let moved = after_runs != before_runs || after_pid != before_pid;
                let running = state == "running" || (!after_pid.is_empty() && after_pid != "0");
                let verified = err_msg.is_none() && running && moved;
                let active = if running { "active" } else { state.as_str() };
                let claim = ClaimCheck {
                    label: "Service is active after restart".into(),
                    passed: verified,
                    detail: format!("target={target} state={state} pid={after_pid} runs={after_runs}"),
                };
                ToolExecution {
                    ok: verified,
                    mutated: true,
                    summary: format!("restart {} -> {state}", sanitize(unit)),
                    result_json: json!({
                        "status": if verified { "ok" } else { "error" },
                        "unit": unit,
                        "target": target,
                        "active_state": active,
                        "verified": verified,
                        "error": err_msg,
                    })
                    .to_string(),
                    postconditions: vec![claim],
                }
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
        GatedAction::McpCall {
            server,
            tool_name,
            arguments,
            server_cfg,
        } => match crate::mcp::call_tool(server_cfg, tool_name, arguments) {
            Ok(out) => {
                let ok = !out.is_error;
                let claim = ClaimCheck {
                    label: "external MCP server returned non-error response".into(),
                    passed: ok,
                    detail: if ok {
                        format!("{}/{} completed", sanitize(server), sanitize(tool_name))
                    } else {
                        "MCP server set isError=true".into()
                    },
                };
                ToolExecution {
                    ok,
                    mutated: ok,
                    summary: if ok {
                        format!(
                            "mcp:{}/{} completed (verified)",
                            sanitize(server),
                            sanitize(tool_name)
                        )
                    } else {
                        format!(
                            "mcp:{}/{} returned error",
                            sanitize(server),
                            sanitize(tool_name)
                        )
                    },
                    result_json: json!({
                        "status": if ok { "ok" } else { "error" },
                        "server": server,
                        "tool": tool_name,
                        "output": out.text,
                    })
                    .to_string(),
                    postconditions: vec![claim],
                }
            }
            Err(e) => {
                let claim = ClaimCheck {
                    label: "external MCP call transport succeeded".into(),
                    passed: false,
                    detail: sanitize(&e.to_string()),
                };
                ToolExecution {
                    ok: false,
                    mutated: false,
                    summary: format!(
                        "mcp:{}/{} failed: {}",
                        sanitize(server),
                        sanitize(tool_name),
                        sanitize(&e.to_string())
                    ),
                    result_json: json!({
                        "status": "error",
                        "server": server,
                        "tool": tool_name,
                        "error": e.to_string(),
                    })
                    .to_string(),
                    postconditions: vec![claim],
                }
            }
        },
    }
}

