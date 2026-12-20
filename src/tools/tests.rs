use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use super::policy::*;
use super::*;
use crate::caps::Cap;

fn test_ctx(dir: &Path) -> WorkspaceCtx {
    WorkspaceCtx {
        host: "testbox".into(),
        default_dir: dir.to_path_buf(),
        left_summary: format!("Files at {}", dir.display()),
        right_summary: "Agent".into(),
        active_side: 1,
        use_trash: false,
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
fn tool_registry_exposes_all_35_tools_with_matching_tiers() {
    let schemas = tool_schemas();
    assert_eq!(schemas.len(), 35);
    let mut ro = 0usize;
    let mut gated = 0usize;
    for s in &schemas {
        let name = s
            .pointer("/function/name")
            .and_then(|v| v.as_str())
            .expect("tool name");
        match tier_of(name) {
            Tier::ReadOnly => ro += 1,
            Tier::Gated => gated += 1,
            Tier::Denied => panic!("tool {name} missing tier"),
        }
    }
    assert_eq!(ro, 20);
    assert_eq!(gated, 15);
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
    let v: serde_json::Value = serde_json::from_str(&exec.result_json).unwrap();
    let matches = v["matches"].as_array().expect("matches array");
    assert_eq!(matches.len(), 1, "{}", exec.result_json);
    assert!(
        matches[0]["rel"].as_str().is_some_and(|s| s.ends_with("app.log")),
        "{}",
        exec.result_json
    );
    assert!(
        matches[0]["modified"].as_str().is_some_and(|s| s.ends_with('Z')),
        "expected RFC3339 UTC modified timestamp: {}",
        exec.result_json
    );
    #[cfg(unix)]
    assert!(
        matches[0]["mode"].as_str().is_some_and(|s| s.len() == 4),
        "expected 4-digit octal mode: {}",
        exec.result_json
    );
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

#[test]
fn path_traversal_symlink_chains_and_system_dirs_are_hard_denied() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = test_ctx(dir.path());

    // Direct and lexical `..` traversal into protected roots/system directories.
    for target in [
        "/",
        "/etc",
        "/etc/passwd",
        "/usr/bin/sh",
        "/proc/1/status",
        "../../../../../../../etc/shadow",
    ] {
        let dec = evaluate(
            "p1",
            "write_text_file",
            &format!(r#"{{"path":"{target}","content":"x","overwrite":true}}"#),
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
            "expected PROTECTED_TARGET for {target}, got {dec:?}"
        );
    }

    // Chained symlink inside workspace pointing out to `/etc`.
    let link1 = dir.path().join("hop1");
    let link2 = dir.path().join("hop2");
    std::os::unix::fs::symlink("/etc", &link1).unwrap();
    std::os::unix::fs::symlink(&link1, &link2).unwrap();
    let sym_dec = evaluate(
        "p2",
        "write_text_file",
        r#"{"path":"hop2/evil.conf","content":"x","overwrite":true}"#,
        &ctx,
    );
    assert!(matches!(
        sym_dec,
        GateDecision::Deny {
            code: "PROTECTED_TARGET",
            ..
        }
    ));
}

#[test]
fn invalid_unit_container_k8s_names_and_malformed_json_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = test_ctx(dir.path());

    // Unit injection attempts must be rejected before approval.
    for bad_unit in ["", "../sshd", "nginx;rm -rf /", "bad unit", "foo\nbar"] {
        assert!(!valid_unit_name(bad_unit), "{bad_unit:?} must fail");
    }
    assert!(valid_unit_name("nginx.service"));
    assert!(valid_unit_name("getty@tty1.service"));

    // Container ID validation.
    for bad_id in ["", "a b", ";id", "bad/id", "$(whoami)"] {
        assert!(!valid_container_id(bad_id), "{bad_id:?} must fail");
    }
    assert!(valid_container_id("my_app-1.2"));

    // Kubernetes DNS name & context validation.
    for bad_k8s in ["", "has space", "../kube-system", "bad;cmd", "$(id)"] {
        assert!(!valid_k8s_name(bad_k8s), "{bad_k8s:?} must fail");
    }
    assert!(valid_k8s_name("web-frontend.v1"));
    assert!(is_protected_k8s_namespace("kube-system"));
    assert!(is_protected_k8s_namespace("kube-public"));
    assert!(is_protected_k8s_namespace("kube-node-lease"));
    assert!(!is_protected_k8s_namespace("production"));

    // Malformed JSON arguments fail closed with INVALID_ARGUMENTS.
    let bad_json = evaluate("j1", "read_file", "{not-valid-json", &ctx);
    assert!(matches!(
        bad_json,
        GateDecision::Deny {
            code: "INVALID_ARGUMENTS",
            ..
        }
    ));
}

#[test]
fn write_cap_ambiguous_edit_overwrite_guard_and_pid_protection() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = test_ctx(dir.path());

    // Oversized write (> 256 KiB) is denied before approval.
    let huge = "a".repeat(MAX_WRITE_BYTES + 16);
    let dec = evaluate(
        "w1",
        "write_text_file",
        &serde_json::json!({"path": "big.txt", "content": huge}).to_string(),
        &ctx,
    );
    assert!(matches!(
        dec,
        GateDecision::Deny {
            code: "INVALID_ARGUMENTS",
            ..
        }
    ));

    // edit_text_file with ambiguous multiple occurrences refuses without replace_all=true.
    let f = dir.path().join("dup.txt");
    fs::write(&f, "foo = 1\nfoo = 1\n").unwrap();
    let dup = evaluate(
        "e1",
        "edit_text_file",
        r#"{"path":"dup.txt","old_text":"foo = 1","new_text":"foo = 2"}"#,
        &ctx,
    );
    assert!(matches!(
        dup,
        GateDecision::Deny {
            code: "PRECONDITION_FAILED",
            ..
        }
    ));

    // copy_file with overwrite=false onto existing destination is denied.
    let dst = dir.path().join("exists.txt");
    fs::write(&dst, "original").unwrap();
    let clash = evaluate(
        "c1",
        "copy_file",
        r#"{"source":"dup.txt","destination":"exists.txt","overwrite":false}"#,
        &ctx,
    );
    assert!(matches!(
        clash,
        GateDecision::Deny {
            code: "PRECONDITION_FAILED",
            ..
        }
    ));

    // PID 0, PID 1, PID 2, and self PID must all be protected.
    assert!(protected_pid_reason(0).is_some());
    assert!(protected_pid_reason(1).is_some());
    assert!(protected_pid_reason(2).is_some());
    assert!(protected_pid_reason(std::process::id()).is_some());
}

#[test]
fn search_file_content_finds_text_skips_binaries_and_respects_glob() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join("src/app.rs"), "fn main() {\n    let port = 9292;\n}\n").unwrap();
    fs::write(dir.path().join("src/notes.txt"), "PORT 9292 in notes\n").unwrap();
    fs::write(dir.path().join("src/blob.bin"), b"\0\x01\x02port = 9292\0").unwrap();
    fs::write(dir.path().join(".git/HEAD"), "port 9292\n").unwrap();
    let ctx = test_ctx(dir.path());

    let GateDecision::AllowReadOnly { plan, .. } = evaluate(
        "s1",
        "search_file_content",
        r#"{"query":"9292","glob":"*.rs"}"#,
        &ctx,
    ) else {
        panic!("expected AllowReadOnly");
    };
    let exec = execute_read_only(plan);
    assert!(exec.ok, "{}", exec.summary);
    assert!(exec.result_json.contains("app.rs"), "{}", exec.result_json);
    assert!(!exec.result_json.contains("notes.txt"), "glob must filter notes.txt");
    assert!(!exec.result_json.contains("blob.bin"), "binary files must be skipped");
    assert!(!exec.result_json.contains(".git"), ".git must be skipped");
}

