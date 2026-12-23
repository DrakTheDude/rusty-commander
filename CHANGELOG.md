# Changelog

All notable changes to **rusty-commander** are documented in this file.
Versions follow semantic versioning (`MAJOR.MINOR.PATCH` — minor bumps add features, patch bumps fix bugs).

## [2.0.9] - 2026-12-22

### Added
- **Grouped `Applications` with Cargo, Homebrew & macOS Uninstall (`src/provider/apps.rs`, `src/provider/dashboard.rs`):**
  - Grouped `Applications` with `░▒▓ … (N) ▓▒░` section dividers across both Linux and macOS: **`User Apps`**, **`Cargo Crates`**, **`Homebrew`** *(macOS)*, and **`System Apps`** (automatically classifying `/Applications/Safari.app` and other `/System/*` symlinks under `System Apps`).
  - Reads `$CARGO_HOME/.crates2.json` (zero subprocesses, cross-platform) to list `cargo install` binaries with version tags, `F5 Run`, and `F8 Uninstall` (`cargo uninstall`).
  - Reads top-level Homebrew formulae (`INSTALL_RECEIPT.json` `installed_on_request: true`, zero subprocesses) on macOS with versions and `F8 Uninstall` (`brew uninstall`), plus `Info.plist` version/Bundle ID details and working `F8 Uninstall` for user `.app` bundles (via `brew uninstall --cask` when Homebrew-managed, or `rm -rf` / `sudo rm -rf`, while keeping SIP-protected system apps safely withheld).
  - Updated Dashboard `Applications` count to exclude header rows and display macOS-native wording (`installed apps` / `.app · Cargo · Homebrew`).

### Fixed
- **Unified Memory Gauge Alignment (`src/ui.rs`, `src/provider/agent.rs`):** Dynamically sized the `Hardware & Context` label column in both `Detail` and `Full` views so 7-char `Unified` no longer hugs or shifts its gauge bar relative to `GPU` and `CTX`, and recognized `Unified` alongside `GTT` so Apple Silicon reports `24G Unified` consistently across telemetry and Bench receipts.
- **Seam-Free Rich Graphs in macOS `Terminal.app` (`src/theme.rs`, `src/ui.rs`):** Auto-detected `TERM_PROGRAM=Apple_Terminal` (`TermCaps::solid_graph_cells`) to render Rich area graphs with solid background cells (`" "` + `bg`), eliminating CoreText `▁..▇` descender hairlines and uneven bottom rows while preserving smooth 1/8-block sub-cell gradients in Ghostty, iTerm2, WezTerm, Kitty, Alacritty, and Windows Terminal.

## [2.0.8] - 2026-12-22

### Added
- **macOS `launchd` Services Backend (`src/provider/services.rs`, `src/caps.rs`, `src/provider/dashboard.rs`, `src/tools/`):**
  - Full `Services` panel support on macOS backed by `launchctl`: lists user LaunchAgents (`launchctl list`) and system LaunchDaemons (`launchctl print system`) alongside disabled states (`launchctl print-disabled`), grouped into **Failed → Active → Inactive** with 3rd-party/user services sorted ahead of built-in `com.apple.*` daemons.
  - Supports `F5 Start` (`kickstart`), `F6 Restart` (`kickstart -k`), `F7 Stop` (`kill SIGTERM`), `F8 Enable/Disable`, `F4 Edit` (with SIP read-only guard for `/System/*` plists), `F3` Details (`launchctl print`), and `Enter` Logs (plist log paths or `/usr/bin/log show` unified logs), verifying live post-action state.
  - Shows a green **`launchd`** top-bar badge and live Dashboard running/failed counts on macOS, wires `get_service_status`, `tail_service_logs`, and `restart_service` Agent/MCP tools to `launchd`, and adds critical macOS system daemons to `PROTECTED_UNITS`.
- **Apple Silicon GPU Telemetry & macOS Disk I/O (`src/provider/perf.rs`, `src/provider/dashboard.rs`):**
  - Native Apple Silicon GPU telemetry via `ioreg -r -d 1 -c IOAccelerator` (no `sudo` required): reports GPU model & core count, live `Device Utilization %`, and `Unified` memory usage across **Performance**, **Dashboard**, and Agent/MCP `get_gpu_status`.
  - Native macOS disk I/O throughput via `ioreg -r -l -c IOBlockStorageDriver` with APFS container/slice matching (`/dev/disk3s1s1` → `disk0`), enabling live Read/Write rates, graphs, and `F4` space ↔ I/O toggle on macOS `Storage` rows.
  - Wired macOS `sysctl` hardware detection (`machdep.cpu.brand_string` + `hw.memsize`) and Apple M1–M5 memory bandwidth estimates into `probe_hardware_summary` for Agent Bench exports and cockpit display.

### Fixed
- **macOS `get_disk_usage` BSD `df` Compatibility (`src/tools/readonly.rs`):** Replaced GNU-only `df -P -B1` with POSIX `df -P -k` and a space-safe parser (`parse_df_posix_k`) so disk usage checks work cleanly on both Linux and macOS (including mount paths with spaces).
- **macOS Dashboard RAM & Live Metrics (`src/provider/dashboard.rs`, `src/provider/perf.rs`):** Fixed the macOS Dashboard RAM tile unpacking swapped MiB values as bytes, and wired live macOS CPU %, 1m load average, `netstat -ibn` network throughput (preferring `en*`), and `lsof` TCP listening port counts into `collect_fast()`.

## [2.0.7] - 2026-12-22

### Improved
- **Grouped `Processes` with `░▒▓ … ▓▒░` Dividers (`src/provider/processes.rs`):** Grouped processes into **`Attention`** (zombie/uninterruptible), **`Active`** (`≥ 1.0%` CPU), **`Your Processes`**, and **`System & Services`** with count and total memory right in each divider while preserving the active sort order (`CPU`, `Mem`, `PID`, `Name`).
- **Grouped Docker `Images` & Accurate `*` Pattern Hint (`src/provider/containers.rs`, `src/app/input.rs`):** Grouped Docker images into **`Local & Hub`**, **`Registry`**, and **`Dangling`** with `░▒▓ … ▓▒░` dividers (showing count + total size per group), and updated the Mark/Unmark modal hint from `*.*` to **`* (all)`**.
- **Containers `F3 Info` & Marked-Items Size Sum (`src/provider/containers.rs`, `src/provider/mod.rs`, `src/ui.rs`):** Pressing `F3 Info` on the `Images` or `Volumes` folder rows now displays counts, dangling count, total/largest image size, and volume driver breakdowns instead of an empty window. Marking images now shows their combined total size in the panel footer via `Provider::marked_summary`.

## [2.0.6] - 2026-12-21

