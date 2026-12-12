# rusty-commander

A two-panel terminal workspace for Ubuntu and Debian, in the Norton Commander tradition: a clean
top menu bar with live system badges, two flexible panels, a rolling headline & job bar right
above a live command line, and an F-key bar.

The panels are not just files. Each one can show **Agent** (a local LLM assistant with gated
system tools and a live telemetry cockpit), **Applications**, **Containers**, **Files**,
**Jobs** (durable background transfers & shell jobs that survive `Ctrl+Q` and SSH drops),
**Kubernetes**, **Network** (live interfaces, shares & mounts, SSH hosts, and listening ports),
**Performance** (with live NVIDIA & native AMD GPU/APU telemetry and Windows host stats on WSL),
**Processes**, or **Services** — and the F-keys change to match what is selected.

It runs in any terminal — including over SSH and bare Ubuntu Server consoles (`TERM=linux`),
with automatic color & glyph adaptation and zero GNOME dependencies — works with the keyboard or
the mouse, and ships in two skins (**Ubuntu** and **Classic** Norton Commander blue, `Ctrl+T`).
See [CHANGELOG.md](CHANGELOG.md) for what's new in every release.

![Agent panel with live F9 Telemetry & Braille decode-speed graph](screenshots/agent-detail-cockpit.png)

## Install

Download the `.deb` for your machine from [Releases](../../releases/latest) (`amd64` for most
PCs and servers, `arm64` for ARM boards and servers), verify `SHA256SUMS`, and install:

```bash
sha256sum -c SHA256SUMS --ignore-missing
sudo apt install ./rusty-commander_<version>-1_amd64.deb
```

On non-Debian distros (RHEL, Rocky, Alma, Alpine, rescue ISOs), grab the zero-dependency static
`musl` tarball (`rusty-commander-<version>-x86_64-linux-musl.tar.gz` or `aarch64-linux-musl.tar.gz`)
from [Releases](../../releases/latest) and copy `rusty-commander` into `/usr/local/bin/`.

Start it with `rusty-commander` (optional flags: `--color auto|truecolor|256|16|ascii`, `--ascii`,
`--version`), or from your desktop's app menu.

- **Upgrade:** install the newer `.deb` the same way.
- **Had `drax-commander`?** That was this app's old name. Installing `rusty-commander` replaces
  it and migrates your settings, history, and recent shares automatically on first start.
- **Remove:** `sudo apt remove rusty-commander`
- **Requirements:** Ubuntu 22.04+ or Debian 12+ (`glibc >= 2.35`).

## Panels (`F2 Source`, alphabetical)

- **Agent (Rusty):** Talk to any local OpenAI-compatible LLM (`llama-swap` / `llama.cpp`,
  Ollama, vLLM) right beside your panels — zero cloud keys, Unicode-aligned Markdown tables, and
  IDE-style syntax & red/green unified-diff highlighting across both skins. Chat and `F7 Bench`
  leaderboards persist across restarts (`F4 New` clears the saved chat while keeping your saved
  benchmarks, `F5 Model` switches models, `F7 Bench` benchmarks the active model, `F8`/`Ctrl+C`
  stops a reply or benchmark). Press **`Ctrl+A`** from any panel to hand off the selected item to
  Rusty in the opposite panel. LLM-dependent controls automatically grey out when no local LLM is
  reachable.
  - **30 built-in tools, enforced in Rust outside the model:** 17 read-only inspections (files,
    recursive `find_files`, processes, services & logs, Docker containers & logs, live network
    interfaces & listening ports, Kubernetes workloads & pod logs, disk, GPU, and `get_llm_status`
    including saved cross-session `F7 Bench` results) run automatically. 13 mutating tools
    (creating text files or executable scripts, surgical `edit_text_file` with unified diff
    preview, `copy_file`/`copy_directory`, cross-filesystem `move_file`, measured `delete_path`,
    `mkdir -p`, diagnostic snapshots, signalling processes, restarting services or containers,
    scaling or rollout-restarting Kubernetes workloads) pause inline with a preview first, then
    require explicit confirmation (`Enter`/`F6` → `A`; `Enter` inside the modal is ignored;
    single-use 60 s token; verified afterwards). Protected targets (PID 1/2, kernel threads, this
    app, `sshd`/`dbus`, `/`, `$HOME`, system dirs, mount points, scaling `kube-system` to 0) fail
    closed automatically.
  - **`F9` Detail & Full Screen:** Press `F9` once for **`Agent · Telemetry & Bench`** (live
    `tok/s`, TTFT, GPU/VRAM & dynamic auto-detected context gauges, live Braille decode-speed
    graph, and score-ranked persistent `F7 Bench` leaderboard). `F7` arms with a warning, warms up
    the model, and runs a 6-step speed + tool/safety + ops-reasoning benchmark with a live progress
    bar in the headline bar. Press `F9` again for a centered Full-Screen chat with a live HUD bar
    and rotating ASCII Rusty gear.
  - **Smart Context & QoL:** Auto-compacts bulky older tool outputs before hitting context limits
    (plus automatic HTTP 400 recovery retry), with `Ctrl+K` manual compact, `Ctrl+E`/`Ctrl+X`
    prompt history recall, and `Ctrl+Y` OSC 52 clipboard copy of the last code block or reply.
  - See [docs/local-llm.md](docs/local-llm.md) for measured model benchmarks (8 GB to 24 GB GPUs)
    and [examples/llm-stack/](examples/llm-stack/) for a ready-to-run `llama-swap` Docker Compose
    stack and optional Windows WSL2 system tray.
