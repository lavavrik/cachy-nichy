//! The post-update summary: what is left to do after the update, one row per item.

use crate::app::App;
use crate::format::{self, display_safe};
use crate::summary::{ItemKind, ItemState, PostState};
use crate::theme::Token;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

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
        ItemKind::RunParu => format!(
            "▶ Run paru in the terminal to finish {}",
            display_safe(&post.run_paru.as_deref().unwrap_or_default().join(" "))
        ),
        ItemKind::Reboot => "⟳ Reboot to start the new kernel".into(),
        ItemKind::Services => {
            let all = post.services.as_deref().unwrap_or_default();
            if all.is_empty() {
                // Only the restart results are left to show.
                "⚙ No services use old files now".into()
            } else {
                format!("⚙ {} services use old files: {}", all.len(), first_three(all))
            }
        }
        ItemKind::Pacnew => match facts.map(|f| &f.pacnew) {
            Some(Ok(p)) if p.is_empty() && !post.changed_this_session.is_empty() => format!(
                "≡ {} .pacnew files changed this session (undo available)",
                post.changed_this_session.len()
            ),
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

/// Greedy word wrap to `w` columns; words wider than a row are split. Continuation rows are
/// indented two columns past the text's own indent.
pub(super) fn wrap(text: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let indent = text
        .chars()
        .take_while(|c| c.is_whitespace() || "▸".contains(*c))
        .count();
    let cont = " ".repeat((indent + 2).min(w.saturating_sub(1)));
    let mut rows: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ') {
        // Empty words come from leading indent; keep them as spaces.
        let sep = usize::from(!cur.is_empty());
        if !cur.is_empty() && cur.width() + sep + word.width() > w {
            rows.push(std::mem::replace(&mut cur, cont.clone()));
        }
        if !cur.is_empty() && cur != cont {
            cur.push(' ');
        }
        let mut word = word;
        while cur.width() + word.width() > w && !word.is_empty() {
            let room = w.saturating_sub(cur.width()).max(1);
            let mut n = 0;
            let mut cw = 0;
            for c in word.chars() {
                let cc = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                if cw + cc > room && n > 0 {
                    break;
                }
                cw += cc;
                n += c.len_utf8();
            }
            cur.push_str(&word[..n]);
            rows.push(std::mem::replace(&mut cur, cont.clone()));
            word = &word[n..];
        }
        cur.push_str(word);
    }
    if !cur.trim().is_empty() || rows.is_empty() {
        rows.push(cur);
    }
    rows
}

pub(super) fn draw(f: &mut Frame, app: &App, post: &PostState, area: Rect) {
    let t = &app.theme;
    // On a tiny terminal the border would eat the whole area: drop it.
    let inner = if area.height < 5 {
        area
    } else {
        let block = super::pane(t, " After the update ", true);
        let inner = block.inner(area);
        f.render_widget(block, area);
        inner
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let w = usize::from(inner.width);
    let mut lines: Vec<Line> = Vec::new();
    let push = |lines: &mut Vec<Line>, text: &str, st| {
        for row in wrap(text, w) {
            lines.push(Line::from(Span::styled(row, st)));
        }
    };
    // Rows of the selected item and its sub-lines.
    let mut block = (0, 0);
    if post.items.is_empty() {
        push(&mut lines, " Nothing else to do.", t.style(Token::Text));
    }
    for (i, (kind, state)) in post.items.iter().enumerate() {
        let mut text = item_text(post, *kind);
        match state {
            ItemState::Pending => {}
            ItemState::Busy => text.push_str(" · working…"),
            ItemState::Done(m) if m.is_empty() => text.push_str(" · done"),
            ItemState::Done(m) => text.push_str(&format!(" · {}", display_safe(m))),
            ItemState::Failed(e) => text.push_str(&format!(" · {}", display_safe(e))),
        }
        let start = lines.len();
        let (mark, st) = if i == post.sel {
            ("▸", t.style(Token::Selected))
        } else {
            (" ", t.style(Token::Text))
        };
        push(&mut lines, &format!("{mark}{text}"), st);
        if *kind == ItemKind::Services {
            let after = post.after_reboot();
            if !after.is_empty() {
                let names = after
                    .iter()
                    .map(|u| display_safe(u))
                    .collect::<Vec<_>>()
                    .join(", ");
                push(
                    &mut lines,
                    &format!("  {names} apply after reboot"),
                    t.style(Token::Warn),
                );
                push(
                    &mut lines,
                    &format!("  {NETWORK_NOTE}"),
                    t.style(Token::Dim),
                );
            }
            for (unit, ok, state) in &post.service_results {
                let (g, tok) = if *ok {
                    ("✓", Token::Ok)
                } else {
                    ("✗", Token::Err)
                };
                let text = format!("  {g} {} {}", display_safe(unit), display_safe(state));
                push(&mut lines, &text, t.style(tok));
            }
        }
        if i == post.sel {
            block = (start, lines.len());
        }
    }
    let total = lines.len();
    let h = usize::from(inner.height);
    let mut viewport = if total > h && h >= 2 { h - 1 } else { h };
    let want = |vp: usize| block.1.saturating_sub(vp).min(block.0);
    let mut scroll = want(viewport).min(total.saturating_sub(viewport));
    if total > h && scroll + viewport >= total {
        // Nothing is clipped below: use the marker row for content.
        viewport = h;
        scroll = want(viewport).min(total - viewport);
    }
    let body = Rect {
        height: u16::try_from(viewport).unwrap_or(u16::MAX),
        ..inner
    };
    f.render_widget(
        Paragraph::new(lines).scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
        body,
    );
    let more = total.saturating_sub(scroll + viewport);
    if more > 0 && viewport < h {
        let y = Rect {
            y: inner.y + body.height,
            height: 1,
            ..inner
        };
        f.render_widget(
            Paragraph::new(Span::styled(format!("↓ {more} more"), t.style(Token::Dim))),
            y,
        );
    }
}
