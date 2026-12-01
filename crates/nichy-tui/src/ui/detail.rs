//! The detail pane for the selected update.

use crate::app::{App, Row};
use crate::format::{self, display_safe};
use crate::theme::Token;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

pub(super) fn draw(f: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let i = match app.selected_row() {
        Some(Row::Repo(i)) => i,
        Some(Row::Aur(i)) => return draw_aur(f, app, i, area),
        Some(Row::Flatpak(i)) => return draw_flatpak(f, app, i, area),
        _ => return,
    };
    let u = &app.updates[i];
    let info = &u.info;
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(display_safe(&u.name).into_owned(), t.style(Token::Title)),
            Span::raw(format!(
                "  {} → {}   ({})",
                display_safe(&u.old),
                display_safe(&u.new),
                format::bytes(u.download_size)
            )),
        ]),
        Line::from(display_safe(&info.desc).into_owned()),
        Line::raw(""),
    ];
    let why = if info.explicit {
        "you installed it".to_string()
    } else if info.required_by.is_empty() {
        "dependency".to_string()
    } else {
        let first: Vec<&str> = info
            .required_by
            .iter()
            .take(3)
            .map(String::as_str)
            .collect();
        let mut s = format!("dependency of {}", first.join(", "));
        if info.required_by.len() > 3 {
            s.push_str(&format!(", (+{})", info.required_by.len() - 3));
        }
        s
    };
    lines.push(Line::from(format!("Why installed: {}", display_safe(&why))));
    if !info.optional_for.is_empty() {
        lines.push(Line::from(format!(
            "Optional for: {}",
            display_safe(&info.optional_for.join(", "))
        )));
    }
    lines.push(Line::from(format!(
        "Upstream: {}",
        display_safe(info.url.as_deref().unwrap_or(format::NONE))
    )));
    let news = app
        .news
        .iter()
        .find(|n| mentions(&n.title, &u.name) || mentions(&n.body_text, &u.name));
    lines.push(Line::from(format!(
        "Arch news mentioning it: {}",
        news.map_or(format::NONE.to_string(), |n| display_safe(&n.title)
            .into_owned())
    )));
    if u.held {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "⏸ Held back. Release with h.",
            t.style(Token::Warn),
        )));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

fn draw_aur(f: &mut Frame, app: &App, i: usize, area: Rect) {
    let t = &app.theme;
    let Some((u, _)) = app.aur_rows().get(i) else {
        return;
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(display_safe(&u.name).into_owned(), t.style(Token::Title)),
        Span::raw(format!(
            "  {} → {}",
            display_safe(&u.old),
            display_safe(&u.new)
        )),
    ])];
    if let Some(info) = app.aur_info.get(&u.name) {
        lines.push(Line::from(
            display_safe(info.desc.as_deref().unwrap_or(format::NONE)).into_owned(),
        ));
        lines.push(Line::raw(""));
        let who = match &info.maintainer {
            Some(m) => format!("maintainer {}", display_safe(m)),
            None => "orphaned".to_string(),
        };
        lines.push(Line::from(format!("From the AUR · {who}")));
        if let Some(d) = chrono::DateTime::from_timestamp(info.last_modified, 0) {
            lines.push(Line::from(format!("Last updated {}", d.format("%Y-%m-%d"))));
        }
        lines.push(Line::from(format!(
            "Upstream: {}",
            display_safe(info.url.as_deref().unwrap_or(format::NONE))
        )));
    } else {
        lines.push(Line::raw(""));
        lines.push(Line::from("From the AUR"));
    }
    if app.holds.held.contains(&u.name) {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "⏸ Held back. Release with h.",
            t.style(Token::Warn),
        )));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

fn draw_flatpak(f: &mut Frame, app: &App, i: usize, area: Rect) {
    let t = &app.theme;
    let Some((u, _)) = app.flatpak_rows().get(i) else {
        return;
    };
    let lines = vec![
        Line::from(vec![
            Span::styled(display_safe(&u.app).into_owned(), t.style(Token::Title)),
            Span::raw(format!(
                "  {} → {}",
                display_safe(&u.old),
                display_safe(&u.new)
            )),
        ]),
        Line::raw(""),
        Line::from(format!(
            "Branch {} · from {} · {} install",
            display_safe(&u.branch),
            display_safe(&u.origin),
            display_safe(&u.installation)
        )),
    ];
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

/// True when `name` appears in `text` as a whole word (package names contain `-_+.`).
fn mentions(text: &str, name: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '+' | '.');
    text.split(|c: char| !is_word(c))
        .any(|w| w.trim_matches('.') == name)
}
