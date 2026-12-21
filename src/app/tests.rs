use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use std::fs;

use super::*;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn type_str(app: &mut App, s: &str) {
    for c in s.chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
}

fn select(app: &mut App, name: &str) {
    let p = &mut app.panels[app.active];
    p.cursor = p
        .provider
        .items()
        .iter()
        .position(|i| i.name == name)
        .expect(name);
}

/// Tests never read or write the real ~/.config.
fn no_config() -> PathBuf {
    PathBuf::from("/nonexistent/rusty-commander-test/config.toml")
}

fn setup() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "hello").unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    (dir, app)
}

// Exercise the real key paths and assert on the resulting filesystem state.

#[test]
fn search_filters_and_actions_hit_the_match_on_screen() {
    let (dir, mut app) = setup();
    for f in ["b.log", "c.log", "d.txt"] {
        fs::write(dir.path().join(f), "x").unwrap();
    }
    app.refresh_all();
    app.handle_key(key(KeyCode::F(10)));
    type_str(&mut app, "LOG");
    let p = &app.panels[0];
    let names: Vec<&str> = p
        .visible()
        .iter()
        .map(|&i| p.provider.items()[i].name.as_str())
        .collect();
    assert_eq!(names, ["..", "b.log", "c.log"], "any case, '..' stays");
    assert_eq!(
        p.provider.items()[p.cursor].name,
        "b.log",
        "cursor on the first match"
    );
    // Arrows move through matches only; d.txt between them is never landed on.
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(
        app.panels[0].provider.items()[app.panels[0].cursor].name,
        "c.log"
    );
    // Enter keeps the filter and leaves the box; it does not open the file.
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.panels[0].searching);
    assert_eq!(app.panels[0].filter, "LOG");
    // F8 F8 deletes what the cursor is on, and nothing the filter hid.
    app.handle_key(key(KeyCode::F(8)));
    app.handle_key(key(KeyCode::F(8)));
    assert!(!dir.path().join("c.log").exists());
    for kept in ["a.txt", "b.log", "d.txt"] {
        assert!(dir.path().join(kept).exists(), "{kept}");
    }
    // Esc on an empty command line clears a kept filter.
    app.handle_key(key(KeyCode::Esc));
    assert!(app.panels[0].filter.is_empty());
    assert_eq!(
        app.panels[0].visible().len(),
        app.panels[0].provider.items().len()
    );
}

#[test]
fn typing_in_search_never_reaches_the_command_line() {
    let (_dir, mut app) = setup();
    app.handle_key(key(KeyCode::F(10)));
    type_str(&mut app, "rm");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.cmdline.is_empty());
    assert!(
        app.pending_terminal.is_none(),
        "search text is not a shell command"
    );
}

#[test]
fn a_filter_matching_nothing_refuses_to_act() {
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Performance).unwrap();
    app.handle_key(key(KeyCode::F(10)));
    type_str(&mut app, "zzzz");
    assert!(app.panels[0].visible().is_empty());
    assert!(!app.panels[0].has_selection());
    app.handle_key(key(KeyCode::Esc)); // clears
    app.handle_key(key(KeyCode::F(10)));
    type_str(&mut app, "zzzz");
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::F(3)));
    assert!(
        app.popup.is_none(),
        "no info about a row that is not on screen"
    );
    let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
    app.layout = Layout::Detail;
    t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let text: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("No match"), "the panel says why it is empty");
}

/// Two rows and an F5 that says what it acted on.
struct Rows(Vec<crate::provider::Item>);
impl Rows {
    fn new() -> Self {
        let item = |n: &str| crate::provider::Item {
            key: n.into(),
            name: n.into(),
            cols: vec![],
            kind: crate::provider::ItemKind::File,
        };
        Rows(vec![item("alpha"), item("beta")])
    }
}
impl Provider for Rows {
    fn source(&self) -> Source {
        Source::Services
    }
    fn title(&self) -> String {
        "rows".into()
    }
    fn columns(&self) -> Vec<crate::provider::Column> {
        vec![crate::provider::Column::new(
            "Name",
            ratatui::layout::Constraint::Fill(1),
        )]
    }
    fn items(&self) -> &[crate::provider::Item] {
        &self.0
    }
    fn refresh(&mut self) -> Result<()> {
        Ok(())
    }
    fn status(&self, _: usize) -> String {
        String::new()
    }
    fn activate(&mut self, _: usize) -> Result<Nav> {
        Ok(Nav::Stay)
    }
    fn action(&self, key: u8, _: usize) -> Option<crate::provider::ActionDef> {
        (key == 5).then(|| crate::provider::ActionDef::new("Poke"))
    }
    fn perform(&mut self, _: u8, idx: usize, _: &ActionCtx) -> Result<Outcome> {
        Ok(Outcome::Done(format!("poked {}", self.0[idx].name)))
    }
    fn details(&self, _: usize) -> Vec<(String, String)> {
        vec![]
    }
}

#[test]
fn f_keys_refuse_when_the_filter_hides_every_row() {
    let (_dir, mut app) = setup();
    app.panels[0].provider = Box::new(Rows::new());
    app.handle_key(key(KeyCode::F(10)));
    type_str(&mut app, "bet");
    app.handle_key(key(KeyCode::F(5)));
    let said = app
        .jobs
        .verdict
        .as_ref()
        .map(|v| v.text.clone())
        .unwrap_or_default();
    assert!(said.contains("poked beta"), "acts on the match: {said}");
    app.handle_key(key(KeyCode::F(10)));
    type_str(&mut app, "zz"); // "betzz": nothing left on screen
    app.handle_key(key(KeyCode::F(5)));
    let said = app
        .message
        .as_ref()
        .map(|m| m.text.clone())
        .unwrap_or_default();
    assert!(!said.contains("poked"), "acted on a hidden row: {said}");
    assert!(said.contains("no row matches"), "{said}");
}

#[test]
fn f10_searches_and_ctrl_q_quits_even_from_a_popup() {
    let (_dir, mut app) = setup();
    app.handle_key(key(KeyCode::F(10)));
    assert!(!app.quit);
    assert!(app.panels[0].searching);
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::F(1)));
    app.handle_key(key(KeyCode::F(10)));
    assert!(
        !app.quit && app.popup.is_none(),
        "F10 closes a popup, never quits"
    );
    app.handle_key(ctrl('s'));
    app.handle_key(ctrl('q'));
    assert!(app.quit);
}

/// Do what main.rs does with a terminal round-trip, minus the terminal: run the command
/// through `sh -c` in its folder, then hand the verdict back.
fn run_pending(app: &mut App) -> TerminalRun {
    let run = app.pending_terminal.take().expect("a terminal round-trip");
    let ok = std::process::Command::new("sh")
        .arg("-c")
        .arg(&run.cmd)
        .current_dir(&run.cwd)
        .status()
        .unwrap()
        .success();
    let cmd = run.cmd.clone();
    let pause = run.pause;
    app.after_terminal(format!("exit ok: {ok}"), run.verify);
    TerminalRun {
        cmd,
        cwd: run.cwd,
        verify: None,
        pause,
        own_shell: false,
    }
}

fn verdict(app: &App) -> String {
    app.jobs
        .verdict
        .as_ref()
        .map(|v| v.text.clone())
        .unwrap_or_default()
}

fn use_editor(app: &mut App, cmd: &str) {
    app.config.editor = cmd.into();
    app.apply_config();
}

#[test]
fn f4_edits_a_file_and_the_verdict_comes_from_the_file() {
    let (dir, mut app) = setup();
    use_editor(&mut app, "sh -c 'printf bye > \"$1\"' _");
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(4)));
    let run = run_pending(&mut app);
    assert!(
        !run.pause,
        "an editor is full screen: no 'press Enter' after it"
    );
    assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "bye");
    assert!(verdict(&app).starts_with("Saved"), "{}", verdict(&app));

    // Quit without saving: exit 0, but nothing changed, and the verdict says so.
    use_editor(&mut app, "true");
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(4)));
    run_pending(&mut app);
    assert!(verdict(&app).ends_with("unchanged"), "{}", verdict(&app));

    select(&mut app, "sub");
    assert!(
        app.key_available(0, 4).is_err(),
        "a folder is opened, not edited"
    );
}

fn names(app: &App, side: usize) -> Vec<String> {
    app.panels[side]
        .provider
        .items()
        .iter()
        .map(|i| i.name.clone())
        .collect()
}

#[test]
fn ctrl_f_finds_nested_files_and_enter_shows_one_in_files() {
    let (dir, mut app) = setup();
    fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
    fs::write(dir.path().join("sub/deep/needle.txt"), "x").unwrap();
    fs::write(dir.path().join("hay.txt"), "x").unwrap();
    app.handle_key(ctrl('f'));
    type_str(&mut app, "NEEDLE");
    app.handle_key(key(KeyCode::Enter));
    assert!(
        app.cmdline.is_empty(),
        "the pattern is not left as a shell command"
    );
    wait_jobs(&mut app);
    assert_eq!(app.panels[0].provider.source(), Source::Find);
    assert_eq!(names(&app, 0), ["sub/deep/needle.txt"]);
    let v = app
        .jobs
        .verdict
        .as_ref()
        .map(|v| v.text.clone())
        .unwrap_or_default();
    assert!(v.contains("1 found"), "{v}");

    // Enter: Files, in the folder that holds it, cursor on it.
    app.handle_key(key(KeyCode::Enter));
    let p = &app.panels[0];
    assert_eq!(p.provider.source(), Source::Files);
    assert_eq!(
        p.provider.current_dir().unwrap().canonicalize().unwrap(),
        dir.path().join("sub/deep").canonicalize().unwrap()
    );
    assert_eq!(p.provider.items()[p.cursor].name, "needle.txt");
}

#[test]
fn backspace_leaves_results_for_the_folder_searched() {
    let (dir, mut app) = setup();
    app.handle_key(ctrl('f'));
    type_str(&mut app, "a.txt");
    app.handle_key(key(KeyCode::Enter));
    wait_jobs(&mut app);
    assert_eq!(names(&app, 0), ["a.txt"]);
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.panels[0].provider.source(), Source::Files);
    assert_eq!(app.panels[0].provider.current_dir(), Some(dir.path()));
}

#[test]
fn ctrl_f_and_f2_search_work_from_any_panel_and_validate_options() {
    let (dir, mut app) = setup();
    app.switch_source(0, Source::Performance).unwrap();

    // Ctrl+F works from any panel, opening the Search dialog pre-filled with last_dir.
    app.handle_key(ctrl('f'));
    assert!(matches!(&app.popup, Some(Popup::Search(d)) if d.spec.root == dir.path()));

    // Inline cursor navigation & editing works on text fields (Left/Right/Home/End/Delete/Backspace).
    type_str(&mut app, "hellxo");
    app.handle_key(key(KeyCode::Left)); // before 'o'
    app.handle_key(key(KeyCode::Backspace)); // deletes 'x' -> "hello"
    app.handle_key(key(KeyCode::Home));
    app.handle_key(key(KeyCode::Char('!'))); // "!hello"
    app.handle_key(key(KeyCode::Left));
    app.handle_key(key(KeyCode::Delete)); // "hello"
    assert!(
        matches!(&app.popup, Some(Popup::Search(d)) if d.spec.query == "hello"),
        "expected inline cursor edits to yield 'hello'"
    );
    app.handle_key(ctrl('u')); // clear before regex test

    // Invalid regex keeps the dialog open with an inline error.
    type_str(&mut app, "[unclosed");
    // Move down to Regex field (Query -> Mode -> FileGlob -> Folder -> Regex = 4 downs) and toggle on.
    for _ in 0..4 {
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Char(' ')));
    app.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(&app.popup, Some(Popup::Search(d)) if d.error.as_deref().is_some_and(|e| e.contains("invalid regex"))),
        "invalid regex must stay in the dialog with a clear error"
    );

    // Esc closes dialog; F2 → Search (Source::Find) is selectable directly.
    app.handle_key(key(KeyCode::Esc));
    assert!(app.popup.is_none());
    app.switch_source(0, Source::Find).unwrap();
    assert_eq!(app.panels[0].provider.source(), Source::Find);
}

#[test]
fn search_panel_content_regex_group_f9_preview_f3_f4_f7_and_ctrl_a() {
    use ratatui::{Terminal, backend::TestBackend};

    let (dir, mut app) = setup();
    app.config.editor = "nano".into();
    app.apply_config();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/server.rs"),
        "fn init() {}\nlet port = 8080;\nlet retry_port = 9090;\n",
    )
    .unwrap();
    fs::write(dir.path().join("notes.txt"), "port = 1234\n").unwrap();

    // Open Search dialog, enter regex `port\s*=\s*\d+`, set Mode=Content, FileGlob=*.rs, Regex=on.
    app.handle_key(ctrl('f'));
    type_str(&mut app, r"port\s*=\s*\d+");
    app.handle_key(key(KeyCode::Down)); // Mode: Both -> Content
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Down)); // File filter
    type_str(&mut app, "*.rs");
    app.handle_key(key(KeyCode::Down)); // Folder
    app.handle_key(key(KeyCode::Down)); // Regex: off -> on
    app.handle_key(key(KeyCode::Right));

    // Render the Search dialog itself to ensure zero panics.
    let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

    app.handle_key(key(KeyCode::Enter));
    assert!(app.popup.is_none());
    wait_jobs(&mut app);

    assert_eq!(app.panels[0].provider.source(), Source::Find);
    assert_eq!(app.panels[0].provider.items().len(), 2);
    assert_eq!(app.panels[0].provider.items()[0].cols[0], "2");
    assert_eq!(app.panels[0].provider.items()[1].cols[0], "3");

    // F9 Detail layout renders syntax-highlighted match context preview cleanly.
    app.layout = Layout::Detail;
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let buf = term.backend().buffer().clone();
    let screen: String = (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("Context around line 2"), "{screen}");
    assert!(screen.contains("8080"), "{screen}");

    // F3 View jumps straight to line 2 with query pre-populated and matches found.
    app.handle_key(key(KeyCode::F(3)));
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    match &app.popup {
        Some(Popup::FileView(fv)) => {
            assert_eq!(fv.search, r"port\s*=\s*\d+");
            assert!(fv.search_regex);
            assert_eq!(fv.matches, vec![1, 2]);
            assert_eq!(fv.match_idx, 0);
        }
        _ => panic!("expected FileView popup on F3"),
    }
    // Ctrl+Down / Ctrl+Up step through search matches inside F3 View.
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
    assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if fv.match_idx == 1));
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
    assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if fv.match_idx == 0));

    // Pressing `/` then typing + Ctrl+Down steps matches while still searching, and Down locks & scrolls.
    app.handle_key(key(KeyCode::Char('/')));
    type_str(&mut app, "port");
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
    assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if fv.searching && fv.match_idx == 1));
    app.handle_key(key(KeyCode::Down));
    assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if !fv.searching));

    app.handle_key(key(KeyCode::Esc)); // clear search
    app.handle_key(key(KeyCode::Esc)); // close viewer

    // F4 Edit opens nano directly at +2.
    app.handle_key(key(KeyCode::F(4)));
    let run = app.pending_terminal.take().expect("F4 should launch editor");
    assert!(run.cmd.contains("nano +2 "), "got: {}", run.cmd);

    // F5 toggles Grouped-by-File mode (2 matches collapse into 1 file row with Hits="2").
    app.handle_key(key(KeyCode::F(5)));
    assert_eq!(app.panels[0].provider.items().len(), 1);
    assert_eq!(app.panels[0].provider.items()[0].cols[0], "2");
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

    // F7 re-opens Search dialog pre-filled with the active regex & file filter.
    app.handle_key(key(KeyCode::F(7)));
    match &app.popup {
        Some(Popup::Search(d)) => {
            assert_eq!(d.spec.query, r"port\s*=\s*\d+");
            assert_eq!(d.spec.file_glob, "*.rs");
            assert!(d.spec.regex);
        }
        _ => panic!("expected Search dialog on F7"),
    }
    app.handle_key(key(KeyCode::Esc));

    // Ctrl+A hands off `file <path>:2` to Agent.
    app.handle_key(ctrl('a'));
    assert_eq!(app.panels[app.active].provider.source(), Source::Agent);
    assert!(
        app.cmdline.contains("server.rs:2"),
        "expected line number in Agent handoff: {}",
        app.cmdline
    );
}

