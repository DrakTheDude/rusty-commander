//! Drawing. Reads `App`, writes a frame. The only mutation is the table scroll state.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Block, Chart, Clear, Dataset, GraphType, LegendPosition, Paragraph, Row, Table, Wrap,
};

use crate::app::{App, Layout as Mode, Panel, Popup};
use crate::caps::Cap;
use crate::jobs::{human_bytes, human_duration};
use crate::provider::{ItemKind, Source};
use crate::settings::{Setting, SettingsState};
use crate::theme::Theme;

pub fn draw(f: &mut Frame, app: &mut App) {
    let mut theme = app.theme.clone();
    let focus_t = app.focus_progress();
    let popup_t = app.popup_progress();
    if theme.rich && focus_t < 0.999
        && let (Some(rest), Some(act)) = (theme.border.fg, theme.border_active.fg)
    {
        let mode = theme_color_mode(&theme);
        theme.border_active = theme
            .border_active
            .fg(lerp_theme_color(rest, act, focus_t, mode));
    }
    // Paint the ground everywhere first, so no cell keeps the terminal's own colour by accident.
    f.render_widget(Block::new().style(theme.ground), f.area());

    // Always one line: news when there is some, the rolling headline/hints ticker otherwise.
    // Sits directly above the command line and F-key bar so the top stays clean and hints sit
    // next to where you type.
    let news_h = 1;
    let [menu, body, news, cmd, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(news_h),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(f.area());

    (
        app.hit.settings_button,
        app.hit.badges,
        app.hit.close,
        app.hit.dash_button,
    ) = draw_menu(f, menu, app);
    if theme.rich {
        apply_menu_gradient(f.buffer_mut(), menu, &theme);
    }
    app.hit.lists = [None, None];
    app.hit.chat_max_scroll = 0;
    app.hit.dash_cards.clear();
    app.hit.dash_cols = 1;

    let active = app.active;
    let llm_offline: Option<String> = match app.probe.get().llm {
        Cap::Missing(why) => Some(why),
        _ => None,
    };
    let llm_notice = match llm_offline.as_deref() {
        Some(why) => Some(LlmHeroNotice::Offline(why)),
        None if app.is_llm_model_missing() => Some(LlmHeroNotice::ModelMissing),
        None => None,
    };
    let marks = [0, 1].map(|side| RowMarks {
        armed: app.armed_row(side),
        armed_marked: app
            .armed
            .as_ref()
            .is_some_and(|a| a.side == side && a.item == crate::app::MARKED),
        busy: app
            .jobs
            .running
            .iter()
            .filter(|j| j.side == side)
            .flat_map(|j| j.busy_keys.iter().cloned())
            .collect(),
    });
    let [m0, m1] = marks;
    let mut marks = [Some(m0), Some(m1)];
    let mut take_marks = |side: usize| marks[side].take().unwrap_or_default();
    match app.layout {
        Mode::Split => {
            let [l, r] = Layout::horizontal([Constraint::Percentage(50); 2]).areas(body);
            for (side, area) in [(0, l), (1, r)] {
                let is_active = side == active;
                let mut chat_max = 0usize;
                let mut dash_hit = None;
                app.hit.lists[side] = Some(draw_panel(
                    f,
                    area,
                    &mut app.panels[side],
                    is_active,
                    false,
                    llm_notice,
                    take_marks(side),
                    &theme,
                    &mut chat_max,
                    if is_active { Some(&mut dash_hit) } else { None },
                ));
                if is_active {
                    app.hit.chat_max_scroll = chat_max;
                    if let Some((cards, cols)) = dash_hit {
                        app.hit.dash_cards = cards;
                        app.hit.dash_cols = cols;
                    }
                }
            }
        }
        Mode::Detail => {
            // The active panel keeps its side; the details pane takes the other panel's place.
            let (wide, narrow) = (Constraint::Percentage(60), Constraint::Percentage(40));
            let [a, b] = Layout::horizontal(if active == 0 {
                [wide, narrow]
            } else {
                [narrow, wide]
            })
            .areas(body);
            let (panel_area, detail_area) = if active == 0 { (a, b) } else { (b, a) };
            let mut chat_max = 0usize;
            let mut dash_hit = None;
            app.hit.lists[active] = Some(draw_panel(
                f,
                panel_area,
                &mut app.panels[active],
                true,
                false,
                llm_notice,
                take_marks(active),
                &theme,
                &mut chat_max,
                Some(&mut dash_hit),
            ));
            app.hit.chat_max_scroll = chat_max;
            if let Some((cards, cols)) = dash_hit {
                app.hit.dash_cards = cards;
                app.hit.dash_cols = cols;
            }
            draw_details(f, detail_area, &app.panels[active], &theme);
        }
        Mode::Full => {
            if app.panels[active].provider.source() == Source::Agent {
                let [chat_col, bench_col] =
                    Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                        .areas(body);
                let mut chat_max = 0usize;
                app.hit.lists[active] = Some(draw_panel(
                    f,
                    chat_col,
                    &mut app.panels[active],
                    true,
                    true,
                    llm_notice,
                    take_marks(active),
                    &theme,
                    &mut chat_max,
                    None,
                ));
                app.hit.chat_max_scroll = chat_max;
                if let Some(d) = app.panels[active].provider.agent_detail() {
                    draw_agent_full_workbench(f, bench_col, &d, &theme);
                }
            } else {
                let mut chat_max = 0usize;
                let mut dash_hit = None;
                app.hit.lists[active] = Some(draw_panel(
                    f,
                    body,
                    &mut app.panels[active],
                    true,
                    true,
                    llm_notice,
                    take_marks(active),
                    &theme,
                    &mut chat_max,
                    Some(&mut dash_hit),
                ));
                app.hit.chat_max_scroll = chat_max;
                if let Some((cards, cols)) = dash_hit {
                    app.hit.dash_cards = cards;
                    app.hit.dash_cols = cols;
                }
            }
        }
    }

    draw_news(f, news, app);
    draw_cmdline(f, cmd, app);
    app.hit.key_cell = draw_keybar(f, keys, app);
    app.hit.keybar = keys;

    let mut settings_rows = None;
    let mut search_rows = None;
    let mut list_rows = None;
    let mut modal_area: Option<Rect> = None;
    let full_area = f.area();
    if app.popup.is_some() && theme.rich {
        apply_modal_backdrop(f.buffer_mut(), full_area, &theme, popup_t);
    }
    if let Some(Popup::FileView(fv)) = &mut app.popup {
        let mut max_scroll = 0;
        modal_area = Some(draw_file_view(f, fv, &theme, &mut max_scroll));
        app.hit.help_max = max_scroll;
    } else {
        match &app.popup {
            Some(Popup::Settings(st)) => {
                let (rows, area) = draw_settings(f, app, st);
                settings_rows = Some(rows);
                modal_area = Some(area);
            }
            Some(Popup::Search(dlg)) => {
                let (rows, area) = draw_search_dialog(f, app, dlg);
                search_rows = Some(rows);
                modal_area = Some(area);
            }
            Some(Popup::Transfer(tr)) => {
                modal_area = Some(draw_transfer(f, tr, &theme));
            }
            Some(Popup::Bench {
                side,
                selected,
                sort,
                status,
                batch_pick,
            }) => {
                modal_area = Some(draw_bench_board(
                    f,
                    app,
                    *side,
                    *selected,
                    *sort,
                    status.as_ref(),
                    *batch_pick,
                ));
            }
            Some(Popup::Input {
                title,
                label,
                hint,
                value,
                cursor,
                ..
            }) => {
                modal_area = Some(draw_input_modal(f, title, label, hint, value, *cursor, &theme));
            }
            Some(Popup::FileView(_)) => {}
            Some(p) => {
                let unavailable: Vec<Option<String>> =
                    Source::ALL.iter().map(|s| app.unavailable(*s)).collect();
                let mut help_max = 0;
                let (rows, area) = draw_popup(
                    f,
                    p,
                    &theme,
                    app.panels[app.active].provider.source(),
                    &unavailable,
                    &app.config.bookmarks,
                    &mut help_max,
                );
                list_rows = rows;
                modal_area = area;
                app.hit.help_max = help_max;
            }
            None => {}
        }
    }
    if let Some(mr) = modal_area
        && theme.rich
    {
        apply_drop_shadow(f.buffer_mut(), mr, full_area, &theme, popup_t);
    }
    app.hit.settings_rows = settings_rows;
    app.hit.search_rows = search_rows;
    app.hit.popup_list = list_rows;
    if app.theme.ascii {
        sanitize_ascii_buffer(f.buffer_mut());
    }
}

// ---- Rich visual effects (TrueColor + 256-color + Classic, zero deps) ---- //

fn color_to_rgb(c: Color) -> Option<(u8, u8, u8)> {
    match c {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Black => Some((0, 0, 0)),
        Color::Red => Some((170, 0, 0)),
        Color::Green => Some((0, 170, 0)),
        Color::Yellow => Some((170, 85, 0)),
        Color::Blue => Some((0, 0, 170)),
        Color::Magenta => Some((170, 0, 170)),
        Color::Cyan => Some((0, 170, 170)),
        Color::Gray => Some((170, 170, 170)),
        Color::DarkGray => Some((85, 85, 85)),
        Color::LightRed => Some((255, 85, 85)),
        Color::LightGreen => Some((85, 255, 85)),
        Color::LightYellow => Some((255, 255, 85)),
        Color::LightBlue => Some((85, 85, 255)),
        Color::LightMagenta => Some((255, 85, 255)),
        Color::LightCyan => Some((85, 255, 255)),
        Color::White => Some((255, 255, 255)),
        Color::Indexed(idx) => {
            if idx < 16 {
                const ANSI16: [(u8, u8, u8); 16] = [
                    (0, 0, 0),
                    (128, 0, 0),
                    (0, 128, 0),
                    (128, 128, 0),
                    (0, 0, 128),
                    (128, 0, 128),
                    (0, 128, 128),
                    (192, 192, 192),
                    (128, 128, 128),
                    (255, 0, 0),
                    (0, 255, 0),
                    (255, 255, 0),
                    (0, 0, 255),
                    (255, 0, 255),
                    (0, 255, 255),
                    (255, 255, 255),
                ];
                Some(ANSI16[idx as usize])
            } else if idx < 232 {
                const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let n = idx - 16;
                Some((
                    STEPS[(n / 36) as usize],
                    STEPS[((n / 6) % 6) as usize],
                    STEPS[(n % 6) as usize],
                ))
            } else {
                let v = 8 + (idx - 232) * 10;
                Some((v, v, v))
            }
        }
        Color::Reset => None,
    }
}

fn rgb_to_indexed(r: u8, g: u8, b: u8) -> u8 {
    // Grayscale ramp when channels are nearly neutral (excluding pure black/white cube corners).
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    if max_c - min_c <= 8 && max_c > 4 && min_c < 248 {
        let gray = ((r as u16 + g as u16 + b as u16) / 3) as i32;
        let idx = ((gray - 8 + 5) / 10).clamp(0, 23) as u8;
        return 232 + idx;
    }
    let to_cube = |v: u8| -> u8 {
        const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
        let vi = v as i32;
        STEPS
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| (vi - **s).abs())
            .map_or(0, |(i, _)| i as u8)
    };
    16 + 36 * to_cube(r) + 6 * to_cube(g) + to_cube(b)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThemeColorMode {
    TrueColor,
    Color256,
    Ansi16,
}

fn theme_color_mode(t: &Theme) -> ThemeColorMode {
    match t.ground.bg.or(t.panel.bg).or(t.ok.fg) {
        Some(Color::Rgb(..)) => ThemeColorMode::TrueColor,
        Some(Color::Indexed(..)) => ThemeColorMode::Color256,
        _ => ThemeColorMode::Ansi16,
    }
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    let t = t.clamp(0.0, 1.0);
    ((a as f32) + ((b as f32) - (a as f32)) * t)
        .round()
        .clamp(0.0, 255.0) as u8
}

fn lerp_theme_color(a: Color, b: Color, t: f32, mode: ThemeColorMode) -> Color {
    match mode {
        ThemeColorMode::Ansi16 => {
            if t < 0.5 {
                a
            } else {
                b
            }
        }
        ThemeColorMode::TrueColor | ThemeColorMode::Color256 => {
            let (Some((r1, g1, b1)), Some((r2, g2, b2))) = (color_to_rgb(a), color_to_rgb(b))
            else {
                return b;
            };
            let (r, g, bl) = (lerp_u8(r1, r2, t), lerp_u8(g1, g2, t), lerp_u8(b1, b2, t));
            if mode == ThemeColorMode::TrueColor {
                Color::Rgb(r, g, bl)
            } else {
                Color::Indexed(rgb_to_indexed(r, g, bl))
            }
        }
    }
}

fn shift_theme_color(c: Color, delta: i16, mode: ThemeColorMode) -> Color {
    let Some((r, g, b)) = color_to_rgb(c) else {
        return c;
    };
    let nr = (r as i16 + delta).clamp(0, 255) as u8;
    let ng = (g as i16 + delta).clamp(0, 255) as u8;
    let nb = (b as i16 + delta).clamp(0, 255) as u8;
    match mode {
        ThemeColorMode::TrueColor => Color::Rgb(nr, ng, nb),
        ThemeColorMode::Color256 => Color::Indexed(rgb_to_indexed(nr, ng, nb)),
        ThemeColorMode::Ansi16 => c,
    }
}

fn scale_theme_color(c: Color, factor: f32, mode: ThemeColorMode) -> Color {
    let Some((r, g, b)) = color_to_rgb(c) else {
        return c;
    };
    let nr = ((r as f32) * factor).round().clamp(0.0, 255.0) as u8;
    let ng = ((g as f32) * factor).round().clamp(0.0, 255.0) as u8;
    let nb = ((b as f32) * factor).round().clamp(0.0, 255.0) as u8;
    match mode {
        ThemeColorMode::TrueColor => Color::Rgb(nr, ng, nb),
        ThemeColorMode::Color256 => Color::Indexed(rgb_to_indexed(nr, ng, nb)),
        ThemeColorMode::Ansi16 => c,
    }
}

/// Smooth horizontal gradient across the top menu bar (leaves button chips untouched).
fn apply_menu_gradient(buf: &mut ratatui::buffer::Buffer, area: Rect, t: &Theme) {
    let mode = theme_color_mode(t);
    if mode == ThemeColorMode::Ansi16 {
        return;
    }
    let Some(base_bg) = t.menu_bar.bg else {
        return;
    };
    if area.width < 4 || area.height == 0 {
        return;
    }
    let left_bg = shift_theme_color(base_bg, if t.light_bg { 7 } else { 10 }, mode);
    let right_bg = shift_theme_color(base_bg, if t.light_bg { -9 } else { -11 }, mode);
    let denom = (area.width.saturating_sub(1)).max(1) as f32;
    for x in area.x..area.right() {
        let cell = &mut buf[(x, area.y)];
        if cell.bg == base_bg {
            let frac = (x - area.x) as f32 / denom;
            cell.set_bg(lerp_theme_color(left_bg, right_bg, frac, mode));
        }
    }
}

/// Gently dim and recede background panels behind an open modal popup.
fn apply_modal_backdrop(buf: &mut ratatui::buffer::Buffer, area: Rect, t: &Theme, progress: f32) {
    let p = progress.clamp(0.0, 1.0);
    if p <= 0.01 {
        return;
    }
    let mode = theme_color_mode(t);
    if mode != ThemeColorMode::Ansi16 {
        let (scrim, bg_amt, fg_amt) = if t.light_bg {
            (Color::Rgb(0xC2, 0xCA, 0xD6), 0.34 * p, 0.42 * p)
        } else {
            let dark_base = scale_theme_color(
                t.ground.bg.unwrap_or(Color::Rgb(0, 0, 0)),
                0.30,
                mode,
            );
            (dark_base, 0.50 * p, 0.50 * p)
        };
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let cell = &mut buf[(x, y)];
                cell.bg = lerp_theme_color(cell.bg, scrim, bg_amt, mode);
                cell.fg = lerp_theme_color(cell.fg, scrim, fg_amt, mode);
            }
        }
    } else {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let cell = &mut buf[(x, y)];
                cell.modifier.insert(Modifier::DIM);
            }
        }
    }
}

/// Cast a subtle 2-column right + 1-row bottom drop shadow under a floating modal popup.
fn apply_drop_shadow(
    buf: &mut ratatui::buffer::Buffer,
    modal: Rect,
    bounds: Rect,
    t: &Theme,
    progress: f32,
) {
    let p = progress.clamp(0.0, 1.0);
    if p <= 0.05 || modal.width >= bounds.width || modal.height >= bounds.height {
        return;
    }
    let mode = theme_color_mode(t);
    let darken = |cell: &mut ratatui::buffer::Cell| {
        if mode != ThemeColorMode::Ansi16 {
            let factor = if t.light_bg {
                1.0 - 0.24 * p
            } else {
                1.0 - 0.58 * p
            };
            cell.bg = scale_theme_color(cell.bg, factor, mode);
            cell.fg = scale_theme_color(cell.fg, factor, mode);
        } else {
            cell.set_bg(Color::Black);
            cell.set_fg(Color::DarkGray);
        }
    };
    // Right shadow edge (2 cells wide, offset down by 1 row).
    for y in (modal.y + 1)..(modal.bottom() + 1).min(bounds.bottom()) {
        for x in modal.right()..(modal.right() + 2).min(bounds.right()) {
            darken(&mut buf[(x, y)]);
        }
    }
    // Bottom shadow edge (1 row tall, offset right by 2 cols).
    if modal.bottom() < bounds.bottom() {
        let y = modal.bottom();
        for x in (modal.x + 2).min(bounds.right())..modal.right().min(bounds.right()) {
            darken(&mut buf[(x, y)]);
        }
    }
}

/// Smooth gradient line for section headers (`░▒▓ ... ▓▒░`) when `Rich` is enabled.
fn gradient_header_line(text: &str, t: &Theme) -> Line<'static> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len().max(1);
    let (Some(start), Some(end)) = (t.header.fg, t.dim.fg) else {
        return Line::from(text.to_string());
    };
    let mode = theme_color_mode(t);
    let denom = (n.saturating_sub(1)).max(1) as f32;
    Line::from(
        chars
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let frac = ((i as f32 / denom) * 0.65).clamp(0.0, 1.0);
                let style = Style::new()
                    .fg(lerp_theme_color(start, end, frac, mode))
                    .add_modifier(Modifier::BOLD);
                Span::styled(c.to_string(), style)
            })
            .collect::<Vec<_>>(),
    )
}

/// Final safety net for `--ascii` / `DisplayMode::Ascii` / `LANG=C`: guarantees zero non-ASCII
/// bytes ever leave the terminal buffer (including ratatui's internal `Chart` axes and any
/// provider text containing Unicode punctuation).
fn sanitize_ascii_buffer(buf: &mut ratatui::buffer::Buffer) {
    for cell in buf.content.iter_mut() {
        let sym = cell.symbol();
        if sym.is_ascii() {
            continue;
        }
        let ch = sym.chars().next().unwrap_or('?');
        let mapped = match ch {
            '█' => "#",
            '▓' | '▒' | '▍' | '▌' | '▋' | '▊' | '▉' => "=",
            '░' | '▏' | '▎' | '…' | '·' | '•' | '○' => ".",
            '─' | '═' | '—' | '–' => "-",
            '│' | '║' => "|",
            '┌' | '┐' | '└' | '┘' | '╔' | '╗' | '╚' | '╝' | '╭' | '╮' | '╰' | '╯' | '├'
            | '┤' | '┬' | '┴' | '┼' => "+",
            '●' | '✓' => "*",
            '✗' | '×' => "x",
            '≡' => "=",
            '►' | '»' | '▸' | '›' | '→' | '↪' => ">",
            '◄' | '←' => "<",
            '↑' => "^",
            '↓' => "v",
            '°' => " ",
            '≥' => ">",
            '≤' => "<",
            '±' => "+",
            '≈' => "~",
            '“' | '”' => "\"",
            '‘' | '’' => "'",
            '▗' | '▛' | '▘' | '▟' => "/",
            _ => "?",
        };
        cell.set_symbol(mapped);
    }
}

/// Returns where the Settings button, the Status button, ×, and `[Dash]` landed, for mouse hits.
fn draw_menu(f: &mut Frame, area: Rect, app: &App) -> (Rect, Rect, Rect, Rect) {
    let t = &app.theme;
    let side = |i: usize| app.panels[i].provider.source().label();
    let ptr = if t.ascii { ">" } else { "▸" };
    let l_lbl = if app.active == 0 {
        format!("{ptr} Left: {}", side(0))
    } else {
        format!("Left: {}", side(0))
    };
    let r_lbl = if app.active == 1 {
        format!("{ptr} Right: {}", side(1))
    } else {
        format!("Right: {}", side(1))
    };
    let layout_tag = match app.layout {
        Mode::Split => String::new(),
        m => format!("[{}]", m.label()),
    };
    let left = if app.layout == Mode::Full {
        format!("  {ptr} {}", side(app.active))
    } else {
        format!("  {l_lbl}   {r_lbl}")
    };
    // Compact Status button right beside ≡ Settings: shows aggregate subsystem health on the
    // same cohesive chip style in both Rusty and Classic, and opens the full System Status popup.
    let caps = app.probe.get();
    let cap_list = caps.list();
    let missing = cap_list
        .iter()
        .filter(|(_, c)| matches!(c, Cap::Missing(_)))
        .count();
    let warn = cap_list
        .iter()
        .filter(|(_, c)| matches!(c, Cap::Warn(_)))
        .count();
    let unknown = cap_list
        .iter()
        .filter(|(_, c)| matches!(c, Cap::Unknown))
        .count();
    let status_open = matches!(
        &app.popup,
        Some(Popup::Info { title, .. }) if title == crate::app::STATUS_TITLE
    );
    let (dot, status_tail) = if missing > 0 {
        ("!", format!(" Status ({missing}) "))
    } else if warn > 0 {
        ("!", format!(" Status ({warn}) "))
    } else if unknown > 0 {
        (
            if t.ascii {
                "."
            } else if t.limited_font {
                "·"
            } else {
                "○"
            },
            " Status ".to_string(),
        )
    } else {
        (if t.ascii { "*" } else { "●" }, " Status ".to_string())
    };
    let status_base = if status_open {
        t.title_active
    } else {
        t.key_label
    };
    let status_dot = if status_open {
        t.title_active
    } else {
        t.status_dot(missing, warn, unknown)
    };
    // Space before and after the dot gives ambiguous-width `●` room in RDP/Nerd fonts.
    let status_spans = vec![
        Span::styled(" ", status_base),
        Span::styled(dot, status_dot),
        Span::styled(status_tail, status_base),
    ];
    let status_w: usize = status_spans.iter().map(|s| s.content.chars().count()).sum();
    let dash_active = app.panels[app.active].provider.source() == Source::Dashboard;
    let dash_btn = if t.ascii || t.limited_font {
        " Dash "
    } else {
        " ⊞ Dash "
    };
    let dw = dash_btn.chars().count();
    let button = if t.ascii { " = Settings " } else { " ≡ Settings " };
    let clock = chrono::Local::now().format(" %H:%M ").to_string();
    let bw = button.chars().count();
    // × closes the app (as Ctrl+Q). `×` is Latin-1: every terminal font has it.
    let close = if t.ascii { " x " } else { " × " };
    let cw = close.chars().count();
    let right = status_w + 1 + dw + 1 + bw + clock.len() + cw;
    let avail_left = (area.width as usize).saturating_sub(right);
    let left = if left.chars().count() > avail_left {
        if avail_left <= 1 {
            String::new()
        } else {
            left.chars().take(avail_left - 1).chain(['…']).collect()
        }
    } else {
        left
    };
    let left_w = left.chars().count();
    let tag_w = layout_tag.chars().count();
    let total_w = area.width as usize;
    let center_x = total_w.saturating_sub(tag_w) / 2;
    let open = matches!(app.popup, Some(Popup::Settings(_)));
    let mut spans = if !layout_tag.is_empty()
        && center_x > left_w + 1
        && center_x + tag_w < total_w.saturating_sub(right)
    {
        let pre_pad = center_x - left_w;
        let post_pad = total_w.saturating_sub(right + center_x + tag_w);
        vec![
            Span::raw(left),
            Span::raw(" ".repeat(pre_pad)),
            Span::styled(layout_tag, t.menu_bar.add_modifier(Modifier::BOLD)),
            Span::raw(" ".repeat(post_pad)),
        ]
    } else {
        let joined = if layout_tag.is_empty() {
            left
        } else {
            format!("{left}   {layout_tag}")
        };
        let jw = joined.chars().count();
        let pad = total_w.saturating_sub(jw + right);
        vec![Span::raw(joined), Span::raw(" ".repeat(pad))]
    };
    spans.extend(status_spans);
    spans.push(Span::styled(" ", t.menu_bar));
    spans.push(Span::styled(
        dash_btn,
        if dash_active {
            t.title_active
        } else {
            t.key_label
        },
    ));
    spans.push(Span::styled(" ", t.menu_bar));
    spans.push(Span::styled(
        button,
        if open { t.title_active } else { t.key_label },
    ));
    spans.push(Span::raw(clock.clone()));
    let armed = app.quit_armed;
    spans.push(Span::styled(
        close,
        if armed { t.armed } else { t.key_label },
    ));
    f.render_widget(Paragraph::new(Line::from(spans)).style(t.menu_bar), area);
    let x = area.x + total_w.saturating_sub(right) as u16;
    let status_at = Rect::new(x, area.y, status_w as u16, 1).intersection(area);
    let dash_x = x + (status_w + 1) as u16;
    let dash_at = Rect::new(dash_x, area.y, dw as u16, 1).intersection(area);
    let button_at = Rect::new(dash_x + (dw + 1) as u16, area.y, bw as u16, 1).intersection(area);
    let close_x = dash_x + (dw + 1 + bw + clock.len()) as u16;
    let close_at = Rect::new(close_x, area.y, cw as u16, 1).intersection(area);
    (button_at, status_at, close_at, dash_at)
}

