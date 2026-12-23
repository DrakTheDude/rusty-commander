//! Colours by *role*, not by value.
//!
//! Widgets ask for `theme.armed`, never for `Color::Red`. A new skin is a new constructor here;
//! nothing downstream changes. Semantic roles keep their meaning in every skin: `ok` is healthy,
//! `bad` and `armed` are danger, and the accent (borders, cursor) never signals state.

use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::BorderType;

/// Terminal color depth detected from `$TERM` / `$COLORTERM` / `$WT_SESSION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorCaps {
    /// 24-bit RGB (`COLORTERM=truecolor|24bit`, Windows Terminal, Kitty, Ghostty, etc.).
    TrueColor,
    /// 256-color indexed palette (`TERM=*-256color`, tmux/screen/SSH without `COLORTERM`).
    Color256,
    /// 16-color basic ANSI (`TERM=linux`, `vt100`, `vt220`, serial/IPMI consoles).
    Ansi16,
}

/// Terminal rendering capabilities used to pick safe palettes and glyphs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermCaps {
    pub colors: ColorCaps,
    /// True on Linux virtual consoles (`TERM=linux`) and legacy VT/serial TTYs whose PSF
    /// fonts lack Braille (`U+2800..`), eighth-block meters (`▏..▉`), `▓`, and quadrant blocks.
    pub limited_font: bool,
    /// True when pure 7-bit ASCII is requested (`--ascii`, `DisplayMode::Ascii`, or non-UTF-8 locale).
    pub ascii: bool,
    /// True on macOS built-in `Terminal.app` (`TERM_PROGRAM=Apple_Terminal`), where CoreText
    /// renders `▁..▇` lower blocks with a 2px descender gap; Rich graphs use solid background cells
    /// instead to avoid horizontal seams and uneven bottom rows.
    pub solid_graph_cells: bool,
}

