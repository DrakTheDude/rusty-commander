//! The headline bar when there is no news: a ticker. It never leaves the screen, so the
//! panels never jump when a job starts or a verdict fades.
//!
//! The look is a headline: the info item sits on a band of the accent colour, fading in and
//! out with shade blocks (`░▒▓ … ▓▒░`), and `░▒▓▒░` divides the items after it.
//!
//! What it carries, in order: who and where (app, host, uptime, date), anything missing on
//! this machine (red: no Docker, no sudo), then hints for the panel you are in and the keys
//! the F-key bar cannot show (Ctrl+F, Ctrl+O, Alt+F8). It scrolls, or with the Headline
//! setting on "still", shows one item at a time.

use std::time::Duration;

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::caps::{Cap, Caps};
use crate::provider::Source;
use crate::theme::Theme;

/// Opens and closes the info block.
pub const FADE_IN: &str = "░▒▓";
pub const FADE_OUT: &str = "▓▒░";
/// Between items.
pub const SEP: &str = "░▒▓▒░";
/// One character every this often when scrolling.
pub const STEP: Duration = Duration::from_millis(120);
/// How long each item stays when still.
pub const HOLD: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Info,
    Hint,
    Warn,
    Bad,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seg {
    pub text: String,
    pub kind: Kind,
}

fn seg(text: impl Into<String>, kind: Kind) -> Seg {
    Seg {
        text: text.into(),
        kind,
    }
}

/// Hints for the panel in front of you. Keys the F-key bar already labels are not repeated.
pub fn hints(src: Source) -> &'static [&'static str] {
    match src {
        Source::Dashboard => &[
            "Arrows or Tab select a card · Enter or click opens that panel",
            "F5 refreshes · F2 switches panel · Ctrl+D or Esc returns",
        ],
        Source::Files => &[
            "Ctrl+F finds files below this folder",
            "Insert marks files; + marks by pattern; F5 F6 F8 take them all",
            "Type `bg <cmd>` for a background shell job that survives Ctrl+Q",
            "F10 filters this panel as you type",
            "F9 gives the panel the width and a live details pane",
        ],
        Source::Jobs => &[
            "Durable jobs survive Ctrl+Q and SSH disconnects",
            "F3 views shell job logs; Enter jumps to transfer destinations",
            "F8 cancels a running job (arms first) or removes a finished one; F7 clears done",
        ],
        Source::Network => &[
            "F4 toggles active/all interfaces; F5 mounts a share (\\\\server\\share)",
            "F6 probes reachability & shares; F7 pings the selected host or gateway",
            "F9 Detail draws live 2-minute RX/TX graphs on interfaces",
            "Enter opens SSH hosts or shares in Files; F8 unmounts or forgets a share",
        ],
        Source::Apps => &[
            "Enter runs an app",
            "F4 edits a launcher through your own copy",
        ],
        Source::Services => &[
            "Enter shows a service's logs",
            "F4 edits a unit through an override, never the vendor file",
        ],
        Source::Containers => &[
            "Enter on a project opens it; Backspace goes back",
            "Enter on a container shows its logs; F4 opens a shell inside",
        ],
        Source::Kubernetes => &[
            "Enter drills into contexts / namespaces / workloads, or tails pod logs",
            "Backspace goes up a level; F4 toggles All Pods or opens a pod shell",
            "F5 scales replicas; F6 restarts a rollout; F7 shows events or previous logs",
            "F8 deletes a pod or scales a workload to 0 (arms first)",
        ],
        Source::Processes => &[
            "F8 asks a process to stop; F7 forces it",
            "F6 changes the sort; F4 shows only yours",
        ],
        Source::Performance => &["F9 Detail draws two minutes of the selected resource"],
        Source::Agent => &[
            "Type below and press Enter to chat; Tab switches panels",
            "F5 picks a model; F4 starts a new chat; Ctrl+K compacts older tool outputs",
            "Ctrl+Y copies last code block or reply; Ctrl+E/X recalls previous prompts",
            "F7 benchmarks the active model; F9 shows live GPU, tok/s graph & results",
            "F8 or Ctrl+C stops a streaming reply or benchmark",
        ],
        Source::Find => &[
            "F3 views at matched line · F4 edits at line · F5 ByFile/Matches · F7 new search · F9 context preview",
        ],
    }
}

const GENERAL: [&str; 4] = [
    "Ctrl+O hides the panels for your shell; Ctrl+D comes back",
    "Ctrl+E brings back the last command; Alt+F8 lists them all",
    "Ctrl+S settings",
    "Ctrl+Q quits",
];