fn item_style(kind: ItemKind, t: &Theme) -> Style {
    match kind {
        ItemKind::Up | ItemKind::Dir => t.dir,
        ItemKind::Exec => t.exec,
        ItemKind::Link => t.link,
        ItemKind::Dim => t.dim,
        ItemKind::Ok => t.ok,
        ItemKind::Warn => t.warn,
        ItemKind::Bad => t.bad,
        ItemKind::Header => t.border_active,
        ItemKind::File | ItemKind::App => t.panel,
    }
}

/// A title too long for the frame keeps its tail (where you are) and says it was cut.
fn fit_title(full: String, width: u16) -> String {
    let max = (width as usize).saturating_sub(6);
    let n = full.chars().count();
    if n > max {
        let tail: String = full.chars().skip(n - max.saturating_sub(1)).collect();
        format!("…{tail}")
    } else {
        full
    }
}

const ASCII_BORDER: ratatui::symbols::border::Set = ratatui::symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

fn bordered<'a>(t: &Theme, active: bool) -> Block<'a> {
    let b = Block::bordered();
    if t.ascii {
        b.border_set(ASCII_BORDER)
    } else {
        b.border_type(if active {
            t.border_type_active
        } else {
            t.border_type
        })
    }
}

fn dash_tone_style(tone: crate::provider::dashboard::DashTone, t: &Theme) -> Style {
    use crate::provider::dashboard::DashTone;
    match tone {
        DashTone::Normal => t.panel,
        DashTone::Ok => t.ok,
        DashTone::Warn => t.warn,
        DashTone::Bad => t.bad,
        DashTone::Dim => t.dim,
        DashTone::Accent => t.header.add_modifier(Modifier::BOLD),
    }
}

/// Render the 2.0 Dashboard card grid inside `area`. Returns `(card_hitboxes, cols)`.
fn draw_dashboard_grid(
    f: &mut Frame,
    area: Rect,
    cards: &[crate::provider::dashboard::DashCard],
    shown: &[usize],
    cursor: usize,
    panel_active: bool,
    t: &Theme,
) -> (Vec<Rect>, usize) {
    let mut hit = vec![Rect::ZERO; cards.len()];
    let cols = if area.width >= 104 {
        4
    } else if area.width >= 66 {
        3
    } else if area.width >= 38 {
        2
    } else {
        1
    };
    if shown.is_empty() || area.width < 12 || area.height < 4 {
        if shown.is_empty() {
            f.render_widget(
                Paragraph::new(Line::styled(
                    "No cards match the filter (Esc clears)",
                    t.dim,
                ))
                .centered(),
                area,
            );
        }
        return (hit, cols);
    }

    let cols = cols.min(shown.len()).max(1);
    let total_rows = shown.len().div_ceil(cols);
    let card_h = (area.height / total_rows as u16).clamp(4, 10);
    let vis_rows = (area.height / card_h).max(1) as usize;
    let cursor_pos = shown.iter().position(|&i| i == cursor).unwrap_or(0);
    let cursor_row = cursor_pos / cols;
    let start_row = if cursor_row >= vis_rows {
        (cursor_row + 1 - vis_rows).min(total_rows.saturating_sub(vis_rows))
    } else {
        0
    };
    let end_row = (start_row + vis_rows).min(total_rows);

    let col_constraints = vec![Constraint::Ratio(1, cols as u32); cols];
    for (vis_r, r) in (start_row..end_row).enumerate() {
        let y = area.y + (vis_r as u16) * card_h;
        let h = card_h.min(area.bottom().saturating_sub(y));
        if h < 3 {
            break;
        }
        let row_rect = Rect::new(area.x, y, area.width, h);
        let col_rects = Layout::horizontal(col_constraints.clone()).split(row_rect);
        for c in 0..cols {
            let pos = r * cols + c;
            let Some(&card_idx) = shown.get(pos) else {
                continue;
            };
            let card = &cards[card_idx];
            let cell = col_rects[c];
            hit[card_idx] = cell;

            let selected = panel_active && card_idx == cursor;
            let title_str = if t.ascii || t.limited_font {
                t.safe_text(card.title)
            } else {
                card.title.to_string()
            };
            let title_style = if selected {
                t.title_active.add_modifier(Modifier::BOLD)
            } else if !card.available {
                t.dim
            } else {
                t.header.add_modifier(Modifier::BOLD)
            };
            let block = bordered(t, selected)
                .title(Line::from(format!(" {title_str} ")).centered().style(title_style))
                .style(if selected { t.cursor } else { t.panel })
                .border_style(if selected {
                    t.border_active
                } else if !card.available {
                    t.dim
                } else {
                    t.border
                });
            let raw_inner = block.inner(cell);
            f.render_widget(block, cell);
            if raw_inner.width < 4 || raw_inner.height == 0 {
                continue;
            }
            let inner = if raw_inner.width >= 8 {
                Rect::new(
                    raw_inner.x + 1,
                    raw_inner.y,
                    raw_inner.width - 2,
                    raw_inner.height,
                )
            } else {
                raw_inner
            };

            let mode = theme_color_mode(t);
            let sel_bg = t.cursor.bg;
            let sel_fg = t.cursor.fg.unwrap_or(Color::White);
            let with_sel_bg = |st: Style| -> Style {
                if let Some(bg) = sel_bg {
                    st.bg(bg)
                } else {
                    st
                }
            };
            let sel_rule_fg = if mode != ThemeColorMode::Ansi16 {
                sel_bg.map_or(sel_fg, |bg| lerp_theme_color(bg, sel_fg, 0.36, mode))
            } else {
                t.border_active.fg.unwrap_or(sel_fg)
            };
            let sel_muted_fg = if mode != ThemeColorMode::Ansi16 {
                sel_bg.map_or(sel_fg, |bg| lerp_theme_color(bg, sel_fg, 0.64, mode))
            } else {
                sel_fg
            };
            let sel_rule_style = with_sel_bg(Style::new().fg(sel_rule_fg));
            let sel_muted_style = with_sel_bg(Style::new().fg(sel_muted_fg));

            let badge_str = if t.ascii || t.limited_font {
                t.safe_text(&card.badge)
            } else {
                card.badge.clone()
            };
            let badge_style = if selected {
                if mode != ThemeColorMode::Ansi16
                    && matches!(
                        card.badge_tone,
                        crate::provider::dashboard::DashTone::Bad
                            | crate::provider::dashboard::DashTone::Warn
                    )
                {
                    let tone_fg = dash_tone_style(card.badge_tone, t).fg.unwrap_or(sel_fg);
                    with_sel_bg(Style::new().fg(tone_fg).add_modifier(Modifier::BOLD))
                } else {
                    t.cursor.add_modifier(Modifier::BOLD)
                }
            } else {
                dash_tone_style(card.badge_tone, t).add_modifier(Modifier::BOLD)
            };
            let page_dots = match card.page {
                Some((idx, total)) if total > 1 => Some((idx, total)),
                _ => None,
            };

            let h = inner.height as usize;
            let w = inner.width as usize;
            let hair_ch = if t.ascii { "-" } else { "─" };
            let hairline = Line::styled(
                hair_ch.repeat(w),
                if selected { sel_rule_style } else { t.border },
            );
            let clip = |text: &str| -> String {
                let s = if t.ascii || t.limited_font {
                    t.safe_text(text)
                } else {
                    text.to_string()
                };
                if s.chars().count() > w && w > 1 {
                    s.chars().take(w - 1).chain(['…']).collect()
                } else {
                    s.chars().take(w).collect()
                }
            };
            let make_meter = |frac: f64| -> Line<'static> {
                let pct_lbl = format!(" {:>3.0}%", frac * 100.0);
                let bar_w = w.saturating_sub(pct_lbl.len()).min(18);
                let fill = ((frac.clamp(0.0, 1.0) * bar_w as f64).round() as usize).min(bar_w);
                let empty = bar_w.saturating_sub(fill);
                let (fc, ec) = if t.ascii { ("#", ".") } else { ("█", "░") };
                let bar_style = if selected {
                    t.cursor.add_modifier(Modifier::BOLD)
                } else if frac >= 0.90 {
                    t.bad
                } else if frac >= 0.70 {
                    t.warn
                } else {
                    t.ok
                };
                Line::from(vec![
                    Span::styled(fc.repeat(fill), bar_style),
                    Span::styled(
                        ec.repeat(empty),
                        if selected { sel_rule_style } else { t.dim },
                    ),
                    Span::styled(
                        pct_lbl,
                        if selected { sel_muted_style } else { t.dim },
                    ),
                ])
                .centered()
            };
            let footer_line = {
                let mut fspans = vec![Span::styled(badge_str, badge_style)];
                if let Some((active_dot, total_dots)) = page_dots {
                    let (on, off) = if t.ascii || t.limited_font {
                        ("*", ".")
                    } else {
                        ("●", "○")
                    };
                    fspans.push(Span::styled(
                        " · ",
                        if selected { sel_muted_style } else { t.dim },
                    ));
                    for di in 0..total_dots {
                        let is_on = di == active_dot;
                        let st = if selected {
                            if is_on {
                                t.cursor.add_modifier(Modifier::BOLD)
                            } else {
                                sel_muted_style
                            }
                        } else {
                            t.dim
                        };
                        fspans.push(Span::styled(if is_on { on } else { off }, st));
                    }
                }
                Line::from(fspans).centered()
            };

            let mut lines: Vec<Line<'static>> = Vec::with_capacity(h);
            if h >= 6 {
                // Header metric -> hairline -> body (+ optional meter) -> hairline -> centered footer.
                if let Some((text, tone)) = card.lines.first() {
                    lines.push(
                        Line::styled(
                            clip(text),
                            if selected {
                                t.cursor.add_modifier(Modifier::BOLD)
                            } else {
                                dash_tone_style(*tone, t)
                            },
                        )
                        .centered(),
                    );
                }
                lines.push(hairline.clone());
                let mid_slots = h.saturating_sub(4);
                let text_slots = if card.meter.is_some() && mid_slots >= 2 {
                    mid_slots - 1
                } else {
                    mid_slots
                };
                for (text, tone) in card.lines.iter().skip(1).take(text_slots) {
                    lines.push(
                        Line::styled(
                            clip(text),
                            if selected {
                                t.cursor
                            } else {
                                dash_tone_style(*tone, t)
                            },
                        )
                        .centered(),
                    );
                }
                if let Some(frac) = card.meter
                    && mid_slots >= 1
                    && w >= 10
                {
                    lines.push(make_meter(frac));
                }
                while lines.len() < h.saturating_sub(2) {
                    lines.push(Line::raw(""));
                }
                lines.push(hairline);
                lines.push(footer_line);
            } else {
                let body_slots = h.saturating_sub(1);
                let text_slots = if card.meter.is_some() && body_slots >= 2 {
                    body_slots - 1
                } else {
                    body_slots
                };
                for (text, tone) in card.lines.iter().take(text_slots) {
                    lines.push(
                        Line::styled(
                            clip(text),
                            if selected {
                                t.cursor
                            } else {
                                dash_tone_style(*tone, t)
                            },
                        )
                        .centered(),
                    );
                }
                if let Some(frac) = card.meter
                    && body_slots >= 2
                    && w >= 10
                {
                    lines.push(make_meter(frac));
                }
                while lines.len() < h.saturating_sub(1) {
                    lines.push(Line::raw(""));
                }
                lines.push(footer_line);
            }
            f.render_widget(Paragraph::new(lines), inner);
        }
    }
    (hit, cols)
}

fn frame(t: &Theme, title: String, active: bool) -> Block<'static> {
    let shown = if t.ascii || t.limited_font {
        t.safe_text(&title)
    } else {
        title
    };
    let title = Line::from(format!(" {shown} ")).centered();
    bordered(t, active)
        .title(if active {
            title.style(t.title_active)
        } else {
            title.style(t.header)
        })
        .style(t.panel)
        .border_style(if active { t.border_active } else { t.border })
}

/// What the app knows about rows that the provider does not: armed, or busy with a job.
#[derive(Default)]
struct RowMarks {
    armed: Option<usize>,
    /// A destructive key is armed on the marked rows: they all wear the armed colour.
    armed_marked: bool,
    busy: Vec<String>,
}

#[derive(Clone, Copy)]
enum LlmHeroNotice<'a> {
    Offline(&'a str),
    ModelMissing,
}

/// Returns the table area (header row first), for mouse hits.
#[allow(clippy::too_many_arguments)]
fn draw_panel(
    f: &mut Frame,
    area: Rect,
    panel: &mut Panel,
    active: bool,
    full_screen: bool,
    llm_notice: Option<LlmHeroNotice<'_>>,
    marks: RowMarks,
    t: &Theme,
    chat_max_scroll: &mut usize,
    dash_out: Option<&mut Option<(Vec<Rect>, usize)>>,
) -> Rect {
    let armed = marks.armed;
    let p = &panel.provider;
    let shown = panel.visible();
    let mut title = p.title();
    if !panel.marks.is_empty() {
        title.push_str(&format!("  [{} marked]", panel.marks.len()));
    }
    if !panel.filter.is_empty() || panel.searching {
        let real = |i: &usize| p.items()[*i].kind != ItemKind::Up;
        let n = shown.iter().filter(|i| real(i)).count();
        let of = (0..p.items().len()).filter(real).count();
        title.push_str(&format!("  [/{}: {n} of {of}]", panel.filter));
    }
    let block = frame(t, fit_title(title, area.width), active);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [list, rule, status] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    if let Some(cards) = p.dashboard_cards() {
        let (hit_cards, hit_cols) =
            draw_dashboard_grid(f, list, cards, &shown, panel.cursor, active, t);
        let total_rows = shown.len().div_ceil(hit_cols.max(1));
        let card_h = (list.height / total_rows.max(1) as u16).clamp(4, 10);
        let vis_rows = (list.height / card_h).max(1) as usize;
        if let Some(out) = dash_out {
            *out = Some((hit_cards, hit_cols));
        }
        let rule_ch = if t.ascii { "-" } else { "─" };
        f.render_widget(
            Paragraph::new(rule_ch.repeat(rule.width as usize)).style(if active {
                t.border_active
            } else {
                t.border
            }),
            rule,
        );
        let mut st_txt = p.status(panel.cursor);
        if total_rows > vis_rows {
            let cur_pos = shown.iter().position(|&i| i == panel.cursor).unwrap_or(0);
            let cur_row = cur_pos / hit_cols.max(1) + 1;
            let arrows = if t.ascii { "^v" } else { "↑↓" };
            st_txt = format!("row {cur_row}/{total_rows} {arrows} · {st_txt}");
        }
        let st_fit = clip_chars(&t.safe_text(&st_txt), status.width as usize);
        f.render_widget(
            Paragraph::new(Line::raw(st_fit).centered()).style(t.panel),
            status,
        );
        return list;
    }

    if let Some(chat) = p.chat_view() {
        let detail = if full_screen { p.agent_detail() } else { None };
        *chat_max_scroll =
            draw_agent_body(f, list, &chat, detail.as_ref(), full_screen, llm_notice, t);
        let rule_ch = if t.ascii { "-" } else { "─" };
        f.render_widget(
            Paragraph::new(rule_ch.repeat(rule.width as usize)).style(if active {
                t.border_active
            } else {
                t.border
            }),
            rule,
        );
        let status_line = if chat.scroll_from_bottom > 0 {
            let raw = format!(
                "↑ scrolled back · End for latest · {}",
                p.status(panel.cursor)
            );
            Line::styled(clip_chars(&t.safe_text(&raw), status.width as usize), t.warn)
        } else {
            Line::raw(clip_chars(
                &t.safe_text(&p.status(panel.cursor)),
                status.width as usize,
            ))
        };
        f.render_widget(Paragraph::new(status_line), status);
        return list;
    }

    let cols = p.columns();
    let header = Row::new(cols.iter().map(|c| {
        if c.right {
            Line::from(c.title).right_aligned()
        } else {
            Line::from(c.title)
        }
    }))
    .style(t.header);
    let rows = shown.iter().enumerate().map(|(row_idx, &i)| {
        let it = &p.items()[i];
        let busy = marks.busy.contains(&it.key);
        let marked = panel.marks.contains(&it.key);
        let is_armed = armed == Some(i) || (marked && marks.armed_marked);
        let mut style = if is_armed {
            t.armed
        } else if busy {
            t.busy
        } else if marked {
            t.marked
        } else {
            item_style(it.kind, t)
        };
        if t.rich
            && row_idx % 2 == 1
            && !is_armed
            && it.kind != ItemKind::Header
            && let Some(zbg) = t.zebra_bg
        {
            style = style.bg(zbg);
        }
        // A mark shows in the name too: the cursor's colours hide the row colour.
        let mut name = if busy {
            format!("» {}", it.name)
        } else if marked {
            format!("✓ {}", it.name)
        } else {
            it.name.clone()
        };
        if t.limited_font {
            name = t.safe_text(&name);
        }
        let is_header = it.kind == ItemKind::Header;
        let cells = std::iter::once(&name)
            .chain(&it.cols)
            .zip(&cols)
            .enumerate()
            .map(|(col_idx, (text, col))| {
                if col.gauge {
                    return gauge_line(text, t);
                }
                let shown = if t.limited_font {
                    t.safe_text(text)
                } else {
                    text.clone()
                };
                if col_idx == 0 && it.key.starts_with("cores:") && !t.ascii {
                    return style_core_cluster_line(&shown, t);
                }
                if is_header
                    && col_idx == 0
                    && t.rich
                    && theme_color_mode(t) != ThemeColorMode::Ansi16
                {
                    return gradient_header_line(&shown, t);
                }
                let line = Line::from(shown);
                if col.right {
                    line.right_aligned()
                } else {
                    line
                }
            });
        Row::new(cells).style(style)
    });
    let highlight = match (active, armed) {
        (true, Some(_)) => t.armed,
        (true, None) => t.cursor,
        (false, _) => Style::default(),
    };
    let table = Table::new(rows, cols.iter().map(|c| c.width))
        .header(header)
        .column_spacing(1)
        .row_highlight_style(highlight);
    panel
        .state
        .select(shown.iter().position(|&i| i == panel.cursor));
    f.render_stateful_widget(table, list, &mut panel.state);
    let hit = list;

    let rule_ch = if t.ascii { "-" } else { "─" };
    f.render_widget(
        Paragraph::new(rule_ch.repeat(rule.width as usize)).style(if active {
            t.border_active
        } else {
            t.border
        }),
        rule,
    );
    let line = if !panel.marks.is_empty() {
        let raw = if let Some(extra) = panel.provider.marked_summary(&panel.marks) {
            format!(
                "{} marked ({extra}) · Insert toggles · + − by pattern · * inverts · Esc clears",
                panel.marks.len()
            )
        } else {
            format!(
                "{} marked · Insert toggles · + − by pattern · * inverts · Esc clears",
                panel.marks.len()
            )
        };
        Line::styled(clip_chars(&t.safe_text(&raw), status.width as usize), t.marked)
    } else if panel.has_selection() {
        Line::raw(clip_chars(
            &t.safe_text(&panel.provider.status(panel.cursor)),
            status.width as usize,
        ))
    } else {
        Line::styled(
            clip_chars(
                &format!("No match for \"{}\". Esc clears.", panel.filter),
                status.width as usize,
            ),
            t.warn,
        )
    };
    f.render_widget(Paragraph::new(line), status);
    hit
}

/// Pure-ASCII 3x7 rotating Rusty gear frames (monospaced & unambiguous-width in every terminal).
const GEAR_3X7: [[&str; 3]; 4] = [
    [r" \_|_/ ", "--(O)--", r" / | \ "],
    [r" ._|_. ", " =(O)= ", r" ' | ' "],
    [r" / | \ ", "--(O)--", r" \ | / "],
    [r"  \|/  ", " -(O)- ", r"  /|\  "],
];

/// Inline 1-line spinning Rusty cog for streaming, tool execution, and benchmarking.
const COG_INLINE: [&str; 4] = ["(*)", "(+)", "(x)", "(+)"];

