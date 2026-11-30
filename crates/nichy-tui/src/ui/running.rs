//! The running-progress screen: one bordered bar per stage and a log tail.

use crate::app::App;
use crate::format::{self, display_safe};
use crate::progress::ProgressBar;
use crate::run_state::{ForeignStage, RunState, StageProg};
use crate::theme::Token;
use nichy_proto::Stage;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::time::Instant;

const STAGES: [&str; 4] = ["sync", "download", "install", "hooks"];

/// The step (0-based) the user sees for a stage.
fn step(s: Stage) -> usize {
    match s {
        Stage::Sync => 0,
        Stage::Prepare | Stage::Download => 1,
        Stage::Install => 2,
        Stage::Hooks | Stage::Done => 3,
    }
}

pub(super) fn draw(f: &mut Frame, app: &App, rs: &RunState, body: Rect, now: Instant, tick: u64) {
    let t = &app.theme;
    let foreign = rs.foreign_stage;
    let cur = step(rs.stage);
    let label = match foreign {
        Some(s) => s.step().1,
        None if rs.stage == Stage::Prepare => "preparing",
        None if !rs.repo => "starting",
        None => STAGES[cur],
    };
    // The repo stage is over once a foreign stage runs.
    let cur = if foreign.is_some() { STAGES.len() } else { cur };
    let (n, of) = match foreign {
        Some(s) => (s.step().0, 6),
        None if rs.aur.is_some() || rs.flatpak.is_some() => (cur + 1, 6),
        None => (cur + 1, 4),
    };
    let stage_h = if app.log_expanded { 0 } else { 3 };
    let repo_h = if rs.repo { stage_h } else { 0 };
    let mut cons = vec![Constraint::Length(1)];
    cons.extend([Constraint::Length(repo_h); 4]);
    cons.push(Constraint::Length(if rs.aur.is_some() {
        stage_h
    } else {
        0
    }));
    cons.push(Constraint::Length(if rs.flatpak.is_some() {
        stage_h
    } else {
        0
    }));
    cons.push(Constraint::Min(0));
    let areas = Layout::vertical(cons).split(body);
    f.render_widget(
        Paragraph::new(Span::styled(
            format!(" Updating · step {n} of {of}: {label}"),
            t.style(Token::Title),
        )),
        areas[0],
    );
    for (i, area) in areas[1..5]
        .iter()
        .enumerate()
        .filter(|_| !app.log_expanded && rs.repo)
    {
        let (ratio, text) = progress_for(rs, i, cur, now);
        let tok = if i < cur {
            Token::Ok
        } else if i == cur {
            Token::Accent
        } else {
            Token::Dim
        };
        let title = format!(" {} {} ", i + 1, STAGES[i]);
        let block = super::pane(t, &title, i == cur).border_style(t.style(tok));
        let inner = block.inner(*area);
        f.render_widget(block, *area);
        f.render_widget(
            ProgressBar {
                ratio,
                label: Some(&text),
                theme: t,
                tick,
            },
            inner,
        );
    }
    if !app.log_expanded {
        for (s, name, area) in [
            (ForeignStage::Aur, "AUR", areas[5]),
            (ForeignStage::Flatpak, "Flatpak", areas[6]),
        ] {
            if let Some(p) = rs.prog(s) {
                foreign_pane(f, app, p, name, foreign == Some(s), area, tick);
            }
        }
    }
    let log = areas[7];
    let block = super::pane(t, " Log ", false);
    let inner = block.inner(log);
    f.render_widget(block, log);
    let h = inner.height as usize;
    let w = inner.width as usize;
    // A foreign stage's own output, while it runs.
    let lines_src: &std::collections::VecDeque<String> = match foreign.and_then(|s| rs.prog(s)) {
        Some(p) if !p.tail.is_empty() => &p.tail,
        _ => &rs.log,
    };
    let skip = lines_src.len().saturating_sub(h);
    let lines: Vec<Line> = lines_src
        .iter()
        .skip(skip)
        .map(|l| {
            Line::from(Span::styled(
                format::truncate(&display_safe(l), w),
                t.style(Token::Dim),
            ))
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

/// One AUR or flatpak stage: `┌ AUR ─ 1/3 ─ building foo`, with ✓ or ✗ when it ended.
fn foreign_pane(
    f: &mut Frame,
    app: &App,
    p: &StageProg,
    name: &str,
    active: bool,
    area: Rect,
    tick: u64,
) {
    let t = &app.theme;
    let (done, total) = (p.done.len(), p.total);
    let tok = match p.ok {
        _ if p.skipped.is_some() => Token::Info,
        Some(true) => Token::Ok,
        Some(false) => Token::Err,
        None if active => Token::Accent,
        None => Token::Dim,
    };
    let title = if p.skipped.is_some() {
        format!(" {name} ─ skipped ")
    } else if name == "AUR" {
        let status = match (p.ok, &p.current) {
            (Some(true), _) => "✓".to_string(),
            (Some(false), _) => "✗ AUR build failed".to_string(),
            (None, Some(c)) => format!("building {}", display_safe(c)),
            (None, None) if active => "starting".to_string(),
            (None, None) => "waiting".to_string(),
        };
        format!(" {name} ─ {done}/{total} ─ {status} ")
    } else {
        let mark = match (p.ok, &p.current) {
            (Some(true), _) => " ✓".to_string(),
            (Some(false), _) => " ✗".to_string(),
            (None, _) if p.checking => " ─ checking what was updated…".to_string(),
            (None, Some(c)) => format!(" ─ updating {}", display_safe(c)),
            (None, None) => String::new(),
        };
        format!(" {name} ─ {done}/{total}{mark} ")
    };
    let block = super::pane(t, &title, active).border_style(t.style(tok));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let text = match (&p.error, p.ok) {
        _ if p.skipped.is_some() => display_safe(p.skipped.as_deref().unwrap_or("")).into_owned(),
        (Some(e), _) => display_safe(e).into_owned(),
        (None, Some(true)) => "done".to_string(),
        (None, Some(false)) if name == "AUR" => "see the log below".to_string(),
        (None, Some(false)) => "flatpak update failed".to_string(),
        (None, None) if active => match &p.current {
            Some(c) if name == "AUR" => format!("building {}", display_safe(c)),
            Some(c) => format!("updating {}", display_safe(c)),
            None => "starting".to_string(),
        },
        (None, None) => "waiting".to_string(),
    };
    f.render_widget(
        ProgressBar {
            ratio: format::percent(done as u64, Some(total as u64)),
            label: Some(&format::truncate(&text, inner.width as usize)),
            theme: t,
            tick,
        },
        inner,
    );
}

fn progress_for(rs: &RunState, i: usize, cur: usize, now: Instant) -> (Option<f64>, String) {
    if i < cur {
        return (Some(1.0), "done".to_string());
    }
    if i > cur {
        return (Some(0.0), "waiting".to_string());
    }
    match i {
        0 => {
            let (done, total) = rs.dbs.iter().fold((0, 0), |a, d| (a.0 + d.1, a.1 + d.2));
            let names: Vec<&str> = rs.dbs.iter().map(|d| d.0.as_str()).collect();
            (
                format::percent(done, Some(total)),
                display_safe(&names.join(", ")).into_owned(),
            )
        }
        1 => match &rs.plan {
            Some((_, total)) => (
                format::percent(rs.downloaded, Some(*total)).or(Some(0.0)),
                format!(
                    "{} / {} · {}",
                    format::bytes(rs.downloaded),
                    format::bytes(*total),
                    format::speed(rs.speed.rate(now) as u64)
                ),
            ),
            None => (None, "preparing".to_string()),
        },
        2 => {
            let text = match &rs.current {
                Some((_, pkg, _)) => {
                    format!("{} ({}/{})", display_safe(pkg), rs.pkgs_done, rs.pkgs_total)
                }
                None => "starting".to_string(),
            };
            (
                format::percent(rs.pkgs_done as u64, Some(rs.pkgs_total as u64)),
                text,
            )
        }
        _ => match &rs.hook {
            Some((name, pos, total)) => (
                format::percent(*pos as u64, Some(*total as u64)),
                format!("{} ({pos}/{total})", display_safe(name)),
            ),
            None => (None, "hooks".to_string()),
        },
    }
}
