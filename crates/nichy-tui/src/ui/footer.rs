//! The footer: key hints for the current screen or popup.

use crate::app::{App, Popup, Screen};
use crate::format;
use crate::theme::Token;
use nichy_proto::Stage;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::time::Instant;

fn hints(app: &App) -> Vec<(&'static str, &'static str)> {
    if let Some(p) = &app.popup {
        return match p {
            Popup::ConfirmUpdate | Popup::HoldWarning { .. } | Popup::Fallback { .. } => {
                vec![("enter", "yes"), ("esc", "no")]
            }
            Popup::Plan { .. } => vec![("enter", "proceed"), ("esc", "abort"), ("j/k", "scroll")],
            Popup::Question { q, .. } => match q {
                nichy_proto::Question::SelectProvider { .. } => {
                    vec![("↑↓", "choose"), ("1-9", "pick"), ("enter", "confirm")]
                }
                _ => vec![("y/n", "choose"), ("↑↓", "move"), ("enter", "confirm")],
            },
            Popup::News { .. } => vec![("←→", "prev/next"), ("j/k", "scroll"), ("o", "open"), ("esc", "close")],
            Popup::CantStop | Popup::Help => vec![("any key", "close")],
            // plan 2 Task 7 renders the post-update popups with their own hints.
            Popup::ServicesPick { .. }
            | Popup::PacnewList { .. }
            | Popup::ConfirmPacnew { .. }
            | Popup::ConfirmCache
            | Popup::ConfirmReboot
            | Popup::ConfirmModulesHook => vec![("esc", "close")],
        };
    }
    match &app.screen {
        Screen::Checking => vec![("q", "quit")],
        Screen::CheckFailed(_) => vec![("r", "retry"), ("q", "quit")],
        Screen::Updates if app.filtering => {
            vec![("type", "filter"), ("enter", "apply"), ("esc", "clear")]
        }
        Screen::Updates => vec![
            ("u", "update"),
            ("h", "hold"),
            ("/", "filter"),
            ("n", "news"),
            ("o", "open"),
            ("r", "refresh"),
            ("?", "help"),
            ("q", "quit"),
        ],
        Screen::Running(rs) if rs.stage >= Stage::Install => vec![("l", "log"), ("q", "can't stop now")],
        Screen::Running(_) => vec![("l", "log"), ("q", "cancel")],
        Screen::Done(_) => vec![("l", "log"), ("q", "quit")],
    }
}

pub(super) fn draw(f: &mut Frame, app: &App, area: Rect, now: Instant) {
    let t = &app.theme;
    if let Some(msg) = app.live_toast(now) {
        let text = format::truncate(&format!(" {}", format::display_safe(msg)), area.width as usize);
        f.render_widget(Paragraph::new(Span::styled(text, t.style(Token::Warn))), area);
        return;
    }
    let mut spans = vec![Span::raw(" ")];
    for (k, l) in hints(app) {
        spans.push(Span::styled(k, t.style(Token::Key)));
        spans.push(Span::styled(format!(" {l}  "), t.style(Token::KeyLabel)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}
