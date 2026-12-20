//! MCP-shaped JSON tool schemas and deterministic `Tier` classification.

use serde_json::{Value, json};

use super::Tier;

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
                "description": "List files and folders in a directory with size, modified/created UTC timestamps (when available), and permissions (defaults to the other Files panel's current folder if path is omitted or relative). Read-only.",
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
                "description": "Recursively search for files and folders by name substring or glob pattern (* and ?, case-insensitive) returning path, size, modified/created UTC timestamps (when available), and permissions, without following symlinks or crossing filesystems. Read-only.",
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
                "name": "search_file_content",
                "description": "Recursively search for text inside UTF-8 files under a folder (grep-style; skips binaries, symlinks, and .git/target/node_modules; capped to 50 matches). Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Text substring to search for inside files." },
                        "path": { "type": "string", "description": "Root directory or file to search (defaults to the active Files panel folder)." },
                        "glob": { "type": "string", "description": "Optional filename filter (e.g. '*.rs', '*.conf', '*.log')." },
                        "case_sensitive": { "type": "boolean", "description": "Match exact case (default false)." },
                        "max_matches": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum matching lines to return (default 30)." }
                    },
                    "required": ["query"]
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
                "description": "List Docker containers, local images, or volumes. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "all": { "type": "boolean", "description": "Include stopped containers when view='containers' (default false)." },
                        "view": { "type": "string", "enum": ["containers", "images", "volumes"], "description": "What to list (default: 'containers')." }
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
                "description": "List Kubernetes namespaces, Deployments, StatefulSets, DaemonSets, CronJobs, Services, Ingresses, ConfigMaps, or Pods via kubectl. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "context": { "type": "string", "description": "Optional kubeconfig context name (defaults to current context)." },
                        "namespace": { "type": "string", "description": "Kubernetes namespace (default: 'default'). Ignored when kind='namespaces'." },
                        "kind": { "type": "string", "enum": ["all", "deployments", "statefulsets", "daemonsets", "cronjobs", "services", "ingresses", "configmaps", "pods", "namespaces"], "description": "Resource type to list (default: 'all' workloads & namespace resources)." }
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
                "name": "list_durable_jobs",
                "description": "List detached durable background jobs (F2 -> Jobs: transfers & `bg` shell tasks) and optionally tail a job's log output by job_id. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string", "description": "Optional job ID to inspect in detail and tail its shell log." },
                        "log_lines": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Number of tail log lines when job_id is given (default 40)." }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "inspect_archive",
                "description": "List members inside a .tar/.tar.gz/.tar.xz/.tar.zst/.zip/.deb archive, or preview a single text file member without unpacking it. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path to the archive file." },
                        "subdir": { "type": "string", "description": "Optional virtual subfolder inside the archive to list (default: root)." },
                        "member": { "type": "string", "description": "Optional member file path inside the archive to read text contents from (capped to 16 KiB)." }
                    },
                    "required": ["path"]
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
                "description": "Propose deleting a file, symlink, or directory (set recursive=true for folders). Supports optional XDG Trash (use_trash=true, defaults to user setting). Measures item count and byte size before asking for approval, never follows symlinks, never crosses filesystems, and hard-denies /, $HOME, system directories, top-level folders, and mount points. Gated: requires explicit human approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Target file, symlink, or directory path to delete." },
                        "recursive": { "type": "boolean", "description": "Must be true to delete a directory and its contents (default false)." },
                        "use_trash": { "type": "boolean", "description": "Move to XDG Trash (~/.local/share/Trash) instead of permanent delete (defaults to user's Delete to Trash setting)." }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "chmod_path",
                "description": "Propose changing Unix permissions on a file or directory (octal like '0755'/'644' or symbolic like '+x', '-w', 'go-rwx') and verifying the resulting mode on disk. Gated: requires human approval; system directories and symlinks are forbidden.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Target file or directory path." },
                        "mode": { "type": "string", "description": "Octal mode (e.g. '0755', '644') or symbolic spec (e.g. '+x', 'go-rwx')." }
                    },
                    "required": ["path", "mode"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "extract_archive",
                "description": "Propose extracting a file or folder member from a .tar*/.zip/.deb archive into a destination folder (with Zip-Slip traversal protection and flattened output). Gated: requires human approval; system destination directories are forbidden.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "archive_path": { "type": "string", "description": "Path to the archive file." },
                        "member": { "type": "string", "description": "Member file or folder path inside the archive to extract." },
                        "destination_dir": { "type": "string", "description": "Existing writable directory to extract into (defaults to the active Files panel folder)." }
                    },
                    "required": ["archive_path", "member"]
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
        | "search_file_content"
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
        | "tail_k8s_pod_logs"
        | "list_durable_jobs"
        | "inspect_archive" => Tier::ReadOnly,
        "write_text_file"
        | "edit_text_file"
        | "copy_file"
        | "copy_directory"
        | "move_file"
        | "delete_path"
        | "chmod_path"
        | "extract_archive"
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

