# Security Policy

## Threat Model

`rusty-commander` is a local terminal workspace that operates with the invoking user's privileges and includes a local LLM assistant (`Rusty`) capable of proposing system inspection and mutating tool calls.

### Core Security Invariants

1. **Model-external policy enforcement (`src/tools/`):** The LLM is treated as untrusted input. Every tool name, argument type, filesystem path, unit name, container ID, Kubernetes resource name, and PID is validated deterministically in Rust outside the model. Unregistered tools fail closed.
2. **Hard-denied protected targets:**
   - **Paths:** `/`, `$HOME`, top-level system directories (`/bin`, `/boot`, `/dev`, `/etc`, `/lib`, `/lib64`, `/proc`, `/root`, `/run`, `/sbin`, `/sys`, `/usr`), mount points, and symlink chains resolving into any protected path.
   - **Processes:** PID 0, PID 1 (`init`), PID 2 (`kthreadd`), kernel threads (`ppid == 2`), `rusty-commander` itself, and its entire ancestor process chain.
   - **Services:** Critical system services and sockets (`sshd`, `ssh`, `systemd-journald`, `dbus`, `systemd-logind`, `systemd-udevd`, `systemd-networkd`, `NetworkManager`, `polkit`, `systemd-resolved`).
   - **Kubernetes:** Scaling workloads in `kube-system`, `kube-public`, or `kube-node-lease` to `0`.
3. **Ephemeral human approval gates:** Every mutating tool (`Tier::Gated`) pauses inline with a preview and opens an approval modal bound to a single-use token with a 60-second TTL. `Enter` is ignored; only explicit `A` approves. Execution re-validates TTL, single-use replay protection, and TOCTOU target identity, then verifies live postconditions.
4. **Redacted audit trail:** All Agent tool evaluations, approvals, denials, and executions are logged as append-only JSONL to `~/.local/state/rusty-commander/agent.jsonl` with automatic redaction of secret-bearing JSON keys (`api_key`, `token`, `password`, `secret`, `authorization`, etc.).
5. **Terminal escape injection defense:** Untrusted filesystem names, process commands, and logs are stripped of control/escape characters via `provider::sanitize` before rendering.

## Reporting a Vulnerability

If you discover a security vulnerability (such as a protected-path bypass, symlink escape, TOCTOU race, approval-gate bypass, or terminal escape injection):

- **Please do not open a public issue with exploit details.**
- Use GitHub's **Private Vulnerability Reporting** ("Security" → "Report a vulnerability") on [DrakTheDude/rusty-commander](https://github.com/DrakTheDude/rusty-commander/security).
- Include reproduction steps, affected version, and impact. We aim to acknowledge reports within 48 hours and release a patch promptly.
