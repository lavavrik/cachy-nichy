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
    if app.updates.is_empty() {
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
    for (pos, row) in vis.iter().enumerate() {
        // AUR and flatpak rows are drawn in Task 7.
        let Row::Repo(i) = *row else {
            continue;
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
        let selected = pos == app.sel;
        if selected {
            sel_start = lines.len();
        }
        let tok = if u.held { Token::Dim } else { Token::Text };
        let mk = |s: String, tok: Token| {
            if selected {
                let pad = w.saturating_sub(s.width());
                Line::from(Span::styled(s + &" ".repeat(pad), t.style(Token::Selected)))
            } else {
                Line::from(Span::styled(s, t.style(tok)))
            }
        };
        lines.push(mk(text, tok));
        if u.info.is_kernel {
            lines.push(mk(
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
