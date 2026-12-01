//! The cleanup view: packages nobody needs, the cache, unused flatpak runtimes.

use super::pane;
use crate::app::App;
use crate::cleanup::{CleanupOp, CleanupState, Row};
use crate::format::{self, display_safe};
use crate::theme::Token;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// What the status line says while an operation runs.
fn busy_text(op: &CleanupOp) -> &'static str {
    match op {
        CleanupOp::Remove(_) => "Removing…",
        CleanupOp::Keep(_) | CleanupOp::Undo(_) => "Keeping…",
        CleanupOp::Cache => "Cleaning the cache…",
        CleanupOp::Flatpak => "Removing unused flatpaks…",
    }
}

/// The dim line under the selected package row.
fn detail(c: &CleanupState, row: &Row) -> Option<String> {
    let cand = c.candidate(row)?;
    if let Some(b) = crate::cleanup::blocked_text(cand) {
        return Some(display_safe(&b).into_owned());
    }
    Some(if cand.cascade.is_empty() {
        "Nothing else goes with it.".to_string()
    } else {
        let names: Vec<String> = cand
            .cascade
            .iter()
            .map(|n| display_safe(n).into_owned())
            .collect();
        format!(
            "Removing it also removes: {} ({})",
            names.join(", "),
            format::bytes(cand.size + cand.cascade_size)
        )
    })
}

/// The text of one row (no styling).
fn row_text(c: &CleanupState, row: &Row) -> String {
    match row {
        Row::Header(h) => display_safe(h).into_owned(),
        Row::Orphan(_) | Row::Optional(_) => {
            let Some(cand) = c.candidate(row) else {
                return String::new();
            };
            let name = display_safe(&cand.name);
            let mark = if cand.protected || cand.blocked_by.is_some() {
                "🔒 ".to_string()
            } else if c.selected.contains(&cand.name) {
                "[x]".to_string()
            } else {
                "[ ]".to_string()
            };
            let mut s = format!(
                "{mark} {name}  {}  {}",
                format::bytes(cand.size),
                display_safe(&cand.desc)
            );
            if !cand.optional_for.is_empty() {
                let of: Vec<_> = cand
                    .optional_for
                    .iter()
                    .map(|n| display_safe(n).into_owned())
                    .collect();
                s.push_str(&format!(" · optional for {}", of.join(", ")));
            }
            s
        }
        Row::Cache => match c.facts.as_ref().map(|f| &f.cache) {
            Some(Ok(d)) => format!(
                "⌫ {} can be freed ({} packages)",
                format::bytes(d.bytes),
                d.candidates
            ),
            _ => String::new(),
        },
        Row::Flatpak => {
            let ids = c.flatpak_ids();
            let ids: Vec<_> = ids.iter().map(|i| display_safe(i).into_owned()).collect();
            format!("{} runtimes no app uses: {}", ids.len(), ids.join(", "))
        }
        Row::Kept(n) => format!("✓ {}  kept", display_safe(n)),
    }
}

pub(super) fn draw(f: &mut Frame, app: &App, c: &CleanupState, body: Rect) {
    if body.width == 0 || body.height == 0 {
        return;
    }
    let t = &app.theme;
    let block = pane(t, " Cleanup ", true);
    let inner = block.inner(body);
    f.render_widget(block, body);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let w = usize::from(inner.width.saturating_sub(1)).max(1);
    let mut list = inner;
    if let Some(op) = &c.op {
        // The busy line sits on the pane's last row.
        if inner.height >= 2 {
            list.height -= 1;
        }
        let line = Rect {
            y: inner.y + inner.height - 1,
            height: 1,
            ..inner
        };
        let text = format::truncate(&format!(" {}", busy_text(op)), inner.width.into());
        f.render_widget(
            Paragraph::new(Span::styled(text, t.style(Token::Info))),
            line,
        );
        if inner.height < 2 {
            return;
        }
    }
    let failed = c
        .scan_error
        .as_ref()
        .map(|e| format!("Couldn't scan for things to clean up: {}", display_safe(e)));
    if c.facts.is_none() {
        let (text, style) = match &failed {
            Some(e) => (format!(" {e}"), t.style(Token::Warn)),
            None => (
                " Looking for things to clean up…".into(),
                t.style(Token::Dim),
            ),
        };
        let text = format::truncate(&text, w);
        f.render_widget(Paragraph::new(Span::styled(text, style)), list);
        return;
    }
    let scan_errs: Vec<String> = c
        .facts
        .as_ref()
        .map(|f| {
            // A rescan that failed outright keeps the last facts, under its error.
            let mut v: Vec<String> = failed.into_iter().collect();
            if let Err(e) = &f.cache {
                v.push(format!(
                    "Couldn't check the package cache: {}",
                    display_safe(e)
                ));
            }
            if let Some(Err(e)) = &f.flatpak_unused {
                v.push(format!(
                    "Couldn't check unused flatpaks: {}",
                    display_safe(e)
                ));
            }
            v
        })
        .unwrap_or_default();
    if c.rows.is_empty() && scan_errs.is_empty() {
        let text = format::truncate(" Nothing to clean up.", w);
        f.render_widget(Paragraph::new(Span::styled(text, t.style(Token::Ok))), list);
        return;
    }
    // Display lines; remember where the selected row sits so it stays in view.
    let mut lines: Vec<Line> = Vec::new();
    let mut sel_at = (0, 1);
    for e in &scan_errs {
        let text = format::truncate(&format!(" {e}"), w);
        lines.push(Line::from(Span::styled(text, t.style(Token::Warn))));
    }
    for (i, row) in c.rows.iter().enumerate() {
        let is_sel = i == c.sel && row.selectable();
        let text = format::truncate(&format!(" {}", row_text(c, row)), w);
        let style = match row {
            Row::Header(_) => t.style(Token::Title),
            _ if is_sel => t.style(Token::Selected),
            Row::Orphan(_) | Row::Optional(_)
                if c.candidate(row)
                    .is_some_and(|x| x.protected || x.blocked_by.is_some()) =>
            {
                t.style(Token::Dim)
            }
            _ => t.style(Token::Text),
        };
        let start = lines.len();
        lines.push(Line::from(Span::styled(text, style)));
        if is_sel && let Some(d) = detail(c, row) {
            let d = format::truncate(&format!("     {d}"), w);
            lines.push(Line::from(Span::styled(d, t.style(Token::Dim))));
        }
        if i == c.sel {
            sel_at = (start, lines.len() - start);
        }
    }
    let h = usize::from(list.height);
    let end = sel_at.0 + sel_at.1;
    let top = end
        .saturating_sub(h)
        .min(sel_at.0)
        .min(lines.len().saturating_sub(h));
    let shown: Vec<Line> = lines.into_iter().skip(top).take(h).collect();
    f.render_widget(Paragraph::new(shown), list);
}