#[test]
fn inspect_and_extract_archive_tools_enforce_zip_slip_and_verify_output() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    let out = dir.path().join("out");
    fs::create_dir_all(pkg.join("docs")).unwrap();
    fs::create_dir_all(&out).unwrap();
    fs::write(pkg.join("docs/info.txt"), "archive secret line\n").unwrap();
    let arch = dir.path().join("demo.tar.gz");
    let st = std::process::Command::new("tar")
        .args(["-czf"])
        .arg(&arch)
        .arg("-C")
        .arg(&pkg)
        .arg("docs")
        .status()
        .unwrap();
    assert!(st.success());
    let ctx = test_ctx(dir.path());

    // 1. Read-only inspect_archive lists & reads member.
    let GateDecision::AllowReadOnly { plan, .. } = evaluate(
        "a1",
        "inspect_archive",
        r#"{"path":"demo.tar.gz","member":"docs/info.txt"}"#,
        &ctx,
    ) else {
        panic!("expected AllowReadOnly");
    };
    let read_exec = execute_read_only(plan);
    assert!(read_exec.ok, "{}", read_exec.summary);
    assert!(read_exec.result_json.contains("archive secret line"));

    // 2. Zip-Slip member path is hard-denied.
    let bad = evaluate(
        "a2",
        "extract_archive",
        r#"{"archive_path":"demo.tar.gz","member":"../../etc/passwd","destination_dir":"out"}"#,
        &ctx,
    );
    assert!(matches!(
        bad,
        GateDecision::Deny {
            code: "PROTECTED_TARGET",
            ..
        }
    ));

    // 3. Valid extract_archive requires approval and extracts cleanly with postcondition.
    let GateDecision::RequireApproval(approval) = evaluate(
        "a3",
        "extract_archive",
        r#"{"archive_path":"demo.tar.gz","member":"docs/info.txt","destination_dir":"out"}"#,
        &ctx,
    ) else {
        panic!("expected RequireApproval");
    };
    let mut used = HashSet::new();
    let exec = execute_approved(&mut used, &approval);
    assert!(exec.ok, "{}", exec.summary);
    assert_eq!(
        fs::read_to_string(out.join("info.txt")).unwrap(),
        "archive secret line\n"
    );
}

