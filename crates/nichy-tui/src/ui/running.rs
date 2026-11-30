//! The running-progress screen: one bordered bar per stage and a log tail.

use crate::app::App;
use crate::format::{self, display_safe};
use crate::progress::ProgressBar;
use crate::run_state::RunState;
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
    let cur = step(rs.stage);
    let label = if rs.stage == Stage::Prepare {
        "preparing"
    } else {
        STAGES[cur]
    };
    let stage_h = if app.log_expanded { 0 } else { 3 };
    let [head, s0, s1, s2, s3, log] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(stage_h),
        Constraint::Length(stage_h),
        Constraint::Length(stage_h),
        Constraint::Length(stage_h),
        Constraint::Min(0),
    ])
    .areas(body);
    f.render_widget(
        Paragraph::new(Span::styled(
            format!(" Updating · step {} of 4: {label}", cur + 1),
            t.style(Token::Title),
        )),
        head,
    );
    for (i, area) in [s0, s1, s2, s3]
        .into_iter()
        .enumerate()
        .filter(|_| !app.log_expanded)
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
        let inner = block.inner(area);
        f.render_widget(block, area);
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
    let block = super::pane(t, " Log ", false);
    let inner = block.inner(log);
    f.render_widget(block, log);
    let h = inner.height as usize;
    let w = inner.width as usize;
    let skip = rs.log.len().saturating_sub(h);
    let lines: Vec<Line> = rs
        .log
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
