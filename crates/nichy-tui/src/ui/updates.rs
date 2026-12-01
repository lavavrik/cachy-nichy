//! The updates list and the detail pane beside or below it.

use super::{WIDE_WIDTH, detail, pane};
use crate::app::{App, Row};
use crate::format;
use crate::theme::Token;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

pub(super) fn draw(f: &mut Frame, app: &App, body: Rect) {
    let t = &app.theme;
    let foreign_empty = |r: Option<&Result<usize, ()>>| r.is_none_or(|r| matches!(r, Ok(0)));
    let aur_n = app
        .aur
        .as_ref()
        .map(|r| r.as_ref().map(Vec::len).map_err(|_| ()));
    let flat_n = app
        .flatpak
        .as_ref()
        .map(|r| r.as_ref().map(Vec::len).map_err(|_| ()));
    if app.updates.is_empty() && foreign_empty(aur_n.as_ref()) && foreign_empty(flat_n.as_ref()) {
        super::centered_msg(
            f,
            app,
            body,
            "Your system is up to date.",
            Some(Token::Ok),
            0,
        );
        return;
    }
    let (list, det) = if body.width >= WIDE_WIDTH {
        let lw = app.split.list_width(body.width).min(body.width);
        (
            Rect { width: lw, ..body },
            Some(Rect {
                x: body.x + lw,
                width: body.width - lw,
                ..body
            }),
        )
    } else if let Some(dh) = app.split.detail_height(body.height) {
        let lh = body.height - dh;
        (
            Rect { height: lh, ..body },
            Some(Rect {
                y: body.y + lh,
                height: dh,
                ..body
            }),
        )
    } else {
        (body, None)
    };
    let title = match (&app.filter, app.filtering) {
        (Some(s), true) => format!(" / {s}▏"),
        (Some(s), false) => format!(" filter: {s} "),
        (None, _) => " Updates ".to_string(),
    };
    let block = pane(t, &title, true);
    let inner = block.inner(list);
    f.render_widget(block, list);
    draw_rows(f, app, inner);
    if let Some(d) = det {
        let block = pane(t, " Details ", false);
        let inner = block.inner(d);
        f.render_widget(block, d);
        detail::draw(f, app, inner);
    }
}

fn draw_rows(f: &mut Frame, app: &App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let t = &app.theme;
    let w = area.width as usize;
    let vis = app.visible();
    let mut lines: Vec<Line> = Vec::with_capacity(vis.len() + 4);
    let (mut sel_start, mut sel_end) = (0usize, 0usize);
    let sel_line = |selected: bool, s: String, tok: Token| {
        if selected {
            let pad = w.saturating_sub(s.width());
            Line::from(Span::styled(s + &" ".repeat(pad), t.style(Token::Selected)))
        } else {
            Line::from(Span::styled(s, t.style(tok)))
        }
    };
    for (pos, row) in vis.iter().enumerate() {
        let selected = pos == app.sel;
        let i = match *row {
            Row::Repo(i) => i,
            Row::AurHeader | Row::FlatpakHeader => {
                let (name, n, err, what) = if *row == Row::AurHeader {
                    (
                        "AUR",
                        app.aur_rows().len(),
                        app.aur.as_ref().and_then(|r| r.as_ref().err()),
                        "AUR",
                    )
                } else {
                    (
                        "Flatpak",
                        app.flatpak_rows().len(),
                        app.flatpak.as_ref().and_then(|r| r.as_ref().err()),
                        "flatpak",
                    )
                };
                if pos > 0 {
                    lines.push(Line::raw(""));
                }
                lines.push(Line::from(Span::styled(
                    format::truncate(&format!("── {name} ({n}) ──"), w),
                    t.style(Token::Title),
                )));
                if let Some(e) = err {
                    lines.push(Line::from(Span::styled(
                        format::truncate(
                            &format!(
                                " Couldn't check {what} updates: {}",
                                format::display_safe(e)
                            ),
                            w,
                        ),
                        t.style(Token::Err),
                    )));
                }
                continue;
            }
            Row::Aur(i) => {
                let (u, picked) = &app.aur_rows()[i];
                let held = app.holds.held.contains(&u.name);
                let mark = if held {
                    "⏸".to_string()
                } else if *picked {
                    "[x]".to_string()
                } else {
                    "[ ]".to_string()
                };
                let text = foreign_row(&mark, &u.name, "", &u.old, &u.new, w);
                if selected {
                    sel_start = lines.len();
                }
                lines.push(sel_line(
                    selected,
                    text,
                    if held { Token::Dim } else { Token::Text },
                ));
                if selected {
                    sel_end = lines.len();
                }
                continue;
            }
            Row::Flatpak(i) => {
                let (u, picked) = &app.flatpak_rows()[i];
                let mark = if *picked { "[x]" } else { "[ ]" };
                let text =
                    foreign_row(mark, &u.app, &format!(" ({})", u.branch), &u.old, &u.new, w);
                if selected {
                    sel_start = lines.len();
                }
                lines.push(sel_line(selected, text, Token::Text));
                if selected {
                    sel_end = lines.len();
                }
                continue;
            }
        };
        let u = &app.updates[i];
        let marker = if u.held {
            "⏸"
        } else if u.info.explicit {
            "★"
        } else {
            "↳"
        };
        let vers = format!(
            "{} → {}",
            format::display_safe(&u.old),
            format::display_safe(&u.new)
        );
        let name_w = w.saturating_sub(2 + 2 + vers.width()).max(1);
        let name = format::truncate(&format::display_safe(&u.name), name_w);
        let text = format::truncate(&format!("{marker} {name}  {vers}"), w);
        if selected {
            sel_start = lines.len();
        }
        let tok = if u.held { Token::Dim } else { Token::Text };
        lines.push(sel_line(selected, text, tok));
        if u.info.is_kernel {
            lines.push(sel_line(
                selected,
                format::truncate("  ⚠ kernel: reboot after", w),
                Token::Warn,
            ));
        }
        if selected {
            sel_end = lines.len();
        }
    }
    if vis.is_empty() {
        lines.push(Line::from(Span::styled(
            " No matches.",
            t.style(Token::Dim),
        )));
    }
    let off = sel_end.saturating_sub(area.height as usize).min(sel_start);
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(off)
        .take(area.height as usize)
        .collect();
    f.render_widget(Paragraph::new(shown), area);
}

/// `[x] name (branch)  old → new`, with the name shortened to fit `w` columns.
fn foreign_row(mark: &str, name: &str, suffix: &str, old: &str, new: &str, w: usize) -> String {
    let vers = format!(
        "{} → {}",
        format::display_safe(old),
        format::display_safe(new)
    );
    let fixed = mark.width() + 1 + 2 + vers.width() + suffix.width();
    let name = format::truncate(&format::display_safe(name), w.saturating_sub(fixed).max(1));
    format::truncate(&format!("{mark} {name}{suffix}  {vers}"), w)
}