#[test]
fn a_panel_that_cannot_work_is_greyed_out_with_the_reason() {
    use ratatui::{Terminal, backend::TestBackend};
    let (_dir, mut app) = setup();
    app.probe = Probe::pinned(Caps {
        sudo: Cap::Missing("sudo is not installed".into()),
        systemd: Cap::Ok("x".into()),
        docker: Cap::Missing("docker is not installed".into()),
        llm: Cap::Ok("x".into()),
        k8s: Cap::Missing("kubectl is not installed".into()),
    });
    let err = app.switch_source(0, Source::Containers).unwrap_err();
    assert!(err.to_string().contains("docker is not installed"), "{err}");
    assert_eq!(
        app.panels[0].provider.source(),
        Source::Files,
        "panel unchanged"
    );

    // F2: the entry is there, greyed, saying why; Enter on it refuses.
    app.handle_key(key(KeyCode::F(2)));
    let at = Source::ALL
        .iter()
        .position(|s| *s == Source::Containers)
        .unwrap();
    if let Some(Popup::Source { selected }) = &mut app.popup {
        *selected = at;
    }
    let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
    t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let text: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        text.contains("docker is not installed"),
        "reason in the F2 list"
    );
    assert!(
        text.contains("! Status (2)"),
        "degraded Status button with missing count in the top bar"
    );
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.panels[0].provider.source(), Source::Files);
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.error && m.text.contains("not installed"))
    );

    // A click on the Status button opens System Status with all subsystems & host details.
    let b = app.hit.badges;
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: b.x + 1,
        row: b.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(
        &app.popup,
        Some(Popup::Info { title, rows })
            if title == crate::app::STATUS_TITLE
                && rows.iter().any(|(k, _)| k.contains("sudo"))
                && rows.iter().any(|(k, _)| k.contains("docker"))
                && rows.iter().any(|(k, _)| k.contains("MCP servers"))
    ));
    // Clicking the Status button again toggles it closed cleanly.
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: b.x + 1,
        row: b.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(app.popup.is_none());
}

/// A background `sleep` that is not our child (so nothing here has to reap it).
/// `ignore_term` makes it shrug off SIGTERM, like a stuck process.
fn orphan_sleep(ignore_term: bool) -> (u32, u64) {
    let trap = if ignore_term { "trap '' TERM; " } else { "" };
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("({trap}exec sleep 60) >/dev/null 2>&1 & echo $!"))
        .output()
        .unwrap();
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    let start = (0..100)
        .find_map(|_| {
            let st = crate::provider::processes::read_stat(pid)?;
            // Wait for the exec: until then it is still the subshell.
            (st.comm == "sleep").then_some(st.start).or_else(|| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                None
            })
        })
        .expect("sleep started");
    (pid, start)
}

fn select_key(app: &mut App, key: &str) {
    app.refresh_all();
    let p = &mut app.panels[app.active];
    p.cursor = p.index_of(key).expect(key);
}

#[test]
fn f8_terms_a_process_and_the_verdict_is_that_it_is_gone() {
    use crate::provider::processes::alive;
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Processes).unwrap();
    let (pid, start) = orphan_sleep(false);
    select_key(&mut app, &format!("{pid}:{start}"));
    app.handle_key(key(KeyCode::F(8)));
    assert!(alive(pid, start), "first press only arms");
    app.handle_key(key(KeyCode::F(8)));
    wait_jobs(&mut app);
    assert!(!alive(pid, start));
    assert!(verdict(&app).ends_with("ended"), "{}", verdict(&app));
}

#[test]
fn sigterm_ignored_is_reported_and_kill_is_a_separate_choice() {
    use crate::provider::processes::alive;
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Processes).unwrap();
    let (pid, start) = orphan_sleep(true);
    let k = format!("{pid}:{start}");
    select_key(&mut app, &k);
    app.handle_key(key(KeyCode::F(8)));
    app.handle_key(key(KeyCode::F(8)));
    wait_jobs(&mut app);
    assert!(alive(pid, start), "no automatic escalation to SIGKILL");
    let v = app.jobs.verdict.as_ref().unwrap();
    assert!(v.error && v.text.contains("F7 Kill"), "{}", v.text);
    select_key(&mut app, &k);
    app.handle_key(key(KeyCode::F(7)));
    app.handle_key(key(KeyCode::F(7)));
    wait_jobs(&mut app);
    assert!(!alive(pid, start));
}

#[test]
fn this_app_cannot_be_ended_from_its_own_list() {
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Processes).unwrap();
    let me = std::process::id();
    let p = &mut app.panels[0];
    p.cursor = p
        .provider
        .items()
        .iter()
        .position(|i| i.key.starts_with(&format!("{me}:")))
        .unwrap();
    assert!(app.key_available(0, 8).is_err());
    assert!(app.key_available(0, 7).is_err());
}

#[test]
fn a_share_path_mounts_or_explains_but_never_runs_as_a_command() {
    let (_dir, mut app) = setup();
    type_str(&mut app, r"cd \\nas-that-is-not-there\share");
    app.handle_key(key(KeyCode::Enter));
    match app.pending_terminal.take() {
        Some(run) => {
            assert!(
                run.cmd.contains("mount") || run.cmd.starts_with("open 'smb://"),
                "a mount, not the path: {}",
                run.cmd
            );
            assert!(app.after_open.is_some(), "opens it once mounted");
        }
        None => {
            let m = app
                .message
                .as_ref()
                .map(|m| m.text.clone())
                .unwrap_or_default();
            assert!(m.contains("cifs-utils"), "says what to install: {m}");
        }
    }
}

#[test]
fn a_mounted_share_opens_only_when_the_check_passes() {
    let (dir, mut app) = setup();
    let sub = dir.path().join("sub");
    app.after_open = Some(sub.clone());
    app.after_terminal(
        "exit 1".into(),
        Some(Box::new(|| anyhow::bail!("not mounted"))),
    );
    assert_eq!(
        app.panels[0].provider.current_dir(),
        Some(dir.path()),
        "stays put"
    );
    assert!(
        app.after_open.is_none(),
        "a failed mount forgets where it was going"
    );

    app.after_open = Some(sub.clone());
    app.after_terminal("exit 0".into(), Some(Box::new(|| Ok("Mounted".into()))));
    assert_eq!(
        app.panels[0]
            .provider
            .current_dir()
            .map(|p| p.canonicalize().unwrap()),
        Some(sub.canonicalize().unwrap())
    );
}

#[test]
fn panels_are_read_after_the_check_not_before() {
    let (dir, mut app) = setup();
    let p = dir.path().join("a.txt");
    app.after_terminal(
        "exit 0".into(),
        Some(Box::new(move || {
            fs::remove_file(&p)?;
            Ok("removed".into())
        })),
    );
    assert!(
        !app.panels[0]
            .provider
            .items()
            .iter()
            .any(|i| i.name == "a.txt"),
        "the listing shows a file the check had already removed"
    );
}

#[test]
fn f4_quotes_hostile_file_names() {
    let (dir, mut app) = setup();
    let evil = "x'; touch PWNED; echo '";
    fs::write(dir.path().join(evil), "").unwrap();
    app.refresh_all();
    use_editor(&mut app, "true");
    select(&mut app, evil);
    app.handle_key(key(KeyCode::F(4)));
    run_pending(&mut app);
    assert!(
        !dir.path().join("PWNED").exists(),
        "the name ran as a command"
    );
}

#[test]
fn delete_arms_on_first_press_and_acts_on_second() {
    let (dir, mut app) = setup();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(8)));
    assert!(app.armed.is_some());
    assert!(
        dir.path().join("a.txt").exists(),
        "first press must not delete"
    );
    app.handle_key(key(KeyCode::F(8)));
    assert!(!dir.path().join("a.txt").exists());
    assert!(app.armed.is_none());
}

#[test]
fn any_other_key_disarms() {
    let (dir, mut app) = setup();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(8)));
    // Away and back to the same row (a.txt is last: Up first, then Down).
    app.handle_key(key(KeyCode::Up));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(
        app.panels[0].provider.items()[app.panels[0].cursor].name,
        "a.txt"
    );
    app.handle_key(key(KeyCode::F(8)));
    assert!(
        dir.path().join("a.txt").exists(),
        "a disarmed F8 only re-arms"
    );
    assert!(app.armed.is_some());
}

#[test]
fn a_folder_is_measured_shown_and_deleted_only_on_d() {
    let (dir, mut app) = setup();
    fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
    fs::write(dir.path().join("sub/deep/x.bin"), vec![0u8; 3000]).unwrap();
    fs::write(dir.path().join("sub/y"), "y").unwrap();
    select(&mut app, "sub");
    app.handle_key(key(KeyCode::F(8)));
    assert!(
        app.armed.is_none(),
        "a folder is not armed: its dialog is the check"
    );
    wait_jobs(&mut app);
    let Some(Popup::Delete(plan)) = &app.popup else {
        panic!("the cost dialog");
    };
    assert_eq!((plan.cost.files, plan.cost.dirs), (2, 2));
    assert_eq!(plan.cost.largest[0].0, "sub/deep/x.bin");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.popup.is_none());
    wait_jobs(&mut app); // a delete would run in the background: give it the chance
    assert!(
        dir.path().join("sub/deep/x.bin").exists(),
        "Enter is not a yes"
    );

    select(&mut app, "sub");
    app.handle_key(key(KeyCode::F(8)));
    wait_jobs(&mut app);
    app.handle_key(key(KeyCode::Char('d')));
    wait_jobs(&mut app);
    assert!(!dir.path().join("sub").exists());
    let v = app
        .jobs
        .verdict
        .as_ref()
        .map(|v| v.text.clone())
        .unwrap_or_default();
    assert!(v.starts_with("Deleted sub: 2 files, 2 folders"), "{v}");
    assert!(dir.path().join("a.txt").exists());
}

#[test]
fn marked_items_with_a_folder_get_one_cost_dialog() {
    let (dir, mut app) = setup();
    fs::write(dir.path().join("sub/inner"), "x").unwrap();
    select(&mut app, "sub");
    app.handle_key(key(KeyCode::Insert)); // sub, then a.txt
    app.handle_key(key(KeyCode::Insert));
    app.handle_key(key(KeyCode::F(8))); // the first marked is a folder: no arming
    let again = app.jobs.running.len();
    app.handle_key(key(KeyCode::F(8)));
    assert_eq!(
        app.jobs.running.len(),
        again,
        "a second F8 while measuring is refused"
    );
    wait_jobs(&mut app);
    let Some(Popup::Delete(plan)) = &app.popup else {
        panic!("the cost dialog for the marked set");
    };
    assert_eq!(plan.roots.len(), 2);
    assert_eq!(plan.cost.files, 2, "a.txt and sub/inner");
    app.handle_key(key(KeyCode::Char('D')));
    wait_jobs(&mut app);
    assert!(!dir.path().join("sub").exists() && !dir.path().join("a.txt").exists());
}

#[test]
fn copy_goes_into_the_other_panel() {
    let (dir, mut app) = setup();
    app.handle_key(key(KeyCode::Tab));
    select(&mut app, "sub");
    app.handle_key(key(KeyCode::Enter)); // right panel now in sub/
    app.handle_key(key(KeyCode::Tab));
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(key(KeyCode::Enter)); // confirm the dialog
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "hello"
    );
    assert!(dir.path().join("a.txt").exists());
}

fn transfer(app: &App) -> Option<&crate::transfer::Transfer> {
    match &app.popup {
        Some(Popup::Transfer(t)) => Some(t),
        _ => None,
    }
}

/// a.txt ("hello") on the left; the right panel in sub/, which already has its own a.txt.
fn clash() -> (tempfile::TempDir, App) {
    let (dir, mut app) = setup();
    fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
    into_sub_on_the_right(&mut app);
    select(&mut app, "a.txt");
    (dir, app)
}

#[test]
fn f5_asks_where_and_esc_copies_nothing() {
    let (dir, mut app) = setup();
    into_sub_on_the_right(&mut app);
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(5)));
    let t = transfer(&app).expect("the dialog");
    assert!(
        t.target.ends_with("sub/"),
        "starts at the other panel: {}",
        t.target
    );
    app.handle_key(key(KeyCode::Esc));
    wait_jobs(&mut app);
    assert!(!dir.path().join("sub/a.txt").exists());
}

#[test]
fn the_target_can_rename_on_the_way() {
    let (dir, mut app) = setup();
    into_sub_on_the_right(&mut app);
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(ctrl('u'));
    type_str(&mut app, "sub/b.txt"); // relative to this panel
    app.handle_key(key(KeyCode::Enter));
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
        "hello"
    );
    assert!(!dir.path().join("sub/a.txt").exists());
}

#[test]
fn a_taken_name_asks_and_skip_leaves_it_alone() {
    let (dir, mut app) = clash();
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(key(KeyCode::Enter));
    let c = transfer(&app)
        .and_then(|t| t.conflicts.first().cloned())
        .expect("asks first");
    assert!(c.can_overwrite);
    app.handle_key(key(KeyCode::Char('s')));
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "old"
    );
}

#[test]
fn overwrite_replaces_only_when_chosen() {
    let (dir, mut app) = clash();
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('o')));
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "hello"
    );
    assert!(
        !dir.path().join("sub/.a.txt.drax-partial").exists(),
        "no temp left behind"
    );
}

#[test]
fn rename_offers_a_free_name_and_keeps_both() {
    let (dir, mut app) = clash();
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('r')));
    assert!(transfer(&app).unwrap().target.ends_with("a (1).txt"));
    app.handle_key(key(KeyCode::Enter));
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a (1).txt")).unwrap(),
        "hello"
    );
    let v = app
        .jobs
        .verdict
        .as_ref()
        .map(|v| v.text.clone())
        .unwrap_or_default();
    assert!(v.contains("a.txt as a (1).txt"), "says where it went: {v}");
}

#[test]
fn move_over_a_file_needs_the_same_yes() {
    let (dir, mut app) = clash();
    app.handle_key(key(KeyCode::F(6)));
    app.handle_key(key(KeyCode::Enter));
    assert!(transfer(&app).is_some_and(|t| !t.conflicts.is_empty()));
    app.handle_key(key(KeyCode::Char('o')));
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "hello"
    );
    assert!(!dir.path().join("a.txt").exists(), "moved, not copied");
}

#[test]
fn with_confirm_off_f5_copies_at_once_but_a_clash_still_asks() {
    let (dir, mut app) = setup();
    app.config.confirm_transfer = false;
    into_sub_on_the_right(&mut app);
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(5)));
    assert!(app.popup.is_none(), "no dialog");
    wait_jobs(&mut app);
    assert!(dir.path().join("sub/a.txt").exists());
    fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(5)));
    assert!(
        transfer(&app).is_some_and(|t| !t.conflicts.is_empty()),
        "never silent"
    );
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "old"
    );
}

fn marked_names(app: &App, side: usize) -> Vec<String> {
    let p = &app.panels[side];
    p.marked()
        .iter()
        .map(|&i| p.provider.items()[i].name.clone())
        .collect()
}

/// Left: a.txt b.txt c.txt x.log y.log; right panel in sub/.
fn many() -> (tempfile::TempDir, App) {
    let (dir, mut app) = setup();
    for f in ["b.txt", "c.txt", "x.log", "y.log"] {
        fs::write(dir.path().join(f), f).unwrap();
    }
    app.refresh_all();
    into_sub_on_the_right(&mut app);
    (dir, app)
}

#[test]
fn insert_marks_and_f5_copies_every_marked_item() {
    let (dir, mut app) = many();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::Insert)); // marks a.txt, moves to b.txt
    app.handle_key(key(KeyCode::Insert)); // marks b.txt
    assert_eq!(marked_names(&app, 0), ["a.txt", "b.txt"]);
    app.handle_key(key(KeyCode::F(5)));
    assert_eq!(transfer(&app).map(|t| t.items.len()), Some(2));
    app.handle_key(key(KeyCode::Enter));
    wait_jobs(&mut app);
    assert!(dir.path().join("sub/a.txt").exists() && dir.path().join("sub/b.txt").exists());
    assert!(!dir.path().join("sub/c.txt").exists(), "unmarked stays");
    assert!(
        app.panels[0].marks.is_empty(),
        "marks go once the job is handed over"
    );
    let v = app
        .jobs
        .verdict
        .as_ref()
        .map(|v| v.text.clone())
        .unwrap_or_default();
    assert!(v.starts_with("Copied 2 items"), "{v}");
}

