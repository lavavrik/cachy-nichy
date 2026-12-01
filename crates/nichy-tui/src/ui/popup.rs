//! Centered popups.

use crate::app::{App, CANT_STOP_MESSAGE, Popup, REMOVE_PKGS_WARNING, Screen};
use crate::format::{self, display_safe};
use crate::run_state::ForeignStage;
use crate::theme::Token;
use nichy_proto::{PacnewAction, Planned, Question};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

/// Blank columns on each side of a popup's text, inside the border.
const PAD_X: u16 = 2;
/// Blank rows above and below a popup's text, inside the border.
const PAD_Y: u16 = 1;

pub(super) fn draw(f: &mut Frame, app: &App, p: &Popup, area: Rect) {
    let t = &app.theme;
    let dim = |s: String| Line::from(Span::styled(s, t.style(Token::Dim)));
    let mut focus: Option<usize> = None;
    let (title, lines): (String, Vec<Line>) = match p {
        Popup::ConfirmUpdate => {
            let mut held: Vec<&str> = app
                .updates
                .iter()
                .filter(|u| u.held)
                .map(|u| u.name.as_str())
                .collect();
            held.extend(
                app.aur_rows()
                    .iter()
                    .filter(|(u, _)| app.holds.held.contains(&u.name))
                    .map(|(u, _)| u.name.as_str()),
            );
            let mut l = vec![Line::from(app.confirm_text())];
            if !held.is_empty() {
                l.push(dim(format!("(held: {})", display_safe(&held.join(", ")))));
            }
            (" Update ".into(), l)
        }
        Popup::News { idx } => match app.news.get(*idx) {
            Some(n) => {
                let mut l = vec![dim(n.date.format("%Y-%m-%d").to_string()), Line::raw("")];
                l.extend(
                    n.body_text
                        .lines()
                        .map(|s| Line::from(display_safe(s).into_owned())),
                );
                (format!(" {} ", display_safe(&n.title)), l)
            }
            None => (" News ".into(), vec![Line::raw("No news.")]),
        },
        Popup::HoldWarning { pkg, required_by } => (
            " Hold ".into(),
            vec![
                Line::from(format!(
                    "{} is needed by: {}",
                    display_safe(pkg),
                    display_safe(&required_by.join(", "))
                )),
                Line::from("Holding it back may break those packages. Hold anyway?"),
            ],
        ),
        Popup::Question { q, sel, .. } => {
            let (title, lines, n_opts) = question(app, q, *sel);
            focus = Some((lines.len() - n_opts) + *sel);
            (title, lines)
        }
        Popup::Plan {
            install,
            remove,
            download_total,
        } => plan(app, install, remove, *download_total),
        Popup::CantStop => {
            let msg = match &app.screen {
                Screen::Running(rs) => rs.cant_stop_text(),
                // Only a removal is refused there.
                Screen::Cleanup(_) => nichy_proto::CANT_STOP_REMOVE.to_string(),
                _ => CANT_STOP_MESSAGE.to_string(),
            };
            (" Can't stop ".into(), vec![Line::from(msg)])
        }
        Popup::Fallback { reason } => (
            " Fallback ".into(),
            vec![
                Line::from(format!(
                    "The updater helper couldn't start ({}).",
                    display_safe(reason)
                )),
                Line::from("Run a plain \"sudo pacman -Syu\" in the terminal instead?"),
            ],
        ),
        Popup::Help => (" Keys ".into(), help(app)),
        Popup::ServicesPick {
            units,
            checked,
            sel,
        } => {
            let (l, fl) = services_pick(app, units, checked, *sel);
            focus = Some(fl);
            (" Restart services ".into(), l)
        }
        Popup::PacnewList { sel, diff } => {
            let (l, fl) = pacnew_list(app, *sel, diff.as_deref());
            focus = diff.is_none().then_some(fl);
            (" .pacnew files ".into(), l)
        }
        Popup::ConfirmPacnew {
            path,
            action,
            sensitive,
        } => {
            let shown = display_safe(path);
            let mut l = vec![Line::from(match action {
                PacnewAction::Replace => format!(
                    "Replace {} with the new version?",
                    shown.strip_suffix(".pacnew").unwrap_or(&shown)
                ),
                PacnewAction::Remove => format!("Delete {shown} and keep your version?"),
                PacnewAction::Backup => format!(
                    "Back up {} before merging?",
                    shown.strip_suffix(".pacnew").unwrap_or(&shown)
                ),
            })];
            if *sensitive {
                l.push(Line::from(Span::styled(
                    "This file matters for booting, logging in, networking or pacman. Check the diff first.",
                    t.style(Token::Warn),
                )));
            }
            (" .pacnew ".into(), l)
        }
        Popup::ConfirmCache => {
            let cache = match &app.screen {
                Screen::Cleanup(c) => c.facts.as_ref().map(|f| &f.cache),
                _ => app.post().and_then(|p| p.facts.as_ref()).map(|f| &f.cache),
            };
            let l = match cache {
                Some(Ok(c)) => format!(
                    "Remove {} old package files and free {}?",
                    c.candidates,
                    format::bytes(c.bytes)
                ),
                _ => "Remove old package files?".to_string(),
            };
            (" Package cache ".into(), vec![Line::from(l)])
        }
        Popup::ConfirmRemove {
            all,
            size,
            size_exact,
            optional,
            ..
        } => {
            let mut l = vec![Line::from(format!(
                "Remove {} packages ({}{})?",
                all.len(),
                if *size_exact { "" } else { "at least " },
                format::bytes(*size)
            ))];
            l.extend(all.iter().map(|n| Line::from(display_safe(n).into_owned())));
            for (pkg, users) in optional {
                l.push(dim(format!(
                    "{} is optional for {}",
                    display_safe(pkg),
                    display_safe(&users.join(", "))
                )));
            }
            l.push(dim(
                "A snapshot is taken first if snap-pac is installed.".into()
            ));
            (" Remove ".into(), l)
        }
        Popup::ConfirmFlatpakUnused { ids } => {
            let mut l = vec![Line::from(format!(
                "Remove {} unused flatpak runtimes?",
                ids.len()
            ))];
            l.extend(ids.iter().map(|n| Line::from(display_safe(n).into_owned())));
            (" Flatpak ".into(), l)
        }
        Popup::ConfirmReboot => (" Reboot ".into(), vec![Line::from("Reboot now?")]),
        Popup::ConfirmStop { stage } => match stage {
            ForeignStage::Aur => (
                " Stop ".into(),
                vec![Line::from(
                    "Stop the AUR build? Packages already installed stay installed.",
                )],
            ),
            ForeignStage::Flatpak => (
                " Stop ".into(),
                vec![Line::from("Stop the flatpak update?")],
            ),
        },
        Popup::ConfirmModulesHook => (
            " kernel-modules-hook ".into(),
            vec![Line::from(
                "Install kernel-modules-hook? It keeps the running kernel's modules available until you reboot.",
            )],
        ),
    };
    let to_u16 = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    let max_w = area.width.saturating_sub(4).max(1);
    let widest = lines
        .iter()
        .map(|l| l.width())
        .max()
        .unwrap_or(0)
        .max(title.width());
    let want = to_u16(widest).saturating_add(2 + 2 * PAD_X);
    let w = want.max(30).min(max_w).min(area.width);
    // Horizontal padding gives way first on narrow terminals so text keeps its width.
    let pad_x = if w >= 2 + 2 * PAD_X + 20 { PAD_X } else { 0 };
    let inner_w = usize::from(w.saturating_sub(2 + 2 * pad_x).max(1));
    let row_counts: Vec<usize> = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(inner_w))
        .collect();
    let rows: usize = row_counts.iter().sum();
    // Vertical padding only when the whole popup still fits with it.
    let pad_y = if to_u16(rows).saturating_add(2 + 2 * PAD_Y) <= area.height {
        PAD_Y
    } else {
        0
    };
    let h = to_u16(rows)
        .saturating_add(2 + 2 * pad_y)
        .min(area.height)
        .max(3.min(area.height));
    let r = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    f.render_widget(Clear, r);
    let block = super::pane(t, &title, true);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect {
        x: inner.x + pad_x.min(inner.width / 2),
        y: inner.y + pad_y.min(inner.height / 2),
        width: inner.width.saturating_sub(2 * pad_x),
        height: inner.height.saturating_sub(2 * pad_y),
    };
    app.popup_max_scroll.set(0);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let inner_h = usize::from(inner.height);
    let clipped = rows > inner_h;
    let viewport = if clipped && inner_h >= 2 {
        inner_h - 1
    } else {
        inner_h
    };
    let max_scroll = rows.saturating_sub(viewport);
    let mut scroll = usize::from(app.popup_scroll);
    if let Some(fl) = focus {
        // Keep the focused line (the selected option) inside the viewport.
        let start: usize = row_counts.iter().take(fl).sum();
        let end = start + row_counts.get(fl).copied().unwrap_or(1);
        scroll = end.saturating_sub(viewport);
    }
    let scroll = scroll.min(max_scroll);
    app.popup_max_scroll.set(to_u16(max_scroll));
    let body = Rect {
        height: to_u16(viewport),
        ..inner
    };
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((to_u16(scroll), 0)),
        body,
    );
    let more = rows.saturating_sub(scroll + viewport);
    if clipped && more > 0 && inner_h >= 2 {
        let y = Rect {
            y: inner.y + to_u16(viewport),
            height: 1,
            ..inner
        };
        f.render_widget(
            Paragraph::new(Span::styled(format!("↓ {more} more"), t.style(Token::Dim))),
            y,
        );
    }
}