/// Render an `agy`-style conversational chat transcript inside an Agent panel.
/// In `Mode::Full`, centers the reading column on wide terminals and adds a compact live HUD bar
/// with a rotating ASCII Rusty gear. Uses semantic theme roles only for both Rusty & Classic skins.
fn draw_agent_body(
    f: &mut Frame,
    area: Rect,
    chat: &crate::provider::agent::ChatView<'_>,
    detail: Option<&crate::provider::agent::AgentDetailView<'_>>,
    full_screen: bool,
    llm_notice: Option<LlmHeroNotice<'_>>,
    t: &Theme,
) -> usize {
    use crate::provider::agent::ChatRole;
    use crate::provider::sanitize;

    if area.width < 4 || area.height == 0 {
        return 0;
    }

    let busy = chat.streaming || chat.running_tool.is_some() || chat.bench_step.is_some();
    let gear_frame = if busy {
        chat.started
            .map_or(0, |s| (s.elapsed().as_millis() / 140) as usize)
            % 4
    } else {
        0
    };
    let cog = COG_INLINE[gear_frame];
    let gear_style = if busy { t.border_active } else { t.ok };

    // In Full mode on wide terminals, center the reading column so prose & code stay crisp.
    let col_area = if full_screen && area.width > 112 {
        let col_w = 106u16.min(area.width);
        let pad_x = (area.width - col_w) / 2;
        Rect::new(area.x + pad_x, area.y, col_w, area.height)
    } else {
        area
    };

    // In Full mode, pin a sleek 1-line live HUD ribbon across the top of the reading column.
    let chat_area = if full_screen && col_area.height >= 8 {
        let [hud_area, hud_rule, rest] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(col_area);
        let hud_max = hud_area.width as usize;
        let mut hud_used = 1 + cog.chars().count() + " Rusty · ".chars().count();
        let model_clean = sanitize(chat.model);
        let model_budget = hud_max.saturating_sub(hud_used + 1);
        let model_fit = clip_chars(&model_clean, model_budget.max(6));
        hud_used += model_fit.chars().count();
        let mut hud = vec![
            Span::raw(" "),
            Span::styled(cog, gear_style),
            Span::styled(" Rusty · ", t.header),
            Span::styled(model_fit, t.dir),
        ];
        let mut try_push_chip = |txt: String, st: Style| {
            let cw = txt.chars().count();
            if hud_used + cw <= hud_max {
                hud_used += cw;
                hud.push(Span::styled(txt, st));
            }
        };
        if let Some(d) = detail {
            if let Some(tps) = d.last_tps {
                try_push_chip(format!(" · {tps:.0} tok/s"), t.ok);
            }
            if let Some(gpu) = &d.gpu {
                if gpu.vram_total > 0 {
                    let used_g = gpu.vram_used as f64 / (1024.0 * 1024.0 * 1024.0);
                    let tot_g = gpu.vram_total as f64 / (1024.0 * 1024.0 * 1024.0);
                    let mlbl = if gpu.mem_label.is_empty() {
                        "VRAM"
                    } else {
                        gpu.mem_label.as_str()
                    };
                    try_push_chip(format!(" · {mlbl} {used_g:.1}/{tot_g:.1}G"), t.panel);
                }
                try_push_chip(format!(" · GPU {:.0}%", gpu.util_pct), t.dim);
            }
            if d.ctx_limit > 0 && d.last_ctx_tokens > 0 {
                let pct = ((d.last_ctx_tokens as f64 / d.ctx_limit as f64) * 100.0).min(100.0);
                try_push_chip(format!(" · CTX {pct:.0}%"), t.dim);
            }
            if let Some(step) = &d.bench_status {
                try_push_chip(format!(" · bench {}", sanitize(step)), t.warn);
            }
        }
        f.render_widget(Paragraph::new(Line::from(hud)).style(t.panel), hud_area);
        let hud_rule_ch = if t.ascii { "-" } else { "─" };
        f.render_widget(
            Paragraph::new(hud_rule_ch.repeat(hud_rule.width as usize)).style(t.border),
            hud_rule,
        );
        rest
    } else {
        col_area
    };

    let width = chat_area.width.saturating_sub(2) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    if chat.entries.is_empty() {
        let g = GEAR_3X7[gear_frame];
        let mut hero: Vec<Line<'static>> = vec![
            Line::from(vec![
                Span::raw(" "),
                Span::styled(g[0], gear_style),
                Span::raw("  "),
                Span::styled("Rusty · local LLM workspace assistant", t.header),
            ]),
            Line::from(vec![
                Span::raw(" "),
                Span::styled(g[1], gear_style),
                Span::raw("  "),
                Span::styled("Model     ", t.label),
                Span::styled(sanitize(chat.model), t.dir),
            ]),
            Line::from(vec![
                Span::raw(" "),
                Span::styled(g[2], gear_style),
                Span::raw("  "),
                Span::styled("Endpoint  ", t.label),
                Span::styled(sanitize(chat.url), t.dim),
            ]),
            Line::raw(""),
            Line::styled(" Type a message below and press Enter to start.", t.panel),
        ];
        for wl in wrap_text(
            "F5 model · F7 quick bench · Shift+F7 full 3× · F9 full screen · Ctrl+S settings",
            width.saturating_sub(1).max(20),
        ) {
            hero.push(Line::styled(format!(" {wl}"), t.dim));
        }
        match llm_notice {
            Some(LlmHeroNotice::Offline(why)) => {
                hero.push(Line::raw(""));
                hero.push(Line::from(vec![
                    Span::styled(" ✗ LLM offline: ", t.bad),
                    Span::styled(sanitize(why), t.warn),
                ]));
            }
            Some(LlmHeroNotice::ModelMissing) => {
                hero.push(Line::raw(""));
                hero.push(Line::from(vec![
                    Span::styled(" ! Model not on server: ", t.warn),
                    Span::styled("press F5 to pick a model", t.panel),
                ]));
            }
            None => {}
        }
        if let Some(step) = chat.bench_step {
            hero.push(Line::raw(""));
            hero.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(cog, t.warn),
                Span::styled(
                    format!(" benchmarking {}… (F8 stops)", sanitize(step)),
                    t.warn,
                ),
            ]));
        }
        let top_pad = if full_screen && chat_area.height > hero.len() as u16 + 4 {
            (chat_area.height - hero.len() as u16) / 3
        } else {
            1
        };
        for _ in 0..top_pad {
            lines.push(Line::raw(""));
        }
        lines.extend(hero);
        f.render_widget(Paragraph::new(lines).style(t.panel), chat_area);
        return 0;
    }

    let last_idx = chat.entries.len().saturating_sub(1);

    for (i, entry) in chat.entries.iter().enumerate() {
        if i > 0 {
            lines.push(Line::raw(""));
        }
        let is_live = chat.streaming && i == last_idx && entry.role == ChatRole::Assistant;
        match entry.role {
            ChatRole::User => {
                lines.push(Line::from(vec![Span::styled(" you › ", t.header)]));
                for wl in wrap_text(
                    &crate::markdown::sanitize_multiline(&entry.content),
                    width.saturating_sub(1),
                ) {
                    lines.push(Line::from(vec![Span::raw(" "), Span::styled(wl, t.dir)]));
                }
            }
            ChatRole::Assistant => {
                let mut head = vec![Span::styled(" rusty › ", t.ok)];
                if let Some(m) = &entry.model {
                    head.push(Span::styled(sanitize(m), t.dim));
                }
                if is_live {
                    let state = if chat.thinking_chars > 0 && !chat.received_visible {
                        format!("  {cog} thinking…")
                    } else {
                        format!("  {cog} streaming…")
                    };
                    head.push(Span::styled(state, t.border_active));
                } else if let Some(meta) = &entry.meta {
                    head.push(Span::styled(format!("  · {}", sanitize(meta)), t.dim));
                }
                lines.push(Line::from(head));

                if entry.content.is_empty() && is_live {
                    let wait_msg = if chat.thinking_chars > 0 {
                        " (reasoning…)"
                    } else {
                        " (waiting for first token…)"
                    };
                    lines.push(Line::styled(wait_msg, t.dim));
                } else {
                    lines.extend(crate::markdown::render(&entry.content, width, t));
                }
            }
            ChatRole::ToolOk => {
                let name = entry.model.as_deref().unwrap_or("tool");
                // Extra space after ▸ keeps alignment crisp in Windows Terminal / Cascadia.
                let mut head = vec![
                    Span::styled(" ▸ ", t.label),
                    Span::styled(sanitize(name), t.ok),
                ];
                if let Some(meta) = &entry.meta {
                    head.push(Span::styled(format!(" · {}", sanitize(meta)), t.dim));
                }
                lines.push(Line::from(head));
                for wl in wrap_text(
                    &crate::markdown::sanitize_multiline(&entry.content),
                    width.saturating_sub(3),
                ) {
                    lines.push(Line::from(vec![Span::raw("   "), Span::styled(wl, t.dim)]));
                }
                if let Some((hint, preview)) = &entry.preview {
                    lines.extend(crate::highlight::render_code_lines(
                        preview,
                        Some(hint.as_str()),
                        width,
                        "   │ ",
                        t.dim,
                        t.panel,
                        t,
                    ));
                }
            }
            ChatRole::ToolDenied => {
                let name = entry.model.as_deref().unwrap_or("tool");
                let mut head = vec![
                    Span::styled(" ✗ ", t.bad),
                    Span::styled(sanitize(name), t.bad),
                ];
                if let Some(meta) = &entry.meta {
                    head.push(Span::styled(format!(" · {}", sanitize(meta)), t.warn));
                }
                lines.push(Line::from(head));
                for wl in wrap_text(
                    &crate::markdown::sanitize_multiline(&entry.content),
                    width.saturating_sub(3),
                ) {
                    lines.push(Line::from(vec![Span::raw("   "), Span::styled(wl, t.warn)]));
                }
            }
            ChatRole::Bench => {
                let model = entry.model.as_deref().unwrap_or("model");
                let mut head = vec![
                    Span::styled(" ▸ ", t.border_active),
                    Span::styled(format!("Bench · {}", sanitize(model)), t.header),
                ];
                if let Some(meta) = &entry.meta {
                    head.push(Span::styled(format!("  [{}]", sanitize(meta)), t.dim));
                }
                lines.push(Line::from(head));
                for raw_line in entry.content.lines() {
                    let clean = crate::markdown::sanitize_multiline(raw_line);
                    if clean.trim().is_empty() {
                        lines.push(Line::raw(""));
                    } else if clean.contains("░▒▓") && clean.contains("▓▒░") {
                        lines.push(Line::styled(t.safe_text(&clean), t.header));
                    } else if let Some(prefix) = clean.strip_suffix(" PASS") {
                        lines.push(Line::from(vec![
                            Span::styled(prefix.to_string(), t.panel),
                            Span::styled(" PASS", t.ok),
                        ]));
                    } else if let Some(prefix) = clean.strip_suffix(" FAIL") {
                        lines.push(Line::from(vec![
                            Span::styled(prefix.to_string(), t.panel),
                            Span::styled(" FAIL", t.bad),
                        ]));
                    } else if let Some(prefix) = clean.strip_suffix(" running…") {
                        lines.push(Line::from(vec![
                            Span::styled(prefix.to_string(), t.panel),
                            Span::styled(" running…", t.warn),
                        ]));
                    } else if let Some((lbl, val)) = [
                        "  Model  ",
                        "  GPU    ",
                        "  Mem    ",
                        "  Host   ",
                        "  Score  ",
                        "  Speed  ",
                        "  Clocks ",
                        "  Time   ",
                        "  Status ",
                    ]
                    .iter()
                    .find_map(|p| clean.strip_prefix(p).map(|v| (*p, v)))
                    {
                        let vstyle = if lbl == "  Status "
                            && (val.contains("ERROR") || val.contains("CANCELLED"))
                        {
                            t.bad
                        } else if lbl == "  Score  " {
                            if val.contains("(100%)") {
                                t.ok
                            } else {
                                t.warn
                            }
                        } else {
                            t.panel
                        };
                        let rest_w = width.saturating_sub(lbl.chars().count()).max(12);
                        for (i, wl) in wrap_text(val, rest_w).into_iter().enumerate() {
                            if i == 0 {
                                lines.push(Line::from(vec![
                                    Span::styled(lbl.to_string(), t.label),
                                    Span::styled(wl, vstyle),
                                ]));
                            } else {
                                lines.push(Line::from(vec![
                                    Span::raw(" ".repeat(lbl.chars().count())),
                                    Span::styled(wl, vstyle),
                                ]));
                            }
                        }
                    } else {
                        lines.push(Line::styled(clean, t.dim));
                    }
                }
            }
            ChatRole::Error => {
                lines.push(Line::from(vec![Span::styled(" ✗ error › ", t.bad)]));
                for wl in wrap_text(
                    &crate::markdown::sanitize_multiline(&entry.content),
                    width.saturating_sub(1),
                ) {
                    lines.push(Line::from(vec![Span::raw(" "), Span::styled(wl, t.bad)]));
                }
            }
        }
    }

    if let Some(approval) = chat.pending_approval {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            // Two spaces after ⏸: unicode-width counts U+23F8 as 1 cell, while emoji fallback
            // in Windows Terminal draws it ~2 cells wide and otherwise hugs the next word.
            Span::styled(if t.limited_font { " || " } else { " ⏸  " }, t.warn),
            Span::styled(
                format!(
                    "paused before approval gate · {}",
                    sanitize(&approval.tool_name)
                ),
                t.warn,
            ),
        ]));
        for wl in wrap_text(&sanitize(&approval.summary), width.saturating_sub(3)) {
            lines.push(Line::from(vec![
                Span::raw("   "),
                Span::styled(wl, t.label),
            ]));
        }
        for wl in wrap_text(
            &format!("target: {}", sanitize(&approval.target_identity)),
            width.saturating_sub(3),
        ) {
            lines.push(Line::from(vec![Span::raw("   "), Span::styled(wl, t.dim)]));
        }
        if let Some(preview) = approval.content_preview(16) {
            lines.extend(crate::highlight::render_code_lines(
                &preview,
                approval.preview_hint(),
                width,
                "   │ ",
                t.dim,
                t.panel,
                t,
            ));
        }
        lines.push(Line::from(vec![
            Span::raw("   "),
            Span::styled("Enter / F6", t.label),
            Span::styled(" opens approval gate · ", t.dim),
            Span::styled("↑↓", t.label),
            Span::styled(" scroll · ", t.dim),
            Span::styled("Esc", t.label),
            Span::styled(" denies", t.dim),
        ]));
    } else if let Some(tool) = chat.running_tool {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            format!(" {cog} running tool `{}`…", sanitize(tool)),
            t.border_active,
        ));
    } else if let Some(step) = chat.bench_step {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            format!(" {cog} benchmarking {}… (F8 stops)", sanitize(step)),
            t.warn,
        ));
    }

    let view_h = chat_area.height as usize;
    let max_scroll = lines.len().saturating_sub(view_h);
    let from_bottom = chat.scroll_from_bottom.min(max_scroll);
    let top = max_scroll.saturating_sub(from_bottom);
    f.render_widget(
        Paragraph::new(lines).style(t.panel).scroll((top as u16, 0)),
        chat_area,
    );
    max_scroll
}

/// Word-wrap multiline text to fit `max_w` character cells.
fn wrap_text(text: &str, max_w: usize) -> Vec<String> {
    let max_w = max_w.max(8);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_len = 0usize;
        for word in raw_line.split_inclusive(' ') {
            let wlen = word.chars().count();
            if cur_len > 0 && cur_len + wlen > max_w {
                out.push(cur.trim_end().to_string());
                cur.clear();
                cur_len = 0;
            }
            if wlen > max_w {
                for ch in word.chars() {
                    if cur_len >= max_w {
                        out.push(std::mem::take(&mut cur));
                        cur_len = 0;
                    }
                    cur.push(ch);
                    cur_len += 1;
                }
            } else {
                cur.push_str(word);
                cur_len += wlen;
            }
        }
        if !cur.is_empty() {
            out.push(cur.trim_end().to_string());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn meter_track_bg(t: &Theme) -> Option<Color> {
    let mode = theme_color_mode(t);
    if !t.rich || mode == ThemeColorMode::Ansi16 {
        return None;
    }
    let base = t.panel.bg.or(t.ground.bg)?;
    let hint = t.dim.fg.or(t.border.fg)?;
    Some(lerp_theme_color(
        base,
        hint,
        if t.light_bg { 0.18 } else { 0.22 },
        mode,
    ))
}

/// Style a 4-core `Performance` cluster cell (`" 0 ██   1 ▎    2      3    "`) so each core's
/// 3-cell mini-meter gets a visible recessed track groove and heat gradient.
fn style_core_cluster_line(text: &str, t: &Theme) -> Line<'static> {
    let chars: Vec<char> = text.chars().collect();
    // Each core group in `perf.rs` is formatted as `"{i:>2} {meter3}"` joined by `" "` (7 chars/core, last 6).
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut pos = 0usize;
    while pos + 6 <= chars.len() {
        let lbl: String = chars[pos..pos + 3].iter().collect();
        let bar: String = chars[pos + 3..pos + 6].iter().collect();
        spans.push(Span::styled(lbl, t.label));
        spans.extend(gauge_line(&bar, t).spans);
        pos += 6;
        if pos < chars.len() {
            let sep: String = chars[pos..pos + 1].iter().collect();
            spans.push(Span::raw(sep));
            pos += 1;
        }
    }
    if pos < chars.len() {
        let rest: String = chars[pos..].iter().collect();
        spans.push(Span::raw(rest));
    }
    Line::from(spans)
}

/// A meter coloured by where each cell sits: smooth RGB gradient (`ok` → `warn` → `bad`)
/// with a subtle recessed track groove in `Rich` TrueColor/256 mode, or crisp 70%/90% thresholds
/// on Flat/16-color terminals. Empty strings (rows with no meter) stay blank.
fn gauge_line(text: &str, t: &Theme) -> Line<'static> {
    if text.is_empty() {
        return Line::default();
    }
    let owned;
    let src = if t.limited_font {
        owned = t.safe_text(text);
        owned.as_str()
    } else {
        text
    };
    let n = src.chars().count().max(1);
    let fg = |s: Style| Style::default().fg(s.fg.unwrap_or_default());
    let mode = theme_color_mode(t);
    let track_bg = meter_track_bg(t);
    let smooth_rgb = t.rich
        && mode != ThemeColorMode::Ansi16
        && t.ok.fg.is_some()
        && t.warn.fg.is_some()
        && t.bad.fg.is_some();
    Line::from(
        src.chars()
            .enumerate()
            .map(|(i, c)| {
                let at = (i + 1) as f64 / n as f64;
                let mut style = if smooth_rgb {
                    let (ok, warn, bad) = (t.ok.fg.unwrap(), t.warn.fg.unwrap(), t.bad.fg.unwrap());
                    let col = if at <= 0.65 {
                        lerp_theme_color(ok, warn, (at / 0.65) as f32 * 0.55, mode)
                    } else if at <= 0.88 {
                        lerp_theme_color(ok, warn, 0.55 + ((at - 0.65) / 0.23) as f32 * 0.45, mode)
                    } else {
                        lerp_theme_color(warn, bad, ((at - 0.88) / 0.12) as f32, mode)
                    };
                    Style::default().fg(col)
                } else if at <= 0.7 {
                    fg(t.ok)
                } else if at <= 0.9 {
                    fg(t.warn)
                } else {
                    fg(t.bad)
                };
                if let Some(bg) = track_bg {
                    style = style.bg(bg);
                }
                Span::styled(c.to_string(), style)
            })
            .collect::<Vec<_>>(),
    )
}

/// Truncate `text` to at most `max_chars` characters, appending `…` when clipped.
fn clip_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() > max_chars {
        let keep: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{keep}…")
    } else {
        text.to_string()
    }
}

/// Center `content` inside a headline bar of `width` cells, tucking an optional right-side
/// hint (`Ctrl+C cancel `) at the far right without pulling the info text off-center when room permits.
fn center_news_line(
    content: Vec<Span<'static>>,
    hint: Option<&str>,
    width: usize,
    t: &Theme,
) -> Line<'static> {
    let content_w: usize = content.iter().map(|s| s.content.chars().count()).sum();
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(content.len() + 3);
    if let Some(h) = hint {
        let hint_w = h.chars().count();
        if content_w + 2 + hint_w <= width {
            let ideal_left = width.saturating_sub(content_w) / 2;
            let left_pad = if ideal_left + content_w + 2 + hint_w <= width {
                ideal_left
            } else {
                width.saturating_sub(hint_w + 2 + content_w) / 2
            };
            let right_gap = width.saturating_sub(left_pad + content_w + hint_w);
            if left_pad > 0 {
                spans.push(Span::raw(" ".repeat(left_pad)));
            }
            spans.extend(content);
            if right_gap > 0 {
                spans.push(Span::raw(" ".repeat(right_gap)));
            }
            spans.push(Span::styled(h.to_string(), t.news_dim));
            return Line::from(spans);
        }
    }
    let left_pad = width.saturating_sub(content_w) / 2;
    if left_pad > 0 {
        spans.push(Span::raw(" ".repeat(left_pad)));
    }
    spans.extend(content);
    Line::from(spans)
}

/// Angled yellow/black caution-tape headline bar for approval and destructive delete gates.
///
/// Uses Unicode Block Elements quadrants (`▗`, `▛`, `▘`, `▟` — U+2597..U+259F) instead of
/// geometric triangles (`◢`/`◤`) because terminals draw Block Elements natively at 100% cell
/// height edge-to-edge without vertical font padding, giving crisp continuous `/` stripes.
fn hazard_gate_line(label: &str, width: usize, t: &Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    // Always preserve visible diagonal stripes on both sides whenever the terminal is wide enough.
    let min_flank = if width >= 24 {
        4
    } else if width >= 16 {
        2
    } else {
        0
    };
    let max_inner = width.saturating_sub(min_flank * 2 + 2);
    let banner = if max_inner == 0 {
        String::new()
    } else {
        format!(" {} ", clip_chars(label, max_inner))
    };
    let banner_w = banner.chars().count();
    let total_flank = width.saturating_sub(banner_w);
    let left_w = total_flank / 2;
    let right_w = total_flank - left_w;

    // Left flank (`…▛▗▛▗`): `▗` (lower-right yellow) meets the yellow banner with a `/` slant.
    // On Linux console fonts lacking quadrant blocks, fall back to crisp `/` stripes.
    let left: String = (0..left_w)
        .map(|i| {
            let dist = left_w - 1 - i;
            if t.limited_font {
                if dist.is_multiple_of(2) { '/' } else { ' ' }
            } else if dist.is_multiple_of(2) {
                '▗'
            } else {
                '▛'
            }
        })
        .collect();
    // Right flank (`▘▟▘▟…`): `▘` (upper-left yellow) leaves the yellow banner with the same `/` slant.
    let right: String = (0..right_w)
        .map(|j| {
            if t.limited_font {
                if j.is_multiple_of(2) { '/' } else { ' ' }
            } else if j.is_multiple_of(2) {
                '▘'
            } else {
                '▟'
            }
        })
        .collect();

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(3);
    if !left.is_empty() {
        spans.push(Span::styled(left, t.gate_stripe));
    }
    if !banner.is_empty() {
        spans.push(Span::styled(banner, t.gate_band));
    }
    if !right.is_empty() {
        spans.push(Span::styled(right, t.gate_stripe));
    }
    Line::from(spans)
}

