//! The post-update summary: what is left to do after the update, one row per item.

use crate::app::App;
use crate::format::{self, display_safe};
use crate::summary::{ItemKind, ItemState, PostState};
use crate::theme::Token;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

const NETWORK_NOTE: &str = "Restarting these mid-session can leave you without wifi or Bluetooth, so they pick up the update when you reboot.";

/// "a, b, c, (+N)": the first three names, then how many more.
fn first_three(names: &[String]) -> String {
    let mut s = names
        .iter()
        .take(3)
        .map(|n| display_safe(n).into_owned())
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > 3 {
        s.push_str(&format!(", (+{})", names.len() - 3));
    }
    s
}

fn item_text(post: &PostState, kind: ItemKind) -> String {
    let facts = post.facts.as_ref();
    match kind {
        ItemKind::Reboot => "⟳ Reboot to start the new kernel".into(),
        ItemKind::Services => {
            let all = post.services.as_deref().unwrap_or_default();
            format!("⚙ {} services use old files: {}", all.len(), first_three(all))
        }
        ItemKind::Pacnew => match facts.map(|f| &f.pacnew) {
            Some(Ok(p)) => format!("≡ {} .pacnew files to review", p.len()),
            Some(Err(e)) => format!("≡ .pacnew check failed: {}", display_safe(e)),
            None => String::new(),
        },
        ItemKind::Cache => match facts.map(|f| &f.cache) {
            Some(Ok(c)) => format!(
                "⌫ Package cache: {} can be freed ({} packages)",
                format::bytes(c.bytes),
                c.candidates
            ),
            Some(Err(e)) => format!("⌫ Package cache check failed: {}", display_safe(e)),
            None => String::new(),
        },
        ItemKind::Orphans => {
            let o = facts.map(|f| f.new_orphans.as_slice()).unwrap_or_default();
            format!("ⓘ No longer needed by anything: {}", o.iter().map(|n| display_safe(n)).collect::<Vec<_>>().join(", "))
        }
        ItemKind::ModulesHook => {
            "⚑ Install kernel-modules-hook so the next kernel update doesn't break drivers until you reboot".into()
        }
    }
}

pub(super) fn draw(f: &mut Frame, app: &App, post: &PostState, area: Rect) {
    let t = &app.theme;
    let block = super::pane(t, " After the update ", true);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let w = usize::from(inner.width);
    let mut lines: Vec<Line> = Vec::new();
    let mut sel_line = 0;
    if post.items.is_empty() {
        lines.push(Line::from(Span::styled(
            " Nothing else to do.",
            t.style(Token::Text),
        )));
    }
    for (i, (kind, state)) in post.items.iter().enumerate() {
        let mut text = item_text(post, *kind);
        match state {
            ItemState::Pending => {}
            ItemState::Busy => text.push_str(" · working…"),
            ItemState::Done(_) => text.push_str(" · done"),
            ItemState::Failed(e) => text.push_str(&format!(" · {}", display_safe(e))),
        }
        let selected = i == post.sel;
        if selected {
            sel_line = lines.len();
        }
        let (mark, st) = if selected {
            ("▸", t.style(Token::Selected))
        } else {
            (" ", t.style(Token::Text))
        };
        lines.push(Line::from(Span::styled(
            format::truncate(&format!("{mark}{text}"), w),
            st,
        )));
        if *kind == ItemKind::Services {
            let after = post.after_reboot();
            if !after.is_empty() {
                lines.push(Line::from(Span::styled(
                    format::truncate(
                        &format!(
                            "  {} apply after reboot",
                            after
                                .iter()
                                .map(|u| display_safe(u))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        w,
                    ),
                    t.style(Token::Warn),
                )));
                lines.push(Line::from(Span::styled(
                    format::truncate(&format!("  {NETWORK_NOTE}"), w),
                    t.style(Token::Dim),
                )));
            }
            for (unit, ok, state) in &post.service_results {
                let (g, tok) = if *ok {
                    ("✓", Token::Ok)
                } else {
                    ("✗", Token::Err)
                };
                lines.push(Line::from(Span::styled(
                    format::truncate(
                        &format!("  {g} {} {}", display_safe(unit), display_safe(state)),
                        w,
                    ),
                    t.style(tok),
                )));
            }
        }
    }
    let scroll = (sel_line + 1).saturating_sub(usize::from(inner.height));
    let scroll = u16::try_from(scroll).unwrap_or(u16::MAX);
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}