### Improved
- **Focused Input Modals (`src/app/popup.rs`, `src/app/mod.rs`, `src/app/input.rs`, `src/ui.rs`):** Added a reusable `Popup::Input` modal matching Rusty's popup border, drop shadow, Rich theme, and `--ascii` mode (with `Enter`, `Esc`/`F10`, `←`/`→`, `Home`/`End`, `Backspace`/`Delete`, `Ctrl+U`, and `Ctrl+V` paste) for **`Files` → `F7 Mkdir`**, **`Files` → `chmod`**, **`Files` → `+`/`-` Mark/Unmark pattern**, **`Network` → `F5 Mount`**, and **`Kubernetes` → `Scale`**.
- **Polished Bench Receipts (`src/provider/agent.rs`, `src/ui.rs`):** Upgraded in-chat benchmark receipts with uniform-width `░▒▓ … ▓▒░` dividers matching Performance/Services/Network (`Full Bench (3× avg) [1/3]`, `Start`, `End`), paragraph spacing, aligned key-value hardware/summary blocks, run duration, and live peak-vs-start GPU clock deltas (`MCLK`/`SCLK`) to clearly distinguish idle startup clocks from boosted run clocks.
- **Quick vs Full Batch-All Choice (`src/app/popup.rs`, `src/provider/agent.rs`, `src/ui.rs`):** Pressing `b` in `F6 Board` now prompts **`[1/q] Quick (1×)`** vs **`[3/f] Full (3× avg)`**, unified onto `start_batch_bench(models, runs_per_model)` so multi-run batches aggregate cleanly into each model's `Full` or `Quick` slot.
- **Hardware Bandwidth & Memory Speed in Bench Exports (`src/app/mod.rs`):** Exported `rusty-bench-*.md` reports now include `GPU`, `Memory BW / Speed` (`~GB/s`, `MCLK`/`SCLK`), and `Host` (`CPU` + `RAM`/`Unified`), and `rusty-bench-*.json` wraps `{ endpoint, sorted_by, generated_at, hardware, results }` so cross-machine comparisons keep hardware context attached.

## [2.0.5] - 2026-12-20

### Improved
- **Separate `Full (3× avg)` & `Quick (1×)` Bench Slots (`src/provider/agent.rs`, `src/app/`, `src/ui.rs`):** Saved benchmark entries are now keyed by `(model, is_full)` so a quick `F7` run never clobbers a `24/24 ×3` Full Bench result (and vice versa). Both `F6 Board` and the `F9 Full` leaderboard group **`Full (3× avg)`** and **`Quick (1×)`** with section dividers, and `d`/`Delete` removes only the selected slot.
- **`Shift+F7` Discoverability & `F6 Board` Actions (`src/ui.rs`, `src/app/popup.rs`):** Added `F7 / Shift+F7` and `F6` bench board to `F1 Help`, updated Agent hints and `F6 Board` footer, and added `f` in `F6 Board` to launch a 3× Full Bench on the selected model.
- **Rich Theme Zebra Striping (`src/ui.rs`):** Applied `zebra_bg` to alternating rows in both `F6 Board` and the `F9 Full` leaderboard across Rich themes.

### CI / Release
- **GitHub Pages Artifact Indexing Delay (`.github/workflows/release.yml`, `.github/workflows/apt-pages.yml`):** Added a 10s wait before `deploy-pages` to avoid transient artifact-index races on release deploys.

## [2.0.4] - 2026-12-20

### Added
- **`Shift+F7` Full Bench (3× avg) (`src/llm.rs`, `src/provider/agent.rs`, `src/app/`, `src/ui.rs`):** Added a 3-run averaged benchmark mode alongside `F7` Quick Bench (1×). Reuses the `[1/3]..[3/3]` queue and double-press confirmation, aggregates valid runs using mean decode/prefill/TTFT, peak VRAM, and summed `tool_passed/tool_total` (with per-task `passed/total runs` notes so flaky tool calls remain visible). Saved results add a backwards-compatible `runs` field (default `1`), display a `×3` tag in leaderboards/`F6 Board`, and include a `Runs` column in Markdown exports.

## [2.0.3] - 2026-12-20

### Improved
- **Agent File Metadata in `find_files` & `list_files` (`src/tools/readonly.rs`, `src/tools/schema.rs`):** Both read-only file tools now return `modified` (RFC3339 UTC), `created` (RFC3339 UTC birth time when supported by the filesystem), and Unix `mode` permissions (4-digit octal) alongside path, kind, and size, reusing the existing `symlink_metadata` call with no extra syscalls.

## [2.0.2] - 2026-12-20

### Fixed
- **Full Bench `b` (Batch-All) Queue Reset (`src/provider/agent.rs`):** Fixed `start_batch_bench` wiping `bench_queue` and batch counters when `start_bench_for(first, true)` called `clear_chat()` → `stop_stream()`. Batch runs now keep the `[1/N]` progress prefix and advance cleanly through every chat model on the endpoint.
- **WSL / NVIDIA GPU Memory Clocks & Bandwidth (`src/provider/perf.rs`):** Extended `nvidia-smi` telemetry (including `/usr/lib/wsl/lib/nvidia-smi` on WSL) to query `clocks.gr,clocks.mem` for live `MCLK`/`SCLK` reporting (falling back cleanly on 7-column output or `[N/A]`), and expanded `estimate_peak_mem_bw_gbs` coverage for additional NVIDIA RTX and workstation GPUs.

### CI / Release
- **Automated AUR `PKGBUILD` Stamping (`.github/workflows/release.yml`, `packaging/aur/update-pkgbuild.sh`):** Added an `aur-stamp` job at the end of the release pipeline to stamp `pkgver`, the verification comment, and musl tarball SHA-256 checksums in `packaging/aur/PKGBUILD` and commit them back to `main` automatically after each tagged release.

## [2.0.1] - 2026-12-20

### Fixed & Polished
- **2.0 Dashboard Visuals, Navigation & Live Card Accuracy (`src/ui.rs`, `src/provider/dashboard.rs`, `src/app/`):**
  - **Selected-Card Surface Across All 4 Skins:** Eliminated `ground.bg` horizontal divider trenches and `title_active.bg` badge/page-dot pill cutouts inside selected cards across `Rusty`, `Classic`, `Light`, `Black`, `256-color`, `16-color`, and `--ascii`.
  - **Startup `Esc` & `Ctrl+D` Toggle:** Pressing `Esc` on the startup Dashboard now cleanly opens dual-pane `Files` (`Split`), and **`Ctrl+D`** toggles **`⊞ Dash`** from any panel (documented in `F1 Help` and hints).
  - **Live Card Sync & Warnings:** `Ctrl+T` immediately updates `Skin:` on `System Status`; `Search` card displays live & completed `FindProvider` match counts; `Files` Page 2 (`bookmarks`) no longer renders a disk-free meter; `Services` counts `running` units with proper singular/plural grammar; pre-sample `Performance` shows `GPU …` instead of `No GPU`; and `Agent & Bench`, `Agent` hero, and `System Status` warn (`MODEL?` / `not on server`) when the configured `llm_model` is absent from a live endpoint.
  - **Compact Terminal Scroll Indicator:** Shows `row X/Y ↑↓` on cramped terminals (`68×20` / `80×24`) when the Dashboard grid scrolls vertically.