/// "Breaking news": gates, long-running actions, or what just finished. Lives above the command
/// line so prompts stay yours while jobs run.
fn draw_news(f: &mut Frame, area: Rect, app: &App) {
    if area.height == 0 {
        return;
    }
    let t = &app.theme;
    let w = area.width as usize;

    // 1. Open approval / destructive delete gate modal: angled yellow/black hazard stripes.
    if let Some(Popup::Approve { approval, .. }) = &app.popup {
        let label = format!(
            "APPROVAL GATE · {} · A approve · D/Esc deny",
            crate::provider::sanitize(&approval.tool_name)
        );
        f.render_widget(
            Paragraph::new(hazard_gate_line(&label, w, t)).style(t.gate_stripe),
            area,
        );
        return;
    }
    if let Some(Popup::Delete(plan)) = &app.popup {
        let label = format!(
            "DELETE GATE · {} · D delete · Esc cancel",
            crate::provider::sanitize(&plan.what())
        );
        f.render_widget(
            Paragraph::new(hazard_gate_line(&label, w, t)).style(t.gate_stripe),
            area,
        );
        return;
    }

    const SPIN: [&str; 4] = ["|", "/", "-", "\\"];

    // 2. Running background job (delete, copy, move, service/container/k8s action): centered.
    if let Some(job) = app.jobs.running.first() {
        // Progress first; the label gets whatever room is left, so the bar never falls off.
        let mut tail: Vec<Span> = vec![Span::raw("  ")];
        if job.cancel_requested() {
            tail.push(Span::styled(
                "cancelling…",
                t.warn.bg(t.news.bg.unwrap_or_default()),
            ));
        } else if let Some(total) = job.total.filter(|t| *t > 0) {
            let pct = (job.done as f64 / total as f64).clamp(0.0, 1.0);
            let cells = 16;
            let filled = (pct * cells as f64).round() as usize;
            tail.push(Span::styled("█".repeat(filled), t.news_accent));
            tail.push(Span::styled("░".repeat(cells - filled), t.news_dim));
            tail.push(Span::raw(format!(
                " {:>3.0}%  {} / {}",
                pct * 100.0,
                human_bytes(job.done),
                human_bytes(total)
            )));
            if let Some(eta) = job.eta() {
                tail.push(Span::raw(format!("  {} left", human_duration(eta))));
            }
        } else {
            tail.push(Span::raw(human_duration(job.started.elapsed())));
        }
        let more = app.jobs.running.len() - 1;
        if more > 0 {
            tail.push(Span::styled(format!("   +{more} more"), t.news_accent));
        }
        let hint = "Ctrl+C cancel ";
        let tail_w: usize = tail.iter().map(|s| s.content.chars().count()).sum();
        let room = w.saturating_sub(3 + tail_w + hint.len() + 2);
        let room = if room >= 8 {
            room
        } else {
            w.saturating_sub(3 + tail_w + 1)
        };
        let label = clip_chars(&job.label, room);
        let frame = (job.started.elapsed().as_millis() / 120) as usize % SPIN.len();
        let mut content = vec![
            Span::styled(format!(" {} ", SPIN[frame]), t.news_accent),
            Span::raw(label),
        ];
        content.extend(tail);
        let line = center_news_line(content, Some(hint), w, t);
        f.render_widget(Paragraph::new(line).style(t.news), area);
        return;
    }

    // 2b. Running durable background job (survives Ctrl+Q / SSH disconnect): centered.
    if let Some(dj) = app.durable.running.first() {
        let mut tail: Vec<Span> = vec![Span::raw("  ")];
        if let Some(frac) = dj.fraction() {
            let cells = 14;
            let filled = (frac * cells as f64).round() as usize;
            tail.push(Span::styled("█".repeat(filled), t.news_accent));
            tail.push(Span::styled("░".repeat(cells - filled), t.news_dim));
            if dj.unit == "bytes" {
                let tot = dj.total.unwrap_or(0);
                tail.push(Span::raw(format!(
                    " {:>3.0}%  {} / {}",
                    frac * 100.0,
                    human_bytes(dj.done),
                    human_bytes(tot)
                )));
                if let Some(r) = dj.rate_bps.filter(|&r| r > 0.0) {
                    tail.push(Span::raw(format!("  {}/s", human_bytes(r as u64))));
                }
            } else {
                tail.push(Span::raw(format!(
                    " {:>3.0}%  {} / {}",
                    frac * 100.0,
                    dj.done,
                    dj.total.unwrap_or(0)
                )));
            }
            if let Some(eta) = dj.eta() {
                tail.push(Span::raw(format!("  {} left", human_duration(eta))));
            }
        } else {
            tail.push(Span::raw(dj.progress_summary()));
        }
        let more = app.durable.running.len().saturating_sub(1);
        if more > 0 {
            tail.push(Span::styled(format!("   +{more} more"), t.news_accent));
        }
        let hint = "F2→Jobs [durable] ";
        let tail_w: usize = tail.iter().map(|s| s.content.chars().count()).sum();
        let room = w.saturating_sub(3 + tail_w + hint.len() + 2);
        let room = if room >= 8 {
            room
        } else {
            w.saturating_sub(3 + tail_w + 1)
        };
        let label = clip_chars(&dj.label, room);
        let frame = (app.started.elapsed().as_millis() / 160) as usize % SPIN.len();
        let mut content = vec![
            Span::styled(format!(" {} ", SPIN[frame]), t.news_accent),
            Span::raw(label),
        ];
        content.extend(tail);
        let line = center_news_line(content, Some(hint), w, t);
        f.render_widget(Paragraph::new(line).style(t.news), area);
        return;
    }

    // 3. Running Agent background tool (e.g. approved delete_path / copy_directory / move_file): centered.
    if let Some(tp) = app.active_tool_progress() {
        let tail: Vec<Span> = vec![Span::styled(
            format!("  {}", human_duration(tp.started.elapsed())),
            t.news_dim,
        )];
        let hint = "Ctrl+C stop ";
        let tail_w: usize = tail.iter().map(|s| s.content.chars().count()).sum();
        let room = w.saturating_sub(3 + tail_w + hint.len() + 2);
        let room = if room >= 8 {
            room
        } else {
            w.saturating_sub(3 + tail_w + 1)
        };
        let label = clip_chars(&crate::provider::sanitize(&tp.summary), room);
        let frame = (tp.started.elapsed().as_millis() / 120) as usize % SPIN.len();
        let mut content = vec![
            Span::styled(format!(" {} ", SPIN[frame]), t.news_accent),
            Span::raw(label),
        ];
        content.extend(tail);
        let line = center_news_line(content, Some(hint), w, t);
        f.render_widget(Paragraph::new(line).style(t.news), area);
        return;
    }

    // 4. Live F7 Bench progress bar in the headline bar: centered.
    if let Some(bp) = app.active_bench_progress() {
        let total = bp.total.max(1);
        let completed = bp.step.saturating_sub(1).min(total);
        let pct = (completed as f64 / total as f64).clamp(0.0, 1.0);
        let cells = 16;
        let filled = (pct * cells as f64).round() as usize;
        let tail: Vec<Span> = vec![
            Span::raw("  "),
            Span::styled("█".repeat(filled), t.news_accent),
            Span::styled("░".repeat(cells - filled), t.news_dim),
            Span::raw(format!(
                " {:>3.0}%  {} / {}  {}",
                pct * 100.0,
                bp.step,
                total,
                human_duration(bp.started.elapsed())
            )),
        ];
        let hint = "Ctrl+C cancel ";
        let tail_w: usize = tail.iter().map(|s| s.content.chars().count()).sum();
        let room = w.saturating_sub(3 + tail_w + hint.len() + 2);
        let room = if room >= 8 {
            room
        } else {
            w.saturating_sub(3 + tail_w + 1)
        };
        let raw_label = format!(
            "Bench {} · {}",
            crate::provider::sanitize(&bp.model),
            crate::provider::sanitize(&bp.label)
        );
        let label = clip_chars(&raw_label, room);
        let frame = (bp.started.elapsed().as_millis() / 120) as usize % SPIN.len();
        let mut content = vec![
            Span::styled(format!(" {} ", SPIN[frame]), t.news_accent),
            Span::raw(label),
        ];
        content.extend(tail);
        let line = center_news_line(content, Some(hint), w, t);
        f.render_widget(Paragraph::new(line).style(t.news), area);
        return;
    }

    // 5. Inline Agent approval gate waiting for review: angled yellow/black hazard stripes.
    if let Some((approval, on_active)) = app.pending_gate() {
        let tool = crate::provider::sanitize(&approval.tool_name);
        let label = if on_active {
            format!("GATE PAUSED · {tool} · Enter/F6 open · Esc deny")
        } else {
            format!("GATE PAUSED · {tool} · Tab to Agent · F6 open")
        };
        f.render_widget(
            Paragraph::new(hazard_gate_line(&label, w, t)).style(t.gate_stripe),
            area,
        );
        return;
    }

    // 6. Completed job verdict: centered.
    if let Some(v) = &app.jobs.verdict {
        let (mark, style) = if v.error {
            (
                if t.ascii {
                    " x "
                } else if t.limited_font {
                    " × "
                } else {
                    " ✗ "
                },
                t.bad,
            )
        } else {
            (if t.limited_font { " * " } else { " ✓ " }, t.ok)
        };
        let style = style.bg(t.news.bg.unwrap_or_default());
        let text = t.safe_text(&clip_chars(&v.text, w.saturating_sub(3)));
        let content = vec![Span::styled(mark, style), Span::styled(text, style)];
        let line = center_news_line(content, None, w, t);
        f.render_widget(Paragraph::new(line).style(t.news), area);
        return;
    }

    // 7. No news: the rolling / still ticker.
    draw_ticker(f, area, app);
}

/// No news: the ticker. Who and where, what is missing, and hints for this panel.
fn draw_ticker(f: &mut Frame, area: Rect, app: &App) {
    use crate::ticker;
    let t = &app.theme;
    let now = chrono::Local::now().format("%a %d %b").to_string();
    let info = ticker::info(&app.host, ticker::uptime(), &now);
    let segs = ticker::segments(
        info,
        &app.probe.get(),
        app.panels[app.active].provider.source(),
    );
    let w = area.width as usize;
    let since = app.started.elapsed();
    // On degraded consoles (Linux VT / serial / ASCII), automatically keep the headline still
    // so 115200 baud serial links and fbcon never waste bandwidth on 8 Hz horizontal scrolling.
    let mode = if t.limited_font {
        crate::config::Headline::Still
    } else {
        app.config.headline
    };
    let line = match mode {
        crate::config::Headline::Scroll => {
            let step = (since.as_millis() / ticker::STEP.as_millis()) as usize;
            ticker::scrolling(&segs, w, step, t)
        }
        crate::config::Headline::Still => {
            let which = (since.as_secs() / ticker::HOLD.as_secs()) as usize;
            ticker::still(&segs, w, which, t)
        }
    };
    f.render_widget(Paragraph::new(line).style(t.news), area);
}

/// The live details pane: the same facts F3 shows, minus the ones that cost a subprocess.
fn draw_details(f: &mut Frame, area: Rect, panel: &Panel, t: &Theme) {
    let p = &panel.provider;
    if let Some(detail) = p.agent_detail() {
        draw_agent_details(f, area, &detail, t);
        return;
    }
    if let Some(detail) = p.search_detail(panel.cursor) {
        draw_search_details(f, area, &detail, t);
        return;
    }
    if !panel.has_selection() {
        f.render_widget(frame(t, "Details".into(), false), area);
        return;
    }
    let rows = p.details(panel.cursor);
    let title = p
        .items()
        .get(panel.cursor)
        .map_or_else(|| "Details".to_string(), |i| i.name.clone());
    let block = frame(t, fit_title(title, area.width), false);
    let kw = rows
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line> = rows
        .into_iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!("{k:<kw$}  "), t.label),
                Span::raw(v),
            ])
        })
        .collect();

    let Some(graph) = p.graph(panel.cursor) else {
        lines.push(Line::raw(""));
        lines.push(Line::styled("F3 for more", t.dim));
        f.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    };

    // Facts, then the meters (cores), then the history graph in whatever height is left.
    let inner = block.inner(area);
    f.render_widget(block, area);
    let bar_lines = meter_lines(&graph.bars, inner.width, t);
    let [facts, bars, _, chart] = Layout::vertical([
        Constraint::Length(lines.len() as u16),
        Constraint::Length(bar_lines.len() as u16),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(lines), facts);
    f.render_widget(Paragraph::new(bar_lines), bars);
    draw_graph(f, chart, &graph, t);
}

/// F9 Detail pane for `Source::Find` (`Search`): metadata + syntax-highlighted match context.
fn draw_search_details(
    f: &mut Frame,
    area: Rect,
    d: &crate::provider::find::SearchDetailView,
    t: &Theme,
) {
    use crate::highlight::{Lang, highlight_line};

    let block = frame(t, fit_title(d.title.clone(), area.width), false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 12 || inner.height < 4 {
        return;
    }

    let kw = d
        .meta
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line<'static>> = d
        .meta
        .iter()
        .map(|(k, v)| {
            let max_v = (inner.width as usize).saturating_sub(kw + 3).max(8);
            let val: String = if v.chars().count() > max_v {
                v.chars()
                    .take(max_v.saturating_sub(1))
                    .chain(['…'])
                    .collect()
            } else {
                v.clone()
            };
            Line::from(vec![
                Span::styled(format!(" {k:<kw$}  "), t.label),
                Span::styled(val, t.panel),
            ])
        })
        .collect();

    lines.push(Line::raw(""));
    let rule = if t.ascii { "-" } else { "─" };
    let head = format!(" {rule}{rule} {} ", d.preview_heading);
    let tail_len = (inner.width as usize).saturating_sub(head.chars().count());
    lines.push(Line::from(vec![
        Span::styled(head, t.border_active),
        Span::styled(rule.repeat(tail_len), t.border),
    ]));

    let lang = Lang::detect(Some(&d.lang_hint), d.preview.first().map(|p| p.text.as_str()));
    let num_w = d
        .preview
        .iter()
        .map(|p| p.line_no)
        .max()
        .unwrap_or(1)
        .to_string()
        .len()
        .max(3);
    let sep = if t.ascii { "|" } else { "│" };
    let arrow = if t.ascii { ">" } else { "›" };
    let gutter_w = 2 + num_w + 3; // "› 123 │ "
    let code_w = (inner.width as usize).saturating_sub(gutter_w).max(8);

    let max_preview_rows = (inner.height as usize)
        .saturating_sub(lines.len() + 2)
        .max(1);

    for pl in d.preview.iter().take(max_preview_rows) {
        let mark = if pl.is_match { arrow } else { " " };
        let gutter_style = if pl.is_match { t.title_active } else { t.dim };
        let gutter = format!("{mark} {:>w$} {sep} ", pl.line_no, w = num_w);
        let mut spans = vec![Span::styled(gutter, gutter_style)];

        if !pl.spans.is_empty() {
            // Render matched line with explicit highlight on matched byte spans so hits pop.
            let mut shown = 0usize;
            let mut pos = 0usize;
            for &(s, e) in &pl.spans {
                let s = s.min(pl.text.len());
                let e = e.min(pl.text.len());
                if s > pos && shown < code_w {
                    let seg: String = pl.text[pos..s]
                        .chars()
                        .take(code_w.saturating_sub(shown))
                        .collect();
                    shown += seg.chars().count();
                    spans.extend(highlight_line(&seg, lang, t.panel, t));
                }
                if e > s && shown < code_w {
                    let seg: String = pl.text[s..e]
                        .chars()
                        .take(code_w.saturating_sub(shown))
                        .collect();
                    shown += seg.chars().count();
                    spans.push(Span::styled(seg, t.title_active));
                }
                pos = e;
            }
            if pos < pl.text.len() && shown < code_w {
                let seg: String = pl.text[pos..]
                    .chars()
                    .take(code_w.saturating_sub(shown))
                    .collect();
                spans.extend(highlight_line(&seg, lang, t.panel, t));
            }
        } else {
            let clipped: String = if pl.text.chars().count() > code_w {
                pl.text
                    .chars()
                    .take(code_w.saturating_sub(1))
                    .chain(['…'])
                    .collect()
            } else {
                pl.text.clone()
            };
            spans.extend(highlight_line(&clipped, lang, t.panel, t));
        }
        lines.push(Line::from(spans));
    }

    if let Some(note) = &d.note {
        lines.push(Line::styled(format!(" {note}"), t.dim));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        " F3 View at line · F4 Edit at line · F5 Group · F7 New",
        t.dim,
    ));

    f.render_widget(Paragraph::new(lines).style(t.panel), inner);
}

fn fmt_k(n: usize) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Full-screen (`F9 Full`) LLM Bench Workbench rendered beside Agent Chat:
/// top-left facts + hardware/BW gauges, top-right live Decode Speed graph,
/// middle full leaderboard with Rich speed bars, and bottom `[1/8]..[8/8]` task breakdown.
fn draw_agent_full_workbench(
    f: &mut Frame,
    area: Rect,
    d: &crate::provider::agent::AgentDetailView<'_>,
    t: &Theme,
) {
    use crate::provider::sanitize;

    let block = frame(
        t,
        fit_title("Agent · Full Bench Workbench".into(), area.width),
        false,
    );
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 24 || inner.height < 10 {
        draw_agent_details(f, area, d, t);
        return;
    }

    let sec = |title: &str| {
        if t.ascii {
            format!(".== {title} ==.")
        } else if t.limited_font {
            format!("░▒▒ {title} ▒▒░")
        } else {
            format!("░▒▓ {title} ▓▒░")
        }
    };
    let fmt_meter = |frac: f64, w: usize| t.safe_text(&crate::provider::perf::meter(frac, w));

    let top_h = (inner.height / 2).clamp(9, 13);
    let [top_area, board_area] =
        Layout::vertical([Constraint::Length(top_h), Constraint::Fill(1)]).areas(inner);
    let [hw_area, _, graph_area] = Layout::horizontal([
        Constraint::Percentage(47),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(top_area);

    // 1. Top-Left: Session speed + right-aligned Hardware & Context gauges (matching Detail view).
    let hw_w = hw_area.width as usize;
    let right_pad_line =
        |prefix: Vec<Span<'static>>, val: String, val_style: Style| -> Line<'static> {
            let used: usize = prefix.iter().map(|s| s.content.chars().count()).sum();
            let max_val = hw_w.saturating_sub(used + 2).max(4);
            let fit_val = clip_chars(&val, max_val);
            let vlen = fit_val.chars().count();
            let gap = hw_w.saturating_sub(used + vlen + 1).max(1);
            let mut spans = prefix;
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(fit_val, val_style));
            Line::from(spans)
        };
    let bar_fallback = |frac: f64| -> Style {
        if frac >= 0.90 {
            t.bad
        } else if frac >= 0.70 {
            t.warn
        } else {
            t.ok
        }
    };

    let mut hw_lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled("Model ", t.label),
            Span::styled(
                clip_chars(&sanitize(&d.model), hw_w.saturating_sub(7).max(8)),
                t.header,
            ),
        ]),
        Line::from(vec![
            Span::styled("Speed ", t.label),
            Span::styled(
                d.last_tps
                    .map_or_else(|| "—".into(), |v| format!("{v:.0} tok/s")),
                t.ok,
            ),
            Span::styled(
                d.last_ttft_ms
                    .map_or_else(String::new, |ms| format!(" · TTFT {ms}ms")),
                t.dim,
            ),
        ]),
    ];
    if top_h >= 9 {
        hw_lines.push(Line::styled(
            clip_chars(&sec("Hardware & Context"), hw_w.saturating_sub(1).max(10)),
            t.header,
        ));
    }
    let meter_w = if hw_w >= 38 { 10 } else { 8 };
    let mlbl = d
        .gpu
        .as_ref()
        .map(|g| {
            if g.mem_label.is_empty() {
                "VRAM"
            } else {
                g.mem_label.as_str()
            }
        })
        .unwrap_or("VRAM");
    let lbl_w = mlbl.chars().count().max(4) + 1;
    let val_room = hw_w.saturating_sub(lbl_w + meter_w + 2);
    if let Some(gpu) = &d.gpu {
        let ufrac = (gpu.util_pct / 100.0).clamp(0.0, 1.0);
        let mut prefix = vec![Span::styled(format!("{:<lbl_w$}", "GPU"), t.label)];
        if t.rich {
            prefix.extend(gauge_line(&fmt_meter(ufrac, meter_w), t).spans);
        } else {
            prefix.push(Span::styled(fmt_meter(ufrac, meter_w), bar_fallback(ufrac)));
        }
        let sep = if val_room >= 16 {
            if t.ascii { " . " } else { " · " }
        } else {
            " "
        };
        let mut info = format!("{:.0}%", gpu.util_pct);
        if let Some(c) = gpu.temp_c {
            if t.ascii {
                info.push_str(&format!("{sep}{c}C"));
            } else {
                info.push_str(&format!("{sep}{c}°C"));
            }
        }
        if let Some(w) = gpu.power_w {
            info.push_str(&format!("{sep}{w:.0}W"));
        }
        hw_lines.push(right_pad_line(prefix, info, t.panel));

        if gpu.vram_total > 0 {
            let vfrac = (gpu.vram_used as f64 / gpu.vram_total as f64).clamp(0.0, 1.0);
            let used_g = gpu.vram_used as f64 / (1024.0 * 1024.0 * 1024.0);
            let tot_g = gpu.vram_total as f64 / (1024.0 * 1024.0 * 1024.0);
            let mut vprefix = vec![Span::styled(format!("{mlbl:<lbl_w$}"), t.label)];
            if t.rich {
                vprefix.extend(gauge_line(&fmt_meter(vfrac, meter_w), t).spans);
            } else {
                vprefix.push(Span::styled(fmt_meter(vfrac, meter_w), bar_fallback(vfrac)));
            }
            let full_v = format!("{used_g:.1}/{tot_g:.1}G ({:.0}%)", vfrac * 100.0);
            let v_info = if full_v.chars().count() <= val_room {
                full_v
            } else {
                format!("{used_g:.1}/{tot_g:.1}G")
            };
            hw_lines.push(right_pad_line(vprefix, v_info, t.panel));
        }
    }
    if d.ctx_limit > 0 {
        let cfrac = (d.last_ctx_tokens as f64 / d.ctx_limit as f64).clamp(0.0, 1.0);
        let mut cprefix = vec![Span::styled(format!("{:<lbl_w$}", "CTX"), t.label)];
        if t.rich {
            cprefix.extend(gauge_line(&fmt_meter(cfrac, meter_w), t).spans);
        } else {
            cprefix.push(Span::styled(fmt_meter(cfrac, meter_w), bar_fallback(cfrac)));
        }
        let full_c = format!(
            "{}/{} ({:.0}%)",
            fmt_k(d.last_ctx_tokens),
            fmt_k(d.ctx_limit),
            cfrac * 100.0
        );
        let c_info = if full_c.chars().count() <= val_room {
            full_c
        } else {
            format!("{:.0}%", cfrac * 100.0)
        };
        hw_lines.push(right_pad_line(cprefix, c_info, t.panel));
    }
    let is_unified = d
        .gpu
        .as_ref()
        .is_some_and(|g| matches!(g.mem_label.as_str(), "GTT" | "Unified"));
    let bw = d.gpu.as_ref().and_then(|g| g.mem_bw_gbs).or(d.hw.peak_mem_bw_gbs);
    let mclk = (!is_unified)
        .then(|| d.gpu.as_ref().and_then(|g| g.mem_clock_mhz))
        .flatten();
    let sclk = d.gpu.as_ref().and_then(|g| g.clock_mhz);
    if bw.is_some() || mclk.is_some() || sclk.is_some() || d.hw.ram_total_gib > 0.0 {
        let mem_room = hw_w.saturating_sub(7);
        let mut full_parts: Vec<String> = Vec::new();
        let mut compact_parts: Vec<String> = Vec::new();
        if let Some(gb) = bw {
            full_parts.push(format!("~{gb:.0} GB/s"));
            compact_parts.push(format!("~{gb:.0} GB/s"));
        }
        if let Some(m) = mclk {
            full_parts.push(format!("MCLK {m}MHz"));
            compact_parts.push(format!("{m}MHz"));
        } else if let Some(s) = sclk {
            full_parts.push(format!("SCLK {s}MHz"));
            compact_parts.push(format!("{s}MHz"));
        }
        if d.hw.ram_total_gib > 0.0 {
            full_parts.push(if is_unified {
                format!("{:.0}G Unified", d.hw.ram_total_gib)
            } else {
                format!("{:.0}G RAM", d.hw.ram_total_gib)
            });
            compact_parts.push(format!("{:.0}G", d.hw.ram_total_gib));
        }
        let full_mem = full_parts.join(" · ");
        let mem_txt = if full_mem.chars().count() <= mem_room {
            full_mem
        } else {
            compact_parts.join(" · ")
        };
        hw_lines.push(right_pad_line(
            vec![Span::styled("Mem  ", t.label)],
            mem_txt,
            t.panel,
        ));
    }
    if d.last_prompt_tps.is_some() || d.peak_tps.is_some() {
        let mut extra: Vec<String> = Vec::new();
        if let Some(ptps) = d.last_prompt_tps {
            extra.push(format!("pp {ptps:.0} t/s"));
        }
        if let Some(pk) = d.peak_tps {
            extra.push(format!("peak {pk:.0} t/s"));
        }
        hw_lines.push(right_pad_line(
            vec![Span::styled(
                if is_unified { "APU  " } else { "Perf " },
                t.label,
            )],
            extra.join(" · "),
            t.panel,
        ));
    }
    f.render_widget(Paragraph::new(hw_lines), hw_area);

    // 2. Top-Right: Live Decode Speed graph.
    if graph_area.height >= 4 {
        let [hdr, chart] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(graph_area);
        f.render_widget(
            Paragraph::new(Line::styled(sec("Decode Speed (tok/s)"), t.header)),
            hdr,
        );
        if d.tps_history.len() >= 2 {
            let max_seen = d.tps_history.iter().copied().fold(0.0_f64, f64::max);
            let max_axis = ((max_seen * 1.15) / 20.0).ceil().max(1.0) * 20.0;
            fn fmt_tps(v: f64) -> String {
                format!("{v:.0} t/s")
            }
            let graph = crate::provider::Graph {
                max: max_axis,
                series: vec![("tok/s".into(), d.tps_history.to_vec())],
                fmt: fmt_tps,
                bars: Vec::new(),
            };
            draw_graph(f, chart, &graph, t);
        } else {
            f.render_widget(
                Paragraph::new(Line::styled(
                    "Press F7 Quick Bench · Shift+F7 Full (3×) · F6 Board",
                    t.dim,
                ))
                    .wrap(Wrap { trim: false }),
                chart,
            );
        }
    }

    // 3. Bottom: Full Leaderboard + Active Model Task Breakdown.
    let mut bot_lines: Vec<Line<'static>> = vec![Line::styled(
        sec("Leaderboard (F7 Quick · Shift+F7 Full 3× · F6 Board)"),
        t.header,
    )];
    if let Some(step) = &d.bench_status {
        let bullet = if t.limited_font { ">" } else { "▸" };
        bot_lines.push(Line::styled(
            format!("{bullet} running {}… (F8 stops)", sanitize(step)),
            t.warn,
        ));
    }
    if d.bench_results.is_empty() {
        for wl in wrap_text(
            "No benchmark runs yet. Press F7 Quick Bench, Shift+F7 Full (3×), or F6 Board → b (Batch All).",
            (board_area.width as usize).saturating_sub(1).max(20),
        ) {
            bot_lines.push(Line::styled(wl, t.dim));
        }
    } else {
        let max_decode = d
            .bench_results
            .iter()
            .filter_map(|r| r.decode_tps)
            .fold(1.0_f64, f64::max);
        let max_name = (board_area.width as usize).saturating_sub(50).clamp(12, 26);
        bot_lines.push(Line::styled(
            format!(
                "  {:<w$} {:>6} {:>7} {:>7} {:>6} {:>6}  {}",
                "Model",
                "Score",
                "Decode",
                "Prefill",
                "TTFT",
                "VRAM",
                "Speed",
                w = max_name
            ),
            t.label,
        ));
        let mut ranked: Vec<&crate::llm::BenchResult> = d.bench_results.iter().collect();
        ranked.sort_by(|a, b| {
            let a_ok = a.error.is_none();
            let b_ok = b.error.is_none();
            b_ok.cmp(&a_ok)
                .then_with(|| (b.runs > 1).cmp(&(a.runs > 1)))
                .then_with(|| b.quality_pct().total_cmp(&a.quality_pct()))
                .then_with(|| b.tool_total.cmp(&a.tool_total))
                .then_with(|| {
                    b.decode_tps
                        .unwrap_or(0.0)
                        .total_cmp(&a.decode_tps.unwrap_or(0.0))
                })
        });
        let has_full = ranked.iter().any(|r| r.runs > 1);
        let has_quick = ranked.iter().any(|r| r.runs <= 1);
        let max_rows = (board_area.height as usize).saturating_sub(7).clamp(3, 12);
        let mut last_full: Option<bool> = None;
        for (row_i, res) in ranked.iter().take(max_rows).enumerate() {
            let is_full = res.runs > 1;
            if has_full && has_quick && last_full != Some(is_full) {
                let lbl = if is_full {
                    "  ── Full (3× avg) ──"
                } else {
                    "  ── Quick (1×) ──"
                };
                bot_lines.push(Line::styled(lbl, t.dim));
                last_full = Some(is_full);
            }
            let active = res.model == d.model;
            let mark = if active { "▸ " } else { "  " };
            let name_clean = if res.runs > 1 {
                format!("{} ×{}", sanitize(&res.model), res.runs)
            } else {
                sanitize(&res.model)
            };
            let name_fit: String = if name_clean.chars().count() > max_name {
                name_clean
                    .chars()
                    .take(max_name.saturating_sub(1))
                    .chain(['…'])
                    .collect()
            } else {
                name_clean
            };
            let score = format!("{}/{}", res.tool_passed, res.tool_total);
            let dec = res
                .decode_tps
                .map_or_else(|| "—".into(), |v| format!("{v:.0}"));
            let pre = res
                .prompt_tps
                .map_or_else(|| "—".into(), |v| format!("{v:.0}"));
            let ttft = res.ttft_ms.map_or_else(
                || "—".into(),
                |ms| {
                    if ms >= 1000 {
                        format!("{:.1}s", ms as f64 / 1000.0)
                    } else {
                        format!("{ms}ms")
                    }
                },
            );
            let vram = res
                .vram_used_mib
                .map_or_else(|| "—".into(), |m| format!("{:.1}G", m as f64 / 1024.0));
            let frac = res
                .decode_tps
                .map_or(0.0, |v| (v / max_decode).clamp(0.0, 1.0));
            let bar = fmt_meter(frac, 10);
            let mut spans = vec![
                Span::styled(mark, if active { t.border_active } else { t.dim }),
                Span::styled(
                    format!("{name_fit:<max_name$} "),
                    if active { t.header } else { t.panel },
                ),
                Span::styled(
                    format!("{score:>6} "),
                    if res.tool_passed == res.tool_total && res.tool_total > 0 {
                        t.ok
                    } else {
                        t.warn
                    },
                ),
                Span::styled(format!("{dec:>7} "), t.ok),
                Span::styled(format!("{pre:>7} "), t.panel),
                Span::styled(format!("{ttft:>6} "), t.panel),
                Span::styled(format!("{vram:>6}  "), t.dim),
            ];
            if t.rich {
                spans.extend(gauge_line(&bar, t).spans);
            } else {
                spans.push(Span::styled(bar, t.ok));
            }
            let mut line = Line::from(spans);
            if t.rich
                && !active
                && row_i % 2 == 1
                && let Some(zbg) = t.zebra_bg
            {
                line = line.style(Style::new().bg(zbg));
            }
            bot_lines.push(line);
        }

        // Show wrapped task breakdown (4 chips per row) for the active or top-ranked model.
        if let Some(focus) = ranked
            .iter()
            .copied()
            .find(|r| r.model == d.model)
            .or_else(|| ranked.first().copied())
            && !focus.tasks.is_empty()
        {
            bot_lines.push(Line::raw(""));
            bot_lines.push(Line::styled(
                format!("{} tasks:", sanitize(&focus.model)),
                t.label,
            ));
            let mut row_spans: Vec<Span<'static>> = vec![Span::raw("  ")];
            for (i, task) in focus.tasks.iter().enumerate() {
                if i > 0 && i % 4 == 0 {
                    bot_lines.push(Line::from(row_spans));
                    row_spans = vec![Span::raw("  ")];
                }
                let mark = if task.passed { "✓" } else { "✗" };
                let st = if task.passed { t.ok } else { t.bad };
                row_spans.push(Span::styled(
                    format!("{mark} {:<12}", sanitize(&task.name)),
                    st,
                ));
            }
            if row_spans.len() > 1 {
                bot_lines.push(Line::from(row_spans));
            }
        }
    }
    f.render_widget(Paragraph::new(bot_lines), board_area);
}