#[test]
fn chmod_path_and_list_durable_jobs_work_and_protect_system_paths() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("script.sh");
    fs::write(&f, "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
    let ctx = test_ctx(dir.path());

    // Protected system path is hard-denied.
    let denied = evaluate(
        "ch0",
        "chmod_path",
        r#"{"path":"/etc/passwd","mode":"0644"}"#,
        &ctx,
    );
    assert!(matches!(
        denied,
        GateDecision::Deny {
            code: "PROTECTED_TARGET",
            ..
        }
    ));

    // Valid chmod_path requires approval and verifies resulting mode.
    let GateDecision::RequireApproval(app) = evaluate(
        "ch1",
        "chmod_path",
        r#"{"path":"script.sh","mode":"+x"}"#,
        &ctx,
    ) else {
        panic!("expected RequireApproval");
    };
    let mut used = HashSet::new();
    let exec = execute_approved(&mut used, &app);
    assert!(exec.ok, "{}", exec.summary);
    assert_eq!(
        fs::symlink_metadata(&f).unwrap().permissions().mode() & 0o7777,
        0o755
    );

    // list_durable_jobs succeeds read-only.
    let GateDecision::AllowReadOnly { plan, .. } =
        evaluate("j1", "list_durable_jobs", "{}", &ctx)
    else {
        panic!("expected AllowReadOnly");
    };
    let jobs_exec = execute_read_only(plan);
    assert!(jobs_exec.ok, "{}", jobs_exec.summary);
}

