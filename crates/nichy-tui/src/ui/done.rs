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
    if let Some(e) = &d.error {
        for l in e.lines() {
            lines.push(Line::from(Span::styled(
                format!(" {}", format::truncate(&display_safe(l), w)),
                t.style(Token::Err),
            )));
        }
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
    // The failure block takes at most half the body; the summary keeps the rest.
    let budget = (usize::from(body.height) / 2 / failed.len().max(1)).max(2);
    for (p, head) in failed {
        lines.push(Line::from(Span::styled(
            format!(" {head}"),
            t.style(Token::Err),
        )));
        let mut room = budget - 1;
        if let Some(e) = &p.error {
            lines.push(Line::from(Span::styled(
                format!(" {}", format::truncate(&display_safe(e), w)),
                t.style(Token::Err),
            )));
            room = room.saturating_sub(1);
        }
        let tail: Vec<&String> = p
            .tail
            .iter()
            .skip(p.tail.len().saturating_sub(20))
            .collect();
        let mut room = room.max(1);
        if tail.len() > room && room >= 2 {
            let hidden = tail.len() - (room - 1);
            lines.push(Line::from(Span::styled(
                format::truncate(
                    &format!(" … {hidden} earlier lines (l shows the full log)"),
                    w,
                ),
                t.style(Token::Dim),
            )));
            room -= 1;
        }
        for l in tail.iter().skip(tail.len().saturating_sub(room)) {
            // Leading spaces matter (compiler carets): truncate, never wrap.
            lines.push(Line::from(Span::styled(
                format::truncate(&format!(" {}", display_safe(l)), w),
                t.style(Token::Dim),
            )));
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