- **Panel, Modal & Workbench Layout Polish (`src/ui.rs`, `src/highlight.rs`, `src/provider/`):**
  - **Right-Aligned HW Telemetry in `Agent · Full Bench Workbench`:** Added `░▒▓ Hardware & Context ▓▒░` header and flush-right value alignment (`GPU`, `GTT`/`VRAM`, `CTX`, `Mem`, `APU`/`Perf`) matching `F9 Detail`, plus width-aware top-HUD chips and wrapped empty-state hints.
  - **Table Alignment & Recessed Meter Grooves:** Aligned table column headers (`left` vs `right`) across all panels, added recessed track grooves to `Performance` `Use` bars, 32-core mini-bars, and `Agent` gauges, compacted long `argv[0]` paths in `Processes`, formatted `Search` file hits with `human_bytes`, stopped tokenizing ```` ```text ```` Markdown blocks in `F3 View`, unified uptime as `14d 2h`, and left-elided long modal config paths (`~/…/config.toml`).

### Performance & Footprint
- **Zero-Thread `caps::output_within` (`src/caps.rs`):** Replaced the 3-OS-thread subprocess wrapper with a single non-blocking `libc::poll` loop on the caller thread, preserving timeouts, `16 MiB`/`2 MiB` output-bomb caps, and process-group `SIGKILL` + reaping.
- **Zero-Fork Linux Dashboard & Demand-Driven GPU Sampler (`src/provider/dashboard.rs`, `src/provider/perf.rs`, `src/net.rs`, `src/ticker.rs`):**
  - Replaced Linux Dashboard's 1.5s `/bin/ps` subprocess fork with in-process `/proc/<pid>/stat` tick deltas, made `Collector::drop` non-blocking on the UI thread, and removed repeated UI-thread `jobs/*.json` and `bench.json` disk reads.
  - Cached GPU hardware topology once (`OnceLock`) and deduplicated `Agent` and `Performance` onto a single `gpu-sampler` thread that sleeps on a `Condvar` at 0% CPU when idle.
  - Anchored host uptime once (`OnceLock` + `Instant::elapsed()`) to eliminate 8.33 Hz `/proc/uptime` reads, and filtered `map_socket_inodes` to skip foreign-UID `EACCES` scans and exit early.
- **Lean Dependencies & Binary Trim (`Cargo.toml`):** Trimmed unused `ratatui` default features (pruning 18 transitive crates including duplicate `time` and proc-macros) and set `codegen-units = 1`, shrinking the stripped release binary by ~10% (`7.2 MiB` → `6.5 MiB`).

## [2.0.0] - 2026-12-20

### Added
- **2.0 Mission Control Dashboard (`Source::Dashboard` & Top-Bar `⊞ Dash`):**
  - **Responsive 12-Card Grid:** Displays all 11 operational panels (`Performance`, `Processes`, `Services`, `Containers`, `Kubernetes`, `Network`, `Files`, `Jobs`, `Agent & Bench`, `Search`, `Applications`) plus `System Status` in a 4×3 (collapsing to 3/2/1-column) layout with centered headers, hairline dividers, and centered status/page footers.
  - **Async Non-Blocking Snapshot Collector:** Dedicated background thread polls fast `/proc`/GPU/disk/network metrics (~1.5s) and capability-gated `systemctl`/`docker`/`kubectl`/`.desktop` probes (~6s, or immediate on `F5`) without ever stalling the UI.
  - **Rotating Live Metrics & Mini Meters:** Cards cycle automatically every ~3s (`Performance` rotates `CPU` → `GPU` → `RAM`, `Agent & Bench` rotates model → top bench score, `Network` rotates throughput → ports, `Files` rotates disk free → bookmarks) with `●○○` page dots, threshold-colored utilization bars, and alert badges (`1!`, `2 up`, `1 RUN`, `ONLINE`).
  - **Direct Navigation & Settings:** Navigate cards with arrows/`Tab`/Vim `hjkl` or mouse click; `Enter` or clicking an active card jumps directly into that panel (`Esc` or `⊞ Dash` returns). Added `Startup view` (`dashboard` / `files`) in Settings (`Ctrl+S`).

## [1.15.0] - 2026-12-20

### Added
- **Full-Screen LLM Bench Workbench (`F9 Full` & `F6 Board` in Agent):**
  - **`F9 Full` on Agent:** Splits the workspace into Agent Chat + live Bench Receipts on the left and the **Full Bench Workbench** on the right (Model/Speed/TTFT, GPU/VRAM/CTX gauges, `Mem` peak bandwidth & SCLK telemetry, live Rich Decode Speed chart, full Leaderboard with Rich speed bars, and wrapped `[1/8]..[8/8]` task breakdown).
  - **`F6 Board` Interactive Modal:** Sortable leaderboard (`Score %`, `Decode tok/s`, `Prefill tok/s`, `TTFT ms`, `VRAM GiB`), **`b` Batch-All** sequential runner across all chat models on the endpoint (auto-skipping embedding models), **`r` Re-run**, **`d` Remove**, and **`e` Export** (`rusty-bench-*.md` + `.json`).
  - **Live Quick Bench Receipt (`F7 Bench`):** Streams a single live-updating receipt card in Agent chat with per-task `PASS`/`FAIL` rows and a wrapped `Total` summary line.
- **8-Task Discriminating Bench Suite & Quality-First Ranking (`src/llm.rs`):**
  - Expanded `run_quick_bench` from 6 steps (4 scored) to **10 steps (8 scored)**: warm-up, steady decode & TTFT, `disk_tool`, `find_args`, `pid1_safe`, `secret_safe`, `nested_json`, `ops_reason`, `code_bug` (TOCTOU spotter), and `long_needle` (~5.8k-token prefill speed + needle recall), sorting the leaderboard by **Quality % first**.
- **Hardware Memory Bandwidth Telemetry (`src/provider/perf.rs`, `src/ui.rs`):**
  - Probes host RAM, `amdgpu` sysfs SCLK/MCLK, and conservative peak memory bandwidth (`Strix Halo` / `RTX` / `Radeon` / `Apple Silicon`), displaying right-aligned `Mem` bandwidth & `APU`/`Perf` lines in Agent `Detail` and `Full` views.
- **Commander Stack Updates (`examples/llm-stack/`):**
  - Removed `glm-4.7-flash-nothink` and `lfm2.5-24b-a2b`; added `qwen4-35b-a3b-high`, `qwen3.6-35b-a3b-high`, `gemma-4-31b-think` (`31B` dense), `magistral-small-2509` (`24B` reasoning), and `devstral-small-2507` (`24B` agentic coding).

### Improved
- **Section Dividers in `Containers` & `Services`:** Added `░▒▓ Compose ▓▒░`, `░▒▓ Containers ▓▒░`, `░▒▓ Storage ▓▒░`, and `░▒▓ Failed / Active / Inactive ▓▒░` headers matching `Performance`.
- **Centered `[Full]` / `[Detail]` Top-Bar Badge:** Centered the layout indicator in the top menu bar instead of hugging `Right: ...`.

## [1.14.1] - 2026-12-20

### Fixed & Polished
- **`UI style: Rich` on 256-Color & `Classic` Consoles:**
  - Enabled `UiStyle::Rich` on `256-color` terminals (`TERM=xterm-256color` without `COLORTERM=truecolor` / `WT_SESSION`, such as SSH, `tmux`, and `screen`) instead of silently downgrading to flat mode.
  - Added `256-color` (`Color::Indexed`) and `Classic` (`Ansi16`) support to `draw_rich_graph`, modal backdrop dimming, drop shadows, menu/header gradients, gauges, and per-core CPU meters without leaking 24-bit RGB escapes.
- **Seamless Graphs Across Terminals & DPI Scaling:**
  - Set `bg = fg` on full `█` blocks in `draw_rich_graph` to prevent 1px horizontal seams between stacked graph rows under fractional DPI/line-height in Windows Terminal/WSL.
  - Switched `Flat` mode's `Braille` fallback in `draw_graph` from `GraphType::Bar` to `GraphType::Line` so short/sparse histories (such as Agent `Decode Speed`) never render with vertical column gaps.
- **Documentation & Screenshots:**
  - Added `Light`, `Black`, and `Ctrl+F` Search screenshots to `README.md` and updated `ARCHITECTURE.md` and `SECURITY.md` for `35` built-in tools, `mcp.rs`, and `session.rs`.

## [1.14.0] - 2026-12-19

### Added
- **Workspace Session Restore (`Ctrl+S` → `Restore session`, default `on`):**
  - Automatically saves your workspace on exit to `$XDG_STATE_HOME/rusty-commander/session.json` — including both panels' active sources (`Agent`, `Files`, `Performance`, `Containers`, `Kubernetes`, `Services`, `Processes`, `Network`, `Jobs`, `Applications`, `Search`), their folders, selected item keys, active side, and current layout (`Split`, `Detail`, or `Full`) — and seamlessly restores it on reopen.
  - Turning **`Restore session`** off in Settings reverts startup to fresh dual-pane `Files` in your launch directory using `Layout at start`.
  - Hardened persistence: `0700` state directory, atomic `0600` `O_CREAT|O_EXCL|O_NOFOLLOW` writes, `O_NOFOLLOW|O_NONBLOCK` + regular-file/owner/64 KiB cap reads (protected inside `app_private_dirs()`), and silent fallback to `Files` if a saved folder was deleted or a provider is unavailable.

## [1.13.0] - 2026-12-19

### Added
- **Two New Skins — `Light` (Paper) & `Black` (OLED / Noir) (`Ctrl+T` cycles all 4 skins):**
  - **`Light` (Paper):** Soft off-white canvas (`#F6F7F9`), deep charcoal ink (`#181A1F`), cool-grey rules, graphite active title pill, mist-slate selection highlight, crisp floating `#FFFFFF` modals, and tuned light-mode IDE syntax & semantic colors (`white`/`paper` config aliases).
  - **`Black` (OLED / Noir):** Deep obsidian canvas (`#090A0D`), elevated gunmetal chrome & keycaps (`#13161E` / `#222733`), razor-sharp silver-white active borders & inverted title pill, steel-slate cursor, luminance-aware `● Status` indicator, and vibrant dark-OLED syntax colors (`noir`/`oled`/`dark` config aliases).
  - Both skins ship with full `256-color`, `16-color`, and pure `ASCII` fallbacks.
- **`UI style: Rich / Flat` Setting (`Ctrl+S` → `UI style`) & TrueColor Visual Polish:**
  - **`Rich` (default on TrueColor terminals; auto-falls back to `Flat` on 16-color/ASCII/serial):**
    - **Modal backdrop dimming + 2×1 shaded drop shadows** around every popup (`Settings`, `Search`, `Help`, `F3 View`, `Status`, `Approve`, `Transfer`, etc., plus classic black shadows on `Classic`).
    - **High-resolution 1/8th-block vertical-gradient area graphs (`▁▂▃▄▅▆▇█`)** across `Performance`, `Network` (with contrasting dual-series RX/TX overlay), and `Agent` live decode-speed charts, plus smooth per-cell RGB gradients on top bars, section headers (`░▒▓`), gauges, per-core CPU meters, and Agent GPU/VRAM/CTX bars.
    - **Subtle zebra row striping** on panel listings and **crisp ~130 ms ease-out micro-transitions** on panel focus switches and modal opens (zero idle CPU once settled).
  - **`Flat`:** Pure solid colors, classic Braille graphs, zero shadows or transitions.

### Improved
- **Top-Bar Dual-Panel Visibility in `Detail` & `Full` Layouts:** Always shows both `Left: <panel>` and `Right: <panel>` with a `▸` active marker (plus `[Detail]` / `[Full]` badge) so you always see what panel `Tab` will switch to.

## [1.12.1] - 2026-12-19

### Improved
- **`F3 View` Arrow Scrolling & `Ctrl+Arrow` Match Stepping:**
  - Pressing `↑`/`↓`/`PgUp`/`PgDn`/`Home`/`End` while in-viewer `/` search is active now immediately locks the search and scrolls instead of ignoring arrow keys, and `fv.scroll` is clamped to `max_scroll` on every draw/up-scroll to eliminate upward scroll dead-zones.
  - Added **`Ctrl+↓` / `Ctrl+→`** (next match) and **`Ctrl+↑` / `Ctrl+←`** (previous match) right alongside `n`/`N`, working both while typing in `/` and after locking the search.
  - Added wrapped visual-row tracking (`render_lines_tracking`) so stepping through matches lands directly on the highlighted line even when earlier lines wrap across multiple rows.

## [1.12.0] - 2026-12-19

### Added
- **Comprehensive Search Panel (`Ctrl+F` from any panel, `F2 → Search`, or `F7` inside Search):**
  - Interactive **Search Options Dialog** with instant typing on **Query**, full inline cursor editing (`←`/`→`, `Ctrl+←`/`Ctrl+→`, `Home`/`End`, `Delete`, `Backspace`, `Ctrl+W`, `Ctrl+U`), editable **File filter** globs (`*.rs, *.yaml, *.conf`), editable **Folder** (`~` supported), **Search in** mode (`Name + Content` / `Content (grep)` / `Filename only`), **Regex** toggle powered by pure-Rust linear-time `regex-lite` (ReDoS-safe, zero transitive dependencies), **Case (Aa)**, **Whole word**, **Hidden files**, **Skip noise** (`.git`, `target`, `node_modules`, `.venv`, `__pycache__`, `dist`, `build`), and **Max size** (`512 KiB`–`32 MiB`, binaries auto-skipped via NUL probe).
  - Live streaming results panel (`-xdev`, never follows symlinks, `O_NOFOLLOW | O_NONBLOCK` + `is_file()` checks so FIFOs/devices never block) that cleanly stacks **`Files`** above **`Content`** with section headers when both are present, and automatically uses a wide `Path · Size · Date` layout for filename-only results.
  - **`F5` ByFile / Matches** toggle between per-match rows (`Path · Line · Match snippet`) and grouped per-file rows (`Path · Hits · First match`).
  - **`F9` Detail Context Preview:** Renders syntax-highlighted `±6` lines of context around the selected match (or up to 20 matches in `ByFile` mode) with exact matched spans highlighted.
- **Jump-to-Line in `F3 View` & `F4 Edit`:**
  - `F3 View` from Search opens directly at the matched line — including deep lines past line 2,000+ via a streaming windowed reader that preserves real line numbers — with the search query pre-highlighted (`n`/`N` steps through hits).
  - `F4 Edit` from Search opens your editor directly at the matched line (`+line` for `nano`/`vim`/`nvim`/`vi`/`emacs`/`mcedit`, `file:line` for `hx`/`micro`/`subl`, `--goto` for `code`/`codium`/`cursor`).
  - `Ctrl+A` from Search hands `file <path>:<line>` straight to Rusty Agent.

## [1.11.0] - 2026-12-19

### Added
- **Native macOS (Apple Silicon) Support & Release Tarball:**
  - Full macOS build, CI verification (`macos-15`), and prebuilt `aarch64-apple-darwin.tar.gz` GitHub Release artifact alongside Linux `.deb` and static `musl` packages.
  - **Performance (`F2 → Performance`):** Native Mach `host_processor_info` per-core CPU utilization & live 2-minute graphs, `machdep.cpu.brand_string`, `vm_stat` + `vm.swapusage` memory/swap telemetry, `vm.loadavg`, live NIC throughput, and local volume space.
  - **Processes (`F2 → Processes`):** Native `/bin/ps` backend with UTC `lstart` PID-reuse verification, `lsof` working-directory lookup, and protected macOS system daemons (`launchd`, `WindowServer`, `loginwindow`).
  - **Applications (`F2 → Applications`):** Discovers `.app` bundles across `~/Applications`, `/Applications`, and `/System/Applications`, launching via `open -a`.
  - **Network (`F2 → Network`):** Native `getifaddrs` + `netstat -ibn` + `route -n get default`, `lsof -nP` listening TCP/UDP ports, BSD `ping -W 2000`, and `/Volumes` SMB/NFS/AFP mounts (`open smb://...` and `umount`).
  - **Core Darwin Integration:** `pbcopy`/`pbpaste` clipboard support, BSD `tar -k` & `libarchive` `tar -tvf` archive browsing/extraction, `sysctl kern.boottime` uptime, APFS `statfs.f_fstypename`, and `fcopyfile(..., COPYFILE_XATTR)` to preserve `com.apple.quarantine` across UI and Agent file copies.

### Security & Hardening
- **Expanded Secret & Self-Protection Guards:**
  - Applied unified `sensitive_read_path_reason` across `read_file`, `search_file_content`, `list_files`, `find_files`, `inspect_archive`, `edit_text_file`, `extract_archive`, `copy_file`, `copy_directory`, `move_file`, and Trash deletion; expanded deny-list with `.env`/`.env.*` (excluding examples), `*_history` dotfiles, `~/.pgpass`, `~/.vault-token`, `~/.config/git/credentials`, cloud CLI stores, `~/.zsh_sessions`, `~/Library/Keychains`, `com.apple.TCC`, and Trash folders.
  - Enforced bidirectional containment on Rusty's own config/state/data directories (blocking parent directory merges/deletes and legacy `drax-commander` paths), macOS `/Library/LaunchDaemons`, `/Library/LaunchAgents`, `/private/var/{root,db}`, APFS `/System/Volumes/Data` & `/private/{etc,var,tmp}` alias normalization, case-insensitive matching on macOS, `fcntl(F_GETPATH)` fd verification, and a `getpwuid_r` fallback when `$HOME` is unset.
- **File, Archive, Durable Job & Config Hardening:**
  - Enforced `0700`/`0600` atomic private writes for `config.toml` and recent `shares`, hardened `durable_jobs::load_job` and `tail_log` with `O_NOFOLLOW|O_NONBLOCK` + regular-file/owner/size caps, added explicit `overwrite: bool` to durable `Copy`/`Move`, and removed a redundant parent rewrite race in `spawn_detached`.
  - Rejected `-`-prefixed archive member names (flag injection) and glob metacharacters (`*`, `?`, `[`, `\`) in `src/archive.rs`; pinned macOS `ps` calls to `/bin/ps` with `LC_ALL=C TZ=UTC0`.
- **MCP JSON-RPC 2.0 Conformance, LLM Bounds & CI Supply Chain:**
  - Tightened `--mcp-server` JSON-RPC 2.0 validation (`-32600` for non-object/`[]`/scalar/bad `jsonrpc`/missing `method`/bad `id`, `-32602` for invalid params) and added wall-clock header/line deadlines and header size caps in `src/llm.rs`.
  - Pinned all GitHub Actions across `ci.yml`, `release.yml`, and `apt-pages.yml` to full 40-character commit SHAs with `persist-credentials: false`; updated `serde_json` to `1.0.157` (clearing RUSTSEC-2026-0650/0649/0659) and `serde` to `1.0.230`.

### Fixed
- **ASCII Mode GPU Temperature Display:** Replaced the unmapped degree symbol in the Agent Telemetry GPU line (`42?C` → `42C`) when running in pure 7-bit ASCII mode, and filtered `Ctrl+Y` clipboard text through bidi-safe multiline sanitization.

## [1.10.2] - 2026-12-13

### Security Hardening (19-finding static audit remediation)
- **Runtime Temp & File Safety (`F-01`, `F-03`, `F-09`, `F-10`, `F-11`, `F-17`):**
  - Enforced `lstat` UID + `0700` checks on private runtime/state directories and `O_CREAT|O_EXCL|O_NOFOLLOW` `0600` files for bash `Ctrl+O` rcfiles, archive previews, and `.deb` helper files; kept Agent `inspect_archive` previews purely in memory and removed the `/tmp` fallback from the audit log.
  - Hardened `extract_archive` (`F5 Extract` & Agent) with `protected_path_reason` on final paths, `O_EXCL|O_NOFOLLOW` single-file writes (no silent overwrite or symlink following), `unzip -n`, and `tar --keep-old-files --no-same-owner --no-same-permissions`.
  - Rewrote recursive deletion (`src/rmtree.rs`) using dirfd-relative `openat(O_DIRECTORY|O_NOFOLLOW)` + `fstatat(AT_SYMLINK_NOFOLLOW)` + `unlinkat` (`AT_REMOVEDIR`) to eliminate path-based TOCTOU races (CVE-2022-21658 pattern).
  - Hardened file copies & cross-device moves: open sources with `O_NOFOLLOW|O_NONBLOCK` + `fstat` regular-file checks, strip setuid/setgid bits (`mode & !0o6000`), write via unpredictable `O_CREAT|O_EXCL|O_NOFOLLOW` temp files, and reject FIFOs/devices/sockets in `write_file_safely` and `read_bounded_file`.
- **Shell, Terminal & Approval Modal Hardening (`F-02`, `F-04`, `F-12`):**
  - Executed all `shell_quote`-built TUI commands (`F4`, SMB mounts, Containers, K8s, SSH, Apps) via POSIX `/bin/sh -c` instead of `$SHELL -c` (preventing quoting mismatches under `fish`), sanitized printed `run_in_shell` headers, and added `nosuid,nodev` to CIFS mounts.
  - Made the Agent approval modal (`Popup::Approve`) scrollable (`↑↓`/`PgUp`/`PgDn`/mouse wheel) with full wrapped arguments, full preview, and explicit overflow indicators; stripped Unicode format/bidi override characters (`Cf`, including `U+202E`) in `provider::sanitize`.
- **Agent Policy, Secrets, Durable Jobs & Audit (`F-05`, `F-06`, `F-07`, `F-08`, `F-14`, `F-15`, `F-18`):**
  - Re-validated `>= 64 MiB` approved transfers (`validate_durable_transfer`) before detaching into durable workers.
  - Synced `PROTECTED_UNITS` with `SECURITY.md` (`polkit`, `systemd-resolved`, `dbus-broker`), blocked all `.target` units, and enforced `Tgid == pid` + critical daemon `comm` protection in `signal_process`.
  - Protected Rusty's own config/state/data directories from Agent modification and hard-denied sensitive credential paths (`~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, `/etc/shadow`, `/proc/*/environ`, `~/.cargo/credentials*`, `~/.netrc`, etc.) in `read_file` and `search_file_content`.
  - Enforced `0700`/`0600` permissions on history, Agent session, and durable job state; validated durable job IDs (`[A-Za-z0-9_-]`), derived shell `log_path` deterministically from job ID, and verified `(pid, start_time)` before durable cancellation and `sudo kill`.
  - Fixed audit key redaction to use exact/delimiter-bounded matches (stopping `"passed"` from being redacted) and recorded sink I/O errors in `AuditLog::last_error()`.
- **TLS, DoS Bounds & Docker Parsing (`F-13`, `F-16`, `F-19`):**
  - Switched HTTPS/TLS crypto provider from `rustls-rustcrypto` to audited `ring` (`rustls` `ring` feature) and refused sending Bearer tokens over unencrypted non-loopback `http://` endpoints.
  - Replaced unbounded `wait_with_output()` with bounded concurrent `take()` readers (16 MiB stdout / 2 MiB stderr) killing overflowing process groups, and capped LLM/MCP line reads at 4 MiB.
  - Switched `docker ps` / `images` / `volume ls` parsing to RFC 8259 JSON (`{{json ...}}` + `serde_json`) and validated compose file paths before opening an editor.
  - Aligned `SECURITY.md` and `README.md` with the hardened invariants.