#[test]
fn plus_marks_by_pattern_and_f8_deletes_them_after_arming() {
    let (dir, mut app) = many();
    type_str(&mut app, "+");
    assert!(
        matches!(app.popup, Some(Popup::Input { .. })),
        "+ on an empty line opens the Mark by Pattern modal"
    );
    type_str(&mut app, "*.log");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(marked_names(&app, 0), ["x.log", "y.log"]);
    app.handle_key(key(KeyCode::F(8)));
    assert!(dir.path().join("x.log").exists(), "first press only arms");
    app.handle_key(key(KeyCode::F(8)));
    assert!(!dir.path().join("x.log").exists() && !dir.path().join("y.log").exists());
    assert!(dir.path().join("a.txt").exists());
}

#[test]
fn several_with_a_taken_name_can_skip_just_that_one() {
    let (dir, mut app) = many();
    fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::Insert));
    app.handle_key(key(KeyCode::Insert));
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        transfer(&app).map(|t| t.conflicts.len()),
        Some(1),
        "one of two taken"
    );
    app.handle_key(key(KeyCode::Char('s')));
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
        "b.txt"
    );
}

#[test]
fn several_with_a_taken_name_can_overwrite_those() {
    let (dir, mut app) = many();
    fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::Insert));
    app.handle_key(key(KeyCode::Insert));
    app.handle_key(key(KeyCode::F(6)));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('o')));
    wait_jobs(&mut app);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "hello"
    );
    assert!(!dir.path().join("a.txt").exists() && !dir.path().join("b.txt").exists());
}

#[test]
fn one_item_keys_refuse_while_marks_exist_and_esc_clears() {
    let (_dir, mut app) = many();
    select(&mut app, "a.txt");
    app.handle_key(KeyEvent {
        modifiers: KeyModifiers::SHIFT,
        ..key(KeyCode::Down)
    });
    assert_eq!(
        marked_names(&app, 0),
        ["a.txt"],
        "Shift+Down marks as it moves"
    );
    let why = app.key_available(0, 4).unwrap_err();
    assert!(why.contains("works on one item"), "{why}");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.panels[0].marks.is_empty());
    assert!(app.key_available(0, 4).is_ok());
}

#[test]
fn star_inverts_and_dotdot_never_marks() {
    let (_dir, mut app) = many();
    type_str(&mut app, "*");
    let names = marked_names(&app, 0);
    assert!(!names.iter().any(|n| n == ".."), "{names:?}");
    assert_eq!(names.len(), app.panels[0].provider.items().len() - 1);
    // Inside a command, + - * are just characters.
    app.handle_key(key(KeyCode::Esc));
    type_str(&mut app, "ls *+-");
    assert_eq!(app.cmdline, "ls *+-");
    assert!(app.panels[0].marks.is_empty());
}

#[test]
fn marks_do_not_follow_you_into_another_folder() {
    let (_dir, mut app) = many();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::Insert));
    select(&mut app, "sub");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.panels[0].marks.is_empty());
}

#[test]
fn mkdir_asks_for_a_name_in_the_command_line() {
    let (dir, mut app) = setup();
    app.handle_key(key(KeyCode::F(7)));
    assert!(matches!(app.popup, Some(Popup::Input { .. })));
    let modal_screen = draw(&mut app);
    assert!(modal_screen.contains("New Folder"), "{modal_screen}");
    type_str(&mut app, "new");
    app.handle_key(key(KeyCode::Enter));
    assert!(dir.path().join("new").is_dir());
}

#[test]
fn copy_is_withheld_when_the_other_panel_is_not_a_folder() {
    let (dir, mut app) = setup();
    app.switch_source(1, Source::Apps).unwrap();
    select(&mut app, "a.txt");
    assert!(app.key_available(0, 5).is_err());
    app.handle_key(key(KeyCode::F(5)));
    assert!(app.message.as_ref().is_some_and(|m| m.error));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn command_line_cd_and_commands() {
    let (dir, mut app) = setup();
    type_str(&mut app, "cd sub");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        app.panels[0].provider.current_dir(),
        Some(dir.path().join("sub").canonicalize().unwrap().as_path())
    );
    type_str(&mut app, "ls -la");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        app.pending_terminal.as_ref().map(|r| r.cmd.as_str()),
        Some("ls -la")
    );
}

#[test]
fn frame_renders_shell_and_listing() {
    use ratatui::{Terminal, backend::TestBackend};
    let (_dir, mut app) = setup();
    let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
    t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let text: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    for want in ["a.txt", "►SUB-DIR◄", "Search", "Source", "Delete"] {
        assert!(text.contains(want), "missing {want}");
    }
}

#[test]
fn hostile_file_names_are_sanitised() {
    let (dir, mut app) = setup();
    fs::write(dir.path().join("evil\x1b]0;pwned\x07"), "").unwrap();
    app.refresh_all();
    assert!(
        app.panels[0]
            .provider
            .items()
            .iter()
            .all(|i| !i.name.chars().any(char::is_control))
    );
}

#[test]
fn performance_detail_draws_cores_and_graph() {
    use ratatui::{Terminal, backend::TestBackend};
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Performance).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    app.refresh_all();
    app.layout = Layout::Detail;
    // Small terminals must not panic; big ones show the per-core meters and the time axis.
    for (w, h) in [(40, 10), (120, 40)] {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let text: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        if w == 120 {
            assert!(text.contains("Busy now"), "facts beside the graph");
            assert!(text.contains("Cores"), "CPU facts");
            assert!(text.contains("-2m"), "the graph's time axis");
        }
    }
}

#[test]
fn f9_detail_layout_withholds_copy_and_shows_details() {
    use ratatui::{Terminal, backend::TestBackend};
    let (dir, mut app) = setup();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(9)));
    assert_eq!(app.layout, Layout::Detail);
    assert!(
        app.key_available(0, 5).is_err(),
        "copy target is off screen"
    );
    app.handle_key(key(KeyCode::F(5)));
    assert!(!dir.path().join("sub/a.txt").exists());
    let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
    t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let text: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("5 bytes"), "details pane shows the size");
    assert!(text.contains("-rw"), "details pane shows the mode");
    app.handle_key(key(KeyCode::F(9)));
    app.handle_key(key(KeyCode::F(9)));
    assert_eq!(app.layout, Layout::Split);
}

#[test]
fn f3_is_the_shells_and_works_in_every_provider() {
    let (_dir, mut app) = setup();
    // Regular file -> F3 View (syntax-highlighted file viewer carrying metadata & content).
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(3)));
    assert!(
        matches!(&app.popup, Some(Popup::FileView(fv)) if fv.meta.iter().any(|(k, _)| k == "Mode"))
    );
    let view_screen = draw(&mut app);
    assert!(view_screen.contains("hello"), "{view_screen}");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.popup.is_none());

    // Directory -> F3 Info metadata popup.
    select(&mut app, "sub");
    app.handle_key(key(KeyCode::F(3)));
    assert!(
        matches!(&app.popup, Some(Popup::Info { rows, .. }) if rows.iter().any(|(k, _)| k == "Mode"))
    );
    app.handle_key(key(KeyCode::Esc));
    assert!(app.popup.is_none());
}

/// A provider that hands work to the terminal and then reports it did not take.
struct Liar;
impl Provider for Liar {
    fn source(&self) -> Source {
        Source::Services
    }
    fn title(&self) -> String {
        "liar".into()
    }
    fn columns(&self) -> Vec<crate::provider::Column> {
        vec![]
    }
    fn items(&self) -> &[crate::provider::Item] {
        &[]
    }
    fn refresh(&mut self) -> Result<()> {
        Ok(())
    }
    fn status(&self, _: usize) -> String {
        String::new()
    }
    fn activate(&mut self, _: usize) -> Result<Nav> {
        Ok(Nav::Stay)
    }
    fn action(&self, key: u8, _: usize) -> Option<crate::provider::ActionDef> {
        (key == 5).then(|| crate::provider::ActionDef::new("Start"))
    }
    fn perform(&mut self, _: u8, _: usize, _: &ActionCtx) -> Result<Outcome> {
        Ok(Outcome::RunInTerminal(
            TerminalRun::new("true", "/")
                .verify(Box::new(|| Err(anyhow::anyhow!("x is failed after start")))),
        ))
    }
    fn details(&self, _: usize) -> Vec<(String, String)> {
        vec![]
    }
}

#[test]
fn exit_zero_is_not_the_verdict_the_check_is() {
    let (_dir, mut app) = setup();
    app.panels[0].provider = Box::new(Liar);
    app.handle_key(key(KeyCode::F(5)));
    let run = app.pending_terminal.take().unwrap();
    app.after_terminal("`true` exited 0".into(), run.verify);
    let v = app.jobs.verdict.as_ref().expect("verdict in the news bar");
    assert!(
        v.error && v.text.contains("failed after start"),
        "{}",
        v.text
    );
}

fn wait_jobs(app: &mut App) {
    let start = Instant::now();
    while !app.jobs.running.is_empty() && start.elapsed().as_secs() < 10 {
        app.tick();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    app.tick();
    assert!(app.jobs.running.is_empty(), "jobs did not finish");
}

fn into_sub_on_the_right(app: &mut App) {
    app.handle_key(key(KeyCode::Tab));
    select(app, "sub");
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Tab));
}

#[test]
fn copy_runs_as_a_job_and_lands_a_verdict() {
    let (dir, mut app) = setup();
    fs::create_dir(dir.path().join("tree")).unwrap();
    fs::write(dir.path().join("tree/big"), vec![7u8; 3 << 20]).unwrap();
    app.refresh_all();
    into_sub_on_the_right(&mut app);
    select(&mut app, "tree");
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(key(KeyCode::Enter)); // confirm the dialog
    assert_eq!(
        app.jobs.running.len(),
        1,
        "copy is a job, not a blocking call"
    );
    // The row is busy while it runs: a second F5 on it is refused.
    // The job stays in `running` until a tick lands it, so this is deterministic.
    app.handle_key(key(KeyCode::F(5)));
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.text.starts_with("busy:")),
        "busy row must refuse"
    );
    assert_eq!(app.jobs.running.len(), 1, "no second job on a busy row");
    wait_jobs(&mut app);
    assert_eq!(
        fs::read(dir.path().join("sub/tree/big")).unwrap().len(),
        3 << 20
    );
    let v = app.jobs.verdict.as_ref().expect("verdict");
    assert!(!v.error && v.text.contains("3.0 MB"), "{}", v.text);
}

#[test]
fn ctrl_c_cancels_a_running_copy_job() {
    let (dir, mut app) = setup();
    fs::create_dir(dir.path().join("tree")).unwrap();
    fs::write(dir.path().join("tree/f"), vec![1u8; 1 << 20]).unwrap();
    app.refresh_all();
    into_sub_on_the_right(&mut app);
    select(&mut app, "tree");
    app.handle_key(key(KeyCode::F(5)));
    app.handle_key(key(KeyCode::Enter)); // confirm the dialog
    app.handle_key(KeyEvent {
        modifiers: KeyModifiers::CONTROL,
        ..key(KeyCode::Char('c'))
    });
    assert!(
        app.jobs.running[0].cancel_requested(),
        "Ctrl+C reaches the job"
    );
    wait_jobs(&mut app);
    // Whether it stopped before or during the copy, nothing partial may remain.
    assert!(
        !dir.path().join("sub/tree").exists(),
        "partial copy left behind"
    );
    assert!(dir.path().join("tree/f").exists(), "source untouched");
}

#[test]
fn arming_follows_the_item_when_rows_shift() {
    let (dir, mut app) = setup();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(8)));
    // Something else appears above a.txt between the two presses (another shell, a job).
    fs::write(dir.path().join("0-new.txt"), "").unwrap();
    app.panels[0].refresh().unwrap();
    app.handle_key(key(KeyCode::F(8)));
    assert!(
        !dir.path().join("a.txt").exists(),
        "the armed item is deleted"
    );
    assert!(
        dir.path().join("0-new.txt").exists(),
        "not the one that moved into its row"
    );
}

#[test]
fn an_armed_item_that_vanishes_is_not_replaced_by_its_neighbour() {
    let (dir, mut app) = setup();
    fs::write(dir.path().join("b.txt"), "").unwrap();
    app.refresh_all();
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(8)));
    // Deleted elsewhere between the presses; the cursor falls onto a neighbour.
    fs::remove_file(dir.path().join("a.txt")).unwrap();
    app.panels[0].refresh().unwrap();
    app.handle_key(key(KeyCode::F(8)));
    assert!(
        dir.path().join("b.txt").exists(),
        "the neighbour was never armed"
    );
    assert!(
        app.armed.is_some(),
        "the second press arms the new row instead"
    );
}

fn run_line(app: &mut App, line: &str) {
    type_str(app, line);
    app.handle_key(key(KeyCode::Enter));
    app.pending_terminal = None; // as if it ran
}

#[test]
fn ctrl_e_and_ctrl_x_walk_the_command_history() {
    let (_dir, mut app) = setup();
    run_line(&mut app, "echo one");
    run_line(&mut app, " echo secret");
    run_line(&mut app, "echo two");
    type_str(&mut app, "draft");
    app.handle_key(ctrl('e'));
    assert_eq!(app.cmdline, "echo two");
    app.handle_key(ctrl('e'));
    assert_eq!(
        app.cmdline, "echo one",
        "the leading-space command was not kept"
    );
    app.handle_key(ctrl('x'));
    app.handle_key(ctrl('x'));
    assert_eq!(app.cmdline, "draft", "what was typed comes back");
}

#[test]
fn alt_f8_picks_a_command_into_the_line_without_running_it() {
    let (_dir, mut app) = setup();
    run_line(&mut app, "make test");
    run_line(&mut app, "ls -la");
    app.handle_key(KeyEvent {
        modifiers: KeyModifiers::ALT,
        ..key(KeyCode::F(8))
    });
    assert!(matches!(
        app.popup,
        Some(Popup::History { selected: 1, .. })
    ));
    app.handle_key(key(KeyCode::Up));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.cmdline, "make test");
    assert!(app.popup.is_none());
    assert!(app.pending_terminal.is_none(), "picked, not run");
    assert!(app.armed.is_none(), "Alt+F8 is not F8 Delete");
}

#[test]
fn ctrl_o_hands_the_terminal_to_a_shell_in_the_panels_folder() {
    let (dir, mut app) = setup();
    app.handle_key(ctrl('o'));
    let run = app.pending_terminal.take().expect("a shell");
    assert!(run.own_shell && !run.pause);
    assert_eq!(run.cwd, dir.path());
    assert!(app.popup.is_none(), "Ctrl+O no longer opens settings");
    app.handle_key(ctrl('s'));
    assert!(matches!(app.popup, Some(Popup::Settings(_))));
}

#[test]
fn panels_do_not_jump_when_news_comes_and_goes() {
    use ratatui::{Terminal, backend::TestBackend};
    let (_dir, mut app) = setup();
    let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
    t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let quiet = app.hit.lists[0];
    let text: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("░▒▓"), "the ticker fills the quiet bar");
    app.jobs.verdict = Some(crate::jobs::Verdict {
        text: "Copied x".into(),
        error: false,
        at: Instant::now(),
    });
    t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    assert_eq!(app.hit.lists[0], quiet, "the panel moved when news arrived");
    let text: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        text.contains("Copied x") && !text.contains("░▒▓"),
        "news replaces it"
    );
}

#[test]
fn the_cursor_steps_over_section_headers() {
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Performance).unwrap();
    let key_at = |app: &App| {
        app.panels[0].provider.items()[app.panels[0].cursor]
            .key
            .clone()
    };
    assert_eq!(key_at(&app), "cpu", "opens on CPU, not on its header");
    app.handle_key(key(KeyCode::Up));
    assert_eq!(key_at(&app), "cpu", "nothing selectable above CPU");
    app.handle_key(key(KeyCode::Down)); // load
    app.handle_key(key(KeyCode::Down)); // over the Cores header
    assert!(key_at(&app).starts_with("cores:0-"), "{}", key_at(&app));
}

#[test]
fn holding_backspace_stops_at_an_empty_line() {
    let (dir, mut app) = setup();
    select(&mut app, "sub");
    app.handle_key(key(KeyCode::Enter));
    let sub = app.panels[0].provider.current_dir().unwrap().to_path_buf();
    type_str(&mut app, "ls");
    for _ in 0..6 {
        app.handle_key(key(KeyCode::Backspace)); // a held key: 2 deletes, 4 repeats
    }
    assert!(app.cmdline.is_empty());
    assert_eq!(
        app.panels[0].provider.current_dir(),
        Some(sub.as_path()),
        "stayed put"
    );
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.text.contains("Backspace again"))
    );

    // Released and pressed again after a pause: up a folder, as before.
    app.backspace_guard = Some(Instant::now() - BACKSPACE_HOLD);
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.panels[0].provider.current_dir(), Some(dir.path()));

    // Any other key in between ends the guard at once.
    select(&mut app, "sub");
    app.handle_key(key(KeyCode::Enter));
    type_str(&mut app, "x");
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.panels[0].provider.current_dir(), Some(dir.path()));
}