/// F9 Detail cockpit for `Source::Agent`: session telemetry, live GPU/VRAM/context gauges,
/// a live Braille `tok/s` graph, and the `F7 Bench` model comparison table.
fn draw_agent_details(
    f: &mut Frame,
    area: Rect,
    d: &crate::provider::agent::AgentDetailView<'_>,
    t: &Theme,
) {
    use crate::provider::sanitize;

    let block = frame(
        t,
        fit_title("Agent · Telemetry & Bench".into(), area.width),
        false,
    );
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 12 || inner.height < 4 {
        return;
    }

    let bar_style = |frac: f64| -> Style {
        if frac >= 0.90 {
            t.bad
        } else if frac >= 0.70 {
            t.warn
        } else {
            t.ok
        }
    };

    // 1. Top telemetry lines.
    let speed_str = match (d.last_tps, d.avg_tps, d.peak_tps) {
        (Some(last), Some(avg), Some(peak)) => {
            format!("{last:.0} tok/s (avg {avg:.0} · peak {peak:.0})")
        }
        (Some(last), _, _) => format!("{last:.0} tok/s"),
        _ => "—".into(),
    };
    let latency_str = match (d.last_ttft_ms, d.last_prompt_tps) {
        (Some(ms), Some(ptps)) => format!("TTFT {ms} ms · prompt {:.0} tok/s", ptps),
        (Some(ms), None) => format!("TTFT {ms} ms"),
        (None, Some(ptps)) => format!("prompt {:.0} tok/s", ptps),
        (None, None) => "—".into(),
    };
    let state_style = if d.bench_status.is_some() || d.state == "gate paused" {
        t.warn
    } else if d.state == "streaming" || d.state.starts_with("running ") {
        t.ok
    } else {
        t.panel
    };

    let mut fact_lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled("Model     ", t.label),
            Span::styled(sanitize(&d.model), t.header),
        ]),
        Line::from(vec![
            Span::styled("Endpoint  ", t.label),
            Span::styled(sanitize(d.url), t.dim),
        ]),
        Line::from(vec![
            Span::styled("State     ", t.label),
            Span::styled(sanitize(&d.state), state_style),
        ]),
        Line::from(vec![
            Span::styled("Speed     ", t.label),
            Span::styled(speed_str, t.panel),
        ]),
        Line::from(vec![
            Span::styled("Latency   ", t.label),
            Span::styled(latency_str, t.panel),
        ]),
        Line::from(vec![
            Span::styled("Tokens    ", t.label),
            Span::styled(
                format!(
                    "{} in · {} out · {} turn{}",
                    fmt_k(d.session_prompt_tokens),
                    fmt_k(d.session_completion_tokens),
                    d.turns,
                    if d.turns == 1 { "" } else { "s" }
                ),
                t.panel,
            ),
        ]),
        Line::from(vec![
            Span::styled("Tools     ", t.label),
            Span::styled(
                format!(
                    "{} read · {} ok · {} denied",
                    d.tool_readonly, d.tool_approved, d.tool_denied
                ),
                t.panel,
            ),
        ]),
    ];
    if let Some(err) = d.last_error {
        fact_lines.push(Line::from(vec![
            Span::styled("Error     ", t.label),
            Span::styled(sanitize(err), t.bad),
        ]));
    }

    // 2. Live GPU / VRAM / Context gauges.
    let fmt_meter = |frac: f64, w: usize| {
        let raw = crate::provider::perf::meter(frac, w);
        t.safe_text(&raw)
    };
    let sec = |title: &str| {
        if t.ascii {
            format!(".== {title} ==.")
        } else if t.limited_font {
            format!("░▒▒ {title} ▒▒░")
        } else {
            format!("░▒▓ {title} ▓▒░")
        }
    };
    let mut gauge_lines: Vec<Line<'static>> =
        vec![Line::styled(sec("Hardware & Context"), t.header)];
    let meter_w = 10;
    let hw_w = inner.width as usize;
    let right_pad_line = |prefix: Vec<Span<'static>>, val: String, val_style: Style| -> Line<'static> {
        let used: usize = prefix.iter().map(|s| s.content.chars().count()).sum();
        let vlen = val.chars().count();
        let gap = hw_w.saturating_sub(used + vlen + 1).max(1);
        let mut spans = prefix;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(val, val_style));
        Line::from(spans)
    };
    let mlbl = d
        .gpu
        .as_ref()
        .map(|g| {
            if g.mem_label.is_empty() {
                "VRAM"
            } else {
                g.mem_label.as_str()
            }
        })
        .unwrap_or("VRAM");
    let lbl_w = mlbl.chars().count().max(4) + 1;
    if let Some(gpu) = &d.gpu {
        let ufrac = (gpu.util_pct / 100.0).clamp(0.0, 1.0);
        let mut gpu_info = format!("{:>3.0}%", gpu.util_pct);
        if let Some(c) = gpu.temp_c {
            if t.ascii {
                gpu_info.push_str(&format!(" . {c}C"));
            } else {
                gpu_info.push_str(&format!(" · {c}°C"));
            }
        }
        if let Some(w) = gpu.power_w {
            gpu_info.push_str(&format!(" · {w:.0}W"));
        }
        let mut prefix = vec![Span::styled(format!("{:<lbl_w$}", "GPU"), t.label)];
        if t.rich {
            prefix.extend(gauge_line(&fmt_meter(ufrac, meter_w), t).spans);
        } else {
            prefix.push(Span::styled(fmt_meter(ufrac, meter_w), bar_style(ufrac)));
        }
        gauge_lines.push(right_pad_line(prefix, gpu_info, t.panel));
        if gpu.vram_total > 0 {
            let vfrac = (gpu.vram_used as f64 / gpu.vram_total as f64).clamp(0.0, 1.0);
            let used_g = gpu.vram_used as f64 / (1024.0 * 1024.0 * 1024.0);
            let tot_g = gpu.vram_total as f64 / (1024.0 * 1024.0 * 1024.0);
            let mut prefix = vec![Span::styled(format!("{mlbl:<lbl_w$}"), t.label)];
            if t.rich {
                prefix.extend(gauge_line(&fmt_meter(vfrac, meter_w), t).spans);
            } else {
                prefix.push(Span::styled(fmt_meter(vfrac, meter_w), bar_style(vfrac)));
            }
            let v_info = format!("{used_g:.1}/{tot_g:.1}G ({:.0}%)", vfrac * 100.0);
            gauge_lines.push(right_pad_line(prefix, v_info, t.panel));
        }
    }
    let cfrac = if d.ctx_limit > 0 {
        (d.last_ctx_tokens as f64 / d.ctx_limit as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut c_prefix = vec![Span::styled(format!("{:<lbl_w$}", "CTX"), t.label)];
    if t.rich {
        c_prefix.extend(gauge_line(&fmt_meter(cfrac, meter_w), t).spans);
    } else {
        c_prefix.push(Span::styled(fmt_meter(cfrac, meter_w), bar_style(cfrac)));
    }
    let c_info = format!(
        "{}/{} ({:.0}%)",
        fmt_k(d.last_ctx_tokens),
        fmt_k(d.ctx_limit),
        cfrac * 100.0
    );
    gauge_lines.push(right_pad_line(c_prefix, c_info, t.panel));

    // Hardware memory bandwidth & clock line right-aligned to match GPU/GTT/Unified/CTX.
    let is_unified = d
        .gpu
        .as_ref()
        .is_some_and(|g| matches!(g.mem_label.as_str(), "GTT" | "Unified"));
    let bw = d.gpu.as_ref().and_then(|g| g.mem_bw_gbs).or(d.hw.peak_mem_bw_gbs);
    let mclk = (!is_unified)
        .then(|| d.gpu.as_ref().and_then(|g| g.mem_clock_mhz))
        .flatten();
    let sclk = d.gpu.as_ref().and_then(|g| g.clock_mhz);
    let mut bw_parts: Vec<String> = Vec::new();
    if let Some(gb) = bw {
        bw_parts.push(format!("~{gb:.0} GB/s"));
    }
    if let Some(m) = mclk {
        bw_parts.push(format!("MCLK {m}MHz"));
    } else if let Some(s) = sclk {
        bw_parts.push(format!("SCLK {s}MHz"));
    }
    if d.hw.ram_total_gib > 0.0 {
        bw_parts.push(if is_unified {
            format!("{:.0}G Unified", d.hw.ram_total_gib)
        } else {
            format!("{:.0}G RAM", d.hw.ram_total_gib)
        });
    }
    if !bw_parts.is_empty() {
        gauge_lines.push(right_pad_line(
            vec![Span::styled("Mem  ", t.label)],
            bw_parts.join(" · "),
            t.panel,
        ));
    }

    // 3. F7 Bench leaderboard lines.
    let mut bench_lines: Vec<Line<'static>> =
        vec![Line::styled(sec("Quick Bench (F7)"), t.header)];
    if let Some(step) = &d.bench_status {
        let bullet = if t.limited_font { ">" } else { "▸" };
        bench_lines.push(Line::styled(
            format!("{bullet} running {}… (F8 stops)", sanitize(step)),
            t.warn,
        ));
    }
    if d.bench_results.is_empty() {
        if d.bench_status.is_none() {
            bench_lines.push(Line::styled(
                "Press F7 Bench for warm tok/s, TTFT, prefill & 8-task suite.",
                t.dim,
            ));
        }
    } else {
        let max_name = (inner.width as usize).saturating_sub(28).clamp(10, 26);
        bench_lines.push(Line::styled(
            format!(
                "  {:<w$} {:>6} {:>6} {:>5} {:>5}",
                "Model",
                "tok/s",
                "TTFT",
                "Score",
                "VRAM",
                w = max_name
            ),
            t.label,
        ));
        let mut ranked: Vec<&crate::llm::BenchResult> = d.bench_results.iter().collect();
        ranked.sort_by(|a, b| {
            let a_ok = a.error.is_none();
            let b_ok = b.error.is_none();
            b_ok.cmp(&a_ok)
                .then_with(|| b.quality_pct().total_cmp(&a.quality_pct()))
                .then_with(|| b.tool_total.cmp(&a.tool_total))
                .then_with(|| {
                    b.decode_tps
                        .unwrap_or(0.0)
                        .total_cmp(&a.decode_tps.unwrap_or(0.0))
                })
        });
        let max_rows = if inner.height >= 30 { 9 } else { 6 };
        for res in ranked.into_iter().take(max_rows) {
            let active = res.model == d.model;
            let mark = if active { "▸ " } else { "  " };
            let name_clean = if res.runs > 1 {
                format!("{} ×{}", sanitize(&res.model), res.runs)
            } else {
                sanitize(&res.model)
            };
            let name_fit: String = if name_clean.chars().count() > max_name {
                name_clean
                    .chars()
                    .take(max_name.saturating_sub(1))
                    .chain(['…'])
                    .collect()
            } else {
                name_clean
            };
            if let Some(err) = &res.error {
                let err_clean = sanitize(err);
                let err_room = (inner.width as usize)
                    .saturating_sub(2 + max_name + 1 + 4)
                    .max(6);
                let err_short: String = if err_clean.chars().count() > err_room {
                    err_clean
                        .chars()
                        .take(err_room.saturating_sub(1))
                        .chain(['…'])
                        .collect()
                } else {
                    err_clean
                };
                bench_lines.push(Line::from(vec![
                    Span::styled(mark, if active { t.border_active } else { t.dim }),
                    Span::styled(format!("{name_fit:<max_name$} "), t.panel),
                    Span::styled(format!("ERR {err_short}"), t.bad),
                ]));
                continue;
            }
            let tps = res
                .decode_tps
                .map_or_else(|| "—".into(), |v| format!("{v:.0}"));
            let ttft = res.ttft_ms.map_or_else(
                || "—".into(),
                |ms| {
                    if ms >= 1000 {
                        format!("{:.1}s", ms as f64 / 1000.0)
                    } else {
                        format!("{ms}ms")
                    }
                },
            );
            let tools = format!("{}/{}", res.tool_passed, res.tool_total);
            let vram = res
                .vram_used_mib
                .map_or_else(|| "—".into(), |m| format!("{:.1}G", m as f64 / 1024.0));
            let tool_style = if res.tool_passed == res.tool_total {
                t.ok
            } else {
                t.warn
            };
            bench_lines.push(Line::from(vec![
                Span::styled(mark, if active { t.border_active } else { t.dim }),
                Span::styled(
                    format!("{name_fit:<max_name$} "),
                    if active { t.header } else { t.panel },
                ),
                Span::styled(format!("{tps:>6} "), t.ok),
                Span::styled(format!("{ttft:>6} "), t.panel),
                Span::styled(format!("{tools:>5} "), tool_style),
                Span::styled(format!("{vram:>5}"), t.dim),
            ]));
        }
    }

    let facts_h = (fact_lines.len() as u16 + 1).min(inner.height);
    let gauges_h = (gauge_lines.len() as u16 + 1).min(inner.height.saturating_sub(facts_h));
    let bench_h = (bench_lines.len() as u16).min(inner.height.saturating_sub(facts_h + gauges_h));
    let [facts_area, gauges_area, graph_area, bench_area] = Layout::vertical([
        Constraint::Length(facts_h),
        Constraint::Length(gauges_h),
        Constraint::Fill(1),
        Constraint::Length(bench_h),
    ])
    .areas(inner);

    f.render_widget(Paragraph::new(fact_lines), facts_area);
    f.render_widget(Paragraph::new(gauge_lines), gauges_area);

    // 4. Live Braille decode-speed graph in the flexible middle area.
    if graph_area.height >= 4 {
        let [hdr, chart] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(graph_area);
        f.render_widget(
            Paragraph::new(Line::styled(sec("Decode Speed (tok/s)"), t.header)),
            hdr,
        );
        if d.tps_history.len() >= 2 {
            let max_seen = d.tps_history.iter().copied().fold(0.0_f64, f64::max);
            let max_axis = ((max_seen * 1.15) / 20.0).ceil().max(1.0) * 20.0;
            fn fmt_tps(v: f64) -> String {
                format!("{v:.0} t/s")
            }
            let graph = crate::provider::Graph {
                max: max_axis,
                series: vec![("tok/s".into(), d.tps_history.to_vec())],
                fmt: fmt_tps,
                bars: Vec::new(),
            };
            draw_graph(f, chart, &graph, t);
        } else {
            f.render_widget(
                Paragraph::new(Line::styled(
                    "Stream a reply or press F7 Bench to plot live tok/s.",
                    t.dim,
                )),
                chart,
            );
        }
    }

    if bench_area.height > 0 {
        f.render_widget(Paragraph::new(bench_lines), bench_area);
    }
}

/// Per-core style meters, as many to a line as fit: " 3 ▕████▌   ▏".
fn meter_lines(bars: &[(String, f64)], width: u16, t: &Theme) -> Vec<Line<'static>> {
    const CELL: usize = 14; // label 2, space, 10 meter, gap
    let per_line = (width as usize / CELL).max(1);
    let mode = theme_color_mode(t);
    let track_bg = meter_track_bg(t);
    let smooth_rgb = t.rich
        && mode != ThemeColorMode::Ansi16
        && t.ok.fg.is_some()
        && t.warn.fg.is_some()
        && t.bad.fg.is_some();
    bars.chunks(per_line)
        .map(|chunk| {
            Line::from(
                chunk
                    .iter()
                    .flat_map(|(label, frac)| {
                        let mut style = if smooth_rgb {
                            let f = (*frac as f32).clamp(0.0, 1.0);
                            let (ok, warn, bad) =
                                (t.ok.fg.unwrap(), t.warn.fg.unwrap(), t.bad.fg.unwrap());
                            let col = if f <= 0.75 {
                                lerp_theme_color(ok, warn, f / 0.75, mode)
                            } else {
                                lerp_theme_color(warn, bad, (f - 0.75) / 0.25, mode)
                            };
                            Style::default().fg(col)
                        } else if *frac >= 0.95 {
                            t.bad
                        } else if *frac >= 0.80 {
                            t.warn
                        } else {
                            t.border_active
                        };
                        if let Some(bg) = track_bg {
                            style = style.bg(bg);
                        }
                        let bar = t.safe_text(&crate::provider::perf::meter(*frac, 10));
                        [
                            Span::styled(format!("{label} "), t.label),
                            Span::styled(bar, style),
                            Span::raw(" "),
                        ]
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

/// Smooth gradient color along `0.0..=1.0` (`ok` → `warn` → `bad`) adapted to the theme's color mode.
fn rich_heat_color(frac: f32, t: &Theme) -> Color {
    let f = frac.clamp(0.0, 1.0);
    let (Some(ok), Some(warn), Some(bad)) = (t.ok.fg, t.warn.fg, t.bad.fg) else {
        return t.border_active.fg.unwrap_or(Color::White);
    };
    let mode = theme_color_mode(t);
    if f <= 0.65 {
        lerp_theme_color(ok, warn, f / 0.65, mode)
    } else {
        lerp_theme_color(warn, bad, (f - 0.65) / 0.35, mode)
    }
}

/// Resample a 120-sample right-aligned window onto `cols` terminal columns.
fn resample_window(samples: &[f64], window: usize, cols: usize) -> Vec<Option<f64>> {
    if cols == 0 {
        return Vec::new();
    }
    let start = samples.len().saturating_sub(window);
    let shown = &samples[start..];
    if shown.is_empty() {
        return vec![None; cols];
    }
    let offset = window.saturating_sub(shown.len());
    let mut out = vec![None; cols];
    for (c, slot) in out.iter_mut().enumerate() {
        let x0 = (c as f64 / cols as f64) * window as f64;
        let x1 = ((c + 1) as f64 / cols as f64) * window as f64;
        if x1 <= offset as f64 {
            continue;
        }
        let lo = (x0 - offset as f64).floor().max(0.0) as usize;
        let hi = (x1 - offset as f64).ceil().max(0.0) as usize;
        if lo >= shown.len() {
            continue;
        }
        if hi <= lo + 1 {
            // Smooth linear interpolation when plot is wider than sample window.
            let pos = (x0 + x1) * 0.5 - offset as f64;
            if pos < 0.0 {
                continue;
            }
            let i0 = (pos.floor() as usize).min(shown.len() - 1);
            let i1 = (i0 + 1).min(shown.len() - 1);
            let frac = (pos - i0 as f64).clamp(0.0, 1.0);
            *slot = Some(shown[i0] + (shown[i1] - shown[i0]) * frac);
        } else {
            // Preserve peaks when downsampling multiple samples into one column.
            let end = hi.min(shown.len());
            let peak = shown[lo..end]
                .iter()
                .copied()
                .fold(0.0_f64, f64::max);
            *slot = Some(peak);
        }
    }
    out
}

/// High-res TrueColor vertical-gradient area graph (`▁▂▃▄▅▆▇█`, 8 sub-levels per row)
/// used in `UiStyle::Rich` for Performance, Network, and Agent decode-speed charts.
fn draw_rich_graph(f: &mut Frame, area: Rect, g: &crate::provider::Graph, t: &Theme) {
    const WINDOW: usize = 120;
    const BLOCKS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

    let fmt = g.fmt;
    let lbl_top = fmt(g.max);
    let lbl_mid = fmt(g.max / 2.0);
    let lbl_zero = fmt(0.0);
    let y_label_w = lbl_top
        .chars()
        .count()
        .max(lbl_mid.chars().count())
        .max(lbl_zero.chars().count())
        .min((area.width / 3).max(4) as usize) as u16;
    let plot_x = area.x + y_label_w + 1; // +1 for vertical axis `│`
    let plot_w = area.right().saturating_sub(plot_x);
    // Reserve bottom 2 rows for X-axis rule (`└────`) and `-2m / -1m / now` labels.
    let plot_h = area.height.saturating_sub(2);
    if plot_w < 6 || plot_h < 2 {
        return;
    }

    let max_val = g.max.max(1e-9);
    let primary = g
        .series
        .first()
        .map(|(_, v)| resample_window(v, WINDOW, plot_w as usize))
        .unwrap_or_default();
    let secondary = g
        .series
        .get(1)
        .map(|(_, v)| resample_window(v, WINDOW, plot_w as usize));

    let buf = f.buffer_mut();
    let mode = theme_color_mode(t);
    let base_bg = t.panel.bg.unwrap_or(Color::Reset);
    let axis_fg = t.dim.fg.unwrap_or(Color::Gray);
    let grid_fg = lerp_theme_color(base_bg, axis_fg, 0.35, mode);
    let sec_fg = t.syn_type.fg.unwrap_or(t.border_active.fg.unwrap_or(Color::Cyan));

    // 1. Y-axis ticks & vertical rule.
    let mid_row = area.y + plot_h / 2;
    for r in 0..plot_h {
        let y = area.y + r;
        let lbl = if r == 0 {
            Some(lbl_top.as_str())
        } else if y == mid_row && plot_h >= 4 {
            Some(lbl_mid.as_str())
        } else if r + 1 == plot_h {
            Some(lbl_zero.as_str())
        } else {
            None
        };
        if let Some(txt) = lbl {
            let formatted = format!("{txt:>w$}", w = y_label_w as usize);
            for (dx, ch) in formatted.chars().take(y_label_w as usize).enumerate() {
                let cell = &mut buf[(area.x + dx as u16, y)];
                cell.set_char(ch);
                cell.set_fg(axis_fg);
            }
        }
        let axis_cell = &mut buf[(plot_x - 1, y)];
        axis_cell.set_symbol(if y == mid_row && plot_h >= 4 { "┤" } else { "│" });
        axis_cell.set_fg(axis_fg);
    }

    // 2. Vertical-gradient area fill for primary series + subtle 50% gridline.
    // On macOS Terminal.app (`solid_graph_cells`), CoreText renders `▁..▇` lower blocks with a
    // 2px descender gap below the glyph baseline; using solid background-colored space cells keeps
    // every row seam-free and flush along the bottom axis.
    let total_steps = (plot_h as f64) * 8.0;
    for (col_idx, sample) in primary.iter().enumerate() {
        let x = plot_x + col_idx as u16;
        if t.solid_graph_cells {
            let filled_rows = sample
                .map(|v| {
                    if v <= 0.0 {
                        0
                    } else {
                        ((v / max_val).clamp(0.0, 1.0) * plot_h as f64)
                            .round()
                            .clamp(1.0, plot_h as f64) as usize
                    }
                })
                .unwrap_or(0);
            for r in 0..plot_h {
                let y = area.y + r;
                let row_from_bottom = (plot_h - 1 - r) as usize;
                let frac_y = (row_from_bottom as f32 + 0.5) / (plot_h as f32);
                let cell = &mut buf[(x, y)];
                if row_from_bottom < filled_rows {
                    let col = rich_heat_color(frac_y, t);
                    cell.set_symbol(" ");
                    cell.set_fg(col);
                    cell.set_bg(col);
                } else if y == mid_row && plot_h >= 4 && col_idx % 2 == 0 {
                    cell.set_symbol("·");
                    cell.set_fg(grid_fg);
                }
            }
        } else {
            let fill_steps = sample
                .map(|v| ((v / max_val).clamp(0.0, 1.0) * total_steps).round() as usize)
                .unwrap_or(0);
            for r in 0..plot_h {
                let y = area.y + r;
                let row_from_bottom = (plot_h - 1 - r) as usize;
                let row_lo = row_from_bottom * 8;
                let frac_y = (row_from_bottom as f32 + 0.5) / (plot_h as f32);
                let cell = &mut buf[(x, y)];
                if fill_steps > row_lo {
                    let sub = (fill_steps - row_lo).min(8);
                    let col = rich_heat_color(frac_y, t);
                    cell.set_symbol(BLOCKS[sub]);
                    cell.set_fg(col);
                    // Set bg=col on full blocks so fractional DPI/line-height in Windows Terminal/WSL
                    // never reveals a 1px horizontal background seam between stacked graph rows.
                    cell.set_bg(if sub == 8 { col } else { base_bg });
                } else if y == mid_row && plot_h >= 4 && col_idx % 2 == 0 {
                    cell.set_symbol("·");
                    cell.set_fg(grid_fg);
                }
            }
        }
    }

    // 3. Secondary series crisp contrasting overlay (e.g. Network TX or Disk Write).
    if let Some(sec_vals) = secondary {
        for (col_idx, sample) in sec_vals.iter().enumerate() {
            let Some(v) = *sample else {
                continue;
            };
            let x = plot_x + col_idx as u16;
            let steps = ((v / max_val).clamp(0.0, 1.0) * total_steps).round() as usize;
            let row_from_bottom = if steps == 0 {
                0
            } else {
                ((steps - 1) / 8).min(plot_h as usize - 1)
            };
            let y = area.y + plot_h - 1 - row_from_bottom as u16;
            let sub = if steps == 0 { 1 } else { ((steps - 1) % 8) + 1 };
            let cell = &mut buf[(x, y)];
            // If sitting inside a full primary block, keep primary fill as bg and draw a crisp marker.
            if cell.symbol() == "█" || (t.solid_graph_cells && cell.bg != base_bg) {
                let p_col = if cell.symbol() == "█" { cell.fg } else { cell.bg };
                cell.set_bg(p_col);
                cell.set_fg(sec_fg);
                cell.set_symbol(if t.solid_graph_cells {
                    "▪"
                } else if sub >= 5 {
                    "▀"
                } else {
                    "▄"
                });
            } else {
                cell.set_fg(sec_fg);
                cell.set_symbol(if sub >= 6 {
                    "▔"
                } else if sub >= 3 {
                    "─"
                } else {
                    "▁"
                });
            }
        }
    }

    // 4. Bottom X-axis baseline (`└────`) and `-2m` / `-1m` / `now` labels.
    let axis_y = area.y + plot_h;
    buf[(plot_x - 1, axis_y)].set_symbol("└");
    buf[(plot_x - 1, axis_y)].set_fg(axis_fg);
    for x in plot_x..area.right() {
        let cell = &mut buf[(x, axis_y)];
        cell.set_symbol("─");
        cell.set_fg(axis_fg);
    }
    let lbl_y = axis_y + 1;
    if lbl_y < area.bottom() {
        let put_lbl = |buf: &mut ratatui::buffer::Buffer, start_x: u16, s: &str| {
            for (dx, ch) in s.chars().enumerate() {
                let x = start_x + dx as u16;
                if x < area.right() {
                    buf[(x, lbl_y)].set_char(ch);
                    buf[(x, lbl_y)].set_fg(axis_fg);
                }
            }
        };
        put_lbl(buf, plot_x, "-2m");
        if plot_w >= 14 {
            put_lbl(buf, plot_x + plot_w / 2 - 1, "-1m");
        }
        if plot_w >= 8 {
            put_lbl(buf, area.right().saturating_sub(3), "now");
        }
    }

    // 5. Compact legend (top-left) + live `now` readout (top-right).
    let mut leg_spans: Vec<Span<'static>> = Vec::new();
    for (i, (name, _)) in g.series.iter().enumerate() {
        if name.is_empty() {
            continue;
        }
        if !leg_spans.is_empty() {
            leg_spans.push(Span::styled("  ", t.panel));
        }
        let swatch_col = if i == 0 {
            rich_heat_color(0.45, t)
        } else {
            sec_fg
        };
        leg_spans.push(Span::styled("▪ ", Style::new().fg(swatch_col).bg(base_bg)));
        leg_spans.push(Span::styled(name.clone(), t.dim));
    }
    if !leg_spans.is_empty() {
        let leg_w = leg_spans
            .iter()
            .map(|s| s.content.chars().count())
            .sum::<usize>()
            .min(plot_w as usize) as u16;
        let leg_rect = Rect::new(plot_x + 1, area.y, leg_w, 1).intersection(area);
        f.render_widget(Paragraph::new(Line::from(leg_spans)), leg_rect);
    }

    let now: Vec<String> = g
        .series
        .iter()
        .filter_map(|(_, v)| v.last().map(|x| fmt(*x)))
        .collect();
    if !now.is_empty() {
        let label = format!(" now {} ", now.join(" · "));
        let w = (label.chars().count() as u16).min(area.width);
        let at = Rect::new(area.x + area.width - w, area.y, w, 1);
        f.render_widget(Paragraph::new(label).style(t.border_active), at);
    }
}

/// The last two minutes of a resource, newest at the right edge.
fn draw_graph(f: &mut Frame, area: Rect, g: &crate::provider::Graph, t: &Theme) {
    if area.height < 3 {
        return;
    }
    if t.rich && !t.limited_font && !t.ascii {
        draw_rich_graph(f, area, g, t);
        return;
    }
    const WINDOW: usize = 120;
    let points: Vec<Vec<(f64, f64)>> = g
        .series
        .iter()
        .map(|(_, v)| {
            let start = v.len().saturating_sub(WINDOW);
            let shown = &v[start..];
            let offset = WINDOW - shown.len();
            shown
                .iter()
                .enumerate()
                .map(|(i, y)| ((offset + i) as f64, *y))
                .collect()
        })
        .collect();
    let styles = [t.border_active, t.label];
    let datasets: Vec<Dataset> = g
        .series
        .iter()
        .zip(&points)
        .zip(styles)
        .enumerate()
        .map(|(i, (((name, _), pts), style))| {
            // Use continuous lines for Braille so sparse/short histories never render with
            // vertical column gaps; keep Bar for block/ASCII console markers.
            let kind = if i == 0 && (t.ascii || t.limited_font) {
                GraphType::Bar
            } else {
                GraphType::Line
            };
            let d = Dataset::default()
                .marker(if t.ascii {
                    Marker::Custom('#')
                } else if t.limited_font {
                    Marker::Block
                } else {
                    Marker::Braille
                })
                .graph_type(kind)
                .style(style)
                .data(pts);
            if name.is_empty() {
                d
            } else {
                d.name(name.clone())
            }
        })
        .collect();
    let fmt = g.fmt;
    let chart = Chart::new(datasets)
        .style(t.panel)
        .x_axis(
            Axis::default()
                .bounds([0.0, WINDOW as f64])
                .labels(["-2m", "-1m", "now"])
                .style(t.dim),
        )
        .y_axis(
            Axis::default()
                .bounds([0.0, g.max])
                .labels([fmt(0.0), fmt(g.max / 2.0), fmt(g.max)])
                .style(t.dim),
        )
        .legend_position(Some(LegendPosition::TopLeft))
        .hidden_legend_constraints((Constraint::Percentage(50), Constraint::Percentage(50)));
    f.render_widget(chart, area);
    // The latest value, top right, so the graph reads without the facts above it.
    let now: Vec<String> = g
        .series
        .iter()
        .filter_map(|(_, v)| v.last().map(|x| fmt(*x)))
        .collect();
    if !now.is_empty() {
        let label = format!(" now {} ", now.join(" · "));
        let w = (label.chars().count() as u16).min(area.width);
        let at = Rect::new(area.x + area.width - w, area.y, w, 1);
        f.render_widget(Paragraph::new(label).style(t.border_active), at);
    }
}

/// Render an editable single-line input with horizontal viewport panning around `cursor`.
/// When `cursor == len`, draws a trailing `█`; when `cursor < len`, highlights the char under
/// the cursor so left/right arrow navigation is unmistakably clear.
fn render_editable_spans(
    text: &str,
    cursor: usize,
    max_cells: usize,
    cursor_style: Style,
    dim_style: Style,
) -> Vec<Span<'static>> {
    if max_cells == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let cur = cursor.min(len);
    // Total visual cells needed including the trailing block cursor when at EOL.
    let visual_len = if cur == len { len + 1 } else { len };

    let (start, end, left_cut, right_cut) = if visual_len <= max_cells {
        (0, len, false, false)
    } else {
        // Reserve 1 cell for `…` on the left when scrolled past 0, and 1 cell on the right
        // when more text continues off the right edge.
        let inner = max_cells.saturating_sub(2).max(1);
        let mut s = cur.saturating_sub(inner.saturating_sub(1));
        let mut e = (s + inner).min(len);
        // If we are near the end, pull `s` back to fill the viewport cleanly.
        let need_tail = usize::from(cur == len);
        if e == len && len + need_tail > inner {
            s = (len + need_tail).saturating_sub(inner);
        }
        // Keep `cur` inside `[s..=e]`.
        if cur < s {
            s = cur;
            e = (s + inner).min(len);
        }
        (s, e, s > 0, e < len)
    };

    let mut spans = Vec::with_capacity(5);
    if left_cut {
        spans.push(Span::styled("…", dim_style));
    }
    if cur == len {
        let body: String = chars[start..end].iter().collect();
        if !body.is_empty() {
            spans.push(Span::raw(body));
        }
        spans.push(Span::styled(" ", cursor_style));
    } else {
        let before: String = chars[start..cur].iter().collect();
        let on_cursor = chars[cur].to_string();
        let after: String = chars[(cur + 1).min(end)..end].iter().collect();
        if !before.is_empty() {
            spans.push(Span::raw(before));
        }
        spans.push(Span::styled(on_cursor, cursor_style));
        if !after.is_empty() {
            spans.push(Span::raw(after));
        }
    }
    if right_cut {
        spans.push(Span::styled("…", dim_style));
    }
    spans
}

fn draw_cmdline(f: &mut Frame, area: Rect, app: &App) {
    let t = &app.theme;
    let cmd_bg = t.cmdline.bg.unwrap_or_default();
    let cmd_dim = t.dim.bg(cmd_bg);
    let cmd_warn = t.warn.bg(cmd_bg);
    let cmd_cursor = t.cmdline.add_modifier(ratatui::style::Modifier::REVERSED);
    let w = area.width as usize;
    let panel = &app.panels[app.active];
    let gate_paused = app.is_agent_active()
        && app.cmdline.is_empty()
        && app.panels[app.active].provider.pending_approval().is_some();
    let line = if panel.searching {
        Line::from(vec![
            Span::styled("search: ", t.message),
            Span::raw(panel.filter.clone()),
            Span::styled(" ", cmd_cursor),
            Span::styled("   Enter keeps the filter · Esc clears · ↑↓ move", cmd_dim),
        ])
    } else if let Some(p) = &app.prompt {
        let prefix_w = p.label.chars().count();
        let avail = w.saturating_sub(prefix_w);
        let mut spans = vec![Span::styled(p.label, t.message)];
        spans.extend(render_editable_spans(
            &app.cmdline,
            app.cmdline_cursor,
            avail,
            cmd_cursor,
            cmd_dim,
        ));
        Line::from(spans)
    } else if let Some(m) = app
        .message
        .as_ref()
        .filter(|m| m.error && app.cmdline.is_empty())
    {
        Line::from(Span::styled(m.text.clone(), t.error))
    } else if gate_paused {
        Line::from(vec![
            Span::styled("gate paused> ", cmd_warn),
            Span::styled(
                "Enter / F6 opens approval gate · Esc denies · ↑↓ scroll",
                cmd_dim,
            ),
        ])
    } else if let (Some(m), true) = (&app.message, app.cmdline.is_empty()) {
        Line::from(Span::styled(m.text.clone(), t.message))
    } else {
        let p = &app.panels[app.active].provider;
        let here = match p.current_dir() {
            Some(d) => crate::provider::sanitize(&d.display().to_string()),
            None => p.source().label().to_lowercase(),
        };
        let prefix = format!("{here}> ");
        let prefix_w = prefix.chars().count();
        let avail = w.saturating_sub(prefix_w);
        if avail >= 6 {
            let mut spans = vec![Span::raw(prefix)];
            spans.extend(render_editable_spans(
                &app.cmdline,
                app.cmdline_cursor,
                avail,
                cmd_cursor,
                cmd_dim,
            ));
            Line::from(spans)
        } else {
            let short_prefix = "> ";
            let mut spans = vec![Span::raw(short_prefix)];
            spans.extend(render_editable_spans(
                &app.cmdline,
                app.cmdline_cursor,
                w.saturating_sub(short_prefix.len()),
                cmd_cursor,
                cmd_dim,
            ));
            Line::from(spans)
        }
    };
    f.render_widget(Paragraph::new(line).style(t.cmdline), area);
}

/// Returns the width of one key cell, for mouse hits.
fn draw_keybar(f: &mut Frame, area: Rect, app: &App) -> u16 {
    let t = &app.theme;
    let side = app.active;
    let panel = &app.panels[side];
    let cell = (area.width / 10).max(4) as usize;
    let mut spans = Vec::with_capacity(20);
    for k in 1..=10u8 {
        let (label, style) = match k {
            1 => ("Help", t.key_label),
            2 => ("Source", t.key_label),
            3 => (
                if app.selected_file_path().is_some() {
                    "View"
                } else {
                    "Info"
                },
                t.key_label,
            ),
            9 => ("Layout", t.key_label),
            10 => ("Search", t.key_label),
            _ => {
                let idx = panel.marked().first().copied().unwrap_or(panel.cursor);
                match panel.provider.action(k, idx) {
                    Some(def) => {
                        let style = if app
                            .armed
                            .as_ref()
                            .is_some_and(|a| a.key == k && a.side == side)
                        {
                            t.armed
                        } else if app.key_available(side, k).is_err() {
                            t.key_disabled
                        } else {
                            t.key_label
                        };
                        (def.label, style)
                    }
                    None => ("", t.key_num),
                }
            }
        };
        let num = format!("{k}");
        // One cell of ground after each button, so they read as separate keys.
        let width = cell.saturating_sub(num.len() + 1);
        let label: String = label.chars().take(width).collect();
        spans.push(Span::styled(num, t.key_num));
        spans.push(Span::styled(format!("{label:<width$}"), style));
        spans.push(Span::styled(" ", t.key_num));
    }
    f.render_widget(Paragraph::new(Line::from(spans)).style(t.key_num), area);
    cell as u16
}

/// "Copy notes.txt to: [/dst/█]", or, when names are taken, what clashes and what to do.
fn draw_transfer(f: &mut Frame, tr: &crate::transfer::Transfer, t: &Theme) -> Rect {
    use crate::provider::sanitize;
    let area = f.area();
    let w = area.width.saturating_sub(8).clamp(30, 78);
    let inner = w as usize - 4;
    let fit = |s: String| -> String {
        let n = s.chars().count();
        if n > inner {
            format!("…{}", s.chars().skip(n - inner + 1).collect::<String>())
        } else {
            s
        }
    };
    // The names, at most three of them.
    let names = {
        let shown: Vec<String> = tr.items.iter().take(3).map(|i| sanitize(i)).collect();
        let more = tr.items.len().saturating_sub(3);
        let mut s = shown.join(", ");
        if more > 0 {
            s.push_str(&format!(" and {more} more"));
        }
        s
    };
    let mut lines: Vec<Line> = vec![Line::from(vec![
        Span::styled(format!("{} ", tr.verb), t.popup_label),
        Span::raw(fit(if tr.single() {
            names.clone()
        } else {
            format!("{}: {names}", tr.what())
        })),
    ])];
    match tr.conflicts.as_slice() {
        [] => {
            lines.push(Line::styled("to:", t.popup_label));
            let cursor_ch = if t.ascii { "_" } else { "█" };
            let typed = fit(format!("{}{cursor_ch}", sanitize(&tr.target)));
            lines.push(Line::styled(format!("{typed:<inner$}"), t.cursor));
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                if tr.single() {
                    "a folder keeps the name; any other path renames"
                } else {
                    "a folder; each item keeps its name"
                },
                t.popup_dim,
            ));
            lines.push(Line::styled(
                format!(
                    "Enter {} · Esc cancel · Ctrl+U clear",
                    tr.verb.to_lowercase()
                ),
                t.popup_dim,
            ));
        }
        [c] if tr.single() => {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                fit(format!(
                    "{} is already there",
                    sanitize(&c.dst.display().to_string())
                )),
                t.popup_warn,
            ));
            lines.push(Line::from(vec![
                Span::styled("  there   ", t.popup_label),
                Span::raw(c.there.clone()),
            ]));
            lines.push(Line::from(vec![
                Span::styled("  this    ", t.popup_label),
                Span::raw(format!("{}  ({})", c.this, c.age)),
            ]));
            lines.push(Line::raw(""));
            if c.can_overwrite {
                lines.push(Line::from("[O]verwrite   [R]ename   [S]kip"));
            } else {
                lines.push(Line::styled("folders are not merged", t.popup_dim));
                lines.push(Line::from("[R]ename   [S]kip"));
            }
        }
        cs => {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                format!(
                    "{} of {} names are already taken:",
                    cs.len(),
                    tr.items.len()
                ),
                t.popup_warn,
            ));
            for c in cs.iter().take(5) {
                let name = c
                    .dst
                    .file_name()
                    .map(|n| sanitize(&n.to_string_lossy()))
                    .unwrap_or_default();
                lines.push(Line::raw(fit(format!("  {name}  ({})", c.age))));
            }
            if cs.len() > 5 {
                lines.push(Line::styled(
                    format!("  and {} more", cs.len() - 5),
                    t.popup_dim,
                ));
            }
            lines.push(Line::raw(""));
            if cs.iter().all(|c| c.can_overwrite) {
                lines.push(Line::from(
                    "[O]verwrite those   [S]kip those, do the rest   [C]ancel",
                ));
            } else {
                lines.push(Line::styled("folders are not merged", t.popup_dim));
                lines.push(Line::from("[S]kip those, do the rest   [C]ancel"));
            }
        }
    }
    if let Some(e) = &tr.error {
        lines.push(Line::styled(fit(e.clone()), t.popup_bad));
    }
    let r = centered(area, w, lines.len() as u16 + 2);
    f.render_widget(Clear, r);
    let block = bordered(t, true)
        .title(Line::from(format!(" {} ", tr.verb)).centered())
        .style(t.popup)
        .border_style(t.popup_border);
    f.render_widget(Paragraph::new(lines).block(block), r);
    r
}