fn services_pick<'a>(
    app: &App,
    units: &[String],
    checked: &[bool],
    sel: usize,
) -> (Vec<Line<'a>>, usize) {
    let t = &app.theme;
    let mut l: Vec<Line> = units
        .iter()
        .enumerate()
        .map(|(i, u)| {
            let mark = if checked.get(i).copied().unwrap_or(false) {
                "[x]"
            } else {
                "[ ]"
            };
            let st = if i == sel {
                t.style(Token::Selected)
            } else {
                t.style(Token::Text)
            };
            Line::from(Span::styled(format!("{mark} {}", display_safe(u)), st))
        })
        .collect();
    let after = app.post().map(|p| p.after_reboot()).unwrap_or_default();
    if !after.is_empty() {
        l.push(Line::raw(""));
        for u in after {
            l.push(Line::from(Span::styled(
                format!("(after reboot) {}", display_safe(&u)),
                t.style(Token::Dim),
            )));
        }
    }
    (l, sel.min(units.len().saturating_sub(1)))
}

fn pacnew_list<'a>(app: &App, sel: usize, diff: Option<&str>) -> (Vec<Line<'a>>, usize) {
    let t = &app.theme;
    let paths = app.pacnew_paths();
    let mut l: Vec<Line> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let st = if i == sel {
                t.style(Token::Selected)
            } else {
                t.style(Token::Text)
            };
            let mut spans = vec![Span::styled(display_safe(p).into_owned(), st)];
            if let Some(sug) = app.post().and_then(|po| po.pacnew_suggest.get(p)) {
                spans.push(Span::styled(
                    format!("  — {}", display_safe(sug)),
                    t.style(Token::Dim),
                ));
            }
            Line::from(spans)
        })
        .collect();
    let changed = app.changed_originals();
    if l.is_empty() && changed.is_empty() {
        l.push(Line::from("No .pacnew files."));
    }
    let mut focus = sel.min(paths.len().saturating_sub(1));
    if !changed.is_empty() {
        if !l.is_empty() {
            l.push(Line::raw(""));
        }
        l.push(Line::from(Span::styled(
            "Changed this session",
            t.style(Token::Title),
        )));
        let start = l.len();
        for (i, o) in changed.iter().enumerate() {
            let st = if paths.len() + i == sel {
                t.style(Token::Selected)
            } else {
                t.style(Token::Text)
            };
            l.push(Line::from(vec![
                Span::styled(display_safe(o).into_owned(), st),
                Span::styled("  — changed (u to undo)", t.style(Token::Dim)),
            ]));
        }
        if sel >= paths.len() {
            focus = start + (sel - paths.len()).min(changed.len() - 1);
        }
    }
    if let Some(d) = diff {
        l.push(Line::raw(""));
        let all: Vec<&str> = d.lines().collect();
        if all.is_empty() {
            l.push(Line::from(Span::styled(
                "(no differences)",
                t.style(Token::Dim),
            )));
        }
        for s in all {
            let tok = match s.chars().next() {
                Some('+') => Token::Ok,
                Some('-') => Token::Err,
                _ => Token::Dim,
            };
            l.push(Line::from(Span::styled(
                display_safe(s).into_owned(),
                t.style(tok),
            )));
        }
    }
    (l, focus)
}

