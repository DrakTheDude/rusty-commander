# Security Policy

## Threat Model

`rusty-commander` is a local terminal workspace that operates with the invoking user's privileges and includes a local LLM assistant (`Rusty`) capable of proposing system inspection and mutating tool calls.

### Core Security Invariants

1. **Model-external policy enforcement (`src/tools/`):** The LLM is treated as untrusted input. Every tool name, argument type, filesystem path, unit name, container ID, Kubernetes resource name, and PID is validated deterministically in Rust outside the model. Unregistered tools fail closed. Built-in Agent tools (`src/tools/`) never invoke a shell; interactive user-triggered TUI actions (`F4 Edit`, SMB mounts, `bg <cmd>`, container/K8s logs/shells) invoke POSIX `/bin/sh -c` with `shell_quote` single-quoting (while `Ctrl+O` launches your interactive `$SHELL`).
2. **Hard-denied protected targets:**
   - **Mutating paths:** `/`, `$HOME`, top-level system directories (`/bin`, `/boot`, `/dev`, `/etc`, `/lib`, `/lib64`, `/proc`, `/root`, `/run`, `/sbin`, `/sys`, `/usr`), mount points, Rusty's own config/state/audit directories (`~/.config/rusty-commander`, `~/.local/state/rusty-commander`, `~/.local/share/rusty-commander`), and symlink chains resolving into any protected path.
   - **Sensitive read paths (Agent `read_file` / `search_file_content`):** `/etc/shadow`, `/etc/gshadow`, `/etc/sudoers*`, `/etc/ssh/ssh_host_*`, `/proc/*/environ`, `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, `~/.docker/config.json`, `~/.cargo/credentials*`, `~/.netrc`, `~/.npmrc`, `~/.pypirc`, `~/.git-credentials`, `~/.config/gh`, and Rusty's own private config/state directories.
   - **Processes:** PID 0, PID 1 (`init`), PID 2 (`kthreadd`), kernel threads (`ppid == 2`), non-leader threads (`Tgid != pid`), critical system daemon processes (`sshd`, `systemd-*`, `dbus-*`, `polkitd`, `NetworkManager`), `rusty-commander` itself, and its entire ancestor process chain. Both Agent signaling, durable job cancellation, and `sudo kill` verify `(pid, start_time)` to prevent PID reuse races.
   - **Services:** All `.target` units (`reboot.target`, `poweroff.target`, etc.) plus critical system services and sockets (`sshd`, `ssh`, `systemd-journald`, `dbus`, `dbus-broker`, `systemd-logind`, `systemd-udevd`, `systemd-networkd`, `NetworkManager`, `networking`, `polkit`, `systemd-resolved`, `init`).
   - **Kubernetes:** Scaling workloads in `kube-system`, `kube-public`, or `kube-node-lease` to `0`.
3. **Ephemeral human approval gates:** Every mutating tool (`Tier::Gated`) pauses inline with a preview and opens a scrollable approval modal showing full wrapped arguments and content/diff previews, bound to a single-use token with a 60-second TTL. `Enter` is ignored; only explicit `A` approves. Execution (including `>= 64 MiB` durable transfer handoffs) re-validates TTL, single-use replay protection, and TOCTOU target identity, then verifies live postconditions.
4. **Private state & redacted audit trail:** Runtime temp directories enforce `lstat` UID + `0700` verification and `O_CREAT|O_EXCL|O_NOFOLLOW` `0600` files; history, Agent session, durable job state, and audit logs use `0700`/`0600` permissions. All Agent tool evaluations, approvals, denials, and executions are logged as append-only JSONL to `~/.local/state/rusty-commander/agent.jsonl` with delimiter-aware secret-key redaction (`api_key`, `token`, `password`, `secret`, `authorization`, `cookie`, etc. without redacting non-secret fields like `passed`).
5. **Transport, filesystem & terminal safety:** HTTPS/TLS uses `rustls` backed by `ring`, and Bearer tokens are never sent over unencrypted non-loopback `http://` endpoints. Recursive deletion uses `openat(O_DIRECTORY|O_NOFOLLOW)` + `unlinkat` dirfd traversal; file copies open sources with `O_NOFOLLOW|O_NONBLOCK`, strip setuid/setgid bits (`mode & !0o6000`), and write via unpredictable `O_CREAT|O_EXCL|O_NOFOLLOW` temp files. Untrusted filesystem names, process commands, and logs strip control characters and Unicode bidi/format (`Cf`, including `U+202E`) overrides via `provider::sanitize` before rendering.

## Reporting a Vulnerability

If you discover a security vulnerability (such as a protected-path bypass, symlink escape, TOCTOU race, approval-gate bypass, or terminal escape injection):

- **Please do not open a public issue with exploit details.**
- Use GitHub's **Private Vulnerability Reporting** ("Security" → "Report a vulnerability") on [DrakTheDude/rusty-commander](https://github.com/DrakTheDude/rusty-commander/security).
- Include reproduction steps, affected version, and impact. We aim to acknowledge reports within 48 hours and release a patch promptly.
