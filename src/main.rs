mod app;
mod archive;
mod audit;
mod caps;
mod config;
mod durable_jobs;
mod highlight;
mod history;
mod jobs;
mod llm;
mod markdown;
mod mcp;
mod net;
mod provider;
mod rmtree;
mod session;
mod settings;
mod theme;
mod ticker;
mod tools;
mod transfer;
mod ui;
mod viewer;

use std::io::{self, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind,
};
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::crossterm::{cursor, execute};

use app::App;
use config::DisplayMode;

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    dump_tool_schemas: bool,
    mcp_server: bool,
    run_job: Option<std::path::PathBuf>,
    show_version: bool,
    show_help: bool,
    display_override: Option<DisplayMode>,
}

fn parse_color_mode(raw: &str) -> Result<DisplayMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(DisplayMode::Auto),
        "truecolor" | "24bit" | "rgb" => Ok(DisplayMode::TrueColor),
        "256" | "256color" | "color256" => Ok(DisplayMode::Color256),
        "16" | "ansi16" | "console" => Ok(DisplayMode::Ansi16),
        "ascii" => Ok(DisplayMode::Ascii),
        other => anyhow::bail!(
            "unknown --color mode `{other}` (expected: auto, truecolor, 256, 16, ascii)"
        ),
    }
}

fn parse_cli(args: &[String]) -> Result<CliOpts> {
    let mut opts = CliOpts::default();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--dump-tool-schemas" {
            opts.dump_tool_schemas = true;
        } else if a == "--mcp-server" {
            opts.mcp_server = true;
        } else if a == "--run-job" {
            i += 1;
            let Some(path) = args.get(i) else {
                anyhow::bail!("--run-job requires a job JSON path");
            };
            opts.run_job = Some(std::path::PathBuf::from(path));
        } else if a == "--version" || a == "-V" {
            opts.show_version = true;
        } else if a == "--help" || a == "-h" {
            opts.show_help = true;
        } else if a == "--ascii" {
            opts.display_override = Some(DisplayMode::Ascii);
        } else if let Some(val) = a.strip_prefix("--color=") {
            opts.display_override = Some(parse_color_mode(val)?);
        } else if a == "--color" || a == "--color-mode" {
            i += 1;
            let Some(val) = args.get(i) else {
                anyhow::bail!("{a} requires a value: auto, truecolor, 256, 16, or ascii");
            };
            opts.display_override = Some(parse_color_mode(val)?);
        } else if let Some(val) = a.strip_prefix("--color-mode=") {
            opts.display_override = Some(parse_color_mode(val)?);
        } else {
            anyhow::bail!("unknown argument `{a}` (run `rusty-commander --help` for usage)");
        }
        i += 1;
    }
    Ok(opts)
}

fn print_help() {
    println!(
        "rusty-commander {}\n\
         Two-panel Norton Commander style terminal workspace\n\n\
         USAGE:\n\
         \trusty-commander [OPTIONS]\n\n\
         OPTIONS:\n\
         \t--color <MODE>      Override color/display mode: auto, truecolor, 256, 16, ascii\n\
         \t--ascii             Force 16-color pure 7-bit ASCII mode (serial / IPMI / minimal TTY)\n\
         \t-V, --version       Print version and exit\n\
         \t-h, --help          Print this help and exit\n\
         \t--dump-tool-schemas Print Agent tool JSON schemas and exit\n\
         \t--mcp-server        Run as a read-only stdio MCP server (JSON-RPC 2.0) and exit\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let cli = parse_cli(&raw_args)?;
    if cli.show_version {
        println!("rusty-commander {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if cli.show_help {
        print_help();
        return Ok(());
    }
    if cli.dump_tool_schemas {
        println!("{}", serde_json::to_string_pretty(&tools::tool_schemas())?);
        return Ok(());
    }
    if cli.mcp_server {
        return mcp::run_mcp_server();
    }
    if let Some(path) = cli.run_job {
        return durable_jobs::run_worker(&path);
    }
    let start = std::env::current_dir()?;
    // Renamed from drax-commander in 1.1: bring its settings and history along.
    config::move_old_folders();
    // Pre-create config/state dirs (0700) so APFS case-variants canonicalize to them immediately.
    tools::policy::ensure_app_private_dirs();
    let mut app = App::new(start, config::default_path())?;
    if let Some(mode) = cli.display_override {
        app.set_display_override(mode);
    }
    // ratatui::init installs a panic hook that restores the terminal. Ours runs first and turns
    // mouse reporting off too, or a crash leaves the shell receiving mouse escape codes.
    let mut terminal = ratatui::init();
    let _ = execute!(io::stdout(), EnableBracketedPaste);
    let ratatui_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
        ratatui_hook(info);
    }));
    let result = run(&mut terminal, &mut app);
    let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    result
}

