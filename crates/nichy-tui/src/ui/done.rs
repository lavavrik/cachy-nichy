//! The done screen: result, reboot hints and the log tail.

use crate::app::App;
use crate::format::{self, display_safe};
use crate::run_state::{DoneState, StageProg};
use crate::theme::Token;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub(super) fn draw(f: &mut Frame, app: &App, d: &DoneState, body: Rect) {
    let t = &app.theme;
    let w = body.width.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = Vec::new();
    let head = if d.ok && d.upgraded.is_empty() {
        // The fallback (plain pacman) does not report what it upgraded.
        Span::styled(" ✓ System updated", t.style(Token::Ok))
    } else if d.ok {
        Span::styled(
            format!(" ✓ System updated: {} packages", d.upgraded.len()),
            t.style(Token::Ok),
        )
    } else {
        Span::styled(" ✗ Update failed", t.style(Token::Err))
    };
    lines.push(Line::from(head));
    for n in &d.notes {
        lines.push(Line::from(Span::styled(
            format!(" {}", format::truncate(&display_safe(n), w)),
            t.style(Token::Info),
        )));
    }
    let failed: Vec<(&StageProg, &str)> = [
        (&d.aur, "✗ AUR build failed"),
        (&d.flatpak, "✗ Flatpak update failed"),
    ]
    .into_iter()
    .filter_map(|(p, head)| {
        p.as_ref()
            .filter(|p| p.ok == Some(false))
            .map(|p| (p, head))
    })
    .collect();
    let err_line = |s: &str| {
        Line::from(Span::styled(
            format!(" {}", format::truncate(&display_safe(s), w)),
            t.style(Token::Err),
        ))
    };
    let mut run_errors: Vec<&str> = d.error.as_deref().map_or(vec![], |e| e.lines().collect());
    // One shared budget: with a stage failure, everything above the summary (the head
    // line included) stays within half the body, so the summary keeps the rest.
    let rem = std::cell::Cell::new(if failed.is_empty() {
        usize::MAX
    } else {
        (usize::from(body.height) / 2).saturating_sub(1)
    });
    let n = failed.len();
    let take = |want: usize| {
        let got = want.min(rem.get());
        rem.set(rem.get() - got);
        got
    };
    // a. headers, merged into one line when they don't all fit.
    let headers: Vec<String> = if n == 0 || rem.get() == 0 {
        vec![]
    } else if rem.get() >= n {
        take(n);
        failed.iter().map(|(_, h)| h.to_string()).collect()
    } else {
        take(1);
        vec![
            failed
                .iter()
                .map(|(_, h)| *h)
                .collect::<Vec<_>>()
                .join(" · "),
        ]
    };
    // b. stage errors, then the run's own error lines.
    let stage_errors: Vec<Option<&String>> = failed
        .iter()
        .map(|(p, _)| p.error.as_ref().filter(|_| take(1) == 1))
        .collect();
    let keep = take(run_errors.len());
    run_errors.truncate(keep);
    // c. tails share what is left, evenly; the remainder goes to the first.
    let left = if failed.is_empty() { 0 } else { rem.get() };
    for l in &run_errors {
        lines.push(err_line(l));
    }
    let merged = headers.len() == 1 && n > 1;
    if merged {
        lines.push(err_line(&headers[0]));
    }
    for (i, (p, _)) in failed.iter().enumerate() {
        if !merged && let Some(h) = headers.get(i) {
            lines.push(err_line(h));
        }
        if let Some(e) = stage_errors[i] {
            lines.push(err_line(e));
        }
        let share = left / n.max(1) + usize::from(i < left % n.max(1));
        let tail: Vec<&String> = p
            .tail
            .iter()
            .skip(p.tail.len().saturating_sub(20))
            .collect();
        let dim = |s: String| Line::from(Span::styled(s, t.style(Token::Dim)));
        let shown = if tail.len() <= share {
            tail.len()
        } else if share >= 2 {
            share - 1
        } else {
            0
        };
        if tail.len() > share && share >= 1 {
            let hidden = tail.len() - shown;
            lines.push(dim(format::truncate(
                &format!(" … {hidden} earlier lines (l shows the full log)"),
                w,
            )));
        }
        for l in tail.iter().skip(tail.len() - shown) {
            // Leading spaces matter (compiler carets): truncate, never wrap.
            lines.push(dim(format::truncate(&format!(" {}", display_safe(l)), w)));
        }
    }
    let summary = d.post.facts.is_some() || !d.post.items.is_empty();
    if summary && !app.log_expanded {
        // The summary replaces the kernel hints and the log tail; `l` brings the log back.
        let head_h = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .min(body.height);
        f.render_widget(Paragraph::new(lines), body);
        let rest = Rect {
            y: body.y + head_h,
            height: body.height - head_h,
            ..body
        };
        super::summary::draw(f, app, &d.post, rest);
        return;
    }
    if d.kernel_updated && !app.log_expanded {
        lines.push(Line::raw(""));
        for s in [
            "A new kernel was installed. Reboot when convenient to start using it.",
            "Network and Bluetooth will pick up their updates after the reboot.",
        ] {
            lines.push(Line::from(Span::styled(
                format!(" {}", format::truncate(s, w)),
                t.style(Token::Warn),
            )));
        }
    }
    lines.push(Line::raw(""));
    let room = (body.height as usize).saturating_sub(lines.len());
    let skip = d.log_tail.len().saturating_sub(room);
    for l in d.log_tail.iter().skip(skip) {
        lines.push(Line::from(Span::styled(
            format!(" {}", format::truncate(&display_safe(l), w)),
            t.style(Token::Dim),
        )));
    }
    f.render_widget(Paragraph::new(lines), body);
}