fn options<'a>(app: &App, opts: &[String], sel: usize) -> Vec<Line<'a>> {
    opts.iter()
        .enumerate()
        .map(|(i, o)| {
            let mark = if i == sel { "(•)" } else { "( )" };
            let st = if i == sel {
                app.theme.style(Token::Selected)
            } else {
                app.theme.style(Token::Text)
            };
            Line::from(Span::styled(format!(" {mark} {}", display_safe(o)), st))
        })
        .collect()
}

fn question<'a>(app: &App, q: &Question, sel: usize) -> (String, Vec<Line<'a>>, usize) {
    let yn = || vec!["Yes".to_string(), "No".to_string()];
    let (title, mut head, opts): (&str, Vec<String>, Vec<String>) = match q {
        Question::InstallIgnorepkg { pkg } => (
            " Ignored package ",
            vec![format!(
                "{pkg} is on pacman's IgnorePkg list. Install it anyway?"
            )],
            yn(),
        ),
        Question::Replace { old, new, repo } => (
            " Replace package ",
            vec![format!("Replace {old} with {repo}/{new}?")],
            yn(),
        ),
        Question::Conflict { pkg1, pkg2, reason } => (
            " Conflict ",
            vec![format!(
                "{pkg1} and {pkg2} are in conflict ({reason}). Remove {pkg2}?"
            )],
            yn(),
        ),
        Question::Corrupted { file, reason } => (
            " Corrupted file ",
            vec![format!(
                "{file} is corrupted ({reason}). Delete it and retry?"
            )],
            yn(),
        ),
        Question::ImportKey { fingerprint, uid } => (
            " Import key ",
            vec![format!("Import PGP key {fingerprint}, \"{uid}\"?")],
            yn(),
        ),
        Question::SelectProvider { dep, providers } => (
            " Choose provider ",
            vec![format!("Several packages provide {dep}. Choose one:")],
            providers
                .iter()
                .enumerate()
                .map(|(i, p)| format!("{}. {p}", i + 1))
                .collect(),
        ),
        Question::RemovePkgs { pkgs } => (
            " Skip packages ",
            vec![
                format!("These packages can't be updated: {}", pkgs.join(", ")),
                REMOVE_PKGS_WARNING.to_string(),
                "Skip them anyway?".to_string(),
            ],
            yn(),
        ),
    };
    let mut lines: Vec<Line> = head
        .drain(..)
        .map(|s| Line::from(display_safe(&s).into_owned()))
        .collect();
    lines.push(Line::raw(""));
    lines.extend(options(app, &opts, sel));
    (title.to_string(), lines, opts.len())
}