/// Shown at the bottom of F1 Help.
const AUTHOR: &str = "Petr Draxler";
const REPO: &str = "github.com/DrakTheDude/rusty-commander";

/// Paths under the home folder read better as `~/…`.
fn tilde(s: &str) -> String {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && s.contains(&h) => s.replacen(&h, "~", 1),
        _ => s.to_string(),
    }
}

/// Returns `(rows_rect, modal_outer_rect)` for mouse hits and drop shadow.
fn draw_search_dialog(
    f: &mut Frame,
    app: &App,
    dlg: &crate::app::SearchDialog,
) -> (Rect, Rect) {
    use crate::app::SearchField;
    let t = &app.theme;
    let lw = SearchField::ALL
        .iter()
        .map(|fld| fld.label().len())
        .max()
        .unwrap_or(0);
    let max_val_w = (f.area().width as usize).saturating_sub(lw + 14).clamp(24, 56);
    let mut lines: Vec<Line> = Vec::new();
    for (i, &field) in SearchField::ALL.iter().enumerate() {
        let selected = i == dlg.selected;
        let marker = if selected {
            if t.ascii { ">" } else { "›" }
        } else {
            " "
        };
        let raw_val = dlg.value_display(field);
        // Keep the active Folder row un-abbreviated so the editing cursor lines up 1:1 with text.
        let disp = if field == SearchField::Folder && !selected {
            tilde(&raw_val)
        } else {
            raw_val
        };
        let disp = crate::provider::sanitize(&disp);
        if selected && field.is_text() {
            let chars: Vec<char> = disp.chars().collect();
            let cur = dlg.cursor.min(chars.len());
            // Window long text smoothly around the active cursor position.
            let win = max_val_w.max(12);
            let start = (cur + 1).saturating_sub(win);
            let end = (start + win).min(chars.len());
            let rel_cur = cur.saturating_sub(start);
            let vis: Vec<char> = chars[start..end].to_vec();
            let prefix = if start > 0 { "…" } else { "" };
            let suffix = if end < chars.len() { "…" } else { "" };
            let before: String = vis[..rel_cur.min(vis.len())].iter().collect();
            let (at_cur, after): (String, String) = if rel_cur < vis.len() {
                (
                    vis[rel_cur].to_string(),
                    vis[rel_cur + 1..].iter().collect(),
                )
            } else {
                (" ".into(), String::new())
            };
            lines.push(Line::from(vec![
                Span::styled(format!(" {marker} {:<lw$}  ", field.label()), t.cursor),
                Span::styled(format!("{prefix}{before}"), t.cursor),
                Span::styled(
                    at_cur,
                    t.cursor.add_modifier(ratatui::style::Modifier::REVERSED),
                ),
                Span::styled(format!("{after}{suffix} "), t.cursor),
            ]));
        } else {
            let clipped: String = if disp.chars().count() > max_val_w {
                let skip = disp.chars().count().saturating_sub(max_val_w - 1);
                std::iter::once('…').chain(disp.chars().skip(skip)).collect()
            } else {
                disp
            };
            if selected {
                lines.push(Line::styled(
                    format!(" {marker} {:<lw$}  {clipped} ", field.label()),
                    t.cursor,
                ));
            } else if clipped.is_empty() && field.is_text() {
                let placeholder = match field {
                    SearchField::Query => "(type text, *.glob, or regex)",
                    SearchField::FileGlob => "(all files, or e.g. *.rs, *.yaml)",
                    SearchField::Folder => "(current folder)",
                    _ => "",
                };
                lines.push(Line::from(vec![
                    Span::styled(format!(" {marker} {:<lw$}  ", field.label()), t.popup_label),
                    Span::styled(format!("{placeholder} "), t.popup_dim),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(format!(" {marker} {:<lw$}  ", field.label()), t.popup_label),
                    Span::raw(format!("{clipped} ")),
                ]));
            }
        }
    }
    let sel = dlg.field();
    let body_w = lines.iter().map(Line::width).max().unwrap_or(48);
    lines.push(Line::raw(""));
    lines.push(Line::styled(format!("   {}", sel.hint()), t.popup_label));
    lines.push(Line::styled(
        "   Enter search · ↑ ↓ / Tab field · ← → / Space toggle · Esc close",
        t.popup_dim,
    ));
    if let Some(err) = &dlg.error {
        lines.push(Line::styled(
            format!("   ✗ {}", crate::provider::sanitize(err)),
            t.popup_bad,
        ));
    }
    let hint_w = SearchField::ALL
        .iter()
        .map(|fld| fld.hint().len() + 3)
        .max()
        .unwrap_or(0);
    let w = body_w.max(hint_w).max(68) as u16 + 4;
    let area = centered(f.area(), w, lines.len() as u16 + 2);
    f.render_widget(Clear, area);
    let block = bordered(t, true)
        .title(Line::from(" Search Files & Content ").centered())
        .style(t.popup)
        .border_style(t.popup_border);
    let rows = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        SearchField::ALL.len() as u16,
    )
    .intersection(area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    (rows, area)
}