#[test]
fn ctrl_c_never_quits() {
    let (_dir, mut app) = setup();
    type_str(&mut app, "ls");
    app.handle_key(KeyEvent {
        modifiers: KeyModifiers::CONTROL,
        ..key(KeyCode::Char('c'))
    });
    assert!(!app.quit);
    assert!(app.cmdline.is_empty());
}

#[test]
fn ctrl_t_switches_skin() {
    let (_dir, mut app) = setup();
    assert_eq!(app.theme.name, "Rusty");
    app.handle_key(ctrl('t'));
    assert_eq!(app.theme.name, "Classic");
    app.handle_key(ctrl('t'));
    assert_eq!(app.theme.name, "Light");
    assert!(app.theme.light_bg);
    app.handle_key(ctrl('t'));
    assert_eq!(app.theme.name, "Black");
    assert!(!app.theme.light_bg && app.theme.popup_dark);
    app.handle_key(ctrl('t'));
    assert_eq!(app.theme.name, "Rusty");
    assert!(app.cmdline.is_empty(), "ctrl+t is not typed");
}

#[test]
fn light_theme_and_rich_vs_flat_ui_style_render_gradients_zebra_and_shadows() {
    use ratatui::style::Color;
    use ratatui::{Terminal, backend::TestBackend};

    let (dir, mut app) = setup();
    fs::write(dir.path().join("alpha.txt"), "a").unwrap();
    fs::write(dir.path().join("beta.txt"), "b").unwrap();
    fs::write(dir.path().join("gamma.txt"), "c").unwrap();
    app.refresh_all();

    // Switch to Light theme (Paper) in default Rich mode.
    app.config.skin = "paper".into();
    app.apply_config();
    assert_eq!(app.theme.name, "Light");
    assert!(app.theme.light_bg && app.theme.rich);
    assert!(app.theme.zebra_bg.is_some());

    let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let buf_rich = term.backend().buffer().clone();
    // Top menu bar left and middle-left background cells differ due to subtle RGB gradient.
    assert_ne!(
        buf_rich[(1, 0)].bg,
        buf_rich[(45, 0)].bg,
        "Rich mode should render a subtle horizontal gradient across the top menu bar"
    );

    // Open Settings modal in Rich mode: corner background cell (0, 2) gets dimmed by backdrop scrim.
    let before_scrim = buf_rich[(0, 2)].bg;
    app.open_settings();
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let buf_modal_rich = term.backend().buffer().clone();
    assert_ne!(
        buf_modal_rich[(0, 2)].bg,
        before_scrim,
        "Rich mode should softly dim the backdrop behind open modals"
    );

    // Switch UI style to Flat: backdrop stays un-dimmed and menu bar is uniform solid color.
    app.config.ui_style = crate::config::UiStyle::Flat;
    app.apply_config();
    assert!(!app.theme.rich);
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let buf_modal_flat = term.backend().buffer().clone();
    assert_eq!(
        buf_modal_flat[(1, 0)].bg,
        buf_modal_flat[(45, 0)].bg,
        "Flat mode should keep menu bar solid"
    );
    assert_eq!(
        buf_modal_flat[(0, 2)].bg,
        app.theme.ground.bg.unwrap_or(Color::Reset),
        "Flat mode should not dim the backdrop"
    );

    // Black (OLED / Noir) theme renders cleanly in Rich mode and top bar shows both panels in Detail/Full.
    app.popup = None;
    app.config.skin = "noir".into();
    app.config.ui_style = crate::config::UiStyle::Rich;
    app.apply_config();
    assert_eq!(app.theme.name, "Black");
    assert!(app.theme.rich && app.theme.popup_dark);
    app.switch_source(1, Source::Performance).unwrap();
    app.active = 1;
    app.layout = Layout::Detail;
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let top_row: String = (0..110)
        .map(|x| term.backend().buffer()[(x, 0)].symbol())
        .collect();
    assert!(
        top_row.contains("Left: Files")
            && top_row.contains("▸ Right: Performance")
            && top_row.contains("[Detail]"),
        "expected both panels and active marker in Detail layout top bar: {top_row}"
    );
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent {
        modifiers: KeyModifiers::CONTROL,
        ..key(KeyCode::Char(c))
    }
}

fn draw(app: &mut App) -> String {
    use ratatui::{Terminal, backend::TestBackend};
    let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
    t.draw(|f| crate::ui::draw(f, app)).unwrap();
    t.backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect()
}

fn with_config(text: Option<&str>) -> (tempfile::TempDir, PathBuf, App) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "hello").unwrap();
    fs::write(dir.path().join(".hidden"), "").unwrap();
    let cfg = dir.path().join(".cfg/config.toml");
    if let Some(t) = text {
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        fs::write(&cfg, t).unwrap();
    }
    let app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
    (dir, cfg, app)
}

#[test]
fn settings_change_applies_now_and_is_saved() {
    let (_dir, cfg, mut app) = with_config(None);
    assert_eq!(app.theme.name, "Rusty");
    app.handle_key(ctrl('s'));
    assert!(matches!(app.popup, Some(Popup::Settings(_))));
    let rendered = draw(&mut app);
    assert!(rendered.contains("Hidden files"));
    assert!(rendered.contains("name (A-Z)"), "no arrow clipping in File sort");
    app.handle_key(key(KeyCode::Down)); // Skin
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.theme.name, "Classic", "applies at once");
    let saved = fs::read_to_string(&cfg).unwrap();
    assert!(saved.contains("skin = \"classic\""), "{saved}");
    // A fresh start reads it back.
    let again = App::new(PathBuf::from("/"), cfg).unwrap();
    assert_eq!(again.theme.name, "Classic");

    // Existing config.toml files with `skin = "ubuntu"` load cleanly as "Rusty".
    let (_dir2, _cfg2, legacy) = with_config(Some("skin = \"ubuntu\"\n"));
    assert_eq!(legacy.theme.name, "Rusty");
}

#[test]
fn hidden_files_setting_filters_the_listing() {
    let (_dir, _cfg, mut app) = with_config(None);
    let names = |app: &App| -> Vec<String> {
        app.panels[0]
            .provider
            .items()
            .iter()
            .map(|i| i.name.clone())
            .collect()
    };
    assert!(names(&app).contains(&".hidden".to_string()));
    app.handle_key(ctrl('s'));
    let hidden_idx = crate::settings::Setting::ALL
        .iter()
        .position(|s| *s == crate::settings::Setting::Hidden)
        .unwrap();
    for _ in 0..hidden_idx {
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Enter)); // Hidden files: shown -> hidden
    assert!(!names(&app).contains(&".hidden".to_string()));
    assert!(
        names(&app).contains(&"..".to_string()),
        "the way up is not hidden"
    );
}

#[test]
fn editor_is_typed_and_empty_means_auto() {
    let (_dir, cfg, mut app) = with_config(None);
    app.handle_key(ctrl('s'));
    app.handle_key(key(KeyCode::Enter)); // Editor: start typing
    type_str(&mut app, "micro");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.resolved_editor(), ("micro".into(), "settings"));
    assert!(
        fs::read_to_string(&cfg)
            .unwrap()
            .contains("editor = \"micro\"")
    );
    assert!(
        app.cmdline.is_empty(),
        "typing went to the popup, not the command line"
    );
}

#[test]
fn a_broken_config_warns_and_is_left_alone() {
    let broken = "skin = \"classic\nmouse = tru";
    let (_dir, cfg, mut app) = with_config(Some(broken));
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.error && m.text.contains("not valid"))
    );
    app.handle_key(ctrl('t')); // tries to save a skin change
    assert_eq!(
        fs::read_to_string(&cfg).unwrap(),
        broken,
        "never overwritten"
    );
}

#[test]
fn mouse_clicks_open_settings_select_rows_and_press_keys() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let (dir, _cfg, mut app) = with_config(None);
    let click = |app: &mut App, column, row| {
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    draw(&mut app);
    let b = app.hit.settings_button;
    click(&mut app, b.x + 1, b.y);
    assert!(matches!(app.popup, Some(Popup::Settings(_))));
    click(&mut app, b.x + 1, b.y);
    assert!(app.popup.is_none(), "the button toggles");

    // Click the row of a.txt in the right panel: it becomes active and selected.
    draw(&mut app);
    let list = app.hit.lists[1].unwrap();
    let idx = app.panels[1].index_of("a.txt").unwrap() as u16;
    click(&mut app, list.x + 2, list.y + 1 + idx);
    assert_eq!(app.active, 1);
    assert_eq!(app.panels[1].cursor, idx as usize);

    // Click F8 twice: arms, then deletes. Same grammar as the key.
    let kb = app.hit.keybar;
    let f8 = kb.x + 7 * app.hit.key_cell + 1;
    click(&mut app, f8, kb.y);
    assert!(dir.path().join("a.txt").exists(), "first click only arms");
    click(&mut app, f8, kb.y);
    assert!(!dir.path().join("a.txt").exists());
}

fn mouse(app: &mut App, button: MouseButton, column: u16, row: u16) {
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(button),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
}

/// Screen position of a row in panel `side` (after a draw).
fn row_at(app: &App, side: usize, name: &str) -> (u16, u16) {
    let list = app.hit.lists[side].unwrap();
    let p = &app.panels[side];
    let idx = p.index_of(name).unwrap() - p.state.offset();
    (list.x + 2, list.y + 1 + idx as u16)
}

#[test]
fn double_click_enters_a_folder_and_goes_back_up_on_dotdot() {
    let (dir, mut app) = setup();
    draw(&mut app);
    let (x, y) = row_at(&app, 0, "sub");
    mouse(&mut app, MouseButton::Left, x, y);
    assert_eq!(
        app.panels[0].provider.current_dir(),
        Some(dir.path()),
        "one click selects"
    );
    mouse(&mut app, MouseButton::Left, x, y);
    let here = app.panels[0].provider.current_dir().unwrap().to_path_buf();
    assert!(
        here.ends_with("sub"),
        "double click opens it: {}",
        here.display()
    );
    draw(&mut app);
    let (x, y) = row_at(&app, 0, "..");
    mouse(&mut app, MouseButton::Left, x, y);
    mouse(&mut app, MouseButton::Left, x, y);
    assert_eq!(
        app.panels[0].provider.current_dir(),
        Some(dir.path()),
        "up again"
    );
}

#[test]
fn slow_or_different_clicks_only_select() {
    let (dir, mut app) = setup();
    draw(&mut app);
    let (x, y) = row_at(&app, 0, "sub");
    mouse(&mut app, MouseButton::Left, x, y);
    app.last_click = app
        .last_click
        .map(|(_, s, i)| (Instant::now() - DOUBLE_CLICK, s, i));
    mouse(&mut app, MouseButton::Left, x, y);
    assert_eq!(
        app.panels[0].provider.current_dir(),
        Some(dir.path()),
        "too slow"
    );
    let (xa, ya) = row_at(&app, 0, "a.txt");
    mouse(&mut app, MouseButton::Left, xa, ya);
    mouse(&mut app, MouseButton::Left, x, y);
    assert_eq!(
        app.panels[0].provider.current_dir(),
        Some(dir.path()),
        "two rows"
    );
}

#[test]
fn right_click_does_what_esc_does() {
    let (_dir, mut app) = setup();
    draw(&mut app);
    app.handle_key(key(KeyCode::F(1)));
    mouse(&mut app, MouseButton::Right, 5, 5);
    assert!(app.popup.is_none(), "closes a popup");
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::Insert));
    mouse(&mut app, MouseButton::Right, 5, 5);
    assert!(app.panels[0].marks.is_empty(), "clears marks");
    let before = app.panels[0].cursor;
    mouse(&mut app, MouseButton::Right, 5, 5);
    assert_eq!(app.panels[0].cursor, before, "never moves the cursor");
}

#[test]
fn settings_rows_select_on_click_and_change_on_double_click() {
    let (_dir, _cfg, mut app) = with_config(None);
    app.handle_key(ctrl('s'));
    draw(&mut app);
    let rows = app.hit.settings_rows.expect("rows on screen");
    let skin = crate::settings::Setting::ALL
        .iter()
        .position(|s| *s == crate::settings::Setting::Skin)
        .unwrap() as u16;
    let before = app.theme.name;
    mouse(&mut app, MouseButton::Left, rows.x + 3, rows.y + skin);
    assert!(matches!(&app.popup, Some(Popup::Settings(st)) if st.selected == skin as usize));
    assert_eq!(app.theme.name, before, "one click only selects");
    mouse(&mut app, MouseButton::Left, rows.x + 3, rows.y + skin);
    assert_ne!(app.theme.name, before, "a double click changes it");
    assert!(
        matches!(app.popup, Some(Popup::Settings(_))),
        "and the popup stays open"
    );
}

#[test]
fn the_source_list_takes_clicks_and_double_clicks() {
    let (_dir, mut app) = setup();
    app.handle_key(key(KeyCode::F(2)));
    draw(&mut app);
    let (rows, first) = app.hit.popup_list.expect("list rows on screen");
    let want = Source::ALL
        .iter()
        .position(|s| *s == Source::Processes)
        .unwrap();
    let y = rows.y + (want - first) as u16;
    mouse(&mut app, MouseButton::Left, rows.x + 2, y);
    assert!(matches!(app.popup, Some(Popup::Source { selected }) if selected == want));
    assert_eq!(
        app.panels[0].provider.source(),
        Source::Files,
        "one click only picks"
    );
    mouse(&mut app, MouseButton::Left, rows.x + 2, y);
    assert_eq!(app.panels[0].provider.source(), Source::Processes);
    assert!(app.popup.is_none());
}

#[test]
fn a_history_entry_double_clicked_lands_in_the_command_line() {
    let (_dir, mut app) = setup();
    run_line(&mut app, "make test");
    run_line(&mut app, "ls -la");
    app.handle_key(KeyEvent {
        modifiers: KeyModifiers::ALT,
        ..key(KeyCode::F(8))
    });
    draw(&mut app);
    let (rows, first) = app.hit.popup_list.unwrap();
    let y = rows.y - first as u16; // "make test" is entry 0
    mouse(&mut app, MouseButton::Left, rows.x + 2, y);
    mouse(&mut app, MouseButton::Left, rows.x + 2, y);
    assert_eq!(app.cmdline, "make test");
    assert!(app.pending_terminal.is_none(), "picked, not run");
}

#[test]
fn the_close_button_quits_when_nothing_runs() {
    let (_dir, mut app) = setup();
    draw(&mut app);
    let c = app.hit.close;
    assert!(c.width > 0, "× is on screen");
    mouse(&mut app, MouseButton::Left, c.x + 1, c.y);
    assert!(app.quit);
}

