# Contributing to rusty-commander

Contributions, bug reports, and pull requests are welcome!

## Development Setup

Requirements: Rust stable (`edition = "2024"`). No system OpenSSL or C libraries are required.

```bash
git clone https://github.com/DrakTheDude/rusty-commander.git
cd rusty-commander
cargo test --locked
cargo run
```

## Coding & Review Standards

- **Zero clippy warnings:** Run `cargo clippy --locked --all-targets -- -D warnings` before opening a PR.
- **Deterministic tests:** All unit tests must pass offline without requiring Docker, Kubernetes, `systemd`, or a live LLM server (`cfg!(test)` skips host probes).
- **Minimal dependencies:** Keep the dependency tree small and pure-Rust so static `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` builds continue to work cleanly.
- **Safety-first UX:**
  - Destructive actions must arm before acting (`ActionDef::destructive()`) or present an explicit measured-cost confirmation dialog.
  - Verify real post-action state instead of blindly trusting a subprocess exit code.
  - Sanitize all untrusted strings (filenames, container logs, unit descriptions) with `crate::provider::sanitize` before rendering.
  - Any new Agent tool must have explicit argument validation, fail-closed policy guards, and unit tests in `src/tools/tests.rs`.

## Testing Static `musl` Builds Locally

```bash
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld" \
  cargo build --release --locked --target aarch64-unknown-linux-musl
```

## Submitting Changes

1. Open an issue first for large architectural changes or new panels so we can align on design.
2. Keep PRs focused and include unit tests covering new behavior or bug fixes.
3. Update `CHANGELOG.md` under an `Unreleased` or target version heading when adding user-visible changes.