/// Compact human-readable uptime (`14d 1h` or `3h 7m`), shared by the ticker and System Status.
pub fn format_uptime(u: Duration) -> String {
    let m = u.as_secs() / 60;
    let (d, h, m) = (m / 1440, m / 60 % 24, m % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else {
        format!("{h}h {m}m")
    }
}

/// Who and where, as one item.
pub fn info(host: &str, uptime: Option<Duration>, now: &str) -> String {
    let mut s = format!("rusty-commander {}", env!("CARGO_PKG_VERSION"));
    if !host.is_empty() {
        s.push_str(&format!(" · {host}"));
    }
    if let Some(u) = uptime {
        s.push_str(&format!(" · up {}", format_uptime(u)));
    }
    s.push_str(&format!(" · {now}"));
    s
}

pub fn segments(info_line: String, caps: &Caps, src: Source) -> Vec<Seg> {
    let mut out = vec![seg(info_line, Kind::Info)];
    for (name, cap) in caps.list() {
        match cap {
            Cap::Missing(why) => out.push(seg(format!("✗ {name}: {why}"), Kind::Bad)),
            Cap::Warn(why) => out.push(seg(format!("! {name}: {why}"), Kind::Warn)),
            _ => {}
        }
    }
    out.extend(hints(src).iter().map(|h| seg(*h, Kind::Hint)));
    if src != Source::Agent && !matches!(caps.llm, Cap::Missing(_)) {
        out.push(seg("Ctrl+A asks Rusty about the selected item", Kind::Hint));
    }
    out.extend(GENERAL.iter().map(|h| seg(*h, Kind::Hint)));
    out
}

fn style_of(kind: Kind, t: &Theme) -> Style {
    let fg = |s: Style| t.news.fg(s.fg.unwrap_or_default());
    match kind {
        Kind::Info => t.news,
        Kind::Hint => t.news_dim,
        Kind::Warn => fg(t.warn),
        Kind::Bad => fg(t.bad),
    }
}

/// The headline label: text on a solid band of the accent colour, which the fades lead into.
fn band(t: &Theme) -> Style {
    Style::new()
        .fg(t.news.bg.unwrap_or_default())
        .bg(t.news_accent.fg.unwrap_or_default())
        .add_modifier(ratatui::style::Modifier::BOLD)
}

/// One full loop of the ticker as styled characters: `░▒▓ info ▓▒░   a   ░▒▓▒░   b …`.
fn tape(segs: &[Seg], t: &Theme) -> Vec<(char, Style)> {
    let (fade_in, fade_out, sep) = if t.ascii {
        (".==", "==.", ".=.")
    } else if t.limited_font {
        ("░▒█", "█▒░", "░▒░")
    } else {
        (FADE_IN, FADE_OUT, SEP)
    };
    let mut out = Vec::new();
    let mut put = |s: &str, st: Style| out.extend(s.chars().map(|c| (c, st)));
    for (i, s) in segs.iter().enumerate() {
        if i == 0 {
            put(fade_in, t.news_accent);
            let shown = t.safe_text(&s.text);
            put(&format!(" {shown} "), band(t));
            put(fade_out, t.news_accent);
        } else {
            let shown = t.safe_text(&s.text);
            put(&shown, style_of(s.kind, t));
        }
        put("   ", t.news);
        // The info block's own frame already divides it from the first item.
        if i > 0 && i + 1 < segs.len() {
            put(sep, t.news_accent);
            put("   ", t.news);
        }
    }
    out
}

/// The ticker scrolled `step` characters to the left, `width` wide, wrapping around.
pub fn scrolling(segs: &[Seg], width: usize, step: usize, t: &Theme) -> Line<'static> {
    let tape = tape(segs, t);
    if tape.is_empty() || width == 0 {
        return Line::default();
    }
    let start = step % tape.len();
    let chars = (0..width).map(|i| tape[(start + i) % tape.len()]);
    // Merge runs of the same style back into spans.
    let mut spans: Vec<Span> = Vec::new();
    let mut run = String::new();
    let mut cur: Option<Style> = None;
    for (c, st) in chars {
        if cur.is_some_and(|s| s != st) {
            spans.push(Span::styled(
                std::mem::take(&mut run),
                cur.unwrap_or_default(),
            ));
        }
        cur = Some(st);
        run.push(c);
    }
    spans.push(Span::styled(run, cur.unwrap_or_default()));
    Line::from(spans)
}

/// One item at a time, between the fades, centred: `░▒▓  text  ▓▒░`.
pub fn still(segs: &[Seg], width: usize, which: usize, t: &Theme) -> Line<'static> {
    let Some(s) = segs.get(which % segs.len().max(1)) else {
        return Line::default();
    };
    let (fade_in, fade_out) = if t.ascii {
        (".==", "==.")
    } else if t.limited_font {
        ("░▒█", "█▒░")
    } else {
        (FADE_IN, FADE_OUT)
    };
    let body = fade_in.chars().count() + fade_out.chars().count() + 4;
    let room = width.saturating_sub(body);
    let raw = t.safe_text(&s.text);
    let text: String = if raw.chars().count() > room {
        let ell = if t.ascii { '.' } else { '…' };
        raw.chars()
            .take(room.saturating_sub(1))
            .chain([ell])
            .collect()
    } else {
        raw
    };
    let used = body + text.chars().count();
    let pad = " ".repeat(width.saturating_sub(used) / 2);
    // The info item is the headline label; the rest keep their own colours inside the fades.
    let inner = if s.kind == Kind::Info {
        band(t)
    } else {
        style_of(s.kind, t)
    };
    Line::from(vec![
        Span::styled(pad, t.news),
        Span::styled(fade_in, t.news_accent),
        Span::styled(format!("  {text}  "), inner),
        Span::styled(fade_out, t.news_accent),
    ])
}