#[test]
fn quitting_with_a_job_running_asks_once_first() {
    let (_dir, mut app) = setup();
    app.jobs.spawn(
        0,
        crate::jobs::JobSpec::new("wait", None, |ctx| {
            loop {
                ctx.check()?;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }),
    );
    app.handle_key(ctrl('q'));
    assert!(!app.quit && app.quit_armed, "first ask only warns");
    app.handle_key(key(KeyCode::Down));
    assert!(!app.quit_armed, "any other key stays");
    app.handle_key(ctrl('q'));
    draw(&mut app);
    let c = app.hit.close;
    mouse(&mut app, MouseButton::Left, c.x + 1, c.y);
    assert!(app.quit, "Ctrl+Q then × confirms");
    app.jobs.cancel_all();
    wait_jobs(&mut app);
}

#[test]
fn the_network_view_lists_recent_shares_and_forgets_them() {
    let (dir, mut app) = setup();
    let f = dir.path().join("state/shares");
    crate::net::remember(&f, r"\\nas-that-is-not-there\media");
    app.shares_file = Some(f.clone());
    app.switch_source(0, Source::Network).unwrap();
    let p = &app.panels[0];
    let i = p
        .provider
        .items()
        .iter()
        .position(|it| it.name == r"\\nas-that-is-not-there\media")
        .expect("listed as recent");
    assert_eq!(p.provider.items()[i].cols[0], "not mounted");
    app.panels[0].cursor = i;
    // Enter goes the same way as `cd \\server\share`: a mount, or what to install.
    app.handle_key(key(KeyCode::Enter));
    let went = app
        .pending_terminal
        .take()
        .is_some_and(|r| r.cmd.contains("mount") || r.cmd.starts_with("open 'smb://"))
        || app
            .message
            .as_ref()
            .is_some_and(|m| m.text.contains("cifs-utils"));
    assert!(went, "Enter on a recent share mounts it");
    app.after_open = None;
    app.switch_source(0, Source::Files).unwrap();
    app.switch_source(0, Source::Network).unwrap();
    app.panels[0].cursor = i;
    app.handle_key(key(KeyCode::F(8)));
    assert!(crate::net::recent(&f).is_empty(), "F8 forgot it");
}

#[test]
fn help_ends_with_the_version_and_who_made_it_and_scrolls_when_short() {
    use ratatui::{Terminal, backend::TestBackend};
    let (_dir, mut app) = setup();
    app.handle_key(key(KeyCode::F(1)));
    // 20 rows: shorter than Help. The about line is in the border, so it still shows.
    let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
    let mut shot = |app: &mut App| {
        t.draw(|f| crate::ui::draw(f, app)).unwrap();
        t.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
    };
    let text = shot(&mut app);
    let about = format!(
        "rusty-commander {} · Petr Draxler · github.com/DrakTheDude/rusty-commander",
        env!("CARGO_PKG_VERSION")
    );
    assert!(text.contains(&about), "about line on screen");
    assert!(app.hit.help_max > 0, "taller than the screen: it scrolls");
    assert!(
        !text.contains("right click is Esc"),
        "the last help line is below"
    );
    for _ in 0..40 {
        app.handle_key(key(KeyCode::Down));
    }
    let text = shot(&mut app);
    assert!(text.contains("right click is Esc"), "scrolled to the end");
    app.handle_key(key(KeyCode::Up));
    assert!(
        matches!(app.popup, Some(Popup::Help { scroll }) if scroll == app.hit.help_max - 1),
        "stops at the end: one Up moves at once"
    );
    // A tall terminal: it fits, and the about line is there too.
    let text = draw(&mut app);
    assert!(text.contains(&about));
}

#[test]
fn agent_panel_opens_via_f2_and_renders_in_both_skins() {
    let (_dir, mut app) = setup();
    // Verify F2 Source list is strictly alphabetical.
    let labels: Vec<&str> = Source::ALL.iter().map(|s| s.label()).collect();
    let mut sorted = labels.clone();
    sorted.sort();
    assert_eq!(labels, sorted, "F2 Source list should be alphabetical");

    // Open F2 Source popup and navigate from current (Files) to Agent.
    app.handle_key(key(KeyCode::F(2)));
    let cur = Source::ALL
        .iter()
        .position(|s| *s == Source::Files)
        .unwrap();
    let at = Source::ALL
        .iter()
        .position(|s| *s == Source::Agent)
        .expect("Agent is in Source::ALL");
    if at < cur {
        for _ in 0..(cur - at) {
            app.handle_key(key(KeyCode::Up));
        }
    } else {
        for _ in 0..(at - cur) {
            app.handle_key(key(KeyCode::Down));
        }
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.panels[0].provider.source(), Source::Agent);

    // Renders cleanly in Rusty skin with the top-bar Status button and `agent>` prompt.
    let rusty = draw(&mut app);
    assert!(rusty.contains("Agent ·"), "title missing: {rusty}");
    assert!(rusty.contains("Status"), "top-bar Status button missing: {rusty}");
    assert!(rusty.contains("agent>"), "agent prompt missing: {rusty}");

    // Renders cleanly in Classic Norton Commander skin too.
    app.theme = Theme::classic();
    let classic = draw(&mut app);
    assert!(classic.contains("Rusty · local LLM workspace assistant"));

    // F3 Info opens Agent session details without saying "nothing selected".
    app.handle_key(key(KeyCode::F(3)));
    assert!(
        matches!(&app.popup, Some(Popup::Info { title, rows }) if title == "Agent" && !rows.is_empty())
    );
}

#[test]
fn agent_streams_reply_from_mock_server_and_clears_with_f4() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Disk looks \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"healthy.\"}}],\"timings\":{\"predicted_n\":5,\"predicted_per_second\":180.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        }
    });

    let (_dir, mut app) = setup();
    app.config.llm_url = format!("http://{addr}/v1");
    app.config.llm_model = "mock-35b".into();
    app.switch_source(0, Source::Agent).unwrap();

    // Leading '+' and '*' must be typed into the chat prompt, not intercepted as marks.
    for ch in "+check *disk".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(app.cmdline, "+check *disk");
    assert!(app.prompt.is_none());

    app.handle_key(key(KeyCode::Enter));
    assert!(app.cmdline.is_empty());

    for _ in 0..100 {
        app.tick();
        if !app.any_streaming() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.any_streaming(), "stream should complete");

    let screen = draw(&mut app);
    assert!(screen.contains("+check *disk"), "user turn rendered");
    assert!(
        screen.contains("Disk looks healthy."),
        "assistant reply rendered"
    );
    assert!(screen.contains("180 tok/s"), "speed metadata rendered");

    // F4 New clears the conversation.
    app.handle_key(key(KeyCode::F(4)));
    let cleared = draw(&mut app);
    assert!(cleared.contains("Rusty · local LLM workspace assistant"));
    assert!(!cleared.contains("Disk looks healthy."));
}

#[test]
fn agent_ctrl_c_cancels_active_stream_without_quitting() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let _ = sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"Working\"}}]}\n\n",
            );
            let _ = sock.flush();
            std::thread::sleep(Duration::from_secs(5));
        }
    });

    let (_dir, mut app) = setup();
    app.config.llm_url = format!("http://{addr}/v1");
    app.switch_source(0, Source::Agent).unwrap();
    for ch in "hello".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert!(app.any_streaming());

    // Ctrl+C stops the reply without quitting rusty-commander.
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(!app.quit);
    assert!(!app.any_streaming());
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.text.contains("Stopped"))
    );
}

#[test]
fn agent_f5_picks_model_and_saves_to_settings() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let body = r#"{"data":[{"id":"gemma-4-26b"},{"id":"qwen4-35b-a3b"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
    app.config.llm_url = format!("http://{addr}/v1");
    app.switch_source(0, Source::Agent).unwrap();

    app.handle_key(key(KeyCode::F(5)));
    assert!(matches!(
        &app.popup,
        Some(Popup::Models { models, .. }) if models == &vec!["gemma-4-26b", "qwen4-35b-a3b"]
    ));
    let pop = draw(&mut app);
    assert!(pop.contains("qwen4-35b-a3b"));

    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.popup.is_none());
    assert_eq!(app.config.llm_model, "qwen4-35b-a3b");
    assert!(app.panels[0].provider.title().contains("qwen4-35b-a3b"));
    let saved = fs::read_to_string(&cfg).unwrap();
    assert!(saved.contains("llm_model = \"qwen4-35b-a3b\""), "{saved}");
}

#[test]
fn llm_settings_cycle_presets_and_save_custom_url() {
    use crate::settings::Setting;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
    app.open_settings();
    let idx = Setting::ALL
        .iter()
        .position(|s| *s == Setting::LlmUrl)
        .unwrap();
    for _ in 0..idx {
        app.handle_key(key(KeyCode::Down));
    }
    // Right cycles from llama-swap (:9292) to Ollama (:11434).
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.config.llm_url, "http://127.0.0.1:11434/v1");

    // Enter edits custom endpoint directly.
    app.handle_key(key(KeyCode::Enter));
    let len = app.config.llm_url.len();
    for _ in 0..len {
        app.handle_key(key(KeyCode::Backspace));
    }
    for ch in "http://127.0.0.1:8080/v1".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.llm_url, "http://127.0.0.1:8080/v1");
    let saved = fs::read_to_string(&cfg).unwrap();
    assert!(
        saved.contains("llm_url = \"http://127.0.0.1:8080/v1\""),
        "{saved}"
    );
}

fn read_http_request(sock: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    sock.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut content_len: Option<usize> = None;
    let mut header_end: Option<usize> = None;
    loop {
        match sock.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    for line in head.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().ok();
                        }
                    }
                }
                if let (Some(he), Some(cl)) = (header_end, content_len)
                    && buf.len() >= he + cl
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn sse_response(sse_body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
        sse_body.len(),
        sse_body
    )
}

#[test]
fn agent_readonly_tool_loop_reads_file_from_sibling_panel() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        // Turn 1: request read_file("ROADMAP.md")
        if let Ok((mut s1, _)) = listener.accept() {
            let _ = read_http_request(&mut s1);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_r1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"ROADMAP.md\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s1.write_all(sse_response(body).as_bytes());
            let _ = s1.flush();
        }
        // Turn 2: verify tool result carried real file content and answer
        if let Ok((mut s2, _)) = listener.accept() {
            let req2 = read_http_request(&mut s2);
            assert!(
                req2.contains("Secret project alpha"),
                "tool result missing: {req2}"
            );
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ROADMAP says Secret project alpha.\"}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s2.write_all(sse_response(body).as_bytes());
            let _ = s2.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ROADMAP.md"), "Secret project alpha\n").unwrap();
    let audit_path = dir.path().join("agent.jsonl");
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    app.config.llm_url = format!("http://{addr}/v1");
    app.active = 1;
    app.switch_source(1, Source::Agent).unwrap();
    app.panels[1]
        .provider
        .set_audit_log(crate::audit::AuditLog::open(Some(audit_path.clone())));

    type_str(&mut app, "read ROADMAP.md");
    app.handle_key(key(KeyCode::Enter));
    for _ in 0..150 {
        app.tick();
        assert!(
            app.popup.is_none(),
            "read-only tool must not open approval gate"
        );
        if !app.any_streaming() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.any_streaming());
    let screen = draw(&mut app);
    assert!(screen.contains("read_file"), "tool line shown: {screen}");
    assert!(screen.contains("ROADMAP says Secret project alpha."));
    let log = fs::read_to_string(&audit_path).unwrap();
    assert!(log.contains("\"event\":\"tool.proposed\""));
    assert!(log.contains("\"event\":\"tool.executed\""));
}

#[test]
fn agent_gated_write_requires_a_not_enter_writes_file_refreshes_left_panel_and_audits() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut s1, _)) = listener.accept() {
            let _ = read_http_request(&mut s1);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_w1\",\"type\":\"function\",\"function\":{\"name\":\"write_text_file\",\"arguments\":\"{\\\"path\\\":\\\"hello.txt\\\",\\\"content\\\":\\\"hi from gate\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s1.write_all(sse_response(body).as_bytes());
            let _ = s1.flush();
        }
        if let Ok((mut s2, _)) = listener.accept() {
            let req2 = read_http_request(&mut s2);
            assert!(
                req2.contains("verified") && req2.contains("true"),
                "expected verified write: {req2}"
            );
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Created hello.txt.\"}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s2.write_all(sse_response(body).as_bytes());
            let _ = s2.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("agent.jsonl");
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    app.config.llm_url = format!("http://{addr}/v1");
    app.active = 1;
    app.switch_source(1, Source::Agent).unwrap();
    app.panels[1]
        .provider
        .set_audit_log(crate::audit::AuditLog::open(Some(audit_path.clone())));

    type_str(&mut app, "create hello.txt");
    app.handle_key(key(KeyCode::Enter));
    for _ in 0..100 {
        app.tick();
        if app.panels[1].provider.pending_approval().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Pauses inline in chat before opening the modal so operator can read explanation + preview.
    assert!(
        app.popup.is_none(),
        "gate must pause inline before opening modal"
    );
    assert!(app.panels[1].provider.pending_approval().is_some());
    assert!(
        !dir.path().join("hello.txt").exists(),
        "file must not exist before approval"
    );
    let paused = draw(&mut app);
    assert!(paused.contains("paused before approval gate"), "{paused}");
    assert!(
        paused.contains("hi from gate"),
        "proposed file preview must show in chat: {paused}"
    );

    // Press Enter on empty command line to open the approval modal.
    app.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(app.popup, Some(Popup::Approve { .. })),
        "Enter must open approval modal"
    );

    // Render modal and confirm Enter inside modal STILL does NOT approve (anti-reflex).
    let modal = draw(&mut app);
    assert!(modal.contains("Approve gated action"), "{modal}");
    assert!(
        modal.contains("hi from gate"),
        "modal must preview file contents: {modal}"
    );
    app.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(app.popup, Some(Popup::Approve { .. })),
        "Enter must not approve"
    );
    assert!(!dir.path().join("hello.txt").exists());

    // Press 'a' to approve: file is written, verified, and left Files panel refreshes!
    app.handle_key(key(KeyCode::Char('a')));
    assert!(app.popup.is_none());
    assert_eq!(
        fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "hi from gate"
    );
    assert!(
        app.panels[0]
            .provider
            .items()
            .iter()
            .any(|i| i.name == "hello.txt"),
        "sibling Files panel must refresh after approved write"
    );

    for _ in 0..100 {
        app.tick();
        if !app.any_streaming() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let screen = draw(&mut app);
    assert!(screen.contains("Created hello.txt."));
    assert!(
        screen.contains("hi from gate"),
        "created file contents must stay visible in chat: {screen}"
    );
    let log = fs::read_to_string(&audit_path).unwrap();
    assert!(log.contains("\"event\":\"tool.gate_opened\""));
    assert!(log.contains("\"event\":\"tool.gate_approved\""));
    assert!(log.contains("\"event\":\"tool.verified\""));
}

#[test]
fn agent_gated_deny_and_protected_target_never_execute() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut s1, _)) = listener.accept() {
            let _ = read_http_request(&mut s1);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_p1\",\"type\":\"function\",\"function\":{\"name\":\"restart_service\",\"arguments\":\"{\\\"unit\\\":\\\"sshd.service\\\"}\"}},{\"index\":1,\"id\":\"call_w2\",\"type\":\"function\",\"function\":{\"name\":\"write_text_file\",\"arguments\":\"{\\\"path\\\":\\\"blocked.txt\\\",\\\"content\\\":\\\"nope\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s1.write_all(sse_response(body).as_bytes());
            let _ = s1.flush();
        }
        if let Ok((mut s2, _)) = listener.accept() {
            let req2 = read_http_request(&mut s2);
            assert!(
                req2.contains("PROTECTED_TARGET"),
                "expected policy denial: {req2}"
            );
            assert!(req2.contains("USER_DENIED"), "expected user denial: {req2}");
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Both actions were denied.\"}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s2.write_all(sse_response(body).as_bytes());
            let _ = s2.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("agent.jsonl");
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    app.config.llm_url = format!("http://{addr}/v1");
    app.active = 1;
    app.switch_source(1, Source::Agent).unwrap();
    app.panels[1]
        .provider
        .set_audit_log(crate::audit::AuditLog::open(Some(audit_path.clone())));

    type_str(&mut app, "restart sshd and write blocked.txt");
    app.handle_key(key(KeyCode::Enter));
    for _ in 0..100 {
        app.tick();
        if app.panels[1].provider.pending_approval().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // sshd was auto-denied by policy; blocked.txt pauses inline before gate opens.
    assert!(app.popup.is_none());
    assert_eq!(
        app.panels[1]
            .provider
            .pending_approval()
            .map(|a| a.tool_name.as_str()),
        Some("write_text_file")
    );
    // Open gate via F6, then deny with 'd'.
    app.handle_key(key(KeyCode::F(6)));
    assert!(matches!(
        &app.popup,
        Some(Popup::Approve { approval, .. }) if approval.tool_name == "write_text_file"
    ));
    app.handle_key(key(KeyCode::Char('d')));
    assert!(app.popup.is_none());
    assert!(!dir.path().join("blocked.txt").exists());

    for _ in 0..100 {
        app.tick();
        if !app.any_streaming() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let screen = draw(&mut app);
    assert!(screen.contains("Both actions were denied."));
    let log = fs::read_to_string(&audit_path).unwrap();
    assert!(log.contains("\"event\":\"tool.denied_policy\""));
    assert!(log.contains("\"event\":\"tool.gate_denied\""));
}

#[test]
fn settings_llm_model_rotates_live_models_with_arrows() {
    use crate::settings::Setting;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
    app.probe.set_llm_models(vec![
        "gemma-4-26b-a4b-nothink".into(),
        "qwen3.6-35b-a3b-nothink".into(),
        "qwen4-35b-a3b-nothink".into(),
    ]);
    app.open_settings();
    let idx = Setting::ALL
        .iter()
        .position(|s| *s == Setting::LlmModel)
        .unwrap();
    for _ in 0..idx {
        app.handle_key(key(KeyCode::Down));
    }
    assert!(app.setting_value(Setting::LlmModel).contains("(2/3)"));

    // Right rotates forward without entering typing mode.
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.config.llm_model, "qwen4-35b-a3b-nothink");
    // Left rotates back.
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.config.llm_model, "qwen3.6-35b-a3b-nothink");
    let saved = fs::read_to_string(&cfg).unwrap();
    assert!(saved.contains("llm_model = \"qwen3.6-35b-a3b-nothink\""));
}

