//! The done screen: result, reboot hints and the log tail.

use crate::app::App;
use crate::format::{self, display_safe};
use crate::run_state::DoneState;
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
    for (p, head) in [
        (&d.aur, "✗ AUR build failed"),
        (&d.flatpak, "✗ Flatpak update failed"),
    ] {
        let Some(p) = p.as_ref().filter(|p| p.ok == Some(false)) else {
            continue;
        };
        lines.push(Line::from(Span::styled(
            format!(" {head}"),
            t.style(Token::Err),
        )));
        if let Some(e) = &p.error {
            lines.push(Line::from(Span::styled(
                format!(" {}", display_safe(e)),
                t.style(Token::Err),
            )));
        }
        let skip = p.tail.len().saturating_sub(20);
        for l in p.tail.iter().skip(skip) {
            for row in super::summary::wrap(&format!(" {}", display_safe(l)), w) {
                lines.push(Line::from(Span::styled(row, t.style(Token::Dim))));
            }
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