- **Applications:** Launch (`F5`), edit a user launcher copy (`F4`), or uninstall (`F8`).
- **Containers:** Docker containers grouped by Compose project; logs (`Enter`), shell (`F4`),
  start (`F5`), restart (`F6`), stop (`F7`), remove (`F8`).
- **Files:** Built-in **`F3 View`** read-only file viewer (line-numbered syntax highlighting with
  wrap toggle, rendered Markdown with `M` raw toggle, PNG/JPEG/GIF/WebP/BMP dimension header
  inspection, and hex dump for binaries); durable background copy (`F5`), move (`F6`), and
  measured recursive delete (`F8`) through safe dialogs that never overwrite without asking;
  new folder (`F7`); edit (`F4`); recursive find (`Ctrl+F`). Mark multiple items with `Insert`
  (or `+` / `-` by glob such as `*.log`, `*` to invert) to act on them together.
- **Jobs:** Live monitor for **durable background jobs** that run in detached worker processes
  (`rusty-commander --run-job`) and survive `Ctrl+Q`, terminal closes, and SSH disconnects.
  Large `F5`/`F6`/`F8` operations, `bg <cmd>` shell tasks from the command line, and large
  (`≥ 64 MiB`) Agent transfers detach automatically with live MB/s and ETA in the headline bar
  (`F3` views shell logs, `Enter` jumps to transfer destinations, `F8` cancels or removes, `F7`
  clears finished jobs).
- **Kubernetes:** Drill through **Contexts → Namespaces → Workloads** (`F4` toggles `AllPods`)
  **→ Pods** via `kubectl`; pod logs (`Enter`), shell (`F4`), verified Scale (`F5`), verified
  Rollout Restart (`F6`), Events / Previous logs (`F7`), armed Delete / Scale 0 (`F8`). Greyed out
  in `F2` with the reason when `kubectl` or kubeconfig contexts are absent.
- **Network:** Four live sections (**Interfaces**, **Shares**, **SSH Hosts**, **Ports**): live NICs
  with `F4 All/Active` and 2-minute dual-series RX/TX Braille graphs in `F9` Detail; SMB/NFS shares
  (`F5 Mount`, `F6 Probe`, `F7 Ping`, `F8 Unmount/Forget`, `Enter` opens in Files); **SSH Hosts**
  parsed from `~/.ssh/config` (`Enter` launches `ssh`, `F6` probes port RTT, `F7` pings); and local
  TCP/UDP listening sockets with owning PID/process and peer counts.
- **Performance:** Live CPU per core, memory, swap, NVIDIA (`nvidia-smi`) and native AMD
  (`amdgpu` sysfs/hwmon, including unified-memory APUs with GTT + VRAM carve-out) **GPU**
  utilization / temperature / power / clock and **VRAM / GTT** (when present), disks with space
  and read/write (`F4`), and active network links. `F9` Detail draws a live 2-minute graph for
  the highlighted resource. On WSL2, shows the **Windows host** CPU, RAM, and drives first.
- **Processes:** Sort by CPU, memory, PID, or name (`F6`); `F8` sends `SIGTERM` and verifies
  exit, `F7` forces `SIGKILL` as a separate armed step. Identity-bound by PID + start time.
- **Services:** Inspect systemd units, tail journal logs (`Enter`), edit via override (`F4`),
  start/restart/stop/enable/disable — verified by live unit state afterwards.

Every mutating action verifies what is actually true afterwards instead of blindly trusting an
exit code.

## Screenshots

**Gated approval flow (`F9` Detail):** Rusty explains what it's about to write, pauses inline
with a syntax-highlighted preview, and opens an ephemeral single-use approval modal (`A` approves,
`Enter` is ignored) beside live GPU/VRAM and speed telemetry.