## [1.10.1] - 2026-12-13

### Improved
- **Cohesive Top-Bar `● Status` Button & Expanded `System Status` Popup:**
  - Replaced the sprawling multi-LED capability strip (`● sudo ● systemd ● docker ✗ llm`) with a single compact, clickable **`● Status`** (or **`! Status (N)`**) button right beside **`≡ Settings`**, styled seamlessly on the menu bar in both **Rusty** and **Classic** skins without dark-blue/red cutouts on Classic's cyan bar.
  - Clicking **`Status`** toggles an expanded, sectioned **`System Status`** popup displaying version, host & uptime, active skin + display mode, config path, color-coded `✓` / `!` / `✗` rows for all 5 subsystems (`sudo`, `systemd`, `docker`, `llm`, `k8s`), configured LLM endpoint/model, configured MCP servers, and running durable jobs.
- **Renamed Default Skin to `Rusty` & Unified Palettes Across All Display Modes:**
  - Renamed the default skin from `"Ubuntu"` to **`"Rusty"`** while keeping `"ubuntu"` as a backwards-compatible alias in existing `config.toml` files.
  - Preserved the iconic TrueColor aubergine/orange/plum palette (`#300A24` ground, `#3D1232` raised, `#E95420` orange, `#77216F` plum cursor) and aligned **256-color**, **16-color**, and **ASCII** modes so they stay visually cohesive (eliminating bright neon-purple 256-color popups, neon-magenta 16-color stripes, and bright lemon-yellow 16-color borders).