impl TermCaps {
    pub const fn full() -> Self {
        Self {
            colors: ColorCaps::TrueColor,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    pub const fn linux_console() -> Self {
        Self {
            colors: ColorCaps::Ansi16,
            limited_font: true,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    pub const fn ascii_console() -> Self {
        Self {
            colors: ColorCaps::Ansi16,
            limited_font: true,
            ascii: true,
            solid_graph_cells: false,
        }
    }

    pub fn summary(self) -> &'static str {
        if self.ascii {
            "ASCII"
        } else {
            match (self.colors, self.limited_font) {
                (ColorCaps::TrueColor, _) => "TrueColor",
                (ColorCaps::Color256, _) => "256-color",
                (ColorCaps::Ansi16, true) => "16-color VT",
                (ColorCaps::Ansi16, false) => "16-color",
            }
        }
    }

    /// Resolve the effective capabilities given a configured/CLI `DisplayMode`.
    pub fn resolve(self, mode: crate::config::DisplayMode) -> Self {
        use crate::config::DisplayMode;
        match mode {
            DisplayMode::Auto => self,
            DisplayMode::TrueColor => Self {
                solid_graph_cells: self.solid_graph_cells,
                ..Self::full()
            },
            DisplayMode::Color256 => Self {
                colors: ColorCaps::Color256,
                limited_font: false,
                ascii: false,
                solid_graph_cells: self.solid_graph_cells,
            },
            DisplayMode::Ansi16 => Self::linux_console(),
            DisplayMode::Ascii => Self::ascii_console(),
        }
    }

    /// Detect capabilities from the current process environment (returns `full()` in unit tests
    /// so test output stays deterministic regardless of the host's `$TERM`).
    pub fn detect() -> Self {
        if cfg!(test) {
            return Self::full();
        }
        let locale = std::env::var("LC_ALL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("LC_CTYPE").ok().filter(|s| !s.trim().is_empty()))
            .or_else(|| std::env::var("LANG").ok().filter(|s| !s.trim().is_empty()));
        Self::from_env_locale(
            std::env::var("TERM").ok().as_deref(),
            std::env::var("COLORTERM").ok().as_deref(),
            std::env::var("TERM_PROGRAM").ok().as_deref(),
            std::env::var_os("WT_SESSION").is_some(),
            locale.as_deref(),
        )
    }

    #[cfg(test)]
    pub fn from_env(
        term: Option<&str>,
        colorterm: Option<&str>,
        term_program: Option<&str>,
        wt_session: bool,
    ) -> Self {
        Self::from_env_locale(term, colorterm, term_program, wt_session, None)
    }

    pub fn from_env_locale(
        term: Option<&str>,
        colorterm: Option<&str>,
        term_program: Option<&str>,
        wt_session: bool,
        locale: Option<&str>,
    ) -> Self {
        let term_lc = term.unwrap_or("").trim().to_ascii_lowercase();
        let ct_lc = colorterm.unwrap_or("").trim().to_ascii_lowercase();
        let tp_lc = term_program.unwrap_or("").trim().to_ascii_lowercase();
        let non_utf8_locale = locale
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|l| !l.to_ascii_lowercase().contains("utf"));

        // Linux kernel VT (`tty1`..`tty6`) and serial/legacy VTs: 16 ANSI colors + limited PSF font.
        let mut caps = if term_lc == "linux"
            || term_lc == "dumb"
            || term_lc == "cons25"
            || term_lc == "ansi"
            || term_lc.starts_with("vt1")
            || term_lc.starts_with("vt2")
            || term_lc.starts_with("vt5")
        {
            Self::linux_console()
        } else if ct_lc == "truecolor"
            || ct_lc == "24bit"
            || wt_session
            || term_lc.contains("direct")
            || term_lc.contains("kitty")
            || term_lc.contains("ghostty")
            || term_lc.contains("wezterm")
            || term_lc.contains("alacritty")
            || matches!(
                tp_lc.as_str(),
                "iterm.app" | "wezterm" | "vscode" | "ghostty" | "alacritty" | "hyper"
            )
        {
            Self::full()
        } else if term_lc.contains("256color")
            || term_lc.starts_with("xterm")
            || term_lc.starts_with("screen")
            || term_lc.starts_with("tmux")
            || term_lc.starts_with("rxvt")
        {
            Self {
                colors: ColorCaps::Color256,
                limited_font: false,
                ascii: false,
                solid_graph_cells: false,
            }
        } else if term_lc.is_empty() {
            Self::linux_console()
        } else {
            Self {
                colors: ColorCaps::Ansi16,
                limited_font: false,
                ascii: false,
                solid_graph_cells: false,
            }
        };

        if tp_lc == "apple_terminal" {
            caps.solid_graph_cells = true;
        }
        if non_utf8_locale {
            caps.limited_font = true;
            caps.ascii = true;
        }
        caps
    }
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub name: &'static str,
    /// The ground everything sits on. Matches the terminal's own background where we can.
    pub ground: Style,
    /// Panel body text.
    pub panel: Style,
    pub border: Style,
    pub border_active: Style,
    pub border_type: BorderType,
    pub border_type_active: BorderType,
    /// Panel title of the active panel.
    pub title_active: Style,
    /// Column titles.
    pub header: Style,
    /// The selected row in the active panel.
    pub cursor: Style,
    pub dir: Style,
    pub exec: Style,
    pub link: Style,
    pub dim: Style,
    /// Semantic state. Never reused as decoration.
    pub ok: Style,
    pub warn: Style,
    pub bad: Style,
    /// A destructive verb is armed: the row and its key both wear this.
    pub armed: Style,
    pub menu_bar: Style,
    /// The news bar: running jobs and fresh verdicts.
    pub news: Style,
    pub news_accent: Style,
    pub news_dim: Style,
    /// Approval / delete gate attention bar: bold dark text on safety yellow, and diagonal yellow/black stripes.
    pub gate_band: Style,
    pub gate_stripe: Style,
    /// A row with a job running on it: dimmed, ignores keys until the job lands.
    pub busy: Style,
    /// A marked row (Insert): bright yellow, as NC marked them.
    pub marked: Style,
    pub key_num: Style,
    pub key_label: Style,
    /// A key the current target cannot use (withheld, not offered then refused).
    pub key_disabled: Style,
    pub cmdline: Style,
    pub message: Style,
    pub error: Style,
    pub popup: Style,
    pub popup_border: Style,
    /// Labels in key/value detail views on panels. Foreground only: sits on panel ground.
    pub label: Style,
    /// Foreground-only styles for popups (dark-friendly on Rusty, high-contrast on Classic's gray popup).
    pub popup_label: Style,
    pub popup_dim: Style,
    pub popup_ok: Style,
    pub popup_warn: Style,
    pub popup_bad: Style,
    /// IDE-style syntax highlighting roles (foreground only: inherit panel/popup ground).
    pub syn_keyword: Style,
    pub syn_string: Style,
    pub syn_comment: Style,
    pub syn_number: Style,
    pub syn_type: Style,
    pub syn_func: Style,
    pub syn_var: Style,
    /// Whether `popup` uses a dark background (safe for foreground-only syntax colors).
    pub popup_dark: bool,
    /// True for light-canvas themes (e.g. `Light` / Paper) where shadows/scrims tint darker grey.
    pub light_bg: bool,
    /// Optional subtle alternating-row background tint used on listings when `rich` is enabled.
    pub zebra_bg: Option<Color>,
    /// True when `UiStyle::Rich` is active on a capable terminal (shadows, gradients, zebra, transitions).
    pub rich: bool,
    /// True on Linux virtual consoles (`TERM=linux`) whose PSF font lacks Braille & eighth-blocks.
    pub limited_font: bool,
    /// True when pure 7-bit ASCII output is enabled (`--ascii`, `DisplayMode::Ascii`, or `LANG=C`).
    pub ascii: bool,
    /// True on macOS `Terminal.app` to draw Rich graph bars with solid background cells (no block seams).
    pub solid_graph_cells: bool,
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

impl Theme {
    pub const ALL: [fn() -> Theme; 4] = [Theme::rusty, Theme::classic, Theme::light, Theme::black];

    /// Look a skin up by name, adapted for the terminal's color depth and console font limits.
    /// Accepts `"ubuntu"` as an alias for `"Rusty"`, `"white"`/`"paper"` for `"Light"`,
    /// and `"noir"`/`"oled"`/`"dark"` for `"Black"`.
    pub fn by_name_for(name: &str, caps: TermCaps) -> Option<Theme> {
        if name.eq_ignore_ascii_case("Rusty") || name.eq_ignore_ascii_case("Ubuntu") {
            Some(Self::rusty_for(caps))
        } else if name.eq_ignore_ascii_case("Classic") {
            Some(Self::classic_for(caps))
        } else if name.eq_ignore_ascii_case("Light")
            || name.eq_ignore_ascii_case("White")
            || name.eq_ignore_ascii_case("Paper")
        {
            Some(Self::light_for(caps))
        } else if name.eq_ignore_ascii_case("Black")
            || name.eq_ignore_ascii_case("Noir")
            || name.eq_ignore_ascii_case("OLED")
            || name.eq_ignore_ascii_case("Dark")
        {
            Some(Self::black_for(caps))
        } else {
            None
        }
    }

    /// Rusty skin adapted to the detected terminal capabilities (`TrueColor`, `Color256`, `Ansi16`).
    pub fn rusty_for(caps: TermCaps) -> Self {
        let mut t = match caps.colors {
            ColorCaps::TrueColor => Self::rusty(),
            ColorCaps::Color256 => Self::rusty_256(),
            ColorCaps::Ansi16 => Self::rusty_ansi16(),
        };
        t.limited_font = caps.limited_font || caps.ascii;
        t.ascii = caps.ascii;
        t.solid_graph_cells = caps.solid_graph_cells;
        if t.limited_font {
            t.border_type = BorderType::Plain;
            t.border_type_active = BorderType::Double;
        }
        t
    }

    /// Classic Norton Commander skin adapted for console font safety on `TERM=linux`.
    pub fn classic_for(caps: TermCaps) -> Self {
        let mut t = Self::classic();
        t.limited_font = caps.limited_font || caps.ascii;
        t.ascii = caps.ascii;
        t.solid_graph_cells = caps.solid_graph_cells;
        t
    }

    /// Light (Paper) skin adapted to the detected terminal capabilities (`TrueColor`, `Color256`, `Ansi16`).
    pub fn light_for(caps: TermCaps) -> Self {
        let mut t = match caps.colors {
            ColorCaps::TrueColor => Self::light(),
            ColorCaps::Color256 => Self::light_256(),
            ColorCaps::Ansi16 => Self::light_ansi16(),
        };
        t.limited_font = caps.limited_font || caps.ascii;
        t.ascii = caps.ascii;
        t.solid_graph_cells = caps.solid_graph_cells;
        if t.limited_font {
            t.border_type = BorderType::Plain;
            t.border_type_active = BorderType::Double;
        }
        t
    }

    /// Black (OLED / Noir) skin adapted to the detected terminal capabilities.
    pub fn black_for(caps: TermCaps) -> Self {
        let mut t = match caps.colors {
            ColorCaps::TrueColor => Self::black(),
            ColorCaps::Color256 => Self::black_256(),
            ColorCaps::Ansi16 => Self::black_ansi16(),
        };
        t.limited_font = caps.limited_font || caps.ascii;
        t.ascii = caps.ascii;
        t.solid_graph_cells = caps.solid_graph_cells;
        if t.limited_font {
            t.border_type = BorderType::Plain;
            t.border_type_active = BorderType::Double;
        }
        t
    }

    /// High-contrast dot style for the top-bar Status button chip (`key_label` background).
    /// Keeps the button's own background so the dot never punches a mismatched block into the bar.
    pub fn status_dot(&self, missing: usize, warn: usize, unknown: usize) -> Style {
        let bg = self.key_label.bg.unwrap_or(Color::Reset);
        let fg = match bg {
            Color::Rgb(r, g, b) => {
                // Choose bright vs dark semantic dot based on chip background luminance.
                let bright_chip =
                    (r as u32) * 299 + (g as u32) * 587 + (b as u32) * 114 > 128_000;
                if bright_chip {
                    if missing > 0 {
                        rgb(0x991B1B)
                    } else if warn > 0 {
                        rgb(0x9A3412)
                    } else if unknown > 0 {
                        rgb(0x4B5563)
                    } else {
                        rgb(0x14532D)
                    }
                } else if missing > 0 {
                    rgb(0xF87171)
                } else if warn > 0 {
                    rgb(0xFBBF24)
                } else if unknown > 0 {
                    rgb(0x94A3B8)
                } else {
                    rgb(0x4ADE80)
                }
            }
            Color::Indexed(idx) => {
                let dark_chip = (232..=241).contains(&idx);
                if dark_chip {
                    if missing > 0 {
                        Color::Indexed(203)
                    } else if warn > 0 {
                        Color::Indexed(221)
                    } else if unknown > 0 {
                        Color::Indexed(248)
                    } else {
                        Color::Indexed(114)
                    }
                } else if missing > 0 {
                    Color::Indexed(124)
                } else if warn > 0 {
                    Color::Indexed(130)
                } else if unknown > 0 {
                    Color::Indexed(240)
                } else {
                    Color::Indexed(22)
                }
            }
            Color::Cyan => {
                // Classic Norton Commander: green on cyan has almost zero luminance contrast,
                // so healthy uses crisp black, warnings use deep blue, and missing uses bold red.
                if missing > 0 {
                    Color::Red
                } else if warn > 0 {
                    Color::Blue
                } else if unknown > 0 {
                    Color::DarkGray
                } else {
                    Color::Black
                }
            }
            _ => {
                if missing > 0 {
                    Color::Red
                } else if warn > 0 {
                    Color::Yellow
                } else if unknown > 0 {
                    Color::DarkGray
                } else {
                    Color::Green
                }
            }
        };
        Style::new().fg(fg).bg(bg).add_modifier(Modifier::BOLD)
    }

    /// Render text safely for this theme's terminal font (`ascii` → 7-bit ASCII, `limited_font` → Linux VT PSF safe).
    pub fn safe_text(&self, text: &str) -> String {
        if self.ascii {
            ascii_safe_text(text)
        } else if self.limited_font {
            console_safe_text(text)
        } else {
            text.to_string()
        }
    }

    /// Rusty: signature deep aubergine ground, burnt-orange rules, plum cursor, warm-grey keys. Truecolor.
    pub fn rusty() -> Self {
        let ground = rgb(0x300A24); // deep aubergine ground
        let raised = rgb(0x3D1232); // bars and popups, one step up from the ground
        let news_bg = rgb(0x4A1A3E); // subtle raised ticker bar
        let orange = rgb(0xE95420); // signature Rusty orange
        let ember = rgb(0x8C3A1E); // orange at rest: inactive rules
        let plum = rgb(0x77216F); // plum active row highlight
        let text = rgb(0xEEEEEC);
        let warm_grey = rgb(0xAEA79F);
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Rusty",
            ground: on(text),
            panel: on(text),
            border: on(ember),
            border_active: on(orange),
            border_type: BorderType::Rounded,
            border_type_active: BorderType::Rounded,
            title_active: Style::new()
                .fg(rgb(0xFFFFFF))
                .bg(orange)
                .add_modifier(Modifier::BOLD),
            header: on(orange).add_modifier(Modifier::BOLD),
            cursor: Style::new().fg(rgb(0xFFFFFF)).bg(plum),
            dir: on(rgb(0xFFFFFF)).add_modifier(Modifier::BOLD),
            exec: on(rgb(0x8AE234)),
            link: on(rgb(0x34E2E2)),
            dim: on(rgb(0x8A7F86)),
            ok: on(rgb(0x8AE234)),
            warn: on(rgb(0xF6C343)),
            bad: on(rgb(0xFF5F5F)).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(rgb(0xFFFFFF))
                .bg(rgb(0xC7162B))
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(text).bg(raised),
            news: Style::new().fg(text).bg(news_bg),
            news_accent: Style::new().fg(orange).bg(news_bg),
            news_dim: Style::new().fg(warm_grey).bg(news_bg),
            gate_band: Style::new()
                .fg(rgb(0x1E1E1E))
                .bg(rgb(0xF6C343))
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(rgb(0xF6C343)).bg(rgb(0x1E1E1E)),
            busy: on(rgb(0x8A7F86)).add_modifier(Modifier::ITALIC),
            marked: on(rgb(0xFCE94F)).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(warm_grey).bg(ground),
            key_label: Style::new().fg(rgb(0x1E1E1E)).bg(warm_grey),
            key_disabled: Style::new().fg(rgb(0x8A8580)).bg(rgb(0x5A5450)),
            cmdline: on(text),
            message: on(rgb(0x8AE234)),
            error: on(rgb(0xFF5F5F)).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(text).bg(raised),
            popup_border: Style::new().fg(orange).bg(raised),
            label: Style::new().fg(warm_grey),
            popup_label: Style::new().fg(warm_grey),
            popup_dim: Style::new().fg(rgb(0x9A8B95)),
            popup_ok: Style::new().fg(rgb(0x8AE234)),
            popup_warn: Style::new().fg(rgb(0xF6C343)).add_modifier(Modifier::BOLD),
            popup_bad: Style::new().fg(rgb(0xFF5F5F)).add_modifier(Modifier::BOLD),
            syn_keyword: Style::new().fg(rgb(0xFF8AD8)).add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(rgb(0xA6E3A1)),
            syn_comment: Style::new()
                .fg(rgb(0x9A8B95))
                .add_modifier(Modifier::ITALIC),
            syn_number: Style::new().fg(rgb(0xFAB387)),
            syn_type: Style::new().fg(rgb(0x89DCEB)),
            syn_func: Style::new().fg(rgb(0x89B4FA)),
            syn_var: Style::new().fg(rgb(0xF9E2AF)),
            popup_dark: true,
            light_bg: false,
            zebra_bg: Some(rgb(0x360E2A)),
            rich: false,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Rusty skin for 256-color terminals (`xterm-256color` / `tmux` / SSH without `COLORTERM`).
    /// Closest perceptual xterm-256 match to TrueColor's dark ground, orange rules, and plum cursor
    /// without neon-purple popup clashes.
    fn rusty_256() -> Self {
        let ground = Color::Indexed(234); // deep dark ground (#1c1c1c, closest luma to #300A24)
        let raised = Color::Indexed(236); // subtle raised bars & popups (#303030)
        let news_bg = Color::Indexed(237); // subtle raised ticker (#3a3a3a)
        let orange = Color::Indexed(166); // signature Rusty orange (#d75f00, closest to #E95420)
        let ember = Color::Indexed(94); // muted ember inactive rules (#875f00, closest to #8C3A1E)
        let plum = Color::Indexed(89); // deep plum cursor (#87005f, closest to #77216F)
        let text = Color::Indexed(255);
        let warm_grey = Color::Indexed(248);
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Rusty",
            ground: on(text),
            panel: on(text),
            border: on(ember),
            border_active: on(orange),
            border_type: BorderType::Rounded,
            border_type_active: BorderType::Rounded,
            title_active: Style::new()
                .fg(Color::Indexed(255))
                .bg(orange)
                .add_modifier(Modifier::BOLD),
            header: on(orange).add_modifier(Modifier::BOLD),
            cursor: Style::new()
                .fg(Color::Indexed(255))
                .bg(plum)
                .add_modifier(Modifier::BOLD),
            dir: on(Color::Indexed(255)).add_modifier(Modifier::BOLD),
            exec: on(Color::Indexed(113)),
            link: on(Color::Indexed(80)),
            dim: on(Color::Indexed(244)),
            ok: on(Color::Indexed(113)),
            warn: on(Color::Indexed(221)),
            bad: on(Color::Indexed(203)).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(Color::Indexed(255))
                .bg(Color::Indexed(160))
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(text).bg(raised),
            news: Style::new().fg(text).bg(news_bg),
            news_accent: Style::new()
                .fg(orange)
                .bg(news_bg)
                .add_modifier(Modifier::BOLD),
            news_dim: Style::new().fg(warm_grey).bg(news_bg),
            gate_band: Style::new()
                .fg(Color::Indexed(234))
                .bg(Color::Indexed(221))
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(Color::Indexed(221)).bg(Color::Indexed(234)),
            busy: on(Color::Indexed(244)).add_modifier(Modifier::ITALIC),
            marked: on(Color::Indexed(227)).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(warm_grey).bg(ground),
            key_label: Style::new().fg(Color::Indexed(234)).bg(warm_grey),
            key_disabled: Style::new().fg(Color::Indexed(244)).bg(Color::Indexed(238)),
            cmdline: on(text),
            message: on(Color::Indexed(113)),
            error: on(Color::Indexed(203)).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(text).bg(raised),
            popup_border: Style::new().fg(orange).bg(raised),
            label: Style::new().fg(warm_grey),
            popup_label: Style::new().fg(warm_grey),
            popup_dim: Style::new().fg(Color::Indexed(245)),
            popup_ok: Style::new().fg(Color::Indexed(113)),
            popup_warn: Style::new()
                .fg(Color::Indexed(221))
                .add_modifier(Modifier::BOLD),
            popup_bad: Style::new()
                .fg(Color::Indexed(203))
                .add_modifier(Modifier::BOLD),
            syn_keyword: Style::new()
                .fg(Color::Indexed(212))
                .add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(Color::Indexed(114)),
            syn_comment: Style::new()
                .fg(Color::Indexed(245))
                .add_modifier(Modifier::ITALIC),
            syn_number: Style::new().fg(Color::Indexed(215)),
            syn_type: Style::new().fg(Color::Indexed(117)),
            syn_func: Style::new().fg(Color::Indexed(111)),
            syn_var: Style::new().fg(Color::Indexed(223)),
            popup_dark: true,
            light_bg: false,
            zebra_bg: None,
            rich: false,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Rusty skin for 16-color Linux virtual consoles (`TERM=linux`, serial/IPMI/VM TTYs):
    /// uses ANSI Yellow (`#AA5500` warm rust-orange on VGA/Linux VT) for borders & accents and
    /// Magenta for the plum cursor — avoiding bright neon `LightYellow` borders and magenta stripes.
    fn rusty_ansi16() -> Self {
        let ground = Color::Black;
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Rusty",
            ground: on(Color::White),
            panel: on(Color::White),
            border: on(Color::DarkGray),
            border_active: on(Color::Yellow),
            border_type: BorderType::Plain,
            border_type_active: BorderType::Double,
            title_active: Style::new()
                .fg(Color::White)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            header: on(Color::Yellow),
            cursor: Style::new()
                .fg(Color::White)
                .bg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            dir: on(Color::White).add_modifier(Modifier::BOLD),
            exec: on(Color::LightGreen),
            link: on(Color::LightCyan),
            dim: on(Color::Gray),
            ok: on(Color::LightGreen),
            warn: on(Color::LightYellow),
            bad: on(Color::LightRed).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(Color::White).bg(Color::Black),
            news: Style::new().fg(Color::Gray).bg(Color::Black),
            news_accent: Style::new().fg(Color::Yellow).bg(Color::Black),
            news_dim: Style::new().fg(Color::Gray).bg(Color::Black),
            gate_band: Style::new()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(Color::Yellow).bg(Color::Black),
            busy: on(Color::Gray),
            marked: on(Color::LightYellow).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(Color::Gray).bg(Color::Black),
            key_label: Style::new().fg(Color::Black).bg(Color::Gray),
            key_disabled: Style::new().fg(Color::DarkGray).bg(Color::Black),
            cmdline: on(Color::White),
            message: on(Color::LightGreen),
            error: on(Color::LightRed).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(Color::White).bg(Color::Black),
            popup_border: Style::new().fg(Color::Yellow).bg(Color::Black),
            label: Style::new().fg(Color::Gray),
            popup_label: Style::new().fg(Color::Gray),
            popup_dim: Style::new().fg(Color::Gray),
            popup_ok: Style::new().fg(Color::LightGreen),
            popup_warn: Style::new()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
            popup_bad: Style::new()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
            syn_keyword: Style::new()
                .fg(Color::LightMagenta)
                .add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(Color::LightGreen),
            syn_comment: Style::new().fg(Color::Gray),
            syn_number: Style::new().fg(Color::LightYellow),
            syn_type: Style::new().fg(Color::LightCyan),
            syn_func: Style::new().fg(Color::LightBlue),
            syn_var: Style::new().fg(Color::White),
            popup_dark: true,
            light_bg: false,
            zebra_bg: None,
            rich: false,
            limited_font: true,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// The Norton Commander look: 16 colours, blue ground, bright cyan & gold-yellow on blue.
    pub fn classic() -> Self {
        let ground = Color::Blue;
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Classic",
            ground: on(Color::LightCyan),
            panel: on(Color::LightCyan),
            border: on(Color::LightCyan),
            border_active: on(Color::White),
            border_type: BorderType::Double,
            border_type_active: BorderType::Double,
            title_active: Style::new().fg(Color::Black).bg(Color::Cyan),
            header: on(Color::LightYellow).add_modifier(Modifier::BOLD),
            cursor: Style::new().fg(Color::Black).bg(Color::Cyan),
            dir: on(Color::White).add_modifier(Modifier::BOLD),
            exec: on(Color::LightGreen),
            link: on(Color::White),
            dim: on(Color::Gray),
            ok: on(Color::LightGreen),
            warn: on(Color::LightYellow),
            bad: on(Color::LightRed).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(Color::Black).bg(Color::Cyan),
            news: Style::new().fg(Color::White).bg(Color::Black),
            // White, as the active borders and section headers: yellow means "marked" here.
            news_accent: Style::new().fg(Color::White).bg(Color::Black),
            news_dim: Style::new().fg(Color::Gray).bg(Color::Black),
            gate_band: Style::new()
                .fg(Color::Black)
                .bg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(Color::LightYellow).bg(Color::Black),
            busy: on(Color::Gray).add_modifier(Modifier::ITALIC),
            marked: on(Color::LightYellow).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(Color::White).bg(Color::Black),
            key_label: Style::new().fg(Color::Black).bg(Color::Cyan),
            key_disabled: Style::new().fg(Color::DarkGray).bg(Color::Cyan),
            cmdline: Style::new().fg(Color::Gray).bg(Color::Black),
            message: Style::new().fg(Color::LightGreen).bg(Color::Black),
            error: Style::new()
                .fg(Color::LightRed)
                .bg(Color::Black)
                .add_modifier(Modifier::BOLD),
            popup: Style::new().fg(Color::Black).bg(Color::Gray),
            popup_border: Style::new().fg(Color::White).bg(Color::Gray),
            label: Style::new().fg(Color::LightYellow),
            popup_label: Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
            popup_dim: Style::new().fg(Color::DarkGray),
            popup_ok: Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
            popup_warn: Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
            popup_bad: Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            syn_keyword: Style::new()
                .fg(Color::LightMagenta)
                .add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(Color::LightGreen),
            syn_comment: Style::new().fg(Color::Gray).add_modifier(Modifier::ITALIC),
            syn_number: Style::new().fg(Color::LightYellow),
            syn_type: Style::new().fg(Color::LightCyan),
            syn_func: Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            syn_var: Style::new().fg(Color::LightYellow),
            popup_dark: false,
            light_bg: false,
            zebra_bg: None,
            rich: false,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Light (Paper): crisp soft-white canvas, deep charcoal ink, cool-grey rules and floating white cards.
    pub fn light() -> Self {
        let ground = rgb(0xF6F7F9); // soft paper white (clean without harsh #FFFFFF glare)
        let raised = rgb(0xE6E9EF); // top menu & subtle chrome step
        let news_bg = rgb(0xDFE4EC); // quiet slate-grey headline bar
        let card = rgb(0xFFFFFF); // pure crisp white floating popups
        let ink = rgb(0x181A1F); // deep carbon ink
        let graphite = rgb(0x2B303A); // strong active border & title pill
        let border_rest = rgb(0xBCC4D0); // quiet cool-grey inactive rules
        let muted = rgb(0x5B6472); // secondary slate labels
        let cursor_bg = rgb(0xD6E0EE); // crisp mist-slate selection bar
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Light",
            ground: on(ink),
            panel: on(ink),
            border: on(border_rest),
            border_active: on(graphite),
            border_type: BorderType::Rounded,
            border_type_active: BorderType::Rounded,
            title_active: Style::new()
                .fg(rgb(0xFFFFFF))
                .bg(graphite)
                .add_modifier(Modifier::BOLD),
            header: on(rgb(0x374151)).add_modifier(Modifier::BOLD),
            cursor: Style::new()
                .fg(rgb(0x0F172A))
                .bg(cursor_bg)
                .add_modifier(Modifier::BOLD),
            dir: on(rgb(0x0D1117)).add_modifier(Modifier::BOLD),
            exec: on(rgb(0x166534)),
            link: on(rgb(0x0E7490)),
            dim: on(rgb(0x6B7280)),
            ok: on(rgb(0x15803D)),
            warn: on(rgb(0xB45309)),
            bad: on(rgb(0xB91C1C)).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(rgb(0xFFFFFF))
                .bg(rgb(0xDC2626))
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(ink).bg(raised),
            news: Style::new().fg(ink).bg(news_bg),
            news_accent: Style::new()
                .fg(graphite)
                .bg(news_bg)
                .add_modifier(Modifier::BOLD),
            news_dim: Style::new().fg(muted).bg(news_bg),
            gate_band: Style::new()
                .fg(rgb(0x1E1E1E))
                .bg(rgb(0xF59E0B))
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(rgb(0xD97706)).bg(rgb(0x1F2937)),
            busy: on(rgb(0x6B7280)).add_modifier(Modifier::ITALIC),
            marked: on(rgb(0x9A3412)).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(muted).bg(ground),
            key_label: Style::new().fg(ink).bg(rgb(0xDCE1EA)),
            key_disabled: Style::new().fg(rgb(0x9BA3B0)).bg(rgb(0xECEFF4)),
            cmdline: on(ink),
            message: on(rgb(0x15803D)),
            error: on(rgb(0xB91C1C)).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(ink).bg(card),
            popup_border: Style::new().fg(rgb(0x475569)).bg(card),
            label: Style::new().fg(muted),
            popup_label: Style::new().fg(rgb(0x334155)).add_modifier(Modifier::BOLD),
            popup_dim: Style::new().fg(rgb(0x64748B)),
            popup_ok: Style::new().fg(rgb(0x15803D)).add_modifier(Modifier::BOLD),
            popup_warn: Style::new().fg(rgb(0xB45309)).add_modifier(Modifier::BOLD),
            popup_bad: Style::new().fg(rgb(0xB91C1C)).add_modifier(Modifier::BOLD),
            syn_keyword: Style::new().fg(rgb(0x7C3AED)).add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(rgb(0x15803D)),
            syn_comment: Style::new()
                .fg(rgb(0x6B7280))
                .add_modifier(Modifier::ITALIC),
            syn_number: Style::new().fg(rgb(0xC2410C)),
            syn_type: Style::new().fg(rgb(0x0369A1)),
            syn_func: Style::new().fg(rgb(0x1D4ED8)),
            syn_var: Style::new().fg(rgb(0x92400E)),
            popup_dark: false,
            light_bg: true,
            zebra_bg: Some(rgb(0xEEF0F5)),
            rich: false,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Light skin adapted for 256-color terminals (`xterm-256color` / `tmux` / SSH).
    fn light_256() -> Self {
        let ground = Color::Indexed(255); // #eeeeee soft white
        let raised = Color::Indexed(253); // #dadada light grey chrome
        let news_bg = Color::Indexed(252); // #d0d0d0
        let card = Color::Indexed(231); // #ffffff crisp white popup
        let ink = Color::Indexed(234); // #1c1c1c deep charcoal
        let graphite = Color::Indexed(237); // #3a3a3a
        let muted = Color::Indexed(242); // #6c6c6c
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Light",
            ground: on(ink),
            panel: on(ink),
            border: on(Color::Indexed(249)),
            border_active: on(graphite),
            border_type: BorderType::Rounded,
            border_type_active: BorderType::Rounded,
            title_active: Style::new()
                .fg(card)
                .bg(graphite)
                .add_modifier(Modifier::BOLD),
            header: on(Color::Indexed(238)).add_modifier(Modifier::BOLD),
            cursor: Style::new()
                .fg(Color::Indexed(232))
                .bg(Color::Indexed(189))
                .add_modifier(Modifier::BOLD),
            dir: on(Color::Indexed(232)).add_modifier(Modifier::BOLD),
            exec: on(Color::Indexed(22)),
            link: on(Color::Indexed(24)),
            dim: on(muted),
            ok: on(Color::Indexed(28)),
            warn: on(Color::Indexed(130)),
            bad: on(Color::Indexed(124)).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(card)
                .bg(Color::Indexed(160))
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(ink).bg(raised),
            news: Style::new().fg(ink).bg(news_bg),
            news_accent: Style::new()
                .fg(graphite)
                .bg(news_bg)
                .add_modifier(Modifier::BOLD),
            news_dim: Style::new().fg(muted).bg(news_bg),
            gate_band: Style::new()
                .fg(Color::Indexed(232))
                .bg(Color::Indexed(214))
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new()
                .fg(Color::Indexed(172))
                .bg(Color::Indexed(235)),
            busy: on(muted).add_modifier(Modifier::ITALIC),
            marked: on(Color::Indexed(130)).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(muted).bg(ground),
            key_label: Style::new().fg(ink).bg(Color::Indexed(252)),
            key_disabled: Style::new().fg(Color::Indexed(246)).bg(Color::Indexed(254)),
            cmdline: on(ink),
            message: on(Color::Indexed(28)),
            error: on(Color::Indexed(124)).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(ink).bg(card),
            popup_border: Style::new().fg(Color::Indexed(240)).bg(card),
            label: Style::new().fg(muted),
            popup_label: Style::new()
                .fg(Color::Indexed(238))
                .add_modifier(Modifier::BOLD),
            popup_dim: Style::new().fg(Color::Indexed(244)),
            popup_ok: Style::new()
                .fg(Color::Indexed(28))
                .add_modifier(Modifier::BOLD),
            popup_warn: Style::new()
                .fg(Color::Indexed(130))
                .add_modifier(Modifier::BOLD),
            popup_bad: Style::new()
                .fg(Color::Indexed(124))
                .add_modifier(Modifier::BOLD),
            syn_keyword: Style::new()
                .fg(Color::Indexed(92))
                .add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(Color::Indexed(28)),
            syn_comment: Style::new()
                .fg(Color::Indexed(244))
                .add_modifier(Modifier::ITALIC),
            syn_number: Style::new().fg(Color::Indexed(166)),
            syn_type: Style::new().fg(Color::Indexed(24)),
            syn_func: Style::new().fg(Color::Indexed(26)),
            syn_var: Style::new().fg(Color::Indexed(94)),
            popup_dark: false,
            light_bg: true,
            zebra_bg: None,
            rich: false,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Light skin for 16-color ANSI consoles (`TERM=linux` / serial TTYs).
    fn light_ansi16() -> Self {
        let ground = Color::White;
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Light",
            ground: on(Color::Black),
            panel: on(Color::Black),
            border: on(Color::DarkGray),
            border_active: on(Color::Black),
            border_type: BorderType::Plain,
            border_type_active: BorderType::Double,
            title_active: Style::new()
                .fg(Color::White)
                .bg(Color::Black)
                .add_modifier(Modifier::BOLD),
            header: on(Color::Black).add_modifier(Modifier::BOLD),
            cursor: Style::new()
                .fg(Color::White)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
            dir: on(Color::Black).add_modifier(Modifier::BOLD),
            exec: on(Color::Green),
            link: on(Color::Cyan),
            dim: on(Color::DarkGray),
            ok: on(Color::Green),
            warn: on(Color::Yellow),
            bad: on(Color::Red).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(Color::Black).bg(Color::Gray),
            news: Style::new().fg(Color::Black).bg(Color::Gray),
            news_accent: Style::new()
                .fg(Color::Black)
                .bg(Color::Gray)
                .add_modifier(Modifier::BOLD),
            news_dim: Style::new().fg(Color::DarkGray).bg(Color::Gray),
            gate_band: Style::new()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(Color::Yellow).bg(Color::Black),
            busy: on(Color::DarkGray),
            marked: on(Color::Magenta).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(Color::DarkGray).bg(Color::White),
            key_label: Style::new().fg(Color::Black).bg(Color::Gray),
            key_disabled: Style::new().fg(Color::DarkGray).bg(Color::White),
            cmdline: on(Color::Black),
            message: on(Color::Green),
            error: on(Color::Red).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(Color::Black).bg(Color::White),
            popup_border: Style::new().fg(Color::Black).bg(Color::White),
            label: Style::new().fg(Color::DarkGray),
            popup_label: Style::new().fg(Color::Black).add_modifier(Modifier::BOLD),
            popup_dim: Style::new().fg(Color::DarkGray),
            popup_ok: Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
            popup_warn: Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            popup_bad: Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            syn_keyword: Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(Color::Green),
            syn_comment: Style::new().fg(Color::DarkGray),
            syn_number: Style::new().fg(Color::Red),
            syn_type: Style::new().fg(Color::Blue),
            syn_func: Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
            syn_var: Style::new().fg(Color::Black),
            popup_dark: false,
            light_bg: true,
            zebra_bg: None,
            rich: false,
            limited_font: true,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Black (OLED / Noir): deep obsidian ground, sleek gunmetal chrome, crisp silver-white ink & rules.
    pub fn black() -> Self {
        let ground = rgb(0x090A0D); // deep obsidian black (allows crisp #000000 drop shadows)
        let raised = rgb(0x13161E); // elevated gunmetal menu bar & floating modal cards
        let news_bg = rgb(0x171B24); // subtle smoked-slate headline bar
        let silver = rgb(0xE2E8F0); // razor-sharp active border & inverted title pill
        let border_rest = rgb(0x2D3340); // quiet gunmetal inactive rules
        let cursor_bg = rgb(0x242B38); // clean steel-slate active row highlight
        let text = rgb(0xE6E9EF);
        let muted = rgb(0x7D8698);
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Black",
            ground: on(text),
            panel: on(text),
            border: on(border_rest),
            border_active: on(silver),
            border_type: BorderType::Rounded,
            border_type_active: BorderType::Rounded,
            title_active: Style::new()
                .fg(ground)
                .bg(silver)
                .add_modifier(Modifier::BOLD),
            header: on(rgb(0xCBD5E1)).add_modifier(Modifier::BOLD),
            cursor: Style::new()
                .fg(rgb(0xFFFFFF))
                .bg(cursor_bg)
                .add_modifier(Modifier::BOLD),
            dir: on(rgb(0xFFFFFF)).add_modifier(Modifier::BOLD),
            exec: on(rgb(0x4ADE80)),
            link: on(rgb(0x38BDF8)),
            dim: on(rgb(0x6E7687)),
            ok: on(rgb(0x4ADE80)),
            warn: on(rgb(0xFBBF24)),
            bad: on(rgb(0xF87171)).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(rgb(0xFFFFFF))
                .bg(rgb(0xDC2626))
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(text).bg(raised),
            news: Style::new().fg(text).bg(news_bg),
            news_accent: Style::new()
                .fg(silver)
                .bg(news_bg)
                .add_modifier(Modifier::BOLD),
            news_dim: Style::new().fg(muted).bg(news_bg),
            gate_band: Style::new()
                .fg(rgb(0x090A0D))
                .bg(rgb(0xFBBF24))
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(rgb(0xFBBF24)).bg(rgb(0x090A0D)),
            busy: on(rgb(0x6E7687)).add_modifier(Modifier::ITALIC),
            marked: on(rgb(0xFDE047)).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(muted).bg(ground),
            key_label: Style::new().fg(text).bg(rgb(0x222733)),
            key_disabled: Style::new().fg(rgb(0x4B5263)).bg(rgb(0x13161E)),
            cmdline: on(text),
            message: on(rgb(0x4ADE80)),
            error: on(rgb(0xF87171)).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(text).bg(raised),
            popup_border: Style::new().fg(rgb(0x94A3B8)).bg(raised),
            label: Style::new().fg(muted),
            popup_label: Style::new()
                .fg(rgb(0xCBD5E1))
                .add_modifier(Modifier::BOLD),
            popup_dim: Style::new().fg(rgb(0x7D8698)),
            popup_ok: Style::new().fg(rgb(0x4ADE80)),
            popup_warn: Style::new()
                .fg(rgb(0xFBBF24))
                .add_modifier(Modifier::BOLD),
            popup_bad: Style::new()
                .fg(rgb(0xF87171))
                .add_modifier(Modifier::BOLD),
            syn_keyword: Style::new()
                .fg(rgb(0xC084FC))
                .add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(rgb(0x86EFAC)),
            syn_comment: Style::new()
                .fg(rgb(0x6B7280))
                .add_modifier(Modifier::ITALIC),
            syn_number: Style::new().fg(rgb(0xFDBA74)),
            syn_type: Style::new().fg(rgb(0x67E8F9)),
            syn_func: Style::new().fg(rgb(0x60A5FA)),
            syn_var: Style::new().fg(rgb(0xFDE68A)),
            popup_dark: true,
            light_bg: false,
            zebra_bg: Some(rgb(0x101319)),
            rich: false,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Black (OLED / Noir) skin adapted for 256-color terminals.
    fn black_256() -> Self {
        let ground = Color::Indexed(232); // #080808 jet black
        let raised = Color::Indexed(235); // #262626 gunmetal
        let news_bg = Color::Indexed(236); // #303030
        let silver = Color::Indexed(254); // #e4e4e4
        let text = Color::Indexed(255);
        let muted = Color::Indexed(245);
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Black",
            ground: on(text),
            panel: on(text),
            border: on(Color::Indexed(239)),
            border_active: on(silver),
            border_type: BorderType::Rounded,
            border_type_active: BorderType::Rounded,
            title_active: Style::new()
                .fg(ground)
                .bg(silver)
                .add_modifier(Modifier::BOLD),
            header: on(Color::Indexed(252)).add_modifier(Modifier::BOLD),
            cursor: Style::new()
                .fg(text)
                .bg(Color::Indexed(238))
                .add_modifier(Modifier::BOLD),
            dir: on(text).add_modifier(Modifier::BOLD),
            exec: on(Color::Indexed(114)),
            link: on(Color::Indexed(81)),
            dim: on(muted),
            ok: on(Color::Indexed(114)),
            warn: on(Color::Indexed(221)),
            bad: on(Color::Indexed(203)).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(text)
                .bg(Color::Indexed(160))
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(text).bg(raised),
            news: Style::new().fg(text).bg(news_bg),
            news_accent: Style::new()
                .fg(silver)
                .bg(news_bg)
                .add_modifier(Modifier::BOLD),
            news_dim: Style::new().fg(muted).bg(news_bg),
            gate_band: Style::new()
                .fg(ground)
                .bg(Color::Indexed(221))
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(Color::Indexed(221)).bg(ground),
            busy: on(muted).add_modifier(Modifier::ITALIC),
            marked: on(Color::Indexed(227)).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(muted).bg(ground),
            key_label: Style::new().fg(text).bg(Color::Indexed(237)),
            key_disabled: Style::new().fg(Color::Indexed(241)).bg(raised),
            cmdline: on(text),
            message: on(Color::Indexed(114)),
            error: on(Color::Indexed(203)).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(text).bg(raised),
            popup_border: Style::new().fg(Color::Indexed(248)).bg(raised),
            label: Style::new().fg(muted),
            popup_label: Style::new()
                .fg(Color::Indexed(252))
                .add_modifier(Modifier::BOLD),
            popup_dim: Style::new().fg(muted),
            popup_ok: Style::new().fg(Color::Indexed(114)),
            popup_warn: Style::new()
                .fg(Color::Indexed(221))
                .add_modifier(Modifier::BOLD),
            popup_bad: Style::new()
                .fg(Color::Indexed(203))
                .add_modifier(Modifier::BOLD),
            syn_keyword: Style::new()
                .fg(Color::Indexed(177))
                .add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(Color::Indexed(114)),
            syn_comment: Style::new()
                .fg(Color::Indexed(244))
                .add_modifier(Modifier::ITALIC),
            syn_number: Style::new().fg(Color::Indexed(215)),
            syn_type: Style::new().fg(Color::Indexed(117)),
            syn_func: Style::new().fg(Color::Indexed(111)),
            syn_var: Style::new().fg(Color::Indexed(223)),
            popup_dark: true,
            light_bg: false,
            zebra_bg: None,
            rich: false,
            limited_font: false,
            ascii: false,
            solid_graph_cells: false,
        }
    }

    /// Black (Noir) skin for 16-color consoles (`TERM=linux` / serial TTYs).
    fn black_ansi16() -> Self {
        let ground = Color::Black;
        let on = |fg: Color| Style::new().fg(fg).bg(ground);
        Self {
            name: "Black",
            ground: on(Color::White),
            panel: on(Color::White),
            border: on(Color::DarkGray),
            border_active: on(Color::White),
            border_type: BorderType::Plain,
            border_type_active: BorderType::Double,
            title_active: Style::new()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
            header: on(Color::White).add_modifier(Modifier::BOLD),
            cursor: Style::new()
                .fg(Color::Black)
                .bg(Color::Gray)
                .add_modifier(Modifier::BOLD),
            dir: on(Color::White).add_modifier(Modifier::BOLD),
            exec: on(Color::LightGreen),
            link: on(Color::LightCyan),
            dim: on(Color::DarkGray),
            ok: on(Color::LightGreen),
            warn: on(Color::LightYellow),
            bad: on(Color::LightRed).add_modifier(Modifier::BOLD),
            armed: Style::new()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
            menu_bar: Style::new().fg(Color::White).bg(Color::Black),
            news: Style::new().fg(Color::Gray).bg(Color::Black),
            news_accent: Style::new()
                .fg(Color::White)
                .bg(Color::Black)
                .add_modifier(Modifier::BOLD),
            news_dim: Style::new().fg(Color::DarkGray).bg(Color::Black),
            gate_band: Style::new()
                .fg(Color::Black)
                .bg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
            gate_stripe: Style::new().fg(Color::LightYellow).bg(Color::Black),
            busy: on(Color::DarkGray),
            marked: on(Color::LightYellow).add_modifier(Modifier::BOLD),
            key_num: Style::new().fg(Color::Gray).bg(Color::Black),
            key_label: Style::new().fg(Color::Black).bg(Color::Gray),
            key_disabled: Style::new().fg(Color::DarkGray).bg(Color::Black),
            cmdline: on(Color::White),
            message: on(Color::LightGreen),
            error: on(Color::LightRed).add_modifier(Modifier::BOLD),
            popup: Style::new().fg(Color::White).bg(Color::Black),
            popup_border: Style::new().fg(Color::White).bg(Color::Black),
            label: Style::new().fg(Color::Gray),
            popup_label: Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            popup_dim: Style::new().fg(Color::Gray),
            popup_ok: Style::new().fg(Color::LightGreen),
            popup_warn: Style::new()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
            popup_bad: Style::new()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
            syn_keyword: Style::new()
                .fg(Color::LightMagenta)
                .add_modifier(Modifier::BOLD),
            syn_string: Style::new().fg(Color::LightGreen),
            syn_comment: Style::new().fg(Color::Gray),
            syn_number: Style::new().fg(Color::LightYellow),
            syn_type: Style::new().fg(Color::LightCyan),
            syn_func: Style::new().fg(Color::LightBlue),
            syn_var: Style::new().fg(Color::White),
            popup_dark: true,
            light_bg: false,
            zebra_bg: None,
            rich: false,
            limited_font: true,
            ascii: false,
            solid_graph_cells: false,
        }
    }
}

/// Pure 7-bit ASCII fallback for serial lines, IPMI SOL, non-UTF-8 (`LANG=C`) locales, or `--ascii`.
pub fn ascii_safe_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '█' => out.push('#'),
            '▓' | '▒' | '▍' | '▌' | '▋' | '▊' | '▉' => out.push('='),
            '░' | '▏' | '▎' => out.push('.'),
            '─' | '═' | '—' | '–' => out.push('-'),
            '│' | '║' => out.push('|'),
            '┌' | '┐' | '└' | '┘' | '╔' | '╗' | '╚' | '╝' | '╭' | '╮' | '╰' | '╯' => {
                out.push('+')
            }
            '●' | '✓' => out.push('*'),
            '○' | '·' | '•' => out.push('.'),
            '✗' | '×' => out.push('x'),
            '≡' => out.push('='),
            '►' | '»' | '▸' | '›' | '↪' => out.push('>'),
            '◄' => out.push('<'),
            '→' => out.push_str("->"),
            '←' => out.push_str("<-"),
            '↑' => out.push('^'),
            '↓' => out.push('v'),
            '…' => out.push_str("..."),
            '°' => {}
            '≥' => out.push_str(">="),
            '≤' => out.push_str("<="),
            '±' => out.push_str("+/-"),
            '≈' => out.push('~'),
            '“' | '”' => out.push('"'),
            '‘' | '’' => out.push('\''),
            '▗' | '▛' | '▘' | '▟' => out.push('/'),
            other if other.is_ascii() => out.push(other),
            _ => out.push('?'),
        }
    }
    out
}

/// Replace glyphs missing from Linux kernel console PSF fonts (`Lat15-Fixed16` / `Uni2-Fixed16`)
/// with clean equivalents that exist in every Linux VT font (`█`, `▒`, `░`, ASCII).
pub fn console_safe_text(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '▓' => '▒',
            '▍' | '▌' | '▋' | '▊' | '▉' => '▒',
            '▏' | '▎' => '░',
            '►' | '»' | '▸' | '›' | '↪' => '>',
            '◄' => '<',
            '✓' => '*',
            '✗' => '×',
            '○' => '·',
            '▗' | '▛' | '▘' | '▟' => '/',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_theme_avoids_low_contrast_dark_gray_and_muddy_yellow_on_blue() {
        let t = Theme::classic();
        assert_eq!(t.ground.bg, Some(Color::Blue));
        assert_ne!(
            t.dim.fg,
            Some(Color::DarkGray),
            "DarkGray on Blue is unreadable in Classic mode"
        );
        assert_eq!(t.header.fg, Some(Color::LightYellow));
        assert_eq!(t.warn.fg, Some(Color::LightYellow));
        assert_eq!(t.label.fg, Some(Color::LightYellow));
        // Classic popups have a light gray background, so popup_label must contrast cleanly.
        assert!(!t.popup_dark);
        assert_ne!(t.popup_label.fg, t.label.fg);
        assert_eq!(t.popup_label.fg, Some(Color::Blue));
    }

    #[test]
    fn detects_linux_console_256color_and_truecolor_and_adapts_rusty_palette() {
        let vt = TermCaps::from_env(Some("linux"), None, None, false);
        assert_eq!(vt.colors, ColorCaps::Ansi16);
        assert!(vt.limited_font);

        let ssh = TermCaps::from_env(Some("xterm-256color"), None, None, false);
        assert_eq!(ssh.colors, ColorCaps::Color256);
        assert!(!ssh.limited_font);

        let tc = TermCaps::from_env(Some("xterm-256color"), Some("truecolor"), None, false);
        assert_eq!(tc.colors, ColorCaps::TrueColor);
        assert!(!tc.limited_font);

        let wt = TermCaps::from_env(Some("xterm-256color"), None, None, true);
        assert_eq!(wt.colors, ColorCaps::TrueColor);

        // Rusty on Linux VT uses only 16-color ANSI roles, warm rust-orange borders, plum cursor, and limited_font.
        let r_vt = Theme::by_name_for("Rusty", vt).unwrap();
        assert_eq!(r_vt.name, "Rusty");
        assert!(r_vt.limited_font);
        assert_eq!(r_vt.ground.bg, Some(Color::Black));
        assert_eq!(r_vt.cursor.bg, Some(Color::Magenta));
        assert_eq!(r_vt.menu_bar.bg, Some(Color::Black));
        assert_eq!(r_vt.border_active.fg, Some(Color::Yellow));
        assert_eq!(r_vt.border_type, BorderType::Plain);
        assert_eq!(r_vt.border_type_active, BorderType::Double);

        // Legacy `skin = "ubuntu"` in existing config.toml maps seamlessly to Rusty.
        let legacy = Theme::by_name_for("ubuntu", tc).unwrap();
        assert_eq!(legacy.name, "Rusty");

        // Rusty on 256-color uses Indexed colors (never RGB) and subtle slate raised surfaces.
        let r_256 = Theme::by_name_for("Rusty", ssh).unwrap();
        assert!(!r_256.limited_font);
        assert!(matches!(r_256.ground.bg, Some(Color::Indexed(_))));
        assert!(matches!(r_256.cursor.bg, Some(Color::Indexed(_))));
        assert_ne!(r_256.ground.bg, r_256.cursor.bg);
        assert_eq!(r_256.popup.bg, Some(Color::Indexed(236)));

        // Console glyph sanitizer strips glyphs absent from Lat15-Fixed16 / Uni2-Fixed16.
        assert_eq!(console_safe_text("░▒▓ CPU ▓▒░"), "░▒▒ CPU ▒▒░");
        assert_eq!(console_safe_text("██▌▏  ►UP--DIR◄"), "██▒░  >UP--DIR<");

        // Non-UTF-8 locale (`LANG=C` / `POSIX`) automatically engages pure ASCII mode.
        let c_loc = TermCaps::from_env_locale(Some("xterm-256color"), None, None, false, Some("C"));
        assert!(c_loc.ascii && c_loc.limited_font);
        let r_ascii = Theme::by_name_for("Rusty", c_loc).unwrap();
        assert!(r_ascii.ascii);
        assert_eq!(r_ascii.safe_text("░▒▓ CPU → 50% › ▓▒░"), ".== CPU -> 50% > ==.");
    }
}