![Agent inline pause and ephemeral approval modal with syntax-highlighted preview](screenshots/agent-approval-gate.png)

**Centered Full-Screen Agent (`F9` Full) in Classic Norton Commander skin (`Ctrl+T`):** Clean
106-column reading frame with a live Rusty HUD bar (`tok/s`, VRAM, GPU %, context %) and bottom
headline bar.

![Full-screen Agent panel in Classic Norton Commander skin](screenshots/agent-fullscreen-classic.png)

**Performance (with live NVIDIA GPU & VRAM) + `F2` Source picker:** Alphabetical panel switcher
over the live Performance monitor (Windows host + RTX 4090 GPU/VRAM + 32-core WSL VM) and Files.

![Performance panel with GPU and VRAM rows and alphabetical F2 panel picker](screenshots/performance-f2-picker.png)

**Agent + `Ctrl+S` Settings:** Switch skins, choose local LLM endpoints (`llama-swap` on `:9292`
or Ollama on `:11434`), and rotate live models with arrow keys.

![Agent panel with Ctrl+S settings open](screenshots/agent-settings.png)

**Agent + Files + optional Windows WSL2 GPU Tray:** After approval, `check_and_install_python.sh`
is written as executable (`0755`), verified, and reflected immediately in Files; the companion
tray in [`examples/llm-stack/tray/`](examples/llm-stack/tray/) monitors VRAM and unloads models
in one click.

![Agent creating an executable script beside Files with the Windows WSL2 LLM tray](screenshots/agent-files-tray.png)

**Containers** in the Classic skin: a Compose project opened, with `F3` showing image, restart
policy, and mounts.

![Containers in the Classic Norton Commander skin](screenshots/containers-classic.png)

## Keys at a glance

| key | does |
|---|---|
| `Tab` | switch between panels |
| `Enter` | open folder / run app / service or container logs / submit Agent chat or open paused gate |
| `Backspace` | up one folder |
| `F1` | help: full key reference in the app |
| `F2` | choose what this panel shows (alphabetical) |
| `F3` | **View** regular files (syntax/Markdown/image/hex) or **Info** for other items |
| `F4`–`F8` | context actions for the active panel (Agent: `F4` New, `F5` Model, `F6` Gate, `F7` Bench, `F8` Stop) |
| `F9` | layout: **Split** (two panels) → **Detail** (wide panel + live telemetry/graphs) → **Full** |
| `F10` | filter this panel (`Enter` keeps, `Esc` clears) |
| `Ctrl+F` | recursive find by name below this folder (`*.rs`, etc.) |
| `Ctrl+A` | **Ask Rusty** — open Agent opposite with the selected item's context pre-filled |
| `Ctrl+K` / `Ctrl+Y` | Agent: compact older context / copy last code block or reply (OSC 52) |
| `Ctrl+O` | drop into your shell in this folder (`Ctrl+D` or `exit` returns) |
| `bg <cmd>` | run `<cmd>` as a durable background shell job (survives `Ctrl+Q`; `F2 → Jobs`) |
| `Ctrl+T` | toggle skin (Ubuntu / Classic) |
| `Ctrl+S` | settings (or click **≡ Settings**) |
| `Ctrl+Q` / `×` | quit |

**Two presses for anything destructive.** Delete, stop, kill, unmount: the first press arms it
(red), the same key again acts, any other key cancels. Folder deletion measures files, folders,
size, and largest items first, and only **`D`** deletes.

## Settings (`Ctrl+S`)

Saved atomically to `~/.config/rusty-commander/config.toml`: editor, skin (Ubuntu / Classic),
display mode (auto / truecolor / 256-color / 16-color / ASCII), startup layout, auto-refresh
pace, hidden files, mouse support, headline ticker mode, copy/move confirmation, **LLM endpoint**,
and **LLM model** (live arrow rotation across `/v1/models`).

## Build from source

Requires Rust stable (`edition = "2024"`, zero external C/OpenSSL dependencies):

```bash
git clone https://github.com/DrakTheDude/rusty-commander-releases.git
cd rusty-commander-releases
cargo build --release
./target/release/rusty-commander
```

Run the test & lint suite:

```bash
cargo clippy --all-targets -- -D warnings
cargo test
```

## Feedback & Contributing

Built by **Petr Draxler**. Bug reports, feature ideas, and pull requests are welcome via
[GitHub Issues](https://github.com/DrakTheDude/rusty-commander-releases/issues).

## License

MIT License — copyright (c) 2026 Petr Draxler. See [LICENSE](LICENSE). Bundled open-source
dependencies keep their own licenses in [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES) (also
installed under `/usr/share/doc/rusty-commander/`).