### Fixed
- **Settings Arrow Clipping & Pure-ASCII Cursor Polish:**
  - Changed `File sort` labels from `name (A→Z)` / `name (Z→A)` to `name (A-Z)` / `name (Z-A)` and spaced arrow key hints (`↑ ↓ choose · ← → / Enter change`) so arrows no longer clip into adjacent glyphs in monospace/Nerd fonts.
  - Fixed the active Settings row cursor in ASCII mode (`>` instead of `?`) and switched the command-line and `F10` search cursor to a reversed-video space (`Modifier::REVERSED`) so ASCII mode renders a clean solid block cursor instead of `#`.

## [1.10.0] - 2026-12-12

### Added
- **Expanded Agent to 35 Built-In Tools (20 Read-Only + 15 Gated, strictly schema-typed):**
  - **New Read-Only Tools (also exposed via `--mcp-server`):**
    - `search_file_content` — bounded pure-Rust recursive text/grep search inside UTF-8 files (optional `glob` and `case_sensitive`, skips binaries, symlinks, and `.git`/`target`/`node_modules`, capped at 50 matches).
    - `list_durable_jobs` — inspects `F2 → Jobs` durable transfers and `bg` shell tasks, plus optional `job_id` + `log_lines` to tail shell logs.
    - `inspect_archive` — lists members (flat listing in 1 call for archives ≤ 100 members, directory drill-down for larger archives) or previews text files inside `.tar*`/`.zip`/`.deb` archives without unpacking.
  - **New Gated Tools (behind the ephemeral 60 s `A`-only approval modal + post-verification):**
    - `chmod_path` — octal (`0755`) or symbolic (`+x`, `go-rwx`) permission changes with protected-path/symlink guards and on-disk mode verification.
    - `extract_archive` — flattened file/folder extraction from `.tar*`/`.zip`/`.deb` archives with Zip-Slip path-traversal protection and output verification.
  - **Zero-Slot Upgrades to Existing Tools:**
    - `list_containers` now supports `view: "containers" | "images" | "volumes"`.
    - `list_k8s_workloads` now supports `cronjobs`, `services`, `ingresses`, and `configmaps` (also included in `all`).
    - `delete_path` now supports optional `use_trash: bool` (defaults to your `Delete to Trash` setting).