fn draw_input_modal(
    f: &mut Frame,
    title: &str,
    label: &str,
    hint: &str,
    value: &str,
    cursor: usize,
    t: &Theme,
) -> Rect {
    let screen = f.area();
    let w = screen.width.saturating_sub(4).clamp(38, 68);
    let h = 8u16.min(screen.height.saturating_sub(2)).max(6);
    let area = centered(screen, w, h);
    f.render_widget(Clear, area);

    let block = bordered(t, true)
        .title(Line::from(format!(" {} ", crate::provider::sanitize(title))).centered())
        .style(t.popup)
        .border_style(t.popup_border);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let max_text = (inner.width as usize).saturating_sub(4).max(8);
    let clean_label = crate::provider::sanitize(label);
    let label_fit = fit_modal_text(&clean_label, max_text);
    let field_w = (inner.width as usize).saturating_sub(4).max(8);
    let chars: Vec<char> = value.chars().collect();
    let cur = cursor.min(chars.len());
    let scroll = cur.saturating_sub(field_w.saturating_sub(2));
    let shown: String = chars.iter().skip(scroll).take(field_w).collect();
    let shown_pad = format!(" {shown:<w$} ", w = field_w);

    let lines = vec![
        Line::raw(""),
        Line::styled(format!("  {label_fit}"), t.popup_label),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(shown_pad, t.cursor),
        ]),
        Line::styled(
            format!(
                "  {}",
                crate::provider::sanitize(hint)
                    .chars()
                    .take(max_text)
                    .collect::<String>()
            ),
            t.popup_dim,
        ),
        Line::styled("  Enter confirm · Ctrl+U clear · Ctrl+V paste · Esc cancel", t.popup_dim),
    ];
    f.render_widget(Paragraph::new(lines).style(t.popup), inner);
    if inner.height >= 3 {
        let cx = inner.x + 3 + (cur.saturating_sub(scroll)) as u16;
        let cy = inner.y + 2;
        if cx < inner.x + inner.width && cy < inner.y + inner.height {
            f.set_cursor_position((cx, cy));
        }
    }
    area
}

/// Returns `(rows_rect, modal_outer_rect)` for mouse hits and drop shadow.
fn draw_bench_board(
    f: &mut Frame,
    app: &App,
    side: usize,
    selected: usize,
    sort: crate::app::BenchSort,
    status: Option<&(String, bool)>,
    batch_pick: bool,
) -> Rect {
    let t = &app.theme;
    let rows = app.sorted_bench_results(side, sort);
    let screen = f.area();
    let w = screen.width.saturating_sub(4).clamp(48, 96);
    let inner_w = w.saturating_sub(2) as usize;
    let max_h = screen.height.saturating_sub(4).clamp(12, 30);

    let max_decode = rows
        .iter()
        .filter_map(|r| r.decode_tps)
        .fold(1.0_f64, f64::max);
    let max_name = inner_w.saturating_sub(50).clamp(14, 28);
    let rule_ch = if t.ascii { "-" } else { "─" };
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::styled(
        format!(
            "   {:<w$} {:>7} {:>7} {:>7} {:>6} {:>6}  {}",
            "Model",
            "Score",
            "Decode",
            "Prefill",
            "TTFT",
            "VRAM",
            "Speed",
            w = max_name
        ),
        t.popup_label,
    ));

    if rows.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "   No benchmark runs yet. Press `b` to Batch-Bench all models or `F7` on one.",
            t.popup_dim,
        ));
    } else {
        let has_full = rows.iter().any(|r| r.runs > 1);
        let has_quick = rows.iter().any(|r| r.runs <= 1);
        let max_list = (max_h as usize).saturating_sub(11).clamp(3, 12);
        let sel = selected.min(rows.len().saturating_sub(1));
        let end = (sel + max_list / 2 + 1).max(max_list).min(rows.len());
        let start = end.saturating_sub(max_list);
        let mut last_full: Option<bool> = None;
        for (idx, r) in rows[start..end].iter().enumerate() {
            let is_full = r.runs > 1;
            if has_full && has_quick && last_full != Some(is_full) {
                let lbl = if is_full {
                    format!("   {rule_ch}{rule_ch} Full (3× avg) {rule_ch}{rule_ch}")
                } else {
                    format!("   {rule_ch}{rule_ch} Quick (1×) {rule_ch}{rule_ch}")
                };
                lines.push(Line::styled(lbl, t.popup_dim));
                last_full = Some(is_full);
            }
            let abs_idx = start + idx;
            let is_sel = abs_idx == sel;
            let marker = if is_sel {
                if t.ascii { ">" } else { "▸" }
            } else {
                " "
            };
            let clean = if r.runs > 1 {
                format!("{} ×{}", crate::provider::sanitize(&r.model), r.runs)
            } else {
                crate::provider::sanitize(&r.model)
            };
            let name_fit: String = if clean.chars().count() > max_name {
                clean
                    .chars()
                    .take(max_name.saturating_sub(1))
                    .chain(['…'])
                    .collect()
            } else {
                clean
            };
            let score = format!("{}/{}", r.tool_passed, r.tool_total);
            let dec = r
                .decode_tps
                .map_or_else(|| "—".into(), |v| format!("{v:.0}"));
            let pre = r
                .prompt_tps
                .map_or_else(|| "—".into(), |v| format!("{v:.0}"));
            let ttft = r.ttft_ms.map_or_else(
                || "—".into(),
                |ms| {
                    if ms >= 1000 {
                        format!("{:.1}s", ms as f64 / 1000.0)
                    } else {
                        format!("{ms}ms")
                    }
                },
            );
            let vram = r
                .vram_used_mib
                .map_or_else(|| "—".into(), |m| format!("{:.1}G", m as f64 / 1024.0));
            let frac = r.decode_tps.map_or(0.0, |v| (v / max_decode).clamp(0.0, 1.0));
            let bar = t.safe_text(&crate::provider::perf::meter(frac, 10));
            let row_txt = format!(
                " {marker} {name_fit:<max_name$} {score:>7} {dec:>7} {pre:>7} {ttft:>6} {vram:>6}  "
            );
            if is_sel {
                lines.push(Line::from(vec![
                    Span::styled(row_txt, t.cursor),
                    Span::styled(bar, t.cursor),
                ]));
            } else {
                let mut spans = vec![Span::raw(row_txt)];
                if t.rich {
                    spans.extend(gauge_line(&bar, t).spans);
                } else {
                    spans.push(Span::styled(bar, t.popup_ok));
                }
                let mut line = Line::from(spans);
                if t.rich
                    && idx % 2 == 1
                    && let Some(zbg) = t.zebra_bg
                {
                    line = line.style(Style::new().bg(zbg));
                }
                lines.push(line);
            }
        }

        if let Some(cur) = rows.get(sel) {
            let hdr = format!(
                " {} Task Breakdown · {} ({:.0}%) ",
                rule_ch.repeat(2),
                crate::provider::sanitize(&cur.model),
                cur.quality_pct()
            );
            let trail = inner_w.saturating_sub(hdr.chars().count() + 1);
            lines.push(Line::styled(
                format!("{hdr}{}", rule_ch.repeat(trail)),
                t.popup_label,
            ));
            if cur.tasks.is_empty() {
                lines.push(Line::styled(
                    "   (Legacy 4-task entry — press `r` to run the full 8-task suite)",
                    t.popup_dim,
                ));
            } else {
                let mut chip_spans: Vec<Span<'static>> = vec![Span::raw("   ")];
                for (i, task) in cur.tasks.iter().enumerate() {
                    if i > 0 && i % 4 == 0 {
                        lines.push(Line::from(chip_spans));
                        chip_spans = vec![Span::raw("   ")];
                    }
                    let mark = if task.passed {
                        if t.ascii { "+" } else { "✓" }
                    } else if t.ascii {
                        "x"
                    } else {
                        "✗"
                    };
                    let st = if task.passed { t.popup_ok } else { t.popup_bad };
                    chip_spans.push(Span::styled(
                        format!("{mark} {:<13} ", crate::provider::sanitize(&task.name)),
                        st,
                    ));
                }
                if chip_spans.len() > 1 {
                    lines.push(Line::from(chip_spans));
                }
            }
            if let Some(err) = &cur.error {
                lines.push(Line::styled(
                    format!("   Error: {}", crate::provider::sanitize(err)),
                    t.popup_bad,
                ));
            }
        }
    }

    lines.push(Line::styled(
        format!(" {}", rule_ch.repeat(inner_w.saturating_sub(2))),
        t.popup_dim,
    ));
    if batch_pick {
        lines.push(Line::styled(
            "   Bench ALL models: [1/q] Quick (1×) · [3/f] Full (3× avg) · [Esc] cancel",
            t.popup_label,
        ));
    } else {
        lines.push(Line::styled(
            "   ↑↓ · ←→/s sort · r quick · f full 3× · b all · e export · d del · Esc",
            t.popup_dim,
        ));
    }
    if let Some((msg, err)) = status {
        lines.push(Line::styled(
            format!("   {}", crate::provider::sanitize(msg)),
            if *err { t.popup_bad } else { t.popup_ok },
        ));
    }

    let h = (lines.len() as u16 + 2).min(max_h).max(10);
    let area = centered(screen, w, h);
    f.render_widget(Clear, area);
    let title = format!(" LLM Bench Workbench · Sort: {} ", sort.label());
    let block = bordered(t, true)
        .title(Line::from(title).centered())
        .style(t.popup)
        .border_style(t.popup_border);
    f.render_widget(Paragraph::new(lines).block(block), area);
    area
}

/// Fit a value inside `max_chars` cells: left-elide filesystem paths (`~/…/config.toml`)
/// so the filename at the end stays visible, and right-elide ordinary prose with `…`.
fn fit_modal_text(text: &str, max_chars: usize) -> String {
    let n = text.chars().count();
    if n <= max_chars || max_chars == 0 {
        return text.chars().take(max_chars).collect();
    }
    if max_chars <= 3 {
        return "…".into();
    }
    let trimmed = text.trim_start();
    let lead_spaces = text.len() - trimmed.len();
    let is_path = trimmed.starts_with("~/") || trimmed.starts_with('/');
    if is_path && max_chars > lead_spaces + 6 {
        let pad = " ".repeat(lead_spaces);
        let budget = max_chars - lead_spaces;
        if let Some(rest) = trimmed.strip_prefix("~/") {
            let keep = budget.saturating_sub(3);
            let rlen = rest.chars().count();
            let tail: String = rest.chars().skip(rlen.saturating_sub(keep)).collect();
            return format!("{pad}~/…{tail}");
        }
        let keep = budget.saturating_sub(1);
        let tlen = trimmed.chars().count();
        let tail: String = trimmed.chars().skip(tlen.saturating_sub(keep)).collect();
        return format!("{pad}…{tail}");
    }
    clip_chars(text, max_chars)
}

fn draw_settings(f: &mut Frame, app: &App, st: &SettingsState) -> (Rect, Rect) {
    let t = &app.theme;
    let lw = Setting::ALL
        .iter()
        .map(|s| s.label().len())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line> = Vec::new();
    for (i, s) in Setting::ALL.iter().enumerate() {
        let selected = i == st.selected;
        let cursor_ch = if t.ascii { "_" } else { "█" };
        let value = match (&st.editing, s) {
            (Some(buf), s) if selected && s.is_typed() => format!("{buf}{cursor_ch}"),
            _ => app.setting_value(*s),
        };
        let marker = if selected {
            if t.ascii { ">" } else { "›" }
        } else {
            " "
        };
        let line = if selected {
            Line::styled(format!(" {marker} {:<lw$}  {value} ", s.label()), t.cursor)
        } else {
            Line::from(vec![
                Span::styled(format!(" {marker} {:<lw$}  ", s.label()), t.popup_label),
                Span::raw(format!("{value} ")),
            ])
        };
        lines.push(line);
    }
    let sel = Setting::ALL[st.selected];
    // Size the box by the settings and hints, not by a status or path that may be long.
    let body_w = lines.iter().map(Line::width).max().unwrap_or(40);
    let hint_w = Setting::ALL
        .iter()
        .map(|s| s.hint().len() + 3)
        .max()
        .unwrap_or(0);
    let w = (body_w.max(hint_w).max(50) as u16 + 4).min(f.area().width);
    let inner_w = w.saturating_sub(2) as usize;
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        fit_modal_text(&format!("   {}", sel.hint()), inner_w),
        t.popup_label,
    ));
    let keys = if st.editing.is_some() {
        "   Enter save · Esc cancel"
    } else {
        "   ↑ ↓ choose · ← → / Enter change · Esc close"
    };
    lines.push(Line::styled(fit_modal_text(keys, inner_w), t.popup_dim));
    match (&app.store.broken, &st.status) {
        (Some(why), _) => lines.push(Line::styled(
            fit_modal_text(&format!("   ✗ {why}"), inner_w),
            t.popup_bad,
        )),
        (None, Some((text, err))) => {
            let text = tilde(text);
            let style = if *err { t.popup_bad } else { t.popup_ok };
            let mark = if *err { "✗" } else { "✓" };
            lines.push(Line::styled(
                fit_modal_text(&format!("   {mark} {text}"), inner_w),
                style,
            ));
        }
        (None, None) => lines.push(Line::styled(
            fit_modal_text(
                &format!("   {}", tilde(&app.store.path.display().to_string())),
                inner_w,
            ),
            t.popup_dim,
        )),
    }
    let area = centered(f.area(), w, lines.len() as u16 + 2);
    f.render_widget(Clear, area);
    let block = bordered(t, true)
        .title(Line::from(" Settings ").centered())
        .style(t.popup)
        .border_style(t.popup_border);
    let rows = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        Setting::ALL.len() as u16,
    )
    .intersection(area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    (rows, area)
}

fn draw_file_view(
    f: &mut Frame,
    fv: &mut crate::viewer::FileView,
    t: &Theme,
    max_out: &mut u16,
) -> Rect {
    let full = f.area();
    let w = ((full.width as usize * 90) / 100)
        .max(52)
        .min(full.width as usize) as u16;
    let h = ((full.height as usize * 86) / 100)
        .max(14)
        .min(full.height as usize) as u16;
    let area = centered(full, w, h);
    f.render_widget(Clear, area);

    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2);
    let (lines, target_row) = fv.render_lines_tracking(inner_w, t);
    let max_scroll = (lines.len() as u16).saturating_sub(inner_h);
    *max_out = max_scroll;
    if fv.jump_pending {
        if let Some(row) = target_row {
            fv.scroll = row.saturating_sub(2).min(max_scroll);
        }
        fv.jump_pending = false;
    }
    fv.scroll = fv.scroll.min(max_scroll);
    let scroll = fv.scroll;

    let title = format!(" F3 View · {} [{}] ", fv.title, fv.mode_badge());
    let cursor_ch = if t.ascii { "_" } else { "█" };
    let pos = if fv.matches.is_empty() {
        "0/0".into()
    } else {
        format!("{}/{}", fv.match_idx + 1, fv.matches.len())
    };
    let footer = if fv.searching {
        format!(
            " /{}{}  ({pos}) · Ctrl+↑↓ match · ↑↓ scroll · Enter lock · Esc clear ",
            crate::provider::sanitize(&fv.search),
            cursor_ch,
        )
    } else if !fv.search.is_empty() {
        format!(
            " Search: /{} ({pos}) · Ctrl+↑↓ or n/N match · / new · Esc clear ",
            crate::provider::sanitize(&fv.search)
        )
    } else if fv.is_markdown() {
        " ↑↓/PgUp/PgDn scroll · / search · M raw/md · W wrap · F4 edit · Esc close ".into()
    } else {
        " ↑↓/PgUp/PgDn scroll · / search · W wrap · F4 edit · Esc close ".into()
    };

    let mut block = bordered(t, true)
        .title(Line::styled(title, t.title_active))
        .title_bottom(Line::styled(footer, t.dim).centered())
        .style(t.panel)
        .border_style(t.border_active);
    if max_scroll > 0 {
        let pct = ((scroll as usize * 100) / max_scroll as usize).min(100);
        block = block.title(
            Line::styled(format!(" ↑↓ {pct}% ({scroll}/{max_scroll}) "), t.label).right_aligned(),
        );
    }

    f.render_widget(
        Paragraph::new(lines)
            .style(t.panel)
            .scroll((scroll, 0))
            .block(block),
        area,
    );
    area
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let [r] = Layout::horizontal([Constraint::Length(w.min(area.width))])
        .flex(Flex::Center)
        .areas(area);
    let [r] = Layout::vertical([Constraint::Length(h.min(area.height))])
        .flex(Flex::Center)
        .areas(r);
    r
}

