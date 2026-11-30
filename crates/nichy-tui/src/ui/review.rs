//! The AUR review screen: every package paru will build, and its build files.

use super::pane;
use super::summary::wrap;
use crate::app::App;
use crate::format::display_safe;
use crate::review::{ReviewEntry, ReviewState};
use crate::theme::Token;
use nichy_core::aur::ReviewKind;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthChar;

/// Below this width the list sits above the file instead of beside it.
const SIDE_BY_SIDE: u16 = 60;

pub(super) fn draw(f: &mut Frame, app: &App, r: &ReviewState, body: Rect) {
    if body.width == 0 || body.height == 0 {
        return;
    }
    let (list, file) = if body.width >= SIDE_BY_SIDE {
        let lw = (body.width / 2).clamp(30, 70).min(body.width);
        (
            Rect { width: lw, ..body },
            Rect {
                x: body.x + lw,
                width: body.width - lw,
                ..body
            },
        )
    } else {
        let lh = (body.height / 3).clamp(3, 8).min(body.height);
        (
            Rect { height: lh, ..body },
            Rect {
                y: body.y + lh,
                height: body.height - lh,
                ..body
            },
        )
    };
    let t = &app.theme;
    let block = pane(t, " Review AUR build files ", true);
    let inner = block.inner(list);
    f.render_widget(block, list);
    draw_list(f, app, r, inner);
    let title = r.selected().map_or(" Build files ".to_string(), |e| {
        format!(" {} ", display_safe(&e.info.name))
    });
    let block = pane(t, &title, false);
    let inner = block.inner(file);
    f.render_widget(block, file);
    draw_file(f, app, r, inner);
}

/// The list mark, the text after the name, and the style for one entry. `held`: the
/// user holds this package back (it can only be here as a new dependency then).
fn entry_line(r: &ReviewState, e: &ReviewEntry, held: bool) -> (Vec<String>, Token) {
    let mark = match e.decision {
        Some(true) => "[✓]",
        Some(false) => "[✗]",
        None => "[ ]",
    };
    let mut s = format!("{mark} {}", display_safe(&e.info.name));
    if e.is_dep && held {
        s.push_str(" (held)");
    }
    if e.is_dep && !e.needed_by.is_empty() {
        s.push_str(&format!(
            " (new dependency of {})",
            display_safe(&e.needed_by.join(", "))
        ));
    }
    let mut tok = Token::Text;
    if e.decision == Some(false) {
        tok = Token::Dim;
        if let Some(why) = &e.reason {
            s.push_str(&format!(" ({})", display_safe(why)));
        }
    }
    // Approved, but every package that needs it was dropped, so it won't be built.
    let unneeded = e.is_dep
        && e.decision == Some(true)
        && !e.needed_by.is_empty()
        && e.needed_by.iter().all(|n| {
            r.items
                .iter()
                .any(|d| d.info.name == *n && d.decision == Some(false))
        });
    if unneeded {
        s.push_str(" (approved, but nothing that needs it is being built)");
        tok = Token::Dim;
    }
    (vec![s], tok)
}

fn draw_list(f: &mut Frame, app: &App, r: &ReviewState, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let t = &app.theme;
    let w = area.width as usize;
    if !r.ready {
        let (msg, tok) = match &r.error {
            Some(e) => (
                format!("Couldn't resolve AUR packages: {}", display_safe(e)),
                Token::Err,
            ),
            None => ("Working out what paru will build…".to_string(), Token::Dim),
        };
        let lines: Vec<Line> = wrap(&msg, w)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, t.style(tok))))
            .collect();
        f.render_widget(Paragraph::new(lines), area);
        return;
    }
    let mut lines: Vec<Line> = Vec::new();
    let (mut start, mut end) = (0, 0);
    for (i, e) in r.items.iter().enumerate() {
        let (segs, tok) = entry_line(r, e, app.holds.held.contains(&e.info.name));
        let selected = i == r.sel;
        if selected {
            start = lines.len();
        }
        for l in segs.iter().flat_map(|s| wrap(s, w)) {
            lines.push(if selected {
                let pad = w.saturating_sub(unicode_width::UnicodeWidthStr::width(l.as_str()));
                Line::from(Span::styled(l + &" ".repeat(pad), t.style(Token::Selected)))
            } else {
                Line::from(Span::styled(l, t.style(tok)))
            });
        }
        if selected {
            end = lines.len();
        }
    }
    let off = end.saturating_sub(area.height as usize).min(start);
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(off)
        .take(area.height as usize)
        .collect();
    f.render_widget(Paragraph::new(shown), area);
}