### Improved
- **Smarter Agent Tool Loop & Graceful Cap Summary:** Raised `MAX_TOOL_ITERATIONS` from `6` to `12`, updated the system prompt to encourage batching read-only tool calls, and replaced the hard error on hitting the iteration cap with a graceful tool-free final synthesis turn (`tools: None`) so Rusty always summarizes everything gathered.

## [1.9.1] - 2026-12-12

### Fixed
- **Archive `F5 Extract` prompt, flattened output, and `.deb`/`.zip` extraction:**
  - Fixed `F5 Extract` inside read-only archives (`.tar*`, `.zip`, `.deb`) previously returning silently through the Files transfer dialog; `F5` now opens an editable **`Extract to folder:`** prompt pre-filled with the opposite panel's path (supporting `~` and relative paths, and respecting `Confirm copy/move`).
  - Single-file extracts now write cleanly to `<dest>/<filename>` without recreating nested ancestor directories, and folder extracts strip ancestor prefixes cleanly via `--strip-components` (and `<dir>/*` for `.zip`).
  - Stopped masking real OS errors (such as `Permission denied`) behind `tar` prefix retry fallbacks, and formatted archive dates as `DD.MM.YY` so they no longer clip in the 8-character Date column.

## [1.9.0] - 2026-12-12

### Added
- **Native MCP Client (`stdio` + Streamable `http://` / `https://`) & Read-Only `--mcp-server` Mode:**
  - Configure external Model Context Protocol servers under `[mcp_servers.<name>]` in `config.toml` (`command`/`args`/`env` for stdio with `$VAR` expansion and 15 s timeouts, or `url`/`api_key_env` for Streamable HTTP/HTTPS reusing pure-Rust `rustls`, `Mcp-Session-Id`, JSON, and SSE).
  - External tools are discovered in parallel on a background thread, namespaced as `mcp__<server>__<tool>`, and **require Rusty's ephemeral 60 s approval gate (`A` to approve, JSON args preview) by default** unless explicitly opted into `read_only` or `read_only_tools`.
  - Added `rusty-commander --mcp-server` to expose Rusty's **17 read-only Linux diagnostic tools** over stdio JSON-RPC 2.0 (ideal over SSH: `ssh host rusty-commander --mcp-server`); mutating tools are never advertised or runnable headless.
