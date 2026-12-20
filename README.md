# rusty-commander

[![License: MIT](https://img.shields.io/badge/License-MIT-orange.svg)](LICENSE)
[![crates.io](https://img.shields.io/crates/v/rusty-commander.svg)](https://crates.io/crates/rusty-commander)
[![Release](https://img.shields.io/github/v/release/DrakTheDude/rusty-commander)](https://github.com/DrakTheDude/rusty-commander/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/DrakTheDude/rusty-commander/ci.yml?label=CI)](https://github.com/DrakTheDude/rusty-commander/actions/workflows/ci.yml)

A fast, security-hardened two-panel terminal workspace for **Linux and macOS** in the Norton Commander tradition — built in Rust and [ratatui](https://ratatui.rs) with zero async runtime, zero OpenSSL dependency, and zero desktop requirements.

Manage **files & archives, durable background jobs, systemd services, Docker containers/images/volumes, Kubernetes clusters, network interfaces & SSH hosts, processes, AMD/NVIDIA GPU & system telemetry, and a safety-gated MCP-enabled LLM agent** from a single keyboard- and mouse-driven TUI.

![Agent Detail cockpit in Rusty skin with live tool calls, GPU/VRAM/context gauges, decode-speed graph, F7 benchmark leaderboard, and paused approval gate](screenshots/agent-detail-rusty.jpg)

---

## Highlights

- **Single static binary (Linux & macOS):** No Tokio/async runtime or OpenSSL dependency — HTTPS/TLS uses `rustls` + `ring`. Ships as a signed APT repository / `.deb` (`amd64` & `arm64`), zero-dependency static `musl` binaries (`x86_64` & `aarch64`), Apple Silicon macOS tarballs (`aarch64-apple-darwin`), `cargo install rusty-commander`, and an Arch AUR `PKGBUILD`.
- **Works on every terminal:** Automatically adapts between 24-bit TrueColor, 256-color SSH/`tmux`, 16-color Linux virtual consoles (`TERM=linux` with console-font-safe block graphs), and pure 7-bit ASCII over serial/IPMI links (with automatic redraw throttling). Cycle anytime between **4 built-in skins** (**Rusty**, **Classic**, **Light**, and **Black** via `Ctrl+T`), toggle **`UI style`** between **Rich** (TrueColor vertical-gradient area graphs, modal backdrop dimming & drop shadows, menu/header gradients, zebra rows, crisp transitions) and **Flat**, and inspect host/subsystem/MCP health from the top-bar **`● Status`** button.
- **Security-hardened & post-verified:** Destructive verbs arm red on the first press and act only on the second; recursive deletes measure file/byte cost first, require `D`, and use dirfd-relative `openat(O_NOFOLLOW)` + `unlinkat` traversal; file copies strip setuid/setgid bits and write atomically via unpredictable `O_EXCL|O_NOFOLLOW` temp files; every mutating action verifies real system state afterwards instead of trusting exit codes.
- **Durable background jobs:** Large `F5`/`F6`/`F8` operations, `bg <cmd>` shell tasks, and large Agent transfers detach into `setsid` worker processes (`--run-job`) that survive `Ctrl+Q`, terminal closes, and SSH disconnects, with `(pid, start_time)` identity checks on cancellation.
- **Local-first & HTTPS-capable AI Agent (`Rusty`):** Talks directly to local `http://` or TLS-secured `https://` OpenAI-compatible `/v1` servers (`llama-swap` / `llama.cpp`, Ollama, vLLM, LiteLLM) with env-based Bearer auth (`RUSTY_LLM_API_KEY`, refused over non-loopback `http://`), **35 Rust-enforced tools** + native **MCP client & read-only `--mcp-server`**, fail-closed secret-path and protected-target guards, scrollable single-use approval modals, auto-context compaction, and a built-in `F7` model benchmark suite.

---

## The 12 Panels (`F2 Source` & `⊞ Dash`)

Start on the **2.0 Dashboard** (`Startup view: dashboard`) or toggle it anytime via **`Ctrl+D`**, the top-bar **`⊞ Dash`** button, or `F2 → Dashboard`. Each panel hosts any provider (listed alphabetically in `F2`), and the F-key bar adapts per panel and per selected item:

| Panel | What it shows | Key actions |
|---|---|---|
| **Dashboard** | Responsive 12-card live overview of all 11 panels + System Status, with rotating CPU/GPU/RAM/LLM/Network metrics, mini meters, and alert badges | `Arrows`/`Tab`/click select, `Enter`/click open panel, `F5` Refresh, `Ctrl+D`/`Esc`/`⊞ Dash` return |
| **Agent** | Local/HTTPS LLM chat (`Rusty`), rendered Markdown tables & syntax diffs, `F9` telemetry & Full Bench Workbench | `Enter` send / open gate, `F4` New, `F5` Model, `F6` Board / Gate, `F7` Bench, `F8`/`Ctrl+C` Stop, `Ctrl+K` Compact, `Ctrl+Y` Copy |
| **Applications** | Installed `.desktop` launchers (Linux) or `.app` bundles (macOS) | `Enter`/`F5` Run, `F4` Edit user copy, `F8` Uninstall |
| **Containers** | Docker containers grouped by Compose project plus `images/` & `volumes/` folders with live `docker stats` | `Enter` open project/folder/logs, `F4` Shell or Compose edit, `F5` Start, `F6` Restart, `F7` Stop / Prune, `F8` Remove |
| **Files** | Dual-pane file manager with read-only archive browsing (`.tar*`/`.zip`/`.deb`), configurable sort (`Alt+S`), bookmarks (`Ctrl+B`), `chmod` (`Alt+P`), optional XDG Trash & Vim mode, and built-in **`F3 View`** (syntax/Markdown/image/hex + `/` search) | `Enter` open/browse archive, `F3` View, `F4` Edit, `F5` Copy/Extract, `F6` Move, `F7` Mkdir, `F8` Delete/Trash, `Alt+S` Sort, `Alt+P` chmod, `Ctrl+B` Bookmarks, `Ctrl+F` Search, `Insert`/`+`/`-`/`*` Mark |
| **Jobs** | Detached durable background jobs with live progress, MB/s, and ETA | `Enter` jump to destination / inspect, `F3` view shell log, `F7` Clear done, `F8` Cancel / Remove |
| **Kubernetes** | 4-level drill-down: **Contexts → Namespaces → Workloads** (Deployments, StatefulSets, DaemonSets, CronJobs, Services, Ingresses, ConfigMaps) **→ Pods** via `kubectl` | `Enter` drill / pod logs, `F3` Info & live YAML, `F4` AllPods / shell, `F5` Scale, `F6` Rollout restart, `F7` Events / prev logs, `F8` Delete / Scale 0 |
| **Network** | Live **Interfaces** (2-min RX/TX graphs), SMB/NFS **Shares**, `~/.ssh/config` **SSH Hosts**, and listening **Ports** | `Enter` open share / launch `ssh`, `F4` Active/All, `F5` Mount, `F6` Probe, `F7` Ping, `F8` Unmount / Forget |
| **Performance** | Per-core CPU, memory, swap (Linux `/proc` & macOS Mach/`vm_stat`), **NVIDIA** (`nvidia-smi`) & native **AMD** (`amdgpu` sysfs/hwmon — APU GTT + VRAM carve-out & discrete VRAM), disk space/I/O, NICs, and WSL2 Windows host stats | `F4` Storage space vs I/O, `F9` live 2-minute Detail graphs |
| **Processes** | Direct `/proc` (Linux) or `/bin/ps` + `lsof` (macOS) viewer, identity-bound by PID + start time; protects `init`/`launchd`, `sshd`, `dbus`, and self | `F4` Mine/All, `F6` Sort (CPU/Mem/PID/Name), `F7` Force Kill (`SIGKILL`), `F8` Term (`SIGTERM`) |
| **Search** | Streaming recursive filename & content search (literal, globs, linear-time `regex-lite` regex, whole-word, hidden/noise/size filters) with stacked Files/Content sections & `F9` syntax-highlighted match preview | `Enter` open in Files, `F3` View at line, `F4` Edit at line, `F5` ByFile/Matches, `F7`/`Ctrl+F` New search, `Ctrl+A` Ask Rusty |
| **Services** | `systemd` units with live post-action state verification | `Enter` journal logs, `F4` `systemctl edit` override, `F5`–`F8` Start / Restart / Stop / Enable-Disable |

> **Tip:** Press **`Ctrl+A`** from any non-Agent panel to open Rusty in the opposite panel with the selected item's path and context pre-filled.

---

## Screenshots

### Safety-Gated Agent Actions (Scrollable Approval Gate & Auto-Compacting Tool Loops)
Mutating tools never execute silently. Rusty pauses inline with a hazard-stripe banner and opens a scrollable, single-use 60-second approval modal showing full wrapped arguments, preconditions, and previews where **`Enter` is deliberately ignored** — only **`A`** approves.

![Scrollable single-use approval modal showing wrapped delete scope, preconditions, and token TTL](screenshots/agent-approval-modal.jpg)

![Agent split beside Files with multi-step read-only find_files calls and automatic context compaction](screenshots/agent-files-split.jpg)

### Dual-Pane Files, Classic Skin & Live Settings
Two-pane navigation with `F3 View`, archive browsing, non-clobbering copy/move, top-bar **`● Status`** & **`≡ Settings`**, and instant `Ctrl+T` switching between **Rusty** and **Classic Norton Commander** skins across TrueColor, 256-color, 16-color, and pure ASCII modes.

![Dual-pane Files panel in Rusty skin with Status and Settings top bar](screenshots/files-dual-pane.jpg)

![Classic Norton Commander skin showing Performance Detail GPU graph and live Settings overlay](screenshots/classic-settings.jpg)

### Light (Paper) & Black (OLED / Noir) Skins + `Ctrl+F` Search
Cycle between all four skins (**Rusty**, **Classic**, **Light**, **Black**) anytime with `Ctrl+T`, toggle **`UI style`** (`Rich` vs `Flat`), and search filenames & file contents recursively with `Ctrl+F` (with stacked `Files`/`Content` sections and `F9` syntax-highlighted match preview).

![Light (Paper) skin with modal backdrop dimming, drop shadow, and live Settings overlay](screenshots/light-theme.png)

![Black (OLED / Noir) skin showing Performance Detail telemetry and per-core meters](screenshots/black-theme.png)

![Search panel with stacked Files and Content sections and F9 syntax-highlighted context preview](screenshots/search-panel.png)

### Performance Telemetry & Network Diagnostics (`F9 Detail`)
Live 2-minute graphs for NVIDIA/AMD GPUs, per-core CPU, memory, WSL2 Windows host telemetry, and network RX/TX rates alongside listening ports and SSH/SMB discovery.

![Performance Detail panel showing WSL2 Windows host, RTX 4090 GPU/VRAM live graph, and F3 Info](screenshots/performance-detail.jpg)

![Network Detail panel showing 10GbE interface, live RX/TX graph, listening ports, and F3 Info](screenshots/network-detail.jpg)

### Containers, Kubernetes & Durable Background Jobs
Manage Compose projects, images, and volumes alongside 4-level Kubernetes drill-down and detached `setsid` background jobs that survive quitting Rusty or dropping SSH.

![Containers Detail panel showing Compose stacks, images and volumes folders, and F3 Info](screenshots/containers-detail.png)

![Kubernetes contexts panel beside Durable Background Jobs panel](screenshots/kubernetes-jobs.png)

<details>
<summary><strong>More panels: Services, Processes, Applications &amp; Sectioned F1 Help</strong></summary>

#### Systemd Services (`F9 Detail` + `F3 Info`)
![Systemd Services Detail panel with unit inspector](screenshots/services-detail.jpg)

#### Processes (`F9 Detail` + Self-Protection & `F3 Info`)
![Processes Detail panel sorted by CPU with self-protection guard](screenshots/processes-detail.jpg)

#### Applications (`F9 Detail` + `.desktop` Launcher Info)
![Applications Detail panel with launcher and deb package details](screenshots/applications-detail.jpg)

#### Built-in Scrollable Help (`F1`)
![Sectioned scrollable F1 Help overlay](screenshots/help-overlay.jpg)

</details>

---

## Local LLM Agent & Safety Architecture

All **35 built-in tools** (plus any external MCP tools) are parsed, validated, and enforced in Rust outside the model:

- **20 read-only tools** run automatically (and are also exposed over `--mcp-server`): workspace context, file listing, recursive `find_files`, recursive `search_file_content` (grep), file reading, `inspect_archive` (`.tar*`/`.zip`/`.deb`), `list_durable_jobs` (+ log tail), system summary, processes, systemd status/logs, Docker containers/images/volumes/logs, disk usage, AMD/NVIDIA GPU status, LLM/benchmark status, network interfaces, listening ports, and Kubernetes workloads/CronJobs/Services/Ingresses/ConfigMaps/pod logs.
- **15 gated mutating tools** require explicit human approval (`A` in the scrollable 60 s modal) and run TOCTOU + postcondition checks: `write_text_file`, `edit_text_file` (unified diff preview), `copy_file`, `copy_directory`, `move_file` (cross-filesystem), `delete_path` (measured scope + optional XDG Trash), `chmod_path`, `extract_archive`, `mkdir`, `diagnostic_snapshot`, `signal_process`, `restart_service`, `restart_container`, `scale_k8s_workload`, and `rollout_restart_k8s`.
- **Fail-closed protections:** Unknown tools, sensitive secret paths (`~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, `/etc/shadow`, `/proc/*/environ`, `~/.cargo/credentials*`, `~/.netrc`, Rusty's own config/state/audit dirs), and critical targets (PID 1/2, kernel threads, non-leader TIDs, `sshd`/`dbus`/`polkit`/`systemd-resolved`, `.target` units, `/`, `$HOME`, mount points, scaling `kube-system` to 0) are hard-denied before any gate opens. All actions log redacted `0600` JSONL to `~/.local/state/rusty-commander/agent.jsonl`.
- **Companion docs & stack:** See [SECURITY.md](SECURITY.md) for the full threat model, [docs/local-llm.md](docs/local-llm.md) for measured 8 GB–24 GB GPU model benchmarks, and [examples/llm-stack/](examples/llm-stack/) for a ready-to-run `llama-swap` Docker Compose stack + optional Windows WSL2 tray monitor.

### Native MCP Client & Read-Only `--mcp-server`

Connect external **Model Context Protocol (MCP)** servers over `stdio` or Streamable `http://` / `https://` in `~/.config/rusty-commander/config.toml`. External tools are namespaced as `mcp__<server>__<tool>` and **open Rusty's ephemeral 60 s approval gate by default** unless explicitly opted into `read_only` or `read_only_tools`:

```toml
[mcp_servers.prometheus]
url = "https://mcp.homelab.internal/mcp"
api_key_env = "PROM_MCP_TOKEN"
read_only = true

[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "$GITHUB_TOKEN" }
read_only = false
read_only_tools = ["get_issue", "list_repos"]
```

You can also expose Rusty's **20 read-only Linux diagnostic tools** to external MCP clients (local or over SSH) with zero extra daemons — mutating tools are never advertised or runnable in headless mode:

```bash
ssh my-server rusty-commander --mcp-server
```

---

## Install

### Ubuntu 22.04+ / Debian 12+ (APT Repository or `.deb`)

Install and receive automatic GPG-verified updates via the GitHub Pages APT repository (`amd64` & `arm64`):

```bash
curl -fsSL https://drakthedude.github.io/rusty-commander/rusty-commander.gpg \
  | sudo tee /usr/share/keyrings/rusty-commander.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/rusty-commander.gpg] https://drakthedude.github.io/rusty-commander stable main" \
  | sudo tee /etc/apt/sources.list.d/rusty-commander.list
sudo apt update && sudo apt install rusty-commander
```

Or download the `.deb` (`amd64` or `arm64`) and `SHA256SUMS` directly from [Releases](https://github.com/DrakTheDude/rusty-commander/releases/latest):

```bash
sha256sum -c SHA256SUMS --ignore-missing
sudo apt install ./rusty-commander_<version>-1_amd64.deb
```

### Static Linux Binary (RHEL / Rocky / Alma / Alpine / Rescue ISOs)

Zero dynamic dependencies (`musl` static binary for `x86_64` and `aarch64`):

```bash
tar -xzf rusty-commander-<version>-x86_64-linux-musl.tar.gz
sudo install -m 755 rusty-commander-<version>-x86_64-linux-musl/rusty-commander /usr/local/bin/
```

### macOS (Apple Silicon)

Download the Apple Silicon tarball from [Releases](https://github.com/DrakTheDude/rusty-commander/releases/latest) (or install via `cargo install rusty-commander`):

```bash
tar -xzf rusty-commander-<version>-aarch64-apple-darwin.tar.gz
sudo install -m 755 rusty-commander-<version>-aarch64-apple-darwin/rusty-commander /usr/local/bin/
```

### Cargo (`crates.io`) & Arch Linux (AUR `PKGBUILD`)

- **Cargo (`crates.io`)** (Rust stable, `edition = "2024"`):

```bash
cargo install rusty-commander
```

- **Arch Linux:** Ready-to-use `PKGBUILD` in [packaging/aur/PKGBUILD](packaging/aur/PKGBUILD) (pulls the static `musl` binary for `x86_64` / `aarch64`).

Or clone and build locally:

```bash
git clone https://github.com/DrakTheDude/rusty-commander.git
cd rusty-commander
cargo build --release
./target/release/rusty-commander
```

Run lints and tests:

```bash
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

---

## CLI Options & Key Reference

```text
rusty-commander [OPTIONS]
  --color <MODE>      Override color/display mode: auto, truecolor, 256, 16, ascii
  --ascii             Force 16-color pure 7-bit ASCII mode (serial / IPMI / minimal TTY)
  -V, --version       Print version and exit
  -h, --help          Print help and exit
  --dump-tool-schemas Print Agent tool JSON schemas and exit
  --mcp-server        Run as a read-only stdio MCP server (JSON-RPC 2.0) and exit
```

| Key / Command | Action |
|---|---|
| `Tab` | Switch active panel (or cycle cards on Dashboard) |
| `Enter` | Open folder / launch app / view logs / run command line / submit chat or open approval gate |
| `Backspace` | Go up one level |
| `Ctrl+D` / `⊞ Dash` | Toggle **2.0 Dashboard** overview (`Esc` returns) |
| `F1` | Built-in sectioned scrollable help |
| `F2` | Switch panel source (alphabetical) |
| `F3` | **View** regular files (syntax, Markdown, image, hex, `/` search + `n`/`N` jumps) or show item **Info** / live K8s YAML |
| `F4`–`F8` | Context-sensitive actions for the active panel and item |
| `F9` | Cycle layout: **Split** → **Detail** (live telemetry/graphs) → **Full** |
| `F10` | Live filter current panel (`Enter` keeps, `Esc` clears) |
| `Alt+S` / `Alt+P` | Files: cycle sort order (Name/Size/Modified/Ext) / change permissions (`chmod` octal or `+x`/`go-rwx`) |
| `Ctrl+B` / `Ctrl+F` | Open folder **Bookmarks** / **Search** files & content (regex, globs, `F9` context preview, `F3`/`F4` jump to line) |
| `Ctrl+A` | **Ask Rusty** — open Agent opposite with selected item's context pre-filled |
| `Ctrl+K` / `Ctrl+Y` | Agent: compact older tool outputs / copy last code block or reply |
| `Ctrl+O` | Drop into your interactive shell in the active folder (`Ctrl+D` or `exit` returns) |
| `bg <cmd>` | Run `<cmd>` as a detached durable background shell job (`F2 → Jobs`) |
| `Ctrl+T` | Cycle skin (**Rusty** / **Classic** / **Light** / **Black**) |
| `Ctrl+S` | Open **Settings** (`~/.config/rusty-commander/config.toml` — skin, live **Display mode**, **UI style** Rich/Flat, File sort, Vim mode, Delete to Trash, layout, **Restore session**, refresh, editor, LLM URL/model/API key env) |
| `● Status` (top bar) | Click to toggle **System Status** (host, uptime, display mode, all 5 subsystem checks, LLM & MCP servers, durable jobs) |
| `Ctrl+Q` / `×` | Quit (durable background jobs keep running) |

---

## Documentation, Contributing & License

- **Release history:** See [CHANGELOG.md](CHANGELOG.md).
- **Architecture & Security:** See [ARCHITECTURE.md](ARCHITECTURE.md) and [SECURITY.md](SECURITY.md).
- **Feedback & PRs:** See [CONTRIBUTING.md](CONTRIBUTING.md). Built by **Petr Draxler** — issues and pull requests are welcome via [GitHub Issues](https://github.com/DrakTheDude/rusty-commander/issues).
- **License:** [MIT License](LICENSE) — copyright (c) 2026 Petr Draxler. Third-party crate notices are in [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES).