pub fn hostname() -> String {
    let mut buf = [0 as libc::c_char; 256];
    // SAFETY: `buf` is a writable NUL-bounded buffer of `buf.len()` bytes.
    if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) } == 0 {
        buf[buf.len() - 1] = 0;
        // SAFETY: NUL termination guaranteed above.
        let s = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return crate::provider::sanitize(trimmed);
        }
    }
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| crate::provider::sanitize(h.trim()))
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn read_os_uptime() -> Option<Duration> {
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut boottime: libc::timeval = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::timeval>();
    // SAFETY: valid sysctl MIB and writable `boottime` buffer.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut boottime as *mut libc::timeval).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let boot = u64::try_from(boottime.tv_sec).ok()?;
    Some(Duration::from_secs(now.saturating_sub(boot)))
}

#[cfg(not(target_os = "macos"))]
fn read_os_uptime() -> Option<Duration> {
    let t = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = t.split_whitespace().next()?.parse().ok()?;
    Some(Duration::from_secs_f64(secs))
}

/// Host uptime computed from a one-time boot anchor + monotonic `Instant::elapsed()`
/// (zero `/proc/uptime` or `sysctl` syscalls during 8.33 Hz ticker redraws).
pub fn uptime() -> Option<Duration> {
    use std::sync::OnceLock;
    use std::time::Instant;
    static ANCHOR: OnceLock<Option<(Instant, Duration)>> = OnceLock::new();
    let anchor = ANCHOR.get_or_init(|| read_os_uptime().map(|u| (Instant::now(), u)));
    anchor.map(|(t0, u0)| u0 + t0.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn missing_pieces_come_right_after_the_info_and_in_red() {
        let caps = Caps {
            sudo: Cap::Ok("x".into()),
            systemd: Cap::Ok("x".into()),
            docker: Cap::Missing("Docker is not running".into()),
            llm: Cap::Ok("x".into()),
            k8s: Cap::Missing("kubectl is not installed".into()),
        };
        let s = segments("drax".into(), &caps, Source::Files);
        assert_eq!(s[1].kind, Kind::Bad);
        assert!(s[1].text.contains("docker: Docker is not running"));
        assert!(s.iter().any(|x| x.text.contains("Ctrl+F")), "Files hints");
        let s = segments("drax".into(), &caps, Source::Processes);
        assert!(
            !s.iter().any(|x| x.text.contains("Ctrl+F finds")),
            "hints follow the panel"
        );
    }

    #[test]
    fn the_tape_scrolls_and_wraps_at_a_fixed_width() {
        let t = Theme::rusty();
        let segs = vec![seg("hello", Kind::Info), seg("tip", Kind::Hint)];
        let a = scrolling(&segs, 30, 0, &t);
        assert!(text(&a).starts_with("░▒▓ hello ▓▒░"), "{}", text(&a));
        let b = scrolling(&segs, 30, 2, &t);
        assert_eq!(text(&b).chars().count(), 30, "always the full width");
        assert!(text(&b).starts_with("▓ hello"), "{}", text(&b));
        let len = tape(&segs, &t).len();
        assert_eq!(
            text(&scrolling(&segs, 30, len, &t)),
            text(&a),
            "a full loop is a loop"
        );
        let three = vec![
            seg("hello", Kind::Info),
            seg("a", Kind::Hint),
            seg("b", Kind::Hint),
        ];
        let l = text(&scrolling(&three, 80, 0, &t));
        assert!(l.contains("a   ░▒▓▒░   b"), "{l}");
        assert!(
            !l.contains("▓▒░   ░▒▓▒░"),
            "no double divider after the label: {l}"
        );
    }

    #[test]
    fn still_mode_frames_one_item() {
        let t = Theme::rusty();
        let segs = vec![seg("one", Kind::Info), seg("two", Kind::Hint)];
        let l = text(&still(&segs, 40, 1, &t));
        assert!(l.contains("░▒▓  two  ▓▒░"), "{l}");
    }

    #[test]
    fn uptime_reads_like_a_person_says_it() {
        let s = info(
            "box",
            Some(Duration::from_secs(3 * 3600 + 7 * 60)),
            "Fri 20 Nov",
        );
        assert!(s.ends_with("· box · up 3h 7m · Fri 20 Nov"), "{s}");
        let s = info("", Some(Duration::from_secs(2 * 86400 + 3600)), "x");
        assert!(s.contains("up 2d 1h"), "{s}");
    }
}