/// Splits `s` into rows of at most `w` columns, breaking mid-word: file text is shown
/// whole, never cut off at the edge.
fn hard_wrap(s: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let mut rows = vec![String::new()];
    let mut cur_w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if cur_w + cw > w && cur_w > 0 {
            rows.push(String::new());
            cur_w = 0;
        }
        rows.last_mut().expect("never empty").push(c);
        cur_w += cw;
    }
    rows
}

/// File text safe to draw: tabs become spaces, control characters are removed.
fn safe_line(l: &str) -> String {
    display_safe(&l.replace('\t', "    ")).into_owned()
}

fn draw_file(f: &mut Frame, app: &App, r: &ReviewState, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    r.max_scroll.set(0);
    let t = &app.theme;
    let w = area.width as usize;
    let mut note = |msg: String, tok: Token| {
        let lines: Vec<Line> = wrap(&msg, w)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, t.style(tok))))
            .collect();
        f.render_widget(Paragraph::new(lines), area);
    };
    let Some(e) = r.selected() else {
        return;
    };
    let item = match &e.item {
        None => return note("Fetching build files…".into(), Token::Dim),
        Some(Err(m)) => {
            return note(
                format!("Couldn't fetch build files: {}", display_safe(m)),
                Token::Err,
            );
        }
        Some(Ok(it)) => it,
    };
    let mut y = area.y;
    let mut left = area.height;
    // The warning above the file, wrapped in full.
    if let Some(wn) = &item.warning {
        let rows: Vec<Line> = wrap(&format!("⚠ {}", display_safe(wn)), w)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, t.style(Token::Warn))))
            .collect();
        let h = u16::try_from(rows.len())
            .unwrap_or(u16::MAX)
            .min(left.saturating_sub(2));
        f.render_widget(Paragraph::new(rows), Rect::new(area.x, y, area.width, h));
        y += h;
        left -= h;
    }
    if left == 0 {
        return;
    }
    // The tab strip: scrolled so the current file shows.
    let names: Vec<String> = item
        .files
        .iter()
        .map(|(n, _)| format!(" {} ", display_safe(n)))
        .collect();
    let idx = r.file_idx.min(names.len().saturating_sub(1));
    let mut first = 0;
    while first < idx
        && names[first..=idx]
            .iter()
            .map(|n| unicode_width::UnicodeWidthStr::width(n.as_str()) + 1)
            .sum::<usize>()
            > w
    {
        first += 1;
    }
    let spans: Vec<Span> = names
        .iter()
        .enumerate()
        .skip(first)
        .flat_map(|(i, n)| {
            let style = if i == idx {
                t.style(Token::Selected)
            } else {
                t.style(Token::Dim)
            };
            [Span::styled(n.clone(), style), Span::raw(" ")]
        })
        .collect();
    f.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect::new(area.x, y, area.width, 1),
    );
    y += 1;
    left -= 1;
    if left == 0 {
        return;
    }
    let Some((_, text)) = item.files.get(idx) else {
        return;
    };
    let diff = item.kind == ReviewKind::Diff;
    let mut rows: Vec<Line> = Vec::new();
    for l in text.lines() {
        let tok = match l.chars().next() {
            Some('+') if diff => Token::Ok,
            Some('-') if diff => Token::Err,
            _ => Token::Text,
        };
        for piece in hard_wrap(&safe_line(l), w) {
            rows.push(Line::from(Span::styled(piece, t.style(tok))));
        }
    }
    let max = rows.len().saturating_sub(left as usize);
    r.max_scroll.set(u16::try_from(max).unwrap_or(u16::MAX));
    let off = usize::from(r.scroll).min(max);
    let shown: Vec<Line> = rows.into_iter().skip(off).take(left as usize).collect();
    f.render_widget(
        Paragraph::new(shown),
        Rect::new(area.x, y, area.width, left),
    );
}