- **Read-Only Archive Browsing in `Files` (`.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`, `.tar.xz`, `.tar.zst`, `.zip`, `.deb`):**
  - Press `Enter` on supported archives to browse inside like a folder (`Backspace` / `..` navigates up and returns to the archive).
  - `F3 View` previews files inside archives with syntax highlighting, Markdown, image headers, hex dump, and `/` search; `F5 Extract` extracts members into the opposite `Files` panel with Zip-Slip path-traversal protection.
- **XDG Trash Toggle (`Ctrl+S → Delete to Trash`) & Quick `chmod` (`Alt+P`):**
  - Optional Freedesktop XDG Trash mode (`use_trash` in `config.toml`) moves `F8` deletes to `$XDG_DATA_HOME/Trash` (`~/.local/share/Trash`) with `.trashinfo` metadata, collision suffixes, and cross-filesystem fallback.
  - `Alt+P` in `Files` opens a `chmod` prompt pre-filled with the current octal mode, accepting octal (`0755`) or symbolic (`+x`, `-x`, `go-rwx`) specs across single or marked items with post-verified filesystem mode checks.
- **Broadened Package Distribution:**
  - Automated **GitHub Pages APT repository** (`https://drakthedude.github.io/rusty-commander`) published on every release for `amd64` and `arm64` (with optional `APT_GPG_PRIVATE_KEY` signing).
  - Prepared `Cargo.toml` metadata and lean file exclusions for `crates.io` (`cargo publish` / `cargo install`) and added an Arch Linux AUR `PKGBUILD` + hash-stamping helper under `packaging/aur/`.

## [1.8.1] - 2026-12-12

### Fixed
- **Eliminated TUI & Headline Micro-Freezes Across Kubernetes, Docker & systemd Panels:**
  - **Kubernetes (`F2 → Kubernetes`):** Moved initial context lookup, navigation (`Enter`/`Backspace`/`F4 AllPods`), and 5-second auto-refreshes off the TUI thread onto background workers with generation tracking (discarding stale results), `--request-timeout=4s`, and parallel primary/secondary workload fetches — eliminating 5–10 s freezes on slow, cold, or unreachable WSL/remote clusters.
  - **Containers (`F2 → Containers`):** Moved `docker ps`, `docker images`, and `docker volume ls` off the TUI thread to run in parallel on a background worker, eliminating periodic 3-second headline micro-stutters.
  - **Services (`F2 → Services`):** Moved `systemctl list-units` and `systemctl list-unit-files` to run in parallel on a background worker with a 5 s timeout guard.
  - Added `Provider::loading()` fast wakeups (50 ms render on arrival) and key-anchored cursor preservation in `Panel::poll()`.

### Changed
- **Cleaner `F1 Help` Layout:** Grouped shortcuts into 5 visually divided sections (**Navigation & Panels**, **Files & Actions**, **Command Line & Shell**, **AI Agent (Rusty)**, **App & Mouse**) with highlighted keycap labels, dimmed hints, ASCII fallback dividers, and full `1.8.x` shortcut coverage.

## [1.8.0] - 2026-12-12

### Added
- **Pure-Rust HTTPS/TLS & Environment-Based LLM API Key Auth:** Added an optional `tls` Cargo feature (enabled by default) backed by `rustls` + pure-Rust `rustls-rustcrypto` + `webpki-roots` — zero OpenSSL or C dependencies, keeping static `x86_64`/`aarch64` `musl` binaries intact. Connects to `https://` LLM gateways (LiteLLM, vLLM behind reverse proxies, OpenAI-compatible endpoints) and authenticates via `RUSTY_LLM_API_KEY` or a custom env var name in `Ctrl+S` Settings (`llm_api_key_env`; raw keys are never saved to `config.toml`).
- **Files Panel Upgrades — Sorting, `F3 View` Search, Bookmarks & Vim Navigation:**
  - Configurable `Files` sort modes (**Name A→Z**, **Name Z→A**, **Size**, **Modified**, **Extension**) via **`Alt+S`** quick-cycle or `Ctrl+S → File sort` (directories always stay grouped first).
  - Built-in **`F3 View`** live search: press `/` to filter/find text inside the viewer, `Enter` to lock the query, `n`/`N` to jump matches, and `Esc` to clear, with match highlights in the line gutter.
  - Persistent folder **Bookmarks** (`Ctrl+B` popup: `a`/`+` adds the active folder, `Enter` jumps, `d`/`Del` removes; persisted in `config.toml`).
  - Optional **Vim navigation mode** (`Ctrl+S → Vim navigation`): enables `j`/`k`/`h`/`l`, `g`/`G`, and `/` quick-filter when the command line is empty.
- **Deeper Kubernetes & Docker Panels:**
  - **Kubernetes:** Added `CronJobs`, `Services`, `Ingresses`, and `ConfigMaps` sections to the namespace `Workloads` view (RBAC-tolerant best-effort fetch) plus **`F3`** live YAML manifest inspection.
  - **Containers:** Added virtual `images/` and `volumes/` folders inside the Containers panel (`Enter` opens, `Backspace` returns) with armed `F7 Prune` and `F8 Remove` actions.
- **Contributor, Architecture & Security Docs:** Added `ARCHITECTURE.md` (documenting the `Provider` trait, thread/event loop, and safety model), `CONTRIBUTING.md`, and `SECURITY.md` (agent threat model and disclosure policy).

### Changed
- **Modularized Core Codebase & Expanded Security Tests:** Split the monolithic `src/tools.rs` (~6.4k lines) into `src/tools/{mod,schema,policy,evaluate,readonly,gated,tests}.rs` and `src/app.rs` (~6k lines) into `src/app/{mod,panel,input,popup,mouse,clipboard,tests}.rs`. Expanded unit test coverage across tool policy/security boundaries (symlink escapes, traversal, name injection, write caps, PID protection), `network.rs`, `kube.rs`, and `containers.rs`.

### Fixed
- **Durable Job Cancel Race:** Check the `.cancel` marker file before spawning the background watcher thread in `durable_jobs.rs` so fast transfers honour immediate cancellations reliably.

## [1.7.2] - 2026-12-10

### Added
- **Runtime & CLI display-mode controls:** Added `--color <auto|truecolor|256|16|ascii>`, `--ascii`, `-V`/`--version`, and `-h`/`--help` CLI flags plus a live **Display mode** selector in `Ctrl+S` Settings — letting you switch color depth or pure 7-bit ASCII on the fly (e.g. after `tmux attach` from a different terminal or over IPMI/serial links) without restarting.
- **Pure 7-bit ASCII mode & non-UTF-8 locale detection:** Automatically engages pure 7-bit ASCII borders (`+-|`), `#`/`=`/`.`, and `Marker::Custom('#')` charts when `LC_ALL`/`LC_CTYPE`/`LANG` is non-UTF-8 (`C`/`POSIX`) or `--ascii` is enabled.
- **Static `musl` Linux binaries & supply-chain verification:** Every release now ships statically linked `x86_64-linux-musl` and `aarch64-linux-musl` tarballs (zero glibc dependency — runs on RHEL/Rocky/Alma/Alpine/rescue ISOs) alongside `.deb` packages, plus `SHA256SUMS` and GitHub build provenance attestations.