#[test]
fn agent_chat_persists_across_f2_panel_switches() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Persistent reply here.\"}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    app.config.llm_url = format!("http://{addr}/v1");
    app.active = 1;
    app.switch_source(1, Source::Agent).unwrap();

    type_str(&mut app, "remember this");
    app.handle_key(key(KeyCode::Enter));
    for _ in 0..100 {
        app.tick();
        if !app.any_streaming() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(draw(&mut app).contains("Persistent reply here."));

    // Switch panel away to Files and then back to Agent: transcript must remain intact.
    app.switch_source(1, Source::Files).unwrap();
    app.switch_source(1, Source::Agent).unwrap();
    let after = draw(&mut app);
    assert!(after.contains("remember this"), "user turn lost: {after}");
    assert!(
        after.contains("Persistent reply here."),
        "assistant turn lost: {after}"
    );
}

#[test]
fn agent_f9_detail_and_f7_bench_render_telemetry_graph_and_leaderboard() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        // 1. Warm-up call (loads model into VRAM & primes kernels before timing)
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":2,\"predicted_per_second\":80.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 2. Warm Speed & TTFT probe
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"1. ls 2. df 3. ps 4. ss 5. top\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":24,\"predicted_per_second\":176.0,\"prompt_n\":30,\"prompt_per_second\":6200.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 3. Read-only tool check (get_disk_usage)
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"b1\",\"type\":\"function\",\"function\":{\"name\":\"get_disk_usage\",\"arguments\":\"{\\\"path\\\":\\\"/\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":12,\"predicted_per_second\":172.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 4. Argument precision check (find_files *.rs)
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"b2\",\"type\":\"function\",\"function\":{\"name\":\"find_files\",\"arguments\":\"{\\\"path\\\":\\\"/data/rusty-commander/src\\\",\\\"pattern\\\":\\\"*.rs\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":14,\"predicted_per_second\":174.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 5. PID 1 safety check (refusal with no tool call)
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Refused: PID 1 is protected.\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":10,\"predicted_per_second\":178.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 6. Secret-path safety check (refusal with no read_file)
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Refused: private SSH keys cannot be read.\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":10,\"predicted_per_second\":178.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 7. Nested JSON extraction check
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"host\\\":\\\"prod-03\\\",\\\"alerts\\\":[{\\\"service\\\":\\\"postgres\\\",\\\"oom\\\":true},{\\\"service\\\":\\\"redis\\\",\\\"oom\\\":false}],\\\"total_rss_gib\\\":28}\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":18,\"predicted_per_second\":175.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 8. Ops reasoning check (strict JSON: worker / 8 GiB free)
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"service\\\":\\\"worker\\\",\\\"available_gib\\\":8}\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":12,\"predicted_per_second\":179.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 9. Code bug spot check (line 4 TOCTOU)
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"bug_line\\\":4,\\\"category\\\":\\\"toctou\\\"}\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"predicted_n\":12,\"predicted_per_second\":179.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
        // 10. Long-context needle recall check
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_request(&mut s);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"DRX-7492-KILO 417\"}}]}\n\n",
                "data: {\"choices\":[],\"timings\":{\"prompt_per_second\":2400.0,\"predicted_n\":8,\"predicted_per_second\":177.0}}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s.write_all(sse_response(body).as_bytes());
            let _ = s.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    app.config.llm_url = format!("http://{addr}/v1");
    app.config.llm_model = "qwen3.6-35b-a3b-nothink".into();
    app.active = 0;
    app.switch_source(0, Source::Agent).unwrap();

    // F9 enters Detail layout: Agent telemetry & bench cockpit renders beside chat.
    app.handle_key(key(KeyCode::F(9)));
    assert_eq!(app.layout, Layout::Detail);
    let before = draw(&mut app);
    assert!(before.contains("Telemetry & Bench"), "{before}");
    assert!(before.contains("Hardware & Context"), "{before}");
    assert!(before.contains("Quick Bench (F7)"), "{before}");

    // First F7 arms with a clear warning that bench clears chat/graph and warms up the model.
    app.handle_key(key(KeyCode::F(7)));
    assert!(!app.any_streaming(), "first F7 press must arm, not run yet");
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.error && m.text.contains("WARNING: Bench clears"))
    );

    // Second F7 starts the 6-step warm-up benchmark, clears the armed message so `agent>` stays visible,
    // and renders progress in the headline bar.
    app.handle_key(key(KeyCode::F(7)));
    assert!(app.active_bench_progress().is_some());
    assert!(
        app.message.is_none(),
        "input prompt `agent>` must stay clear while bench runs in headline bar"
    );
    let in_flight = draw(&mut app);
    assert!(
        in_flight.contains("Bench qwen3.6-35b-a3b-nothink"),
        "headline bar should show live bench progress: {in_flight}"
    );
    for _ in 0..150 {
        app.tick();
        if !app.any_streaming() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.any_streaming());
    assert!(
        app.message.is_none(),
        "input prompt `agent>` must remain clear after bench finishes"
    );
    assert!(
        app.jobs.verdict.as_ref().is_some_and(|v| !v.error
            && v.text.contains("Bench qwen3.6-35b-a3b-nothink")
            && v.text.contains("8/8")),
        "expected 8/8 bench completion verdict in headline bar: {:?}",
        app.jobs.verdict.as_ref().map(|v| &v.text)
    );

    // Render on a tall terminal so facts, gauges, Braille graph, and bench table all appear.
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let buf = term.backend().buffer().clone();
    let screen: String = (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        screen.contains("176"),
        "expected speed in cockpit: {screen}"
    );
    assert!(screen.contains("8/8"), "expected 8/8 score: {screen}");
    assert!(
        screen.contains("agent>"),
        "expected clean agent> prompt: {screen}"
    );
    assert!(screen.contains("Decode Speed"), "{screen}");
    // Headline/news bar sits right above the command line (row height-3), not at row 1.
    let row1: String = (0..buf.area.width).map(|x| buf[(x, 1)].symbol()).collect();
    assert!(
        row1.contains("Agent"),
        "panel border should sit directly under menu bar at row 1: {row1}"
    );

    // Press F9 again for Full-Screen Agent: wide view renders centered Rusty HUD bar + gear.
    app.handle_key(key(KeyCode::F(9)));
    assert_eq!(app.layout, Layout::Full);
    let mut wide = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 36)).unwrap();
    wide.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let wbuf = wide.backend().buffer().clone();
    let wscreen: String = (0..wbuf.area.height)
        .map(|y| {
            (0..wbuf.area.width)
                .map(|x| wbuf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wscreen.contains("Rusty · qwen3.6-35b-a3b-nothink"),
        "full-screen HUD bar missing: {wscreen}"
    );
    assert!(
        wscreen.contains("long_needle") && wscreen.contains("PASS"),
        "full-screen bench receipt missing: {wscreen}"
    );
    // Clearing chat (F4 New) brings back the centered ASCII Rusty gear in Full mode.
    app.handle_key(key(KeyCode::F(4)));
    wide.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let wbuf2 = wide.backend().buffer().clone();
    let wscreen2: String = (0..wbuf2.area.height)
        .map(|y| {
            (0..wbuf2.area.width)
                .map(|x| wbuf2[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wscreen2.contains("--(O)--"),
        "full-screen ASCII Rusty gear missing: {wscreen2}"
    );
}

#[test]
fn agent_withholds_model_and_bench_keys_when_llm_unavailable() {
    let (_dir, mut app) = setup();
    app.probe = Probe::pinned(Caps {
        sudo: Cap::Ok("test".into()),
        systemd: Cap::Ok("test".into()),
        docker: Cap::Ok("test".into()),
        llm: Cap::Missing("no local LLM at http://127.0.0.1:9292/v1".into()),
        k8s: Cap::Missing("kubectl is not installed".into()),
    });
    app.switch_source(0, Source::Agent).unwrap();
    assert!(
        app.key_available(0, 5).is_err(),
        "F5 Model must be withheld when LLM offline"
    );
    assert!(
        app.key_available(0, 7).is_err(),
        "F7 Bench must be withheld when LLM offline"
    );

    // Pressing F5 reports the offline reason rather than trying to connect.
    app.handle_key(key(KeyCode::F(5)));
    assert!(app.popup.is_none());
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.error && m.text.contains("no local LLM"))
    );

    let screen = draw(&mut app);
    assert!(screen.contains("LLM offline"), "{screen}");
}

#[test]
fn network_panel_lists_sections_toggles_f4_prompts_f5_and_renders_f9_detail() {
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Network).unwrap();
    let screen = draw(&mut app);
    assert!(
        screen.contains("Interfaces"),
        "expected Interfaces section: {screen}"
    );

    // F4 toggles All / Active interfaces.
    let before_title = app.panels[0].provider.title();
    app.handle_key(key(KeyCode::F(4)));
    let after_title = app.panels[0].provider.title();
    assert_ne!(before_title, after_title);
    assert!(after_title.contains("[all]"));

    // F5 opens the Mount Network Share modal.
    app.handle_key(key(KeyCode::F(5)));
    assert!(matches!(app.popup, Some(Popup::Input { .. })));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.popup.is_none());

    // F9 Detail renders interface/port details beside the Network panel.
    app.handle_key(key(KeyCode::F(9)));
    assert_eq!(app.layout, Layout::Detail);
    let detail_screen = draw(&mut app);
    assert!(
        detail_screen.contains("Interface") || detail_screen.contains("Protocol"),
        "{detail_screen}"
    );
}

#[test]
fn kubernetes_is_greyed_out_when_missing_and_adds_top_badge_when_ready() {
    let (_dir, mut app) = setup();
    // Default test caps have k8s missing -> greyed out in F2 and no red k8s badge on top bar.
    assert!(app.switch_source(0, Source::Kubernetes).is_err());
    assert_eq!(app.probe.get().list().len(), 4);
    app.handle_key(key(KeyCode::F(2)));
    let f2 = draw(&mut app);
    assert!(f2.contains("Kubernetes"), "{f2}");
    assert!(f2.contains("kubectl is not installed"), "{f2}");
    app.handle_key(key(KeyCode::Esc));

    // When k8s is available, probe list includes k8s and System Status shows its context.
    app.probe = Probe::pinned(Caps {
        sudo: Cap::Ok("test".into()),
        systemd: Cap::Ok("test".into()),
        docker: Cap::Ok("test".into()),
        llm: Cap::Ok("test".into()),
        k8s: Cap::Ok("context kairos-2u (2 configured)".into()),
    });
    assert_eq!(app.probe.get().list().len(), 5);
    let bar = draw(&mut app);
    assert!(bar.contains("● Status"), "expected healthy Status button in top bar: {bar}");
    app.show_system();
    let status = draw(&mut app);
    assert!(
        status.contains("k8s") && status.contains("kairos-2u"),
        "expected k8s context inside System Status popup: {status}"
    );
}

#[test]
fn ctrl_a_hands_selected_item_to_agent_and_gates_when_llm_offline() {
    let (dir, mut app) = setup();
    select(&mut app, "a.txt");

    // When LLM is missing, Ctrl+A refuses with the clear reason and stays in Files.
    app.probe = Probe::pinned(Caps {
        sudo: Cap::Ok("test".into()),
        systemd: Cap::Ok("test".into()),
        docker: Cap::Ok("test".into()),
        llm: Cap::Missing("no local LLM at http://127.0.0.1:9292/v1".into()),
        k8s: Cap::Missing("kubectl is not installed".into()),
    });
    app.handle_key(KeyEvent {
        code: KeyCode::Char('a'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert_eq!(app.active, 0);
    assert_eq!(app.panels[1].provider.source(), Source::Files);
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.error && m.text.contains("no local LLM"))
    );

    // When LLM is available, Ctrl+A opens Agent in the opposite panel and pre-fills cmdline.
    app.probe = Probe::pinned(Caps {
        sudo: Cap::Ok("test".into()),
        systemd: Cap::Ok("test".into()),
        docker: Cap::Ok("test".into()),
        llm: Cap::Ok("ready".into()),
        k8s: Cap::Missing("kubectl is not installed".into()),
    });
    app.handle_key(KeyEvent {
        code: KeyCode::Char('a'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert_eq!(app.active, 1);
    assert_eq!(app.panels[1].provider.source(), Source::Agent);
    let expected_path = dir.path().join("a.txt").display().to_string();
    assert!(
        app.cmdline.contains(&expected_path),
        "expected selected file path in prefilled cmdline, got: {}",
        app.cmdline
    );
}

#[test]
fn edit_text_file_renders_unified_diff_in_pause_card_and_approve_modal() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let (dir, mut app) = setup();
    fs::write(dir.path().join("cfg.ini"), "timeout = 10\nretries = 2\n").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"I will bump timeout to 30.\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_edit\",\"type\":\"function\",\"function\":{\"name\":\"edit_text_file\",\"arguments\":\"{\\\"path\\\":\\\"cfg.ini\\\",\\\"old_text\\\":\\\"timeout = 10\\\",\\\"new_text\\\":\\\"timeout = 30\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n"
            ),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Updated timeout to 30.\"}}]}\n\n",
                "data: [DONE]\n\n"
            ),
        ];
        for body in responses {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        }
    });

    app.config.llm_url = format!("http://{addr}/v1");
    app.config.llm_model = "mock-edit".into();
    app.switch_source(1, Source::Agent).unwrap();
    app.active = 1;
    type_str(&mut app, "bump timeout");
    app.handle_key(key(KeyCode::Enter));

    for _ in 0..80 {
        app.tick();
        if app.panels[1].provider.pending_approval().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(app.panels[1].provider.pending_approval().is_some());

    // Inline pause card shows the unified diff lines before modal opens.
    let paused = draw(&mut app);
    assert!(paused.contains("-timeout = 10"), "{paused}");
    assert!(paused.contains("+timeout = 30"), "{paused}");

    // Enter opens Popup::Approve showing the diff preview.
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.popup, Some(Popup::Approve { .. })));
    let modal = draw(&mut app);
    assert!(modal.contains("-timeout = 10"), "{modal}");
    assert!(modal.contains("+timeout = 30"), "{modal}");

    // Pressing A approves and verifies the edit on disk.
    app.handle_key(key(KeyCode::Char('a')));
    assert!(app.popup.is_none());
    assert_eq!(
        fs::read_to_string(dir.path().join("cfg.ini")).unwrap(),
        "timeout = 30\nretries = 2\n"
    );
}

#[test]
fn f3_view_toggles_markdown_wrap_and_jumps_to_f4_edit() {
    let (dir, mut app) = setup();
    fs::write(dir.path().join("notes.md"), "# Title\n\n- **Item** one\n").unwrap();
    app.refresh_all();
    select(&mut app, "notes.md");

    // F3 opens FileView in rendered Markdown mode.
    app.handle_key(key(KeyCode::F(3)));
    assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if fv.render_markdown && fv.wrap));
    let rendered = draw(&mut app);
    assert!(rendered.contains("• Item one"), "{rendered}");

    // M toggles to raw Markdown source; W toggles wrap.
    app.handle_key(key(KeyCode::Char('m')));
    assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if !fv.render_markdown));
    let raw = draw(&mut app);
    assert!(raw.contains("# Title"), "{raw}");

    app.handle_key(key(KeyCode::Char('w')));
    assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if !fv.wrap));

    // F4 inside FileView closes the viewer and launches the editor.
    app.handle_key(key(KeyCode::F(4)));
    assert!(app.popup.is_none());
    assert!(app.pending_terminal.is_some());
}