fn run(terminal: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    let mut mouse_on = false;
    while !app.quit {
        // The Mouse setting can change at any time; follow it.
        if app.config.mouse != mouse_on {
            mouse_on = app.config.mouse;
            if mouse_on {
                execute!(io::stdout(), EnableMouseCapture)?;
            } else {
                execute!(io::stdout(), DisableMouseCapture)?;
            }
        }
        app.tick();
        terminal.draw(|f| ui::draw(f, app))?;
        // Fast while an Agent/Find panel streams, short while jobs run, relaxed otherwise.
        // On degraded consoles (Linux VT / serial / ASCII), throttle idle redraws to <= 2 Hz
        // to avoid saturating 115200 baud serial buffers or fbcon.
        let wait = if app.animating() {
            16
        } else if app.any_streaming() || app.any_loading() {
            if app.theme.limited_font { 250 } else { 50 }
        } else if !app.jobs.running.is_empty() || !app.durable.running.is_empty() {
            if app.theme.limited_font { 500 } else { 100 }
        } else if app.ticker_moving() {
            ticker::STEP.as_millis() as u64
        } else {
            500
        };
        if event::poll(Duration::from_millis(wait))? {
            // Drain queued input events (e.g. mouse-move bursts, key repeats) before redrawing
            // so the UI stays crisp instead of redrawing once per pixel of mouse movement.
            for _ in 0..32 {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => app.handle_key(k),
                    Event::Mouse(m) => app.handle_mouse(m),
                    Event::Paste(text) => app.handle_paste(&text),
                    _ => {}
                }
                if app.quit || app.pending_terminal.is_some() || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        if let Some(clip) = app.pending_clipboard.take() {
            let seq = app::osc52_sequence(&clip);
            let _ = io::stdout().write_all(seq.as_bytes());
            let _ = io::stdout().flush();
            app::write_system_clipboard(clip);
        }
        if let Some(run) = app.pending_terminal.take() {
            // The child must not receive mouse escape codes as input.
            if mouse_on {
                execute!(io::stdout(), DisableMouseCapture)?;
            }
            suspend()?;
            let result = if run.own_shell {
                own_shell(&run.cwd)
            } else {
                run_in_shell(&run.cmd, &run.cwd, run.pause)
            };
            resume(terminal)?;
            if mouse_on {
                execute!(io::stdout(), EnableMouseCapture)?;
            }
            app.after_terminal(result, run.verify);
        }
    }
    // Save last workspace (panels, folders, active side, layout) when Restore session is enabled.
    app.save_session();
    // Quitting with jobs still running (confirmed): stop them the way Ctrl+C does, so a
    // half-done copy removes its partial file, and give them a moment to do it.
    app.stop_background();
    app.jobs.cancel_all();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !app.jobs.running.is_empty() && std::time::Instant::now() < deadline {
        app.jobs.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn suspend() -> io::Result<()> {
    disable_raw_mode()?;
    execute!(
        io::stdout(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        cursor::Show
    )
}

fn resume(terminal: &mut DefaultTerminal) -> io::Result<()> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    terminal.clear()
}

/// Run a command in the user's shell, visibly, then wait for Enter so the output can be read.
/// Returns a one-line result for the command line. Success is the exit status, stated as such;
/// whether the command did what it said is for the panel refresh to show.
/// Ctrl+C at a child's prompt is sent to the whole foreground process group, which includes
/// us. Do what system(3) does: ignore SIGINT/SIGQUIT here while the child runs, and put them
/// back to default inside the child (ignored signals survive exec) so Ctrl+C still stops it.
fn with_interrupts_for_child_only(command: &mut Command) -> io::Result<std::process::ExitStatus> {
    use std::os::unix::process::CommandExt;
    // SAFETY: signal() is async-signal-safe, so it may be called between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }
    // SAFETY: setting and restoring dispositions on our own process; no handlers involved.
    let (old_int, old_quit) = unsafe {
        (
            libc::signal(libc::SIGINT, libc::SIG_IGN),
            libc::signal(libc::SIGQUIT, libc::SIG_IGN),
        )
    };
    let status = command.status();
    unsafe {
        libc::signal(libc::SIGINT, old_int);
        libc::signal(libc::SIGQUIT, old_quit);
    }
    status
}

/// Ctrl+O: the panels step aside and the person's own shell takes the terminal, in the
/// panel's folder. `RUSTY_COMMANDER=1` lets a prompt (or a second copy of this app) know.
fn own_shell(cwd: &Path) -> String {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
    println!("\n[rusty-commander] panels hidden; `exit` or Ctrl+D brings them back\n");
    let mut command = Command::new(&shell);
    // A banner scrolls away (or `clear` wipes it), so for bash the reminder goes into the
    // prompt: a small rc file loads the person's own ~/.bashrc, then prefixes PS1. Other
    // shells get the banner only.
    let mut temp_rc: Option<std::path::PathBuf> = None;
    if Path::new(&shell).file_name().is_some_and(|n| n == "bash")
        && let Ok(rc) = write_bash_rc()
    {
        command.arg("--rcfile").arg(&rc);
        temp_rc = Some(rc);
    }
    command
        .arg("-i")
        .current_dir(cwd)
        .env("RUSTY_COMMANDER", "1");
    let out = match with_interrupts_for_child_only(&mut command) {
        Ok(_) => "Back from the shell".into(),
        Err(e) => format!("{shell} could not start: {e}"),
    };
    if let Some(rc) = temp_rc {
        let _ = std::fs::remove_file(rc);
    }
    out
}

/// The prompt marker for Ctrl+O's bash, in the Rusty skin's orange.
const BASH_RC: &str = r#"[ -f ~/.bashrc ] && . ~/.bashrc
PS1="\[\e[38;2;233;84;32m\](rusty-commander: Ctrl+D)\[\e[0m\] $PS1"
"#;

/// Write the rc file atomically (`O_CREAT|O_EXCL|O_NOFOLLOW`, `0600`) inside a verified `0700`
/// directory owned by the current effective UID so shared `/tmp` can never be hijacked.
fn write_bash_rc() -> io::Result<std::path::PathBuf> {
    let dir = audit::secure_runtime_dir()?;
    let (path, mut file) = audit::create_private_file(&dir, "bashrc", "")?;
    file.write_all(BASH_RC.as_bytes())?;
    Ok(path)
}

/// Runs `cmd` via POSIX `/bin/sh -c` so `shell_quote` single-quoting is always honored even when
/// the user's login `$SHELL` is non-POSIX (such as `fish`). Pauses for Enter when asked, and
/// always after a failure, so an error never flashes past.
fn run_in_shell(cmd: &str, cwd: &Path, pause: bool) -> String {
    let safe_cwd = provider::sanitize(&cwd.display().to_string());
    let safe_cmd = provider::sanitize(cmd);
    println!("\n{safe_cwd}$ {safe_cmd}");
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(cmd).current_dir(cwd);
    let status = with_interrupts_for_child_only(&mut command);
    let ok = matches!(&status, Ok(s) if s.success());
    let result = match status {
        Ok(s) if s.success() => format!("`{safe_cmd}` exited 0"),
        Ok(s) => format!(
            "`{safe_cmd}` exited {}",
            s.code().map_or("by signal".into(), |c| c.to_string())
        ),
        Err(e) => format!("`{safe_cmd}` could not start: {e}"),
    };
    if !pause && ok {
        return result;
    }
    print!("\n[{result}] press Enter to return ");
    io::stdout().flush().ok();
    let mut buf = String::new();
    io::stdin().read_line(&mut buf).ok();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The marker must survive the person's own ~/.bashrc setting PS1 (Ubuntu's does).
    #[test]
    fn the_bash_prompt_keeps_the_way_back() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".bashrc"), "PS1='me$ '\n").unwrap();
        let rc = home.path().join("rc");
        std::fs::write(&rc, BASH_RC).unwrap();
        let out = Command::new("bash")
            .arg("--rcfile")
            .arg(&rc)
            .args(["-i", "-c", "printf %s \"$PS1\""])
            .env("HOME", home.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let ps1 = String::from_utf8_lossy(&out.stdout);
        assert!(ps1.contains("(rusty-commander: Ctrl+D)"), "{ps1}");
        assert!(ps1.ends_with("me$ "), "the person's prompt is kept: {ps1}");
    }

    #[test]
    fn cli_flags_parse_color_ascii_version_help_and_run_job() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_cli(&s(&[])).unwrap(), CliOpts::default());
        assert_eq!(
            parse_cli(&s(&["--ascii"])).unwrap().display_override,
            Some(DisplayMode::Ascii)
        );
        assert_eq!(
            parse_cli(&s(&["--color=16"])).unwrap().display_override,
            Some(DisplayMode::Ansi16)
        );
        assert_eq!(
            parse_cli(&s(&["--color", "256"])).unwrap().display_override,
            Some(DisplayMode::Color256)
        );
        assert_eq!(
            parse_cli(&s(&["--color-mode=truecolor"]))
                .unwrap()
                .display_override,
            Some(DisplayMode::TrueColor)
        );
        assert!(parse_cli(&s(&["-V"])).unwrap().show_version);
        assert!(parse_cli(&s(&["--help"])).unwrap().show_help);
        assert_eq!(
            parse_cli(&s(&["--run-job", "/tmp/j.json"]))
                .unwrap()
                .run_job,
            Some(std::path::PathBuf::from("/tmp/j.json"))
        );
        assert!(parse_cli(&s(&["--color=invalid"])).is_err());
        assert!(parse_cli(&s(&["--unknown-flag"])).is_err());
    }
}