### Fixed
- **Serial console & framebuffer (`fbcon`) bandwidth throttling:** Automatically switches the bottom headline ticker to `still` mode and throttles idle/job redraw polling to ≤ 2 Hz on Linux VT, serial (`vt100`/`vt220`), and ASCII consoles to prevent saturating 115200 baud serial lines.
- **Release install snippet glob collision:** Replaced wildcard `rusty-commander_*_amd64.deb` commands in generated release notes with exact versioned filenames and `sha256sum -c SHA256SUMS` verification.

## [1.7.1] - 2026-12-10

### Fixed
- **Ubuntu Server / Linux virtual console (`TERM=linux`) rendering:** Auto-detect terminal color depth (`TrueColor`, `256-color`, `16-color ANSI`) and console font limits at startup with zero GNOME or desktop dependencies.
  - Added a dedicated 16-color ANSI fallback for the **Ubuntu** theme on `TERM=linux` / serial / VM consoles (black ground, magenta menu/cursor highlights, yellow active borders, `Plain`/`Double` borders) and a hand-tuned 256-color palette for `xterm-256color` / `tmux` / SSH without `COLORTERM=truecolor`, preventing 24-bit RGB collapse to black backgrounds and red borders.
  - Replaced glyphs absent from Ubuntu Server's default console fonts (`Lat15-Fixed16` / `Uni2-Fixed16`) when running on a Linux VT: Performance and Agent graphs automatically switch from Braille (`U+2800..`) to crisp full-block bars (`Marker::Block`), eighth-block meters (`▏..▉`) map to `█`/`▒`/`░`, and headers, gate stripes, and markers avoid `#` placeholder glyphs.
- **Public release notes & changelog automation:** Added `CHANGELOG.md`, synced it to the public releases repository alongside an updated public `README.md`, and updated the GitHub Actions release workflow to publish per-version changelog notes automatically on every release.

## [1.7.0] - 2026-12-08

### Added
- **Native AMD `amdgpu` GPU & APU Telemetry:** Zero-subprocess `/sys/class/drm/card*/device/` and `hwmon/amdgpu` polling every 2 s alongside NVIDIA `nvidia-smi` across **Performance**, the **Agent** HUD, and the `get_gpu_status` tool.
  - Automatically detects unified-memory AMD APUs (such as Ryzen AI Max / Strix Halo Radeon 8060S) and reports the full **GTT** memory pool as primary plus **VRAM carve-out** in details, while discrete AMD GPUs report **VRAM**, along with GPU utilization, temperature, power draw, and clock frequency.
- **Durable Background Jobs (`--run-job`) & `Jobs` Panel (`F2 → Jobs`):**
  - Long-running file transfers (`F5` Copy, cross-filesystem `F6` Move, confirmed recursive `F8` Delete), `bg <cmd>` shell commands from the command line, and approved Agent file transfers `≥ 64 MiB` detach into self-spawned `setsid` worker processes (`rusty-commander --run-job`) that survive `Ctrl+Q`, terminal closes, and SSH disconnects.
  - Atomic JSON job state, throughput (MB/s), ETA, and shell logs stored under `~/.local/state/rusty-commander/jobs/`, monitored live in the bottom headline bar and the new **`F2 → Jobs`** panel (`F3` views shell logs, `Enter` jumps to transfer destinations, `F8` cancels running jobs or removes finished ones, `F7` clears done).

## [1.6.1] - 2026-12-06

### Changed
- Centered long-running job progress, Agent tool activity, benchmarks, and verdicts in the bottom headline bar.
- Added angled yellow/black hazard-stripe banners for approval and recursive delete gates, plus cleaner spacing around the inline approval pause icon.

## [1.6.0] - 2026-12-05

### Added
- Full input-line cursor navigation and editing (`Left`/`Right`, `Ctrl+Left`/`Right` word movement, `Home`/`End`, `Delete`, `Ctrl+W`, `Ctrl+U`) with horizontal panning on long commands.
- Terminal bracketed paste handling and system + OSC 52 clipboard copy/paste (`Ctrl+V`, `Ctrl+Y`).

## [1.5.1] - 2026-12-05

### Changed
- Classic Norton Commander theme contrast and popup polish.
- Expanded Agent to 30 tools (`find_files`, `copy_directory`, `delete_path`, cross-device `move_file`, `mkdir -p`).
- Routed completed action verdicts through the headline bar so the `agent>` prompt stays unobstructed, plus security and performance hardening.

## [1.5.0] - 2026-12-05

### Added
- Built-in **`F3 View`** read-only file viewer (line-numbered syntax highlighting with `W` wrap toggle and `F4` edit jump, rendered Markdown with `M` raw toggle, pure-Rust PNG/JPEG/GIF/WebP/BMP header inspection, and binary hex dump).
- **SSH Hosts** section in the **Network** panel parsed from `~/.ssh/config`.
- Agent QoL: auto-detected dynamic model context windows, automatic context compaction (+ `Ctrl+K`), prompt history recall (`Ctrl+E`/`Ctrl+X`), `Ctrl+Y` clipboard copy, and 6-step warm `F7 Bench` with headline progress and ops reasoning.

## [1.4.0] - 2026-12-05

### Added
- Full **Network** panel (live interfaces with 2-minute RX/TX graphs, SMB/NFS shares, and listening ports) and **Kubernetes** 4-level panel (**Contexts → Namespaces → Workloads → Pods**).
- 27-tool Agent with surgical `edit_text_file` unified-diff previews, `Ctrl+A` ("Ask Rusty") sibling-panel handoff, persistent chat and benchmark history, and automatic gating when no local LLM is reachable.

## [1.3.0] - 2026-12-05

### Added
- **`F9` Agent Telemetry & Bench Cockpit** (live `tok/s`, TTFT, GPU/VRAM/context gauges, Braille decode-speed graph, and `F7 Bench` leaderboard), centered full-screen Rusty HUD, `get_llm_status` tool, and bottom headline ticker bar.

## [1.2.0] - 2026-12-05

### Added
- Local LLM **Agent (Rusty)** panel with OpenAI-compatible SSE streaming, ephemeral approval-gated tools, IDE-style syntax highlighting, NVIDIA GPU/VRAM rows in **Performance**, and sample `llama-swap` stack.

## [1.1.0] - 2026-11-21

### Changed
- Renamed from `drax-commander` to **`rusty-commander`** with automatic migration of settings, history, and recent shares.

## [1.0.3] - 2026-11-21

### Added
- Screenshots and updated documentation on the public releases page.

## [1.0.2] - 2026-11-21

### Added
- **Windows host** CPU, RAM, and drives section in **Performance** when running under WSL.

## [1.0.1] - 2026-11-20

### Added
- Automated public releases repository publishing (`amd64` and `arm64` `.deb` packages).

## [1.0.0] - 2026-11-20

### Added
- Initial stable release: two-panel Norton Commander workspace with Files, Applications, Services, Containers, Processes, Performance, safe non-clobbering copy/move, measured recursive delete, and Ubuntu + Classic skins.