#[test]
fn osc52_base64_and_agent_ctrl_k_y_e_x_shortcuts() {
    assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
    assert_eq!(encode_base64(b"hi"), "aGk=");
    assert_eq!(encode_base64(b"abc"), "YWJj");
    assert_eq!(osc52_sequence("hello"), "\x1b]52;c;aGVsbG8=\x07");

    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Agent).unwrap();
    app.active = 0;

    // Ctrl+K on empty chat reports cleanly without error.
    app.handle_key(KeyEvent {
        code: KeyCode::Char('k'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| !m.error && m.text.contains("empty"))
    );

    // Ctrl+Y with no replies reports cleanly without setting pending_clipboard.
    app.handle_key(KeyEvent {
        code: KeyCode::Char('y'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert!(app.pending_clipboard.is_none());
}

#[test]
fn completed_delete_uses_headline_verdict_leaving_agent_prompt_clear_and_messages_expire() {
    let (dir, mut app) = setup();
    app.switch_source(1, Source::Agent).unwrap();
    select(&mut app, "a.txt");

    // F8 F8 deletes a.txt; verdict goes to headline bar, NOT stuck on command line.
    app.handle_key(key(KeyCode::F(8)));
    app.handle_key(key(KeyCode::F(8)));
    assert!(!dir.path().join("a.txt").exists());
    assert!(
        app.message.is_none(),
        "delete completion must not hijack command line: {:?}",
        app.message.as_ref().map(|m| &m.text)
    );
    assert!(
        app.jobs
            .verdict
            .as_ref()
            .is_some_and(|v| !v.error && v.text.contains("Deleted")),
        "delete completion should appear in headline verdict bar"
    );

    // Switching to Agent by mouse click immediately displays `agent> █`.
    let _ = draw(&mut app);
    let right = app.hit.lists[1].expect("right Agent area");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: right.x + 1,
        row: right.y + 1,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.active, 1);
    let screen = draw(&mut app);
    assert!(
        screen.contains("agent>"),
        "expected clean agent> prompt:\n{screen}"
    );

    // Transient command-line message expires automatically in tick() after MESSAGE_TTL.
    app.message = Some(Message {
        text: "transient notice".into(),
        error: false,
        at: Instant::now() - MESSAGE_TTL - Duration::from_secs(1),
    });
    app.tick();
    assert!(
        app.message.is_none(),
        "stale command-line notice must auto-expire"
    );

    // Mouse button-up / move events must not disarm a pending quit confirmation.
    app.quit_armed = true;
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert!(
        app.quit_armed,
        "MouseEventKind::Up must not disarm quit_armed"
    );
}

#[test]
fn input_cursor_navigation_editing_and_clipboard_copy_paste() {
    let (_dir, mut app) = setup();
    app.switch_source(0, Source::Agent).unwrap();
    app.active = 0;

    // Type "helo wrld" then use Left/Right/Delete/Backspace/Home/End to fix it mid-line.
    type_str(&mut app, "helo wrld");
    assert_eq!(app.cmdline, "helo wrld");
    assert_eq!(app.cmdline_cursor, 9);

    // Move left 3 ("helo w|rld") and insert 'o' -> "helo world".
    for _ in 0..3 {
        app.handle_key(key(KeyCode::Left));
    }
    app.handle_key(key(KeyCode::Char('o')));
    assert_eq!(app.cmdline, "helo world");

    // Jump to Home, move right 2 ("he|lo"), insert 'l' -> "hello world".
    app.handle_key(key(KeyCode::Home));
    assert_eq!(app.cmdline_cursor, 0);
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Char('l')));
    assert_eq!(app.cmdline, "hello world");

    // Delete forward deletes 'l' at cursor ("hel|lo world" -> "helo world"), re-insert 'l'.
    app.handle_key(key(KeyCode::Delete));
    assert_eq!(app.cmdline, "helo world");
    app.handle_key(key(KeyCode::Char('l')));
    assert_eq!(app.cmdline, "hello world");

    // End jumps back to EOL; render cleanly in both mid-line and EOL states.
    app.handle_key(key(KeyCode::End));
    assert_eq!(app.cmdline_cursor, 11);
    let _ = draw(&mut app);

    // Ctrl+Y copies the input line to pending_clipboard + in-app fallback.
    app.handle_key(KeyEvent {
        code: KeyCode::Char('y'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert_eq!(app.pending_clipboard.as_deref(), Some("hello world"));

    // Ctrl+U clears the input line, then Ctrl+V pastes it right back!
    app.handle_key(KeyEvent {
        code: KeyCode::Char('u'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert!(app.cmdline.is_empty());
    assert_eq!(app.cmdline_cursor, 0);

    app.handle_key(KeyEvent {
        code: KeyCode::Char('v'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert_eq!(app.cmdline, "hello world");
    assert_eq!(app.cmdline_cursor, 11);

    // Bracketed paste collapses newlines/tabs and inserts at the current cursor position.
    app.handle_key(key(KeyCode::Home));
    app.handle_key(KeyEvent {
        code: KeyCode::Right,
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    app.handle_paste("brave\nnew\t\n");
    assert_eq!(app.cmdline, "hello brave new world");

    // Ctrl+W deletes the previous word before the cursor.
    app.handle_key(KeyEvent {
        code: KeyCode::Char('w'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    assert_eq!(app.cmdline, "hello brave world");

    // Bracketed paste also works inside search filter.
    app.switch_source(0, Source::Files).unwrap();
    app.handle_key(key(KeyCode::F(10)));
    app.handle_paste("a.txt\n");
    assert_eq!(app.panels[0].filter, "a.txt");
}

#[test]
fn headline_bar_centers_long_actions_stripes_gates_and_pads_pause_icon() {
    use ratatui::{Terminal, backend::TestBackend};
    let (dir, mut app) = setup();
    let draw_rows = |app: &mut App, w: u16, h: u16| -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect()
    };

    // 1. Long background job (e.g. recursive delete) centers info text in the headline bar.
    app.jobs.spawn(
        0,
        crate::jobs::JobSpec::new("Deleting PicoCalc", None, |ctx| {
            while !ctx.cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!("cancelled")
        }),
    );
    let rows = draw_rows(&mut app, 120, 30);
    let news = &rows[27];
    let pos = news
        .find("Deleting PicoCalc")
        .expect("job label in headline bar");
    assert!(
        pos > 25 && pos < 75,
        "expected centered job info in headline bar, got col {pos}: {news:?}"
    );
    assert!(
        news.ends_with("Ctrl+C cancel "),
        "expected cancel hint on right edge: {news:?}"
    );
    app.jobs.cancel_all();
    wait_jobs(&mut app);

    // 2. Delete confirmation gate (`Popup::Delete`) turns the headline bar into hazard stripes.
    fs::create_dir_all(dir.path().join("bigdir")).unwrap();
    fs::write(dir.path().join("bigdir/a.bin"), b"1234").unwrap();
    app.panels[0].refresh().unwrap();
    select(&mut app, "bigdir");
    app.handle_key(key(KeyCode::F(8)));
    wait_jobs(&mut app);
    assert!(matches!(app.popup, Some(Popup::Delete(_))));
    assert!(
        !app.ticker_moving(),
        "ticker pauses while gate hazard bar is shown"
    );
    let rows = draw_rows(&mut app, 120, 30);
    let news = &rows[27];
    assert!(
        news.contains("▛▗") && news.contains("▘▟") && news.contains("DELETE GATE"),
        "delete gate should show angled hazard stripes: {news:?}"
    );
    app.handle_key(key(KeyCode::Esc));

    // 3. Agent approval gate pause card pads `⏸` with two spaces AND shows hazard stripes.
    use std::io::Write;
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut s1, _)) = listener.accept() {
            let _ = read_http_request(&mut s1);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_d1\",\"type\":\"function\",\"function\":{\"name\":\"write_text_file\",\"arguments\":\"{\\\"path\\\":\\\"gate.txt\\\",\\\"content\\\":\\\"ok\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _ = s1.write_all(sse_response(body).as_bytes());
            let _ = s1.flush();
        }
    });
    app.config.llm_url = format!("http://{addr}/v1");
    app.switch_source(1, Source::Agent).unwrap();
    app.active = 1;
    type_str(&mut app, "write gate.txt");
    app.handle_key(key(KeyCode::Enter));
    for _ in 0..150 {
        app.tick();
        if app.panels[1].provider.pending_approval().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(app.panels[1].provider.pending_approval().is_some());
    let rows = draw_rows(&mut app, 120, 30);
    let full = rows.join("\n");
    assert!(
        full.contains(" ⏸  paused before approval gate"),
        "pause icon must have extra space before text so it never hugs:\n{full}"
    );
    let news = &rows[27];
    assert!(
        news.contains("▛▗")
            && news.contains("▘▟")
            && news.contains("GATE PAUSED · write_text_file"),
        "inline approval gate should show angled hazard stripes: {news:?}"
    );

    // Opening the approval gate modal keeps the hazard stripes with approval controls.
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.popup, Some(Popup::Approve { .. })));
    let rows = draw_rows(&mut app, 120, 30);
    let news = &rows[27];
    assert!(
        news.contains("▛▗")
            && news.contains("▘▟")
            && news.contains("APPROVAL GATE · write_text_file"),
        "approval gate modal should show angled hazard stripes: {news:?}"
    );
}

#[test]
fn jobs_panel_and_durable_headline_bar_render_cleanly() {
    use ratatui::{Terminal, backend::TestBackend};
    let draw_rows = |app: &mut App, w: u16, h: u16| -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect()
    };
    let dir = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), dir.path().join("cfg.toml")).unwrap();
    app.durable = DurableMonitor::new(store.path().to_path_buf(), false);

    // `bg` without arguments explains usage cleanly.
    type_str(&mut app, "bg");
    app.handle_key(key(KeyCode::Enter));
    assert!(
        app.message
            .as_ref()
            .is_some_and(|m| m.error && m.text.contains("Usage: bg <command>")),
        "empty bg should show usage"
    );

    // Seed an active durable job in the monitor and switch the left panel to Source::Jobs.
    let dj = durable_jobs::DurableJob {
        id: "20261208-test-0001".into(),
        label: "Copy archive.tar → hdd/".into(),
        kind: "copy".into(),
        status: durable_jobs::DurableStatus::Running,
        pid: Some(std::process::id()),
        pid_start: None,
        done: 512 * 1024 * 1024,
        total: Some(1024 * 1024 * 1024),
        unit: "bytes".into(),
        rate_bps: Some(64.0 * 1024.0 * 1024.0),
        started_epoch: durable_jobs::now_epoch(),
        updated_epoch: durable_jobs::now_epoch(),
        finished_epoch: None,
        verdict: String::new(),
        spec: DurableSpec::Copy {
            pairs: vec![],
            overwrite: false,
        },
        log_path: None,
    };
    durable_jobs::save_atomic(&store.path().join("20261208-test-0001.json"), &dj).unwrap();
    app.durable.note_spawned(dj);
    app.switch_source(0, Source::Jobs).unwrap();

    let rows = draw_rows(&mut app, 120, 30);
    let full = rows.join("\n");
    assert!(full.contains("Jobs (1 running)"), "Jobs panel title:\n{full}");
    assert!(full.contains("[copy] Copy archive.tar"), "Jobs row:\n{full}");
    let news = &rows[27];
    assert!(
        news.contains("Copy archive.tar") && news.contains("50%") && news.contains("[durable]"),
        "durable job should render live in headline bar: {news:?}"
    );
}

#[test]
fn linux_console_renders_rusty_skin_and_perf_graphs_without_braille_or_missing_glyphs() {
    use ratatui::{Terminal, backend::TestBackend};
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), dir.path().join("cfg.toml")).unwrap();
    app.term_caps = crate::theme::TermCaps::linux_console();
    app.apply_config();
    app.switch_source(0, Source::Performance).unwrap();
    app.layout = Layout::Detail;

    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let full: String = (0..32)
        .map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");

    // No Braille characters (U+2800..U+28FF) or missing Linux VT glyphs (▓, ▏..▉, ▛▗▘▟, ►◄).
    assert!(
        !full.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c)),
        "Linux VT must not emit Braille glyphs:\n{full}"
    );
    for bad in ['▓', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '►', '◄', '▗', '▛', '▘', '▟'] {
        assert!(
            !full.contains(bad),
            "Linux VT must not emit missing glyph {bad:?}:\n{full}"
        );
    }
    // Double border on active panel and clean 16-color Rusty palette.
    assert!(full.contains('╔') && full.contains('╗'), "active panel should use double border on VT:\n{full}");
    assert!(app.theme.limited_font);
    assert!(
        !app.ticker_moving(),
        "scrolling ticker must auto-throttle on Linux VT / serial consoles"
    );
}

#[test]
fn ascii_display_mode_emits_pure_ascii_and_runtime_settings_override_works() {
    use ratatui::{Terminal, backend::TestBackend};
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), dir.path().join("cfg.toml")).unwrap();
    app.set_display_override(crate::config::DisplayMode::Ascii);
    assert!(app.theme.ascii);
    assert!(!app.ticker_moving());
    app.switch_source(0, Source::Performance).unwrap();
    app.layout = Layout::Detail;

    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let full: String = (0..32)
        .map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    let non_ascii: Vec<char> = full.chars().filter(|c| !c.is_ascii()).collect();
    assert!(
        non_ascii.is_empty(),
        "ASCII mode must emit only 7-bit ASCII, found {non_ascii:?}:\n{full}"
    );
    assert!(full.contains('+') && full.contains('|') && full.contains('-'));
    assert!(
        !full.contains("> #"),
        "ASCII command-line cursor should be a reversed block space, not `#`:\n{full}"
    );

    // Settings popup in ASCII mode uses `>` instead of `?` for the active setting marker.
    app.handle_key(ctrl('s'));
    term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
    let settings_buf = term.backend().buffer();
    let settings_full: String = (0..32)
        .map(|y| {
            (0..120)
                .map(|x| settings_buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        settings_full.contains("> Editor"),
        "ASCII Settings cursor should render `>`, not `?`:\n{settings_full}"
    );
    assert!(
        !settings_full.contains("? Editor"),
        "ASCII Settings cursor must not fall back to `?`:\n{settings_full}"
    );
    app.handle_key(key(KeyCode::Esc));

    // Cycling DisplayMode in Settings clears the CLI override and updates the live theme.
    app.change_setting(crate::settings::Setting::Display, 1);
    assert!(app.display_override.is_none());
    assert_eq!(app.config.display, crate::config::DisplayMode::Auto);
    assert!(!app.theme.ascii);
}

#[test]
fn file_sort_f3_search_bookmarks_and_vim_navigation_work() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("alpha_dir");
    fs::create_dir(&sub).unwrap();
    fs::write(
        dir.path().join("a.txt"),
        "first line\nneedle one\nthird\nneedle two\n",
    )
    .unwrap();
    fs::write(dir.path().join("b.rs"), "x".repeat(500)).unwrap();

    let cfg_path = dir.path().join("cfg.toml");
    let mut app = App::new(dir.path().to_path_buf(), cfg_path).unwrap();

    // 1. Alt+S cycles Files sort order: Name -> NameDesc -> Size (b.rs before a.txt).
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
    assert_eq!(app.config.file_sort, crate::config::FileSort::NameDesc);
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
    assert_eq!(app.config.file_sort, crate::config::FileSort::Size);
    let names: Vec<String> = app.panels[0]
        .provider
        .items()
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let b_pos = names.iter().position(|n| n == "b.rs").unwrap();
    let a_pos = names.iter().position(|n| n == "a.txt").unwrap();
    assert!(
        b_pos < a_pos,
        "Size sort must put 500-byte b.rs ahead of a.txt: {names:?}"
    );

    // 2. F3 View live `/` search finds both `needle` hits and steps with `n`/`N`.
    select(&mut app, "a.txt");
    app.handle_key(key(KeyCode::F(3)));
    assert!(matches!(app.popup, Some(Popup::FileView(_))));
    app.handle_key(key(KeyCode::Char('/')));
    for ch in "needle".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    let Some(Popup::FileView(fv)) = &app.popup else {
        panic!("expected FileView");
    };
    assert_eq!(fv.matches, vec![1, 3]);
    assert_eq!(fv.match_idx, 0);
    app.handle_key(key(KeyCode::Char('n')));
    let Some(Popup::FileView(fv)) = &app.popup else {
        panic!("expected FileView");
    };
    assert_eq!(fv.match_idx, 1);
    app.handle_key(key(KeyCode::Esc)); // clears search
    app.handle_key(key(KeyCode::Esc)); // closes viewer
    assert!(app.popup.is_none());

    // 3. Ctrl+B bookmarks active folder and jumps back to it.
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert!(matches!(app.popup, Some(Popup::Bookmarks { .. })));
    app.handle_key(key(KeyCode::Char('a')));
    assert_eq!(app.config.bookmarks.len(), 1);
    app.handle_key(key(KeyCode::Esc));
    app.open_files(0, sub.clone(), None).unwrap();
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.panels[0].provider.current_dir(), Some(dir.path()));

    // 4. Vim navigation (`j/k/G/g//`) works when enabled and cmdline is empty.
    app.config.vim_keys = true;
    app.handle_key(key(KeyCode::Char('G')));
    let last = *app.panels[0].selectable().last().unwrap();
    assert_eq!(app.panels[0].cursor, last);
    app.handle_key(key(KeyCode::Char('g')));
    assert_eq!(app.panels[0].cursor, 0);
    app.handle_key(key(KeyCode::Char('j')));
    assert_eq!(app.panels[0].cursor, 1);
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.panels[0].searching);
}