/// For list popups (F2 sources, Alt+F8 history) returns `(list_hit, modal_outer_rect)`.
fn draw_popup(
    f: &mut Frame,
    popup: &Popup,
    t: &Theme,
    current: Source,
    unavailable: &[Option<String>],
    bookmarks: &[String],
    help_max: &mut u16,
) -> (Option<(Rect, usize)>, Option<Rect>) {
    let mut first_row: Option<usize> = None;
    // Scrollable popups (Help and Approve): (scroll_offset, show_about_footer).
    let mut popup_scroll: Option<(u16, bool)> = None;
    let (title, lines): (String, Vec<Line>) = match popup {
        Popup::Settings(_)
        | Popup::Search(_)
        | Popup::Transfer(_)
        | Popup::FileView(_)
        | Popup::Bench { .. }
        | Popup::Input { .. } => {
            return (None, None);
        } // drawn by their own functions
        Popup::Approve {
            approval, scroll, ..
        } => {
            use crate::provider::sanitize;
            popup_scroll = Some((*scroll, false));
            let rem = approval.remaining().as_secs();
            let title = format!(" Approve gated action · {rem}s ");
            // Wrap by terminal display cell width against the actual inner popup width so zero
            // characters (including on 80-col terminals or CJK/wide glyphs) are ever silently clipped.
            let inner_w = f.area().width.saturating_sub(4).clamp(24, 96) as usize;
            let wrap_cells = |s: &str, max_cells: usize| -> Vec<String> {
                let cap = max_cells.max(8);
                if s.is_empty() {
                    return vec![String::new()];
                }
                let mut chunks = Vec::new();
                let mut cur = String::new();
                let mut cur_w = 0usize;
                let mut tmp = [0u8; 4];
                for ch in s.chars() {
                    let cw = Span::raw(ch.encode_utf8(&mut tmp) as &str).width().max(1);
                    if !cur.is_empty() && cur_w + cw > cap {
                        chunks.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
                if !cur.is_empty() {
                    chunks.push(cur);
                }
                chunks
            };
            let mut lines: Vec<Line> = Vec::new();
            let hdr_w = inner_w.saturating_sub(9).max(12);
            let mut push_labeled = |label: &str, val: String, style: Style| {
                for (i, chunk) in wrap_cells(&val, hdr_w).into_iter().enumerate() {
                    let prefix = if i == 0 { label } else { "         " };
                    lines.push(Line::from(vec![
                        Span::styled(prefix.to_string(), t.popup_label),
                        Span::styled(chunk, style),
                    ]));
                }
            };
            push_labeled(" Action  ", sanitize(&approval.summary), t.popup_warn);
            push_labeled(" Tool    ", sanitize(&approval.tool_name), t.popup);
            push_labeled(" Target  ", sanitize(&approval.target_identity), t.popup);
            lines.push(Line::raw(""));
            let kw = approval
                .normalized_args
                .iter()
                .map(|(k, _)| Span::raw(k.as_str()).width())
                .max()
                .unwrap_or(0);
            let arg_pad = " ".repeat(kw + 5);
            let arg_w = inner_w.saturating_sub(kw + 5).max(12);
            for (k, v) in &approval.normalized_args {
                let clean_v = sanitize(v);
                let chunks = wrap_cells(&clean_v, arg_w);
                for (idx, chunk) in chunks.into_iter().enumerate() {
                    if idx == 0 {
                        lines.push(Line::from(vec![
                            Span::styled(format!("   {k:<kw$}  "), t.popup_label),
                            Span::raw(chunk),
                        ]));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled(arg_pad.clone(), t.popup_dim),
                            Span::raw(chunk),
                        ]));
                    }
                }
            }
            if let Some(preview) = approval.content_preview(500) {
                let lang =
                    crate::highlight::Lang::detect(approval.preview_hint(), preview.lines().next());
                let pop_bg = t.popup.bg.unwrap_or_default();
                let prev_w = inner_w.saturating_sub(5).max(12);
                lines.push(Line::raw(""));
                lines.push(Line::styled(" Preview (full, scrollable):", t.popup_label));
                for raw in preview.lines() {
                    for (idx, chunk) in wrap_cells(&sanitize(raw), prev_w).into_iter().enumerate() {
                        let gutter = if idx == 0 { "   │ " } else { "   ↪ " };
                        let mut spans = vec![Span::styled(gutter, t.popup_dim)];
                        if t.popup_dark {
                            spans.extend(
                                crate::highlight::highlight_line(&chunk, lang, t.popup, t)
                                    .into_iter()
                                    .map(|mut s| {
                                        s.style = s.style.bg(pop_bg);
                                        s
                                    }),
                            );
                        } else {
                            spans.push(Span::raw(chunk));
                        }
                        lines.push(Line::from(spans));
                    }
                }
            }
            if !approval.preconditions.is_empty() {
                let pre_w = inner_w.saturating_sub(5).max(12);
                lines.push(Line::raw(""));
                lines.push(Line::styled(" Preconditions:", t.popup_label));
                for c in &approval.preconditions {
                    let mark = if c.passed { "✓" } else { "✗" };
                    let st = if c.passed { t.popup_ok } else { t.popup_bad };
                    let full = format!("{}: {}", sanitize(&c.label), sanitize(&c.detail));
                    for (idx, chunk) in wrap_cells(&full, pre_w).into_iter().enumerate() {
                        if idx == 0 {
                            lines.push(Line::from(vec![
                                Span::styled(format!("   {mark} "), st),
                                Span::raw(chunk),
                            ]));
                        } else {
                            lines.push(Line::from(vec![
                                Span::styled("     ", t.popup_dim),
                                Span::raw(chunk),
                            ]));
                        }
                    }
                }
            }
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                format!(
                    " Token: {} (single-use, TTL {}s)",
                    approval.approval_id, rem
                ),
                t.popup_label,
            ));
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(" A ", t.armed),
                Span::raw(" approve and run     "),
                Span::styled(" D / Esc ", t.cursor),
                Span::raw(" deny   (↑↓ scroll · Enter ignored)"),
            ]));
            (title, lines)
        }
        Popup::Delete(plan) => {
            let c = &plan.cost;
            let count = |n: u64| {
                // 4210 → "4,210": counts are read, not parsed.
                let d = n.to_string();
                let mut out = String::new();
                for (i, ch) in d.chars().enumerate() {
                    if i > 0 && (d.len() - i).is_multiple_of(3) {
                        out.push(',');
                    }
                    out.push(ch);
                }
                out
            };
            let what = crate::provider::sanitize(&plan.what());
            let mut lines = vec![
                Line::from(vec![
                    Span::raw(" Delete "),
                    Span::styled(what.clone(), t.popup_warn),
                    Span::raw(if plan.roots.len() == 1 {
                        " and everything in it?"
                    } else {
                        " and everything in them?"
                    }),
                ]),
                Line::raw(""),
            ];
            let mut total = format!(
                "   {} files · {} folders · {}",
                count(c.files),
                count(c.dirs),
                crate::jobs::human_bytes(c.bytes)
            );
            if c.links > 0 {
                let links = if c.links == 1 { "link" } else { "links" };
                total.push_str(&format!(
                    " · {} {links} (removed, not followed)",
                    count(c.links)
                ));
            }
            lines.push(Line::raw(total));
            if !c.largest.is_empty() {
                lines.push(Line::styled("   largest:", t.popup_label));
                for (path, size) in &c.largest {
                    let p: String = path.chars().take(56).collect();
                    lines.push(Line::raw(format!(
                        "     {p}  {}",
                        crate::jobs::human_bytes(*size)
                    )));
                }
            }
            if let Some(parent) = plan.roots.first().and_then(|r| r.parent()) {
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    format!(
                        "   in {}",
                        crate::provider::sanitize(&parent.display().to_string())
                    ),
                    t.popup_label,
                ));
            }
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![
                Span::styled(" D ", t.armed),
                Span::raw(" deletes it all     Esc keeps it"),
            ]));
            ("Delete".into(), lines)
        }
        Popup::Help { scroll } => {
            popup_scroll = Some((*scroll, true));
            let rule = if t.ascii { "-" } else { "─" };
            let section = |title: &str| {
                let tail = rule.repeat(56usize.saturating_sub(title.chars().count() + 4));
                Line::from(vec![
                    Span::styled(format!(" {rule}{rule} {title} "), t.popup_border),
                    Span::styled(tail, t.popup_dim),
                ])
            };
            let row = |key: &str, desc: &str| {
                if key.is_empty() {
                    Line::from(vec![
                        Span::raw("                 "),
                        Span::styled(desc.to_string(), t.popup_dim),
                    ])
                } else {
                    Line::from(vec![
                        Span::styled(format!(" {key:<15} "), t.popup_label),
                        Span::raw(desc.to_string()),
                    ])
                }
            };
            let lines = vec![
                section("Navigation & Panels"),
                row("Tab", "switch active panel (cycles cards on Dashboard)"),
                row("Enter", "open / drill in / run command line (Services & Pods: logs)"),
                row("Backspace", "go up one level"),
                row("Ctrl+D", "toggle 2.0 Dashboard overview (Esc returns)"),
                row("F2", "choose what this panel shows (Files, Search, Jobs, K8s, Agent, …)"),
                row("F9", "cycle layout: Split / Detail (live graphs & search preview) / Full"),
                row("F10", "filter this panel as you type (Enter keeps, Esc clears)"),
                row("Ctrl+F", "search files & content (regex, globs, F3/F4 jump to line)"),
                row("Ctrl+R", "refresh both panels"),
                Line::raw(""),
                section("Files & Actions"),
                row("F3", "view file (syntax/Markdown/hex + / search, Ctrl+↑↓ or n/N) or info"),
                row(
                    "F4",
                    if cfg!(target_os = "macos") {
                        "edit file, launchd plist, Compose file, or launcher copy"
                    } else {
                        "edit file, systemd override, Compose file, or launcher copy"
                    },
                ),
                row("F5..F8", "context actions; labels adapt per panel and selected row"),
                row("F8 F8", "destructive guard: first press arms red, second press acts"),
                row("Insert", "mark row (Shift+↑↓ marks while moving); + / - pattern,"),
                row("", "* inverts, Esc clears; F5/F6/F8 in Files act on all marks"),
                row("Alt+S", "cycle Files sort (Name / Size / Modified / Extension)"),
                row("Alt+P", "chmod permissions (octal e.g. 0755, or +x / go-rwx)"),
                row("Ctrl+B", "folder bookmarks (a adds current folder, d removes)"),
                row("Archives", "Enter browses .tar*/.zip/.deb; F3 views, F5 extracts"),
                row("Vim mode", "optional j/k/h/l, g/G, and / filter (enable in Ctrl+S)"),
                Line::raw(""),
                section("Command Line & Shell"),
                row("cd <path>", "change folder in active Files panel"),
                row("<cmd> Enter", "run command in your shell in the active folder"),
                row("bg <cmd>", "run as durable background job (survives Ctrl+Q; F2 → Jobs)"),
                row("Ctrl+O", "drop into interactive shell (exit or Ctrl+D returns)"),
                row("← → / Del", "edit input line (Ctrl+←/→ word, Home/End)"),
                row("Ctrl+U / W", "clear input line / delete previous word"),
                row("Ctrl+V / Y", "paste clipboard; copy input line or last Agent reply"),
                row("Ctrl+E / X", "command or prompt history back / forward (Alt+F8 list;"),
                row("", "prefix a command with a space to keep it out of history)"),
                Line::raw(""),
                section("AI Agent (Rusty)"),
                row("Ctrl+A", "Ask Rusty about the selected item (opens Agent opposite)"),
                row("F4 / F5", "new chat / pick LLM model"),
                row("F7 / Shift+F7", "quick bench (1×) / full bench (3× avg)"),
                row("F6 / Enter", "bench board (or open paused approval gate)"),
                row("Ctrl+K", "compact older tool outputs to free context window"),
                row("F8 / Ctrl+C", "stop active stream or benchmark (never quits Rusty)"),
                Line::raw(""),
                section("App & Mouse"),
                row("Ctrl+T", "cycle skin (Rusty / Classic / Light / Black)"),
                row("Ctrl+S", "settings (skin, display, Rich/Flat UI, sort, Vim, LLM)"),
                row("Ctrl+Q", "quit (durable background jobs keep running)"),
                row("Mouse", "click selects, double click opens (as Enter),"),
                row("", "right click is Esc; F-keys, ● Status, ⊞ Dash and ≡ Settings click too"),
            ];
            ("Help".into(), lines)
        }
        Popup::Info { title, rows } => {
            let kw = rows
                .iter()
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, _)| k.chars().count())
                .max()
                .unwrap_or(0);
            let max_val_w = (f.area().width as usize).saturating_sub(kw + 8).max(16);
            let section_style = t
                .popup_label
                .add_modifier(ratatui::style::Modifier::BOLD);
            (
                title.clone(),
                rows.iter()
                    .map(|(k, v)| {
                        if k.is_empty() && v.is_empty() {
                            return Line::raw("");
                        }
                        if v.is_empty() {
                            return Line::styled(k.clone(), section_style);
                        }
                        let v_fit = fit_modal_text(v, max_val_w);
                        let prefix = [
                            ("✓ ", t.popup_ok),
                            ("! ", t.popup_warn),
                            ("✗ ", t.popup_bad),
                            ("… ", t.popup_dim),
                        ]
                        .into_iter()
                        .find_map(|(mark, style)| {
                            k.strip_prefix(mark).map(|rest| (mark, style, rest))
                        });
                        if let Some((mark, mark_style, rest)) = prefix {
                            let rest_w = kw.saturating_sub(2);
                            Line::from(vec![
                                Span::styled(mark, mark_style),
                                Span::styled(format!("{rest:<rest_w$}  "), t.popup_label),
                                Span::raw(v_fit),
                            ])
                        } else {
                            Line::from(vec![
                                Span::styled(format!("{k:<kw$}  "), t.popup_label),
                                Span::raw(v_fit),
                            ])
                        }
                    })
                    .collect(),
            )
        }
        Popup::History { entries, selected } => {
            // A window of 16 around the selection, newest at the bottom like a shell.
            let end = (*selected + 8).max(16).min(entries.len());
            let start = end.saturating_sub(16);
            first_row = Some(start);
            (
                "History: Enter puts it in the command line".into(),
                entries[start..end]
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let shown: String = e.chars().take(70).collect();
                        let line = Line::from(format!(" {shown} "));
                        if start + i == *selected {
                            line.style(t.cursor)
                        } else {
                            line
                        }
                    })
                    .collect(),
            )
        }
        Popup::Models { models, selected } => {
            let end = (*selected + 8).max(16).min(models.len());
            let start = end.saturating_sub(16);
            first_row = Some(start);
            (
                "Pick LLM model (Enter selects)".into(),
                models[start..end]
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        let shown: String = m.chars().take(60).collect();
                        let line = Line::from(format!(" {shown:<32} "));
                        if start + i == *selected {
                            line.style(t.cursor)
                        } else {
                            line
                        }
                    })
                    .collect(),
            )
        }
        Popup::Bookmarks { selected } => {
            first_row = Some(0);
            let mut lines: Vec<Line> = if bookmarks.is_empty() {
                vec![Line::styled(
                    " No bookmarks yet — press `a` in a Files folder to add one ",
                    t.popup_dim,
                )]
            } else {
                bookmarks
                    .iter()
                    .enumerate()
                    .map(|(i, b)| {
                        let shown: String = crate::provider::sanitize(b).chars().take(68).collect();
                        let line = Line::from(format!(" {shown:<44} "));
                        if i == *selected {
                            line.style(t.cursor)
                        } else {
                            line
                        }
                    })
                    .collect()
            };
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                " Enter open · a add current folder · d remove · Esc close ",
                t.popup_dim,
            ));
            ("Bookmarks (Ctrl+B)".into(), lines)
        }
        Popup::Source { selected } => {
            first_row = Some(0);
            (
                "Show in this panel".into(),
                Source::ALL
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        let mark = if *s == current { "•" } else { " " };
                        match unavailable.get(i).cloned().flatten() {
                            // Greyed out, with the reason: the panel cannot work here.
                            Some(why) => {
                                // The full reason is one click away (top-bar badge); keep the
                                // list narrow enough to stay on screen.
                                let short: String = if why.chars().count() > 48 {
                                    why.chars().take(47).chain(['…']).collect()
                                } else {
                                    why
                                };
                                if i == *selected {
                                    Line::styled(
                                        format!(" {mark} {:<14}{short}", s.label()),
                                        t.cursor,
                                    )
                                } else {
                                    Line::from(vec![
                                        Span::styled(
                                            format!(" {mark} {:<14}", s.label()),
                                            t.popup_dim,
                                        ),
                                        Span::styled(short, t.popup_dim),
                                    ])
                                }
                            }
                            None => {
                                let line = Line::from(format!(" {mark} {:<20}", s.label()));
                                if i == *selected {
                                    line.style(t.cursor)
                                } else {
                                    line
                                }
                            }
                        }
                    })
                    .collect(),
            )
        }
    };
    let w = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(10)
        .max(title.chars().count() + 4) as u16
        + 4;
    let about = format!(
        " rusty-commander {} · {AUTHOR} · {REPO} ",
        env!("CARGO_PKG_VERSION")
    );
    let w = if matches!(popup_scroll, Some((_, true))) {
        w.max(about.chars().count() as u16 + 4)
    } else {
        w
    };
    let area = centered(f.area(), w, lines.len() as u16 + 2);
    f.render_widget(Clear, area);
    let mut block = bordered(t, true)
        .title(Line::from(format!(" {title} ")).centered())
        .style(t.popup)
        .border_style(t.popup_border);
    let rows = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        lines.len() as u16,
    )
    .intersection(area);
    let mut para = Paragraph::new(lines.clone());
    if let Some((scroll, show_about)) = popup_scroll {
        // Taller than the screen: scroll, and say so in the top border.
        let room = area.height.saturating_sub(2);
        let max = (lines.len() as u16).saturating_sub(room);
        if max > 0 {
            block = block
                .title(Line::from(format!(" ↑↓ {}/{} ", scroll.min(max), max)).right_aligned());
        }
        *help_max = max;
        para = para.scroll((scroll.min(max), 0));
        if show_about {
            block = block.title_bottom(Line::styled(about, t.popup_label).centered());
        } else if max > 0 {
            block = block.title_bottom(
                Line::styled(
                    format!(
                        " {} more line{} below · ↑↓/PgUp/PgDn scroll · A approve · D/Esc deny ",
                        max.saturating_sub(scroll.min(max)),
                        if max.saturating_sub(scroll.min(max)) == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ),
                    t.popup_warn,
                )
                .centered(),
            );
        }
    }
    f.render_widget(para.block(block), area);
    (first_row.map(|first| (rows, first)), Some(area))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn center_news_line_centers_action_text_and_tucks_cancel_hint_right() {
        let t = Theme::rusty();
        let content = vec![
            Span::styled(" | ", t.news_accent),
            Span::raw("Deleting PicoCalc"),
            Span::raw("  4s"),
        ];
        let line = center_news_line(content, Some("Ctrl+C cancel "), 120, &t);
        let s = line_text(&line);
        assert_eq!(s.chars().count(), 120, "fills full bar width: {s:?}");
        let start = s.find(" | Deleting PicoCalc").unwrap();
        // Content is 24 chars wide; ideal centered start on 120 cols is (120 - 24) / 2 = 48.
        assert_eq!(start, 48, "info text must sit dead-center: {s:?}");
        assert!(
            s.ends_with("Ctrl+C cancel "),
            "hint stays flush right: {s:?}"
        );
    }

    #[test]
    fn hazard_gate_line_fills_width_with_angled_yellow_black_stripes_in_both_themes() {
        for t in [Theme::rusty(), Theme::classic()] {
            let line = hazard_gate_line("GATE PAUSED · delete_path", 80, &t);
            let s = line_text(&line);
            assert_eq!(s.chars().count(), 80, "fills exact width: {s:?}");
            assert!(
                s.contains("▛▗ GATE PAUSED · delete_path ▘▟"),
                "full-height quadrant diagonals must frame the centered yellow band: {s:?}"
            );
            // Verify symmetric flanking stripes on both sides.
            let banner_start = s.find(" GATE PAUSED").unwrap();
            let left_chars = s[..banner_start].chars().count();
            let right_chars = 80 - left_chars - " GATE PAUSED · delete_path ".chars().count();
            assert!((left_chars as isize - right_chars as isize).abs() <= 1);
            assert!(left_chars >= 4 && right_chars >= 4);
            // Every span uses the semantic gate styles (yellow/black only).
            for sp in &line.spans {
                assert!(
                    sp.style == t.gate_band || sp.style == t.gate_stripe,
                    "unexpected style {:?} in {}",
                    sp.style,
                    t.name
                );
            }
            // Narrow terminal still keeps visible diagonal flanks by clipping the label.
            let narrow = line_text(&hazard_gate_line(
                "APPROVAL GATE · very_long_tool_name · A approve · D/Esc deny",
                32,
                &t,
            ));
            assert_eq!(narrow.chars().count(), 32);
            assert!(narrow.contains('▗') && narrow.contains('▘'), "{narrow:?}");
        }
    }

    #[test]
    fn rich_graph_renders_vertical_rgb_gradient_blocks_and_dual_series() {
        use ratatui::{Terminal, backend::TestBackend};

        fn fmt_pct(v: f64) -> String {
            format!("{v:.0}%")
        }
        let g = crate::provider::Graph {
            series: vec![
                ("RX".into(), vec![20.0, 50.0, 85.0, 98.0]),
                ("TX".into(), vec![10.0, 40.0, 30.0, 60.0]),
            ],
            max: 100.0,
            fmt: fmt_pct,
            bars: Vec::new(),
        };
        let mut t = Theme::black();
        t.rich = true;

        let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
        term.draw(|f| draw_graph(f, f.area(), &g, &t)).unwrap();
        let buf = term.backend().buffer().clone();
        // Rightmost column (`x = 59`) has 98% fill: bottom plot row (`y = 9`) and top plot row (`y = 0`)
        // should both be filled blocks with different vertical gradient RGB colors.
        let top_cell = &buf[(59, 1)];
        let bot_cell = &buf[(59, 9)];
        assert!(
            matches!(bot_cell.symbol(), "█" | "▇" | "▆" | "▅" | "▄" | "▃" | "▂" | "▁"),
            "expected smooth block bar in Rich mode, got {:?}",
            bot_cell.symbol()
        );
        assert_ne!(
            top_cell.fg, bot_cell.fg,
            "vertical gradient should shift RGB color from bottom to crest"
        );
    }

    #[test]
    fn rich_graph_and_effects_work_in_256_color_and_classic_without_leaking_rgb() {
        use ratatui::{Terminal, backend::TestBackend};

        fn fmt_pct(v: f64) -> String {
            format!("{v:.0}%")
        }
        let g = crate::provider::Graph {
            series: vec![("CPU".into(), vec![25.0, 60.0, 95.0])],
            max: 100.0,
            fmt: fmt_pct,
            bars: Vec::new(),
        };

        let mut t256 = Theme::by_name_for(
            "Rusty",
            crate::theme::TermCaps {
                colors: crate::theme::ColorCaps::Color256,
                limited_font: false,
                ascii: false,
                solid_graph_cells: false,
            },
        )
        .unwrap();
        t256.rich = true;

        let mut term = Terminal::new(TestBackend::new(50, 10)).unwrap();
        term.draw(|f| draw_graph(f, f.area(), &g, &t256)).unwrap();
        let buf = term.backend().buffer().clone();
        let bot = &buf[(49, 7)];
        assert!(
            matches!(bot.symbol(), "█" | "▇" | "▆" | "▅" | "▄" | "▃" | "▂" | "▁"),
            "expected smooth block bar in 256-color Rich mode, got {:?}",
            bot.symbol()
        );
        assert!(matches!(bot.fg, Color::Indexed(_)));
        if bot.symbol() == "█" {
            assert_eq!(bot.bg, bot.fg, "full block should set bg=fg to prevent DPI seams");
        }

        let mut tc = Theme::classic();
        tc.rich = true;
        let mut term_c = Terminal::new(TestBackend::new(50, 10)).unwrap();
        term_c.draw(|f| draw_graph(f, f.area(), &g, &tc)).unwrap();
        let bot_c = &term_c.backend().buffer()[(49, 7)];
        assert!(
            matches!(bot_c.symbol(), "█" | "▇" | "▆" | "▅" | "▄" | "▃" | "▂" | "▁"),
            "expected smooth block bar in Classic Rich mode, got {:?}",
            bot_c.symbol()
        );

        // macOS Apple Terminal.app uses solid background cells (no `▁..▇` descender seams).
        let apple_caps = crate::theme::TermCaps::from_env_locale(
            Some("xterm-256color"),
            None,
            Some("Apple_Terminal"),
            false,
            Some("en_US.UTF-8"),
        );
        assert!(apple_caps.solid_graph_cells);
        let mut t_apple = Theme::by_name_for("Black", apple_caps).unwrap();
        t_apple.rich = true;
        let mut term_a = Terminal::new(TestBackend::new(50, 10)).unwrap();
        term_a
            .draw(|f| draw_graph(f, f.area(), &g, &t_apple))
            .unwrap();
        let buf_a = term_a.backend().buffer();
        let bot_a = &buf_a[(49, 7)];
        assert_eq!(bot_a.symbol(), " ");
        assert!(matches!(bot_a.bg, Color::Indexed(_)));
        // Ensure zero lower-block glyphs appear in the plot area under Apple_Terminal.
        for y in 0..8 {
            for x in 5..50 {
                assert!(
                    !matches!(
                        buf_a[(x, y)].symbol(),
                        "▁" | "▂" | "▃" | "▄" | "▅" | "▆" | "▇" | "█"
                    ),
                    "unexpected block glyph {:?} at ({x},{y}) in Apple_Terminal mode",
                    buf_a[(x, y)].symbol()
                );
            }
        }
    }
}
