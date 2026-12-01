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
            Popup::News { .. } => vec![
                ("←→", "prev/next"),
                ("j/k", "scroll"),
                ("o", "open"),
                ("esc", "close"),
            ],
            Popup::CantStop | Popup::Help => vec![("any key", "close")],
            Popup::ServicesPick { .. } => {
                vec![
                    ("space", "toggle"),
                    ("a", "all"),
                    ("enter", "restart"),
                    ("esc", "close"),
                ]
            }
            Popup::PacnewList { diff: Some(_), .. } => {
                vec![("↑↓", "scroll"), ("esc", "back to list")]
            }
            // A "Changed this session" row: only undo applies.
            Popup::PacnewList { sel, .. } if *sel >= app.pacnew_paths().len() => {
                vec![("u", "undo"), ("esc", "close")]
            }
            Popup::PacnewList { sel, .. } => {
                let mut v = vec![
                    ("j/k", "move"),
                    ("d", "diff"),
                    ("r", "replace"),
                    ("x", "delete"),
                    ("m", "merge"),
                ];
                // A pending row: undo if the file was changed (e.g. backed up for a merge).
                let can_undo = app.pacnew_paths().get(*sel).is_some_and(|p| {
                    app.changed_this_session(p.strip_suffix(".pacnew").unwrap_or(p))
                });
                if can_undo {
                    v.push(("u", "undo"));
                }
                v.push(("esc", "close"));
                v
            }
            Popup::ConfirmPacnew {
                sensitive: true, ..
            } => vec![("y", "yes"), ("esc", "no")],
            Popup::ConfirmPacnew { .. } | Popup::ConfirmCache | Popup::ConfirmModulesHook => {
                vec![("enter", "yes"), ("esc", "no")]
            }
            Popup::ConfirmReboot
            | Popup::ConfirmStop { .. }
            | Popup::ConfirmRemove { .. }
            | Popup::ConfirmFlatpakUnused { .. } => vec![("y", "yes"), ("esc", "no")],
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
            ("c", "cleanup"),
            ("/", "filter"),
            ("n", "news"),
            ("o", "open"),
            ("r", "refresh"),
            ("?", "help"),
            ("q", "quit"),
        ],
        Screen::Running(rs) if rs.stage >= Stage::Install || rs.foreign_stage.is_some() => {
            vec![("l", "log"), ("q", "can't stop now")]
        }
        Screen::Running(_) => vec![("l", "log"), ("q", "cancel")],
        Screen::Done(d) if !d.post.items.is_empty() => {
            vec![
                ("↑↓", "choose"),
                ("enter", "act"),
                ("l", "log"),
                ("q", "quit"),
            ]
        }
        Screen::Done(_) => vec![("l", "log"), ("q", "quit")],
        Screen::Cleanup(c) => cleanup_hints(c),
        Screen::Review(_) => vec![
            ("a", "approve"),
            ("x", "drop"),
            ("A", "approve all"),
            ("tab", "next file"),
            ("enter", "build"),
            ("esc", "back"),
        ],
    }
}

/// Only the keys that apply to the highlighted row.
fn cleanup_hints(c: &crate::cleanup::CleanupState) -> Vec<(&'static str, &'static str)> {
    use crate::cleanup::Row;
    let mut v = Vec::new();
    match c.selected_row() {
        Some(r @ (Row::Orphan(_) | Row::Optional(_))) => {
            if let Some(x) = c.candidate(r).filter(|x| !x.protected) {
                // Keeping a blocked one is fine; removing it isn't.
                if x.blocked_by.is_none() {
                    v.push(("space", "select"));
                }
                v.push(("k", "keep"));
            }
            if !c.selected.is_empty() {
                v.push(("enter", "remove"));
            }
        }
        Some(Row::Cache | Row::Flatpak) => {
            if c.selected.is_empty() {
                v.push(("enter", "remove"));
            } else {
                v.push(("enter", "remove selected"));
            }
        }
        Some(Row::Kept(_)) => v.push(("u", "undo")),
        _ => {}
    }
    if c.scan_error.is_some() {
        v.push(("r", "retry"));
    }
    v.push(("esc", "back"));
    v
}

pub(super) fn draw(f: &mut Frame, app: &App, area: Rect, now: Instant) {
    let t = &app.theme;
    if let Some(msg) = app.live_toast(now) {
        let text = format::truncate(
            &format!(" {}", format::display_safe(msg)),
            area.width as usize,
        );
        f.render_widget(
            Paragraph::new(Span::styled(text, t.style(Token::Warn))),
            area,
        );
        return;
    }
    let mut spans = vec![Span::raw(" ")];
    for (k, l) in hints(app) {
        spans.push(Span::styled(k, t.style(Token::Key)));
        spans.push(Span::styled(format!(" {l}  "), t.style(Token::KeyLabel)));
    }
    if let Screen::Cleanup(c) = &app.screen
        && !c.selected.is_empty()
        && app.popup.is_none()
    {
        spans.push(Span::styled(
            format!("({} selected)", c.selected.len()),
            t.style(Token::KeyLabel),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}