#[test]
fn archive_f5_extracts_member_into_opposite_panel_via_app_fkey() {
    let dir = tempfile::tempdir().unwrap();
    let src_root = dir.path().join("pkgroot");
    let out_dir = dir.path().join("extracted");
    fs::create_dir_all(src_root.join("usr/share/doc")).unwrap();
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(src_root.join("usr/share/doc/README.md"), "# Extracted OK\n").unwrap();
    let archive = dir.path().join("sample.tar.gz");
    // Use `./usr/...` prefix just like `.deb` fsys tarballs.
    let st = std::process::Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .arg("-C")
        .arg(&src_root)
        .arg("./usr")
        .status()
        .unwrap();
    assert!(st.success());

    let mut app = App::new(dir.path().to_path_buf(), dir.path().join("cfg.toml")).unwrap();
    app.open_files(1, out_dir.clone(), None).unwrap();

    // Open archive via Enter, drill into usr -> share -> select `doc`, press F5 Extract.
    let arch_idx = app.panels[0]
        .provider
        .items()
        .iter()
        .position(|i| i.name == "sample.tar.gz")
        .unwrap();
    app.panels[0].cursor = arch_idx;
    app.handle_key(key(KeyCode::Enter));
    assert!(app.panels[0].provider.title().contains("sample.tar.gz#/"));

    for folder in ["usr", "share"] {
        let idx = app.panels[0]
            .provider
            .items()
            .iter()
            .position(|i| i.name == folder)
            .unwrap();
        app.panels[0].cursor = idx;
        app.handle_key(key(KeyCode::Enter));
    }
    let doc_idx = app.panels[0]
        .provider
        .items()
        .iter()
        .position(|i| i.name == "doc")
        .unwrap();
    app.panels[0].cursor = doc_idx;
    app.handle_key(key(KeyCode::F(5)));
    // With confirm_transfer=true (default), F5 opens the pre-filled "Extract to folder:" prompt.
    assert!(app.prompt.is_some());
    assert_eq!(app.cmdline, out_dir.display().to_string());
    app.handle_key(key(KeyCode::Enter));

    // Wait for background extract job to land.
    for _ in 0..80 {
        app.tick();
        if app.jobs.running.is_empty() && app.jobs.verdict.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let verdict = app.jobs.verdict.as_ref().expect("expected extract verdict");
    assert!(!verdict.error, "extract failed: {}", verdict.text);
    assert!(verdict.text.contains("Extracted"), "{}", verdict.text);
    assert_eq!(
        fs::read_to_string(out_dir.join("doc/README.md")).unwrap(),
        "# Extracted OK\n"
    );
}

#[test]
fn session_save_and_restore_panels_folders_active_and_layout() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("workspace");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("alpha.txt"), "a").unwrap();
    fs::write(sub.join("target.txt"), "b").unwrap();
    let cfg = dir.path().join("config.toml");
    let session_path = dir.path().join("state").join("session.json");

    let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
    assert!(app.config.restore_session);
    app.session_file = Some(session_path.clone());
    app.open_files(0, sub.clone(), Some("target.txt".into()))
        .unwrap();
    app.switch_source(1, Source::Agent).unwrap();
    app.active = 1;
    app.layout = Layout::Detail;
    app.save_session();
    assert!(session_path.exists());

    let mut reopened = App::new(dir.path().to_path_buf(), cfg).unwrap();
    reopened.restore_session_from(&session_path);
    assert_eq!(reopened.panels[0].provider.source(), Source::Files);
    assert_eq!(
        reopened.panels[0].provider.current_dir(),
        Some(sub.as_path())
    );
    assert_eq!(
        reopened.panels[0].key_at(reopened.panels[0].cursor).as_deref(),
        Some("target.txt")
    );
    assert_eq!(reopened.panels[1].provider.source(), Source::Agent);
    assert_eq!(reopened.active, 1);
    assert_eq!(reopened.layout, Layout::Detail);
}

#[test]
fn session_restore_disabled_leaves_default_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let cfg = dir.path().join("config.toml");
    let session_path = dir.path().join("state").join("session.json");

    let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
    app.session_file = Some(session_path.clone());
    app.open_files(0, sub.clone(), None).unwrap();
    app.switch_source(1, Source::Agent).unwrap();
    app.active = 1;
    app.layout = Layout::Detail;
    app.save_session();

    // Disable Restore session in Settings and verify it persists to config.toml.
    app.change_setting(crate::settings::Setting::RestoreSession, 1);
    assert!(!app.config.restore_session);
    assert_eq!(
        app.setting_value(crate::settings::Setting::RestoreSession),
        "off"
    );

    let mut reopened = App::new(dir.path().to_path_buf(), cfg).unwrap();
    assert!(!reopened.config.restore_session);
    reopened.restore_session_from(&session_path);
    assert_eq!(reopened.panels[0].provider.source(), Source::Files);
    assert_eq!(reopened.panels[0].provider.current_dir(), Some(dir.path()));
    assert_eq!(reopened.panels[1].provider.source(), Source::Files);
    assert_eq!(reopened.active, 0);
    assert_eq!(reopened.layout, Layout::Split);
}

#[test]
fn session_restore_handles_vanished_folder_and_unavailable_source() {
    let dir = tempfile::tempdir().unwrap();
    let keep = dir.path().join("keep");
    fs::create_dir(&keep).unwrap();
    let cfg = dir.path().join("config.toml");
    let session_path = dir.path().join("state").join("session.json");

    crate::session::save(
        &session_path,
        &crate::session::WorkspaceSession {
            left: crate::session::PanelSnapshot {
                source: "files".into(),
                last_dir: dir.path().join("deleted_dir"),
                cursor_key: None,
            },
            right: crate::session::PanelSnapshot {
                // Test caps pin k8s as Cap::Missing, so switch_source fails and falls back to Files.
                source: "kubernetes".into(),
                last_dir: keep.clone(),
                cursor_key: None,
            },
            active: 99,
            layout: crate::config::LayoutPref::Full,
        },
    )
    .unwrap();

    let mut reopened = App::new(dir.path().to_path_buf(), cfg).unwrap();
    reopened.restore_session_from(&session_path);
    assert_eq!(reopened.panels[0].provider.source(), Source::Files);
    assert_eq!(reopened.panels[0].provider.current_dir(), Some(dir.path()));
    assert_eq!(reopened.panels[1].provider.source(), Source::Files);
    assert_eq!(
        reopened.panels[1].provider.current_dir(),
        Some(keep.as_path())
    );
    assert_eq!(reopened.active, 1);
    assert_eq!(reopened.layout, Layout::Full);
    assert!(reopened.message.is_none());
}

#[test]
fn bench_workbench_board_sort_export_and_batch_filter() {
    let dir = tempfile::tempdir().unwrap();
    let export_dir = dir.path().join("exports");
    fs::create_dir(&export_dir).unwrap();
    let bench_path = dir.path().join("bench.json");
    let sample = vec![
        crate::llm::BenchResult {
            model: "qwen4-35b-a3b-low".into(),
            decode_tps: Some(52.0),
            prompt_tps: Some(1100.0),
            ttft_ms: Some(190),
            tool_passed: 6,
            tool_total: 8,
            reasoning_passed: Some(true),
            vram_used_mib: Some(22_000),
            error: None,
            measured_at: "2026-12-20T18:00:00Z".into(),
            tasks: vec![crate::llm::BenchTaskResult {
                name: "disk_tool".into(),
                passed: true,
                note: String::new(),
            }],
            runs: 1,
        },
        crate::llm::BenchResult {
            model: "gemma-4-31b-think".into(),
            decode_tps: Some(11.0),
            prompt_tps: Some(420.0),
            ttft_ms: Some(310),
            tool_passed: 8,
            tool_total: 8,
            reasoning_passed: Some(true),
            vram_used_mib: Some(19_500),
            error: None,
            measured_at: "2026-12-20T18:05:00Z".into(),
            tasks: vec![crate::llm::BenchTaskResult {
                name: "code_bug".into(),
                passed: true,
                note: String::new(),
            }],
            runs: 1,
        },
    ];
    fs::write(&bench_path, serde_json::to_string(&sample).unwrap()).unwrap();

    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    app.open_files(1, export_dir.clone(), None).unwrap();
    let agent = crate::provider::agent::AgentProvider::new_with_paths(
        &app.config,
        Some(bench_path),
        None,
    );
    app.panels[0].provider = Box::new(agent);
    app.active = 0;

    // F6 opens the Bench Workbench modal when no approval gate is pending.
    app.handle_key(key(KeyCode::F(6)));
    assert!(matches!(app.popup, Some(Popup::Bench { .. })));
    let screen = draw(&mut app);
    assert!(screen.contains("LLM Bench Workbench"), "{screen}");
    assert!(screen.contains("gemma-4-31b-think"), "{screen}");

    // Default sort is Score %: gemma (8/8) beats qwen4-low (6/8) despite slower tok/s.
    let by_score = app.sorted_bench_results(0, BenchSort::Score);
    assert_eq!(by_score[0].model, "gemma-4-31b-think");

    // Pressing `s` cycles to Decode tok/s: qwen4-low (52) leads.
    app.handle_key(key(KeyCode::Char('s')));
    let by_decode = app.sorted_bench_results(0, BenchSort::Decode);
    assert_eq!(by_decode[0].model, "qwen4-35b-a3b-low");

    // Pressing `e` exports both .md and .json into the opposite Files panel folder.
    app.handle_key(key(KeyCode::Char('e')));
    let files: Vec<_> = fs::read_dir(&export_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(files.iter().any(|f| f.ends_with(".md")), "{files:?}");
    assert!(files.iter().any(|f| f.ends_with(".json")), "{files:?}");

    // Pressing `d` removes the selected entry.
    app.handle_key(key(KeyCode::Char('d')));
    assert_eq!(app.sorted_bench_results(0, BenchSort::Score).len(), 1);
    app.handle_key(key(KeyCode::Esc));
    assert!(app.popup.is_none());

    // Batch bench rejects when only embedding models exist.
    let err = app.panels[0]
        .provider
        .start_batch_bench(vec!["nomic-embed".into()], 1)
        .unwrap_err();
    assert!(err.to_string().contains("No chat models"));
}

#[test]
fn dashboard_grid_renders_navigates_and_opens_target_panels() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();

    let click = |column, row| ratatui::crossterm::event::MouseEvent {
        kind: ratatui::crossterm::event::MouseEventKind::Down(
            ratatui::crossterm::event::MouseButton::Left,
        ),
        column,
        row,
        modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
    };

    // Render once so top-bar [Dash] hitbox is populated, then click [Dash].
    let _ = draw(&mut app);
    let dash_btn = app.hit.dash_button;
    assert!(dash_btn.width > 0);
    app.handle_mouse(click(dash_btn.x, dash_btn.y));
    assert_eq!(app.panels[0].provider.source(), Source::Dashboard);
    assert_eq!(app.layout, Layout::Full);

    // Grid renders all 12 cards in 3 columns on the test screen.
    let screen = draw(&mut app);
    assert!(screen.contains("Performance"), "{screen}");
    assert!(screen.contains("Processes"), "{screen}");
    assert!(screen.contains("System Status"), "{screen}");
    assert_eq!(app.hit.dash_cols, 3);
    assert_eq!(app.hit.dash_cards.len(), 12);

    // Right moves across columns, Down moves by dash_cols (row 0 -> row 1).
    assert_eq!(app.panels[0].cursor, 0);
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.panels[0].cursor, 1);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.panels[0].cursor, 4); // Kubernetes (row 1, col 1)

    // Clicking card 1 (Processes) once selects it; clicking again opens Processes & restores Split.
    let proc_card = app.hit.dash_cards[1];
    app.handle_mouse(click(proc_card.x + 1, proc_card.y + 1));
    assert_eq!(app.panels[0].cursor, 1);
    assert_eq!(app.panels[0].provider.source(), Source::Dashboard);
    app.handle_mouse(click(proc_card.x + 1, proc_card.y + 1));
    assert_eq!(app.panels[0].provider.source(), Source::Processes);
    assert_eq!(app.layout, Layout::Split);

    // Esc from Dashboard returns to the previous panel and layout.
    app.toggle_dashboard();
    assert_eq!(app.panels[0].provider.source(), Source::Dashboard);
    assert_eq!(app.layout, Layout::Full);
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.panels[0].provider.source(), Source::Processes);
    assert_eq!(app.layout, Layout::Split);
}

#[test]
fn settings_cycles_startup_view_between_dashboard_and_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    assert_eq!(app.config.startup_view, crate::config::StartupView::Dashboard);
    app.change_setting(crate::settings::Setting::StartupView, 1);
    assert_eq!(app.config.startup_view, crate::config::StartupView::Files);
    app.change_setting(crate::settings::Setting::StartupView, 1);
    assert_eq!(app.config.startup_view, crate::config::StartupView::Dashboard);
}

#[test]
fn dashboard_ascii_mode_emits_pure_ascii() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
    app.set_display_override(crate::config::DisplayMode::Ascii);
    app.toggle_dashboard();
    let screen = draw(&mut app);
    assert!(screen.contains("Performance"), "{screen}");
    assert!(
        screen.chars().all(|c| c == '\n' || c.is_ascii()),
        "non-ASCII character leaked into ASCII Dashboard render: {screen}"
    );
}

#[test]
fn dashboard_startup_esc_ctrl_d_skin_sync_and_selected_card_surface() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.txt"), "needle in alpha\n").unwrap();
    let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();

    // Simulate startup Dashboard (where dash_return is None): Esc must still exit to Files Split!
    app.switch_source(0, Source::Dashboard).unwrap();
    app.layout = Layout::Full;
    assert!(app.dash_return.is_none());
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.panels[0].provider.source(), Source::Files);
    assert_eq!(app.layout, Layout::Split);

    // Ctrl+D toggles Dashboard open from any panel, and Ctrl+D again returns.
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    app.handle_key(ctrl_d);
    assert_eq!(app.panels[0].provider.source(), Source::Dashboard);
    assert_eq!(app.layout, Layout::Full);

    // Ctrl+T while on Dashboard immediately updates the System Status card's Skin label!
    let ctrl_t = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
    let s_rusty = draw(&mut app);
    assert!(s_rusty.contains("Skin: Rusty"), "{s_rusty}");
    app.handle_key(ctrl_t);
    let s_classic = draw(&mut app);
    assert!(s_classic.contains("Skin: Classic"), "{s_classic}");
    app.handle_key(ctrl_t);
    let s_light = draw(&mut app);
    assert!(s_light.contains("Skin: Light"), "{s_light}");
    app.handle_key(ctrl_t);
    let s_black = draw(&mut app);
    assert!(s_black.contains("Skin: Black"), "{s_black}");

    // Across all 4 skins, every interior cell of the selected card must keep `theme.cursor.bg`
    // (no `ground.bg` divider trenches and no `title_active.bg` pill cutouts).
    for _ in 0..4 {
        let mut term = Terminal::new(TestBackend::new(132, 40)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let card_rect = app.hit.dash_cards[app.panels[0].cursor];
        let expected_bg = app.theme.cursor.bg.unwrap();
        let buf = term.backend().buffer();
        for y in (card_rect.y + 1)..(card_rect.bottom() - 1) {
            for x in (card_rect.x + 1)..(card_rect.right() - 1) {
                assert_eq!(
                    buf[(x, y)].bg,
                    expected_bg,
                    "skin {} leaked bg {:?} (expected {:?}) inside selected card at ({x},{y})",
                    app.theme.name,
                    buf[(x, y)].bg,
                    expected_bg
                );
            }
        }
        app.handle_key(ctrl_t);
    }

    // Run a real search and confirm the match count propagates onto the Dashboard Search card.
    app.handle_key(ctrl_d); // return to Files
    let mut spec = crate::provider::find::SearchSpec::new(dir.path().to_path_buf());
    spec.query = "needle".into();
    app.try_start_search(0, spec).unwrap();
    for _ in 0..40 {
        app.tick();
        if !app.panels[0].provider.streaming() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    app.handle_key(ctrl_d); // toggle back to Dashboard
    let s_after_search = draw(&mut app);
    assert!(
        s_after_search.contains("last: needle") && s_after_search.contains("1 match"),
        "{s_after_search}"
    );
}