#[test]
fn security_hardening_protects_units_targets_app_config_secret_reads_and_bidi() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let ctx = test_ctx(dir.path());

    // F-06: polkit, systemd-resolved, dbus-broker, and any .target unit are protected.
    for unit in [
        "polkit.service",
        "systemd-resolved.service",
        "dbus-broker.service",
        "reboot.target",
        "poweroff.target",
    ] {
        let d = evaluate(
            "u1",
            "restart_service",
            &format!(r#"{{"unit":"{unit}"}}"#),
            &ctx,
        );
        assert!(
            matches!(d, GateDecision::Deny { code: "PROTECTED_TARGET", .. }),
            "{unit} must be protected: {d:?}"
        );
    }

    // F-07: Rusty's own config.toml and audit log cannot be modified by Agent tools.
    if let Some(h) = std::env::var_os("HOME").map(PathBuf::from) {
        let cfg = h.join(".config/rusty-commander/config.toml");
        let d = evaluate(
            "c1",
            "write_text_file",
            &json!({"path": cfg.display().to_string(), "content": "x", "overwrite": true})
                .to_string(),
            &ctx,
        );
        assert!(
            matches!(d, GateDecision::Deny { code: "PROTECTED_TARGET", .. }),
            "config.toml must be protected: {d:?}"
        );
    }

    // F-08: Sensitive credential paths are hard-denied for read_file and search_file_content.
    for secret in ["/etc/shadow", "/proc/self/environ", "~/.ssh/id_ed25519"] {
        let d1 = evaluate("r1", "read_file", &json!({"path": secret}).to_string(), &ctx);
        assert!(
            matches!(d1, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
            "read_file must deny {secret}: {d1:?}"
        );
        let d2 = evaluate(
            "s1",
            "search_file_content",
            &json!({"path": secret, "query": "a"}).to_string(),
            &ctx,
        );
        assert!(
            matches!(d2, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
            "search_file_content must deny {secret}: {d2:?}"
        );
    }

    // F-04: Unicode bidi override (U+202E RLO) is stripped by sanitize().
    let spoofed = "report_\u{202E}gpj.sh";
    let clean = crate::provider::sanitize(spoofed);
    assert!(!clean.contains('\u{202E}'), "bidi RLO must be stripped: {clean:?}");
    assert!(clean.contains('?'), "bidi RLO replaced visibly: {clean:?}");
}

#[test]
fn run2_security_regressions_cover_ancestor_merge_mac_aliases_and_sibling_tools() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let ctx = test_ctx(dir.path());

    // K1 + Lead #5: Parent of app config/state dirs (~/.config, ~/.local/state) and legacy
    // drax-commander dir are hard-denied for mutating tools.
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        let stage = dir.path().join("stage");
        fs::create_dir_all(&stage).unwrap();
        let d_cfg_parent = evaluate(
            "m1",
            "copy_directory",
            &json!({
                "source": stage.display().to_string(),
                "destination": home.join(".config").display().to_string(),
                "overwrite": true
            })
            .to_string(),
            &ctx,
        );
        assert!(
            matches!(d_cfg_parent, GateDecision::Deny { code: "PROTECTED_TARGET", .. }),
            "copy_directory into ~/.config must be hard-denied: {d_cfg_parent:?}"
        );

        let d_legacy = evaluate(
            "m2",
            "mkdir",
            &json!({ "path": home.join(".config/drax-commander").display().to_string() })
                .to_string(),
            &ctx,
        );
        assert!(
            matches!(d_legacy, GateDecision::Deny { code: "PROTECTED_TARGET", .. }),
            "legacy drax-commander dir must be hard-denied: {d_legacy:?}"
        );

        // Lead #1: macOS APFS firmlink spelling `/System/Volumes/Data/<HOME>/.ssh/id_ed25519`
        // must be denied by sensitive_read_path_reason.
        let firmlink = format!("/System/Volumes/Data{}/.ssh/id_ed25519", home.display());
        let d_firm = evaluate("r_firm", "read_file", &json!({"path": firmlink}).to_string(), &ctx);
        assert!(
            matches!(d_firm, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
            "firmlink alias must be denied: {d_firm:?}"
        );

        // Lead #3: Trash dir is read-denied, and delete_path with use_trash=true on ~/.ssh is denied.
        let trash_file = home.join(".local/share/Trash/files/id_ed25519");
        let d_trash_read = evaluate(
            "r_trash",
            "read_file",
            &json!({"path": trash_file.display().to_string()}).to_string(),
            &ctx,
        );
        assert!(
            matches!(d_trash_read, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
            "XDG Trash must be read-denied: {d_trash_read:?}"
        );
        let d_trash_del = evaluate(
            "d_trash",
            "delete_path",
            &json!({"path": "~/.ssh/id_ed25519", "use_trash": true}).to_string(),
            &ctx,
        );
        assert!(
            matches!(d_trash_del, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
            "trashing ~/.ssh must be denied: {d_trash_del:?}"
        );
    }

    // Lead #19: macOS `/private/etc/sudoers` and `/private/etc/ssh/ssh_host_ed25519_key` denied.
    for p in [
        "/private/etc/sudoers",
        "/private/etc/sudoers.d/local",
        "/private/etc/ssh/ssh_host_ed25519_key",
    ] {
        let d = evaluate("r_priv", "read_file", &json!({"path": p}).to_string(), &ctx);
        assert!(
            matches!(d, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
            "{p} must be denied: {d:?}"
        );
    }

    // K2 + K4: inspect_archive & edit_text_file enforce sensitive_read_path_reason before touching file.
    let d_arch = evaluate(
        "a1",
        "inspect_archive",
        &json!({"path": "~/.ssh/backup.tar"}).to_string(),
        &ctx,
    );
    assert!(
        matches!(d_arch, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
        "inspect_archive on ~/.ssh must be denied: {d_arch:?}"
    );
    let d_edit = evaluate(
        "e1",
        "edit_text_file",
        &json!({"path": "~/.aws/credentials", "old_text": "AKIA", "new_text": "X"}).to_string(),
        &ctx,
    );
    assert!(
        matches!(d_edit, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
        "edit_text_file on ~/.aws/credentials must fail with SENSITIVE_PATH before matching: {d_edit:?}"
    );

    // K3: `.env` and shell history dotfiles at any depth are read-denied (`.env.example` allowed).
    let env_file = dir.path().join(".env");
    fs::write(&env_file, "SECRET=1\n").unwrap();
    let d_env = evaluate(
        "r_env",
        "read_file",
        &json!({"path": env_file.display().to_string()}).to_string(),
        &ctx,
    );
    assert!(
        matches!(d_env, GateDecision::Deny { code: "SENSITIVE_PATH", .. }),
        ".env must be denied: {d_env:?}"
    );
    let env_ex = dir.path().join(".env.example");
    fs::write(&env_ex, "SECRET=changeme\n").unwrap();
    let d_ex = evaluate(
        "r_ex",
        "read_file",
        &json!({"path": env_ex.display().to_string()}).to_string(),
        &ctx,
    );
    assert!(
        matches!(d_ex, GateDecision::AllowReadOnly { .. }),
        ".env.example should stay readable: {d_ex:?}"
    );

    // Lead #14: copy_file refuses symlink sources at evaluation time.
    let real_src = dir.path().join("real.txt");
    fs::write(&real_src, "hello").unwrap();
    let sym_src = dir.path().join("link.txt");
    std::os::unix::fs::symlink(&real_src, &sym_src).unwrap();
    let d_sym = evaluate(
        "c_sym",
        "copy_file",
        &json!({
            "source": sym_src.display().to_string(),
            "destination": dir.path().join("out.txt").display().to_string()
        })
        .to_string(),
        &ctx,
    );
    assert!(
        matches!(d_sym, GateDecision::Deny { code: "PRECONDITION_FAILED", .. }),
        "copy_file must refuse symlink source: {d_sym:?}"
    );
}
