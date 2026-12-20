# Architecture

`rusty-commander` is a pure-Rust, single-threaded TUI event loop backed by explicit OS threads for blocking I/O and detached `setsid` worker processes for long-running background jobs.

## Core Design Principles

1. **Zero async runtime, minimal dependencies:** No Tokio, no OpenSSL/C libraries. Blocking work (directory stats, `docker stats`, `nvidia-smi`/`amdgpu` sampling, LLM HTTP/SSE streaming) runs on bounded OS threads communicating over `std::sync::mpsc`.
2. **Uniform `Provider` contract:** Every panel (`Files`, `Jobs`, `Containers`, `Kubernetes`, `Network`, `Performance`, `Processes`, `Services`, `Applications`, `Agent`, `Find`) implements the `Provider` trait in `src/provider/mod.rs`. The shell (menu bar, panel frames, headline bar, command line, F-key bar) never hardcodes provider-specific layout logic.
3. **Model-external safety enforcement:** The local LLM never executes commands or file operations directly. All 35 built-in tools (plus any configured external MCP tools) pass through a deterministic Rust state machine (`src/tools/`) that classifies tools (`ReadOnly` / `Gated` / `Denied`), validates arguments and protected targets, issues single-use 60-second `PendingApproval` tokens, re-checks TOCTOU preconditions at execution time, and verifies real postconditions afterwards.
4. **Adaptive terminal rendering:** `src/theme.rs` detects color depth (`TrueColor`, `Color256`, `Ansi16`) and font/locale limits (`TERM=linux`, serial `vt*`, `LANG=C`, `--color`, `--ascii`) and adapts palettes, chart markers, borders, and redraw cadence accordingly.

## Module Map

```text
src/
├── main.rs            CLI argument parsing, `--run-job` worker entrypoint, terminal event loop
├── app/               Application state machine (100% testable with ratatui TestBackend)
│   ├── mod.rs         Core App struct, tick/job orchestration, F-key dispatch, source switching
│   ├── panel.rs       Panel state (provider, cursor, filter, multi-row marks)
│   ├── input.rs       Keyboard routing, search mode, command-line execution (`cd`, `bg`, shell)
│   ├── popup.rs       Modal popup state & key handling (Help, Source, Delete, Approve, FileView)
│   ├── mouse.rs       Hit-tested click, double-click, and scroll wheel handling
│   ├── clipboard.rs   Input-line cursor editing, bracketed paste, OSC 52 + host clipboard
│   └── tests.rs       End-to-end UI & state tests
├── tools/             Deterministic LLM tool registry & safety gate engine
│   ├── mod.rs         Core types (`Tier`, `GateDecision`, `PendingApproval`, `ToolExecution`)
│   ├── schema.rs      MCP-shaped JSON schemas & fail-closed `tier_of` registry
│   ├── policy.rs      Path normalization, symlink/protected-root guards, `/proc` ancestor checks
│   ├── evaluate.rs    Pre-execution argument validation, scope measurement, diff previews
│   ├── readonly.rs    Read-only inspection tool execution
│   ├── gated.rs       Approved mutating execution with TTL, replay, TOCTOU & postcondition checks
│   └── tests.rs       Security & policy unit test suite
├── provider/          Panel providers implementing `Provider`
│   ├── mod.rs         `Provider` trait, `Source`, `Item`, `Column`, `ActionDef`, `Outcome`, `Nav`
│   ├── files.rs       Dual-pane filesystem browser, non-clobbering copy/move, slow-mount reader
│   ├── jobs_panel.rs  Durable background jobs monitor (`F2 → Jobs`)
│   ├── agent.rs       Local LLM chat panel, tool loop, context compaction, `F7` benchmark runner
│   ├── perf.rs        CPU/mem/disk/NIC + NVIDIA (`nvidia-smi`) & AMD (`amdgpu` sysfs/hwmon)
│   ├── network.rs     Interfaces + RX/TX graphs, SMB/NFS shares, `~/.ssh/config`, listening ports
│   ├── kube.rs        4-level Kubernetes explorer (Contexts → Namespaces → Workloads → Pods)
│   ├── containers.rs  Docker Compose project & container manager with live stats
│   ├── services.rs    `systemd` unit control with `systemctl edit` overrides
│   ├── processes.rs   Direct `/proc` process manager bound by PID + start time
│   ├── apps.rs        `.desktop` application launcher explorer
│   ├── find.rs        Streaming recursive `Ctrl+F` search provider
│   └── winhost.rs     Optional WSL2 Windows host telemetry reader
├── durable_jobs.rs    Detached `setsid` worker engine (`--run-job`) & atomic JSON job store
├── jobs.rs            In-process worker pool for short background tasks & verdicts
├── llm.rs             Pure-Rust HTTP/1.1 + SSE client (`rustls` + `ring`) with tool-call parsing
├── mcp.rs             Native MCP client (`stdio` + Streamable HTTP/HTTPS) and `--mcp-server`
├── ui.rs              Ratatui layout, rendering, Rich 1/8-block charts, popups, ASCII sanitizer
├── theme.rs           4 skins (Rusty/Classic/Light/Black), Rich/Flat polish, capability detection
├── ticker.rs          Bottom headline bar ticker & contextual hints
├── viewer.rs          Built-in `F3 View` syntax/Markdown/image-header/hex file viewer
├── highlight.rs       Zero-dependency IDE-style syntax & unified diff highlighter
├── markdown.rs        Streaming-safe Markdown renderer with Unicode box tables
├── audit.rs           Append-only JSONL audit log with secret key redaction
├── caps.rs            Background machine capability probes (`sudo`, `systemd`, `docker`, `llm`, `k8s`)
├── config.rs          Atomic XDG TOML settings store with unknown-key preservation
├── settings.rs        `Ctrl+S` live Settings state & cycling logic
├── rmtree.rs          Measured recursive deletion with symlink & mount-boundary guards
├── transfer.rs        Safe copy/move destination & overwrite/rename/skip dialog
├── net.rs             UNC/SMB share parsing, mount probing, and `~/.ssh/config` parser
├── session.rs         Hardened workspace session persistence (`session.json`, `0700`/`0600`)
└── history.rs         Persistent command-line history with space-prefix privacy rule
```

## Adding a New Provider

1. Create `src/provider/<name>.rs` implementing `Provider`.
2. Add a variant to `Source` and `Source::ALL` in `src/provider/mod.rs`.
3. Wire instantiation in `App::switch_source` (`src/app/mod.rs`) and add hints in `src/ticker.rs`.
4. Add unit tests verifying listing, `details()`, `action()`/`perform()`, and `TestBackend` rendering.
