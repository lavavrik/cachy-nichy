//! Drawing: turns an `App` into a ratatui frame. Layout follows the design spec sketches.

mod cleanup;
mod detail;
mod done;
mod footer;
mod popup;
mod review;
mod running;
mod summary;
mod updates;

use crate::app::{App, Screen};
use crate::format;
use crate::progress::ProgressBar;
use crate::theme::{Theme, Token};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use std::time::{Instant, SystemTime};
use unicode_width::UnicodeWidthStr;

/// From this width on, the detail pane sits right of the list.
const WIDE_WIDTH: u16 = 110;

/// Draws one frame using the current time.
pub fn draw(f: &mut Frame, app: &App) {
    let tick = std::time::SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| (d.as_millis() / 100) as u64);
    draw_at(f, app, SystemTime::now(), Instant::now(), tick);
}

/// Like [`draw`] with the clocks passed in, so tests are deterministic.
pub fn draw_at(f: &mut Frame, app: &App, now: SystemTime, inst: Instant, tick: u64) {
    let area = f.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let [title, banner, body, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(show_banner(app) && area.height > 6)),
        Constraint::Min(0),
        Constraint::Length(u16::from(area.height > 1)),
    ])
    .areas(area);
    draw_title(f, app, title, now);
    if banner.height > 0 {
        draw_banner(f, app, banner);
    }
    match &app.screen {
        Screen::Checking => centered_msg(f, app, body, "Checking for updates…", None, tick),
        Screen::CheckFailed(r) => {
            let msg = format!("Couldn't check for updates: {}", format::display_safe(r));
            centered_msg(f, app, body, &msg, Some(Token::Err), tick);
        }
        Screen::Updates => updates::draw(f, app, body),
        Screen::Review(r) => review::draw(f, app, r, body),
        Screen::Running(rs) => running::draw(f, app, rs, body, inst, tick),
        Screen::Done(d) => done::draw(f, app, d, body),
        Screen::Cleanup(c) => cleanup::draw(f, app, c, body),
    }
    if foot.height > 0 {
        footer::draw(f, app, foot, inst);
    }
    if let Some(p) = &app.popup {
        popup::draw(f, app, p, area);
    }
}

fn show_banner(app: &App) -> bool {
    matches!(app.screen, Screen::Updates) && app.unread_news > 0
}

fn draw_title(f: &mut Frame, app: &App, area: Rect, now: SystemTime) {
    let t = &app.theme;
    let mut left = match &app.screen {
        Screen::Updates => {
            let held = app.updates.iter().filter(|u| u.held).count();
            let mut s = format!(" Updates · {} repo", app.updates.len());
            if !app.aur_rows().is_empty() {
                s.push_str(&format!(" · {} AUR", app.aur_rows().len()));
            }
            if !app.flatpak_rows().is_empty() {
                s.push_str(&format!(" · {} flatpak", app.flatpak_rows().len()));
            }
            if held > 0 {
                s.push_str(&format!(" · {held} held"));
            }
            s
        }
        Screen::Running(_) => " Updating".to_string(),
        Screen::Done(_) => " Done".to_string(),
        Screen::Cleanup(_) => " Cleanup".to_string(),
        _ => " cachy-nichy".to_string(),
    };
    let right = app
        .checked_at
        .map(|at| format!("⟳ checked {} ", checked_ago(at, now)));
    let w = area.width as usize;
    let rw = right.as_deref().map_or(0, |r| r.width());
    if rw + 4 > w {
        left = format::truncate(&left, w);
    } else {
        left = format::truncate(&left, w - rw);
    }
    let lw = left.width();
    let mut spans = vec![Span::styled(left, t.style(Token::Title))];
    if let Some(r) = right.filter(|r| r.width() + lw <= w) {
        spans.push(Span::raw(" ".repeat(w - lw - r.width())));
        spans.push(Span::styled(r, t.style(Token::Dim)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// "5m ago" style text, rounded down to whole minutes; "just now" under a minute.
fn checked_ago(at: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(at).map_or(0, |d| d.as_secs());
    if secs < 60 {
        return "just now".to_string();
    }
    let d = std::time::Duration::from_secs(secs / 60 * 60);
    format!("{} ago", humantime::format_duration(d))
}

fn draw_banner(f: &mut Frame, app: &App, area: Rect) {
    let Some(item) = app
        .news
        .iter()
        .find(|i| app.last_update_run.is_none_or(|d| i.date >= d))
        .or(app.news.first())
    else {
        return;
    };
    let text = format!(
        " ⓘ Arch news ({}): {} (n to read)",
        item.date.format("%b %d"),
        format::display_safe(&item.title)
    );
    let text = format::truncate(&text, area.width as usize);
    f.render_widget(
        Paragraph::new(Span::styled(text, app.theme.style(Token::Info))),
        area,
    );
}

fn centered_msg(f: &mut Frame, app: &App, area: Rect, msg: &str, tok: Option<Token>, tick: u64) {
    if area.height == 0 {
        return;
    }
    let t = &app.theme;
    let y = area.y + area.height.saturating_sub(2) / 2;
    let line = Rect {
        y,
        height: 1,
        ..area
    };
    let style = t.style(tok.unwrap_or(Token::Text));
    let text = format::truncate(msg, area.width as usize);
    f.render_widget(Paragraph::new(Span::styled(text, style)).centered(), line);
    if tok.is_none() && y + 2 < area.y + area.height {
        let w = area.width.min(40);
        let bar = Rect::new(area.x + (area.width - w) / 2, y + 2, w, 1);
        f.render_widget(
            ProgressBar {
                ratio: None,
                label: None,
                theme: t,
                tick,
            },
            bar,
        );
    }
}

/// A bordered pane with a title.
fn pane<'a>(t: &Theme, title: &'a str, focus: bool) -> Block<'a> {
    let b = if focus {
        Token::BorderFocus
    } else {
        Token::Border
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(t.style(b))
        .title(Span::styled(title, t.style(Token::Title)))
}