fn plan<'a>(
    app: &App,
    install: &[Planned],
    remove: &[String],
    total: u64,
) -> (String, Vec<Line<'a>>) {
    let t = &app.theme;
    let mut l = vec![
        Line::from(format!(
            "Install/upgrade {} · remove {} · download {}",
            install.len(),
            remove.len(),
            format::bytes(total)
        )),
        Line::raw(""),
    ];
    if !remove.is_empty() {
        l.push(Line::from(Span::styled(
            "Will be REMOVED:",
            t.style(Token::Warn),
        )));
        for r in remove {
            l.push(Line::from(Span::styled(
                display_safe(r).into_owned(),
                t.style(Token::Warn),
            )));
        }
        l.push(Line::raw(""));
    }
    for p in install {
        let s = match &p.old {
            Some(o) => format!("{} {} → {}", p.name, o, p.new),
            None => format!("{} {}", p.name, p.new),
        };
        l.push(Line::from(display_safe(&s).into_owned()));
    }
    (" Transaction ".into(), l)
}

fn help<'a>(app: &App) -> Vec<Line<'a>> {
    let t = &app.theme;
    [
        ("↑↓ j k", "move"),
        ("PgUp PgDn g G", "jump"),
        ("u", "update the system"),
        ("c", "clean up unneeded packages"),
        ("h", "hold or release the selected package"),
        ("/", "filter by name"),
        ("n", "read Arch news"),
        ("o", "open upstream page"),
        ("r", "check again"),
        ("q", "quit"),
    ]
    .into_iter()
    .map(|(k, d)| {
        Line::from(vec![
            Span::styled(format!("{k:<14}"), t.style(Token::Key)),
            Span::raw(d),
        ])
    })
    .collect()
}
