use nichy_alpm::{PkgInfo, Update};
use nichy_core::holds::Holds;
use nichy_core::news::NewsItem;
use nichy_proto::{Event, Planned, Question, Stage};
use nichy_tui::app::{App, CANT_STOP_MESSAGE, Popup, REMOVE_PKGS_WARNING, Screen};
use nichy_tui::run_state::{DoneState, RunState};
use nichy_tui::theme::{Theme, ThemeChoice};
use nichy_tui::ui::draw_at;
use ratatui::{Terminal, backend::TestBackend};
use std::time::{Instant, SystemTime};

fn upd(name: &str, explicit: bool, required_by: &[&str], kernel: bool) -> Update {
    Update {
        name: name.into(),
        old: "1.0-1".into(),
        new: "1.1-1".into(),
        repo: "extra".into(),
        download_size: 2 * 1024 * 1024,
        info: PkgInfo {
            name: name.into(),
            version: "1.1-1".into(),
            desc: format!("{name} description"),
            url: Some(format!("https://example.org/{name}")),
            explicit,
            required_by: required_by.iter().map(|s| s.to_string()).collect(),
            optional_for: vec![],
            installed_size: 1,
            is_kernel: kernel,
        },
        held: false,
    }
}

fn sample() -> App {
    let theme = Theme::detect(ThemeChoice::Dark, &|_| None);
    let mut holds = Holds::default();
    holds.held.insert("mesa".into());
    let mut a = App::new(theme, holds);
    a.set_updates(vec![
        upd("mesa", true, &[], false),
        upd("libxkbcommon", false, &["a", "b", "c", "d", "e"], false),
        upd("linux-cachyos", true, &[], true),
    ]);
    a.checked_at = None;
    a
}

fn render(app: &App, w: u16, h: u16) -> Vec<String> {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| draw_at(f, app, SystemTime::now(), Instant::now(), 0))
        .unwrap();
    let buf = t.backend().buffer().clone();
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect()
}

fn text(app: &App, w: u16, h: u16) -> String {
    render(app, w, h).join("\n")
}

#[test]
fn updates_screen_shows_list_and_detail() {
    let mut a = sample();
    let t = text(&a, 120, 30);
    assert!(t.contains("Updates · 3 repo · 1 held"), "{t}");
    assert!(t.contains("⏸ mesa"), "{t}");
    assert!(t.contains("↳ libxkbcommon"), "{t}");
    assert!(t.contains("★ linux-cachyos"), "{t}");
    assert!(t.contains("1.0-1 → 1.1-1"), "{t}");
    assert!(t.contains("  ⚠ kernel: reboot after"), "{t}");
    assert!(t.contains("mesa  1.0-1 → 1.1-1   (2.0 MiB)"), "{t}");
    assert!(t.contains("mesa description"), "{t}");
    assert!(t.contains("Why installed: you installed it"), "{t}");
    assert!(t.contains("Upstream: https://example.org/mesa"), "{t}");
    assert!(t.contains("Arch news mentioning it: —"), "{t}");
    assert!(t.contains("⏸ Held back. Release with h."), "{t}");
    a.sel = 1;
    let t = text(&a, 120, 30);
    assert!(
        t.contains("Why installed: dependency of a, b, c, (+2)"),
        "{t}"
    );
    assert!(!t.contains("Optional for"), "{t}");
}

#[test]
fn news_banner_shown_when_unread() {
    let mut a = sample();
    a.news = vec![NewsItem {
        title: "Big change".into(),
        link: "l".into(),
        date: chrono::NaiveDate::from_ymd_opt(2026, 3, 5).unwrap(),
        body_text: "body".into(),
    }];
    a.unread_news = 1;
    let t = text(&a, 120, 30);
    assert!(
        t.contains("ⓘ Arch news (Mar 05): Big change (n to read)"),
        "{t}"
    );
}

#[test]
fn checked_ago_is_humantime() {
    let mut a = sample();
    let now = SystemTime::now();
    a.checked_at = Some(now - std::time::Duration::from_secs(5 * 60 + 20));
    let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
    t.draw(|f| draw_at(f, &a, now, Instant::now(), 0)).unwrap();
    let s: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(s.contains("⟳ checked 5m ago"), "{s}");
    a.checked_at = Some(now);
    t.draw(|f| draw_at(f, &a, now, Instant::now(), 0)).unwrap();
    let s: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(s.contains("⟳ checked just now"), "{s}");
}

#[test]
fn up_to_date_and_checking() {
    let mut a = sample();
    a.set_updates(vec![]);
    assert!(text(&a, 80, 20).contains("Your system is up to date."));
    a.screen = Screen::Checking;
    assert!(text(&a, 80, 20).contains("Checking for updates…"));
}

#[test]
fn running_screen_shows_stages() {
    let mut a = sample();
    let mut rs = RunState::new();
    rs.apply(&Event::Stage {
        stage: Stage::Download,
    });
    rs.apply(&Event::Log {
        line: "downloading mesa".into(),
        level: nichy_proto::LogLevel::Info,
    });
    a.screen = Screen::Running(rs);
    let t = text(&a, 100, 30);
    assert!(t.contains("Updating · step 2 of 4: download"), "{t}");
    for s in ["sync", "download", "install", "hooks"] {
        assert!(t.contains(s), "{s} {t}");
    }
    assert!(t.contains("downloading mesa"), "{t}");
}

#[test]
fn done_screen_kernel_message() {
    let mut a = sample();
    a.screen = Screen::Done(DoneState {
        ok: true,
        error: None,
        upgraded: vec![Planned {
            name: "linux-cachyos".into(),
            old: None,
            new: "2".into(),
            download_size: 1,
        }],
        kernel_updated: true,
        log_tail: vec!["all good".into()],
        post: Default::default(),
        ..Default::default()
    });
    let t = text(&a, 100, 24);
    assert!(t.contains("✓ System updated: 1 packages"), "{t}");
    assert!(
        t.contains("A new kernel was installed. Reboot when convenient to start using it."),
        "{t}"
    );
    assert!(
        t.contains("Network and Bluetooth will pick up their updates after the reboot."),
        "{t}"
    );
    assert!(t.contains("q quit"), "{t}");
    a.screen = Screen::Done(DoneState {
        ok: false,
        error: Some("boom".into()),
        ..Default::default()
    });
    let t = text(&a, 100, 24);
    assert!(t.contains("✗ Update failed") && t.contains("boom"), "{t}");
}

#[test]
fn check_failed_shows_retry() {
    let mut a = sample();
    a.screen = Screen::CheckFailed("no network".into());
    let t = text(&a, 80, 20);
    assert!(t.contains("Couldn't check for updates: no network"), "{t}");
    assert!(t.contains("r retry"), "{t}");
}

#[test]
fn popups_render() {
    let mut a = sample();
    a.popup = Some(Popup::ConfirmUpdate);
    let t = text(&a, 100, 30);
    assert!(
        t.contains("Update 2 packages?") && t.contains("(held: mesa)"),
        "{t}"
    );
    a.popup = Some(Popup::CantStop);
    assert!(text(&a, 140, 30).contains(CANT_STOP_MESSAGE));
    a.popup = Some(Popup::Question {
        id: 1,
        q: Question::RemovePkgs {
            pkgs: vec!["foo".into()],
        },
        sel: 1,
    });
    let t = text(&a, 100, 30);
    assert!(t.contains(REMOVE_PKGS_WARNING) && t.contains("foo"), "{t}");
    a.popup = Some(Popup::Plan {
        install: vec![Planned {
            name: "mesa".into(),
            old: Some("1".into()),
            new: "2".into(),
            download_size: 5,
        }],
        remove: vec!["gone".into()],
        download_total: 2048,
    });
    let t = text(&a, 100, 30);
    assert!(
        t.contains("mesa 1 → 2") && t.contains("gone") && t.contains("2.0 KiB"),
        "{t}"
    );
    a.popup = Some(Popup::HoldWarning {
        pkg: "x".into(),
        required_by: vec!["dep1".into()],
    });
    assert!(text(&a, 100, 30).contains("dep1"));
    a.popup = Some(Popup::Fallback {
        reason: "helper missing".into(),
    });
    let t = text(&a, 100, 30);
    assert!(
        t.contains("The updater helper couldn't start (helper missing)."),
        "{t}"
    );
    assert!(
        t.contains("Run a plain \"sudo pacman -Syu\" in the terminal instead?"),
        "{t}"
    );
    a.popup = Some(Popup::Help);
    assert!(text(&a, 100, 30).contains("Keys"));
}

#[test]
fn renders_at_20x5_and_with_2000_rows() {
    let mut a = sample();
    for p in [
        None,
        Some(Popup::Help),
        Some(Popup::ConfirmUpdate),
        Some(Popup::CantStop),
    ] {
        a.popup = p;
        let _ = render(&a, 20, 5);
        let _ = render(&a, 1, 1);
    }
    a.popup = None;
    let long = "x".repeat(300);
    let mut ups: Vec<Update> = (0..2000)
        .map(|i| upd(&format!("pkg{i}"), true, &[], false))
        .collect();
    ups.push(upd(&long, true, &[], false));
    a.set_updates(ups);
    a.sel = 1500;
    let t = text(&a, 60, 20);
    assert!(t.contains("pkg1500"), "{t}");
    a.sel = 2000;
    assert!(text(&a, 60, 20).contains('…'));
    for s in [
        Screen::Checking,
        Screen::CheckFailed("x".repeat(500)),
        Screen::Running(RunState::new()),
        Screen::Done(DoneState::default()),
    ] {
        a.screen = s;
        let _ = render(&a, 20, 5);
    }
}

fn plan_app(n: usize) -> App {
    let mut a = sample();
    a.popup = Some(Popup::Plan {
        install: (0..n)
            .map(|i| Planned {
                name: format!("inst{i:03}"),
                old: Some("1".into()),
                new: "2".into(),
                download_size: 1,
            })
            .collect(),
        remove: vec!["doomed-one".into(), "doomed-two".into()],
        download_total: 10,
    });
    a
}

#[test]
fn plan_popup_shows_removals_even_with_200_installs() {
    let a = plan_app(200);
    let t = text(&a, 80, 24);
    assert!(t.contains("Will be REMOVED:"), "{t}");
    assert!(t.contains("doomed-one") && t.contains("doomed-two"), "{t}");
    assert!(t.contains("more"), "{t}");
    assert!(!t.contains("inst199"), "{t}");
}

#[test]
fn plan_popup_scrolling_reveals_later_rows() {
    let mut a = plan_app(200);
    assert!(!text(&a, 80, 24).contains("inst150"));
    for _ in 0..30 {
        a.handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::PageDown,
        ));
    }
    let t = text(&a, 80, 24);
    assert!(t.contains("inst19"), "{t}");
    assert!(!t.contains("doomed-one"), "{t}");
}

#[test]
fn log_expanded_hides_stage_rows() {
    let mut a = sample();
    let mut rs = RunState::new();
    for i in 0..40 {
        rs.apply(&Event::Log {
            line: format!("logline{i:02}"),
            level: nichy_proto::LogLevel::Info,
        });
    }
    a.screen = Screen::Running(rs);
    let t = text(&a, 100, 30);
    assert!(t.contains("1 sync") && !t.contains("logline00"), "{t}");
    assert!(t.contains("l log"), "{t}");
    a.log_expanded = true;
    let t = text(&a, 100, 30);
    assert!(
        !t.contains("1 sync") && t.contains("logline39") && t.contains("logline15"),
        "{t}"
    );
    assert!(t.contains("Updating · step 1 of 4"), "{t}");
}

#[test]
fn question_options_stay_visible_in_short_terminal() {
    let mut a = sample();
    a.popup = Some(Popup::Question {
        id: 1,
        q: Question::SelectProvider {
            dep: "d".into(),
            providers: (0..30).map(|i| format!("prov{i:02}")).collect(),
        },
        sel: 25,
    });
    let t = text(&a, 80, 12);
    assert!(t.contains("26. prov25"), "{t}");
}

fn key(c: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::from(c)
}

#[test]
fn long_wrapped_news_body_scrolls_to_end() {
    let mut a = sample();
    let body = (0..400)
        .map(|i| format!("w{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    a.news = vec![NewsItem {
        title: "T".into(),
        link: "l".into(),
        date: chrono::NaiveDate::from_ymd_opt(2026, 3, 5).unwrap(),
        body_text: format!("{body} LASTWORD"),
    }];
    a.popup = Some(Popup::News { idx: 0 });
    assert!(!text(&a, 60, 20).contains("LASTWORD"));
    for _ in 0..50 {
        text(&a, 60, 20);
        a.handle_key(key(crossterm::event::KeyCode::PageDown));
    }
    assert!(text(&a, 60, 20).contains("LASTWORD"));
}

#[test]
fn scroll_up_is_immediate_after_overshoot() {
    let mut a = plan_app(200);
    text(&a, 80, 24);
    for _ in 0..50 {
        a.handle_key(key(crossterm::event::KeyCode::PageDown));
        text(&a, 80, 24);
    }
    let max = a.popup_max_scroll.get();
    assert_eq!(a.popup_scroll, max);
    a.handle_key(key(crossterm::event::KeyCode::Char('k')));
    assert_eq!(a.popup_scroll, max - 1);
}

#[test]
fn done_log_toggle_renders() {
    let mut a = sample();
    a.screen = Screen::Done(DoneState {
        ok: true,
        kernel_updated: true,
        log_tail: vec!["tail-line".into()],
        ..Default::default()
    });
    assert!(text(&a, 100, 24).contains("A new kernel was installed"));
    a.handle_key(key(crossterm::event::KeyCode::Char('l')));
    let t = text(&a, 100, 24);
    assert!(
        !t.contains("A new kernel was installed") && t.contains("tail-line"),
        "{t}"
    );
}

#[test]
fn toast_shows_in_footer_until_it_expires() {
    let mut a = sample();
    let now = Instant::now();
    a.show_toast("Authentication failed", now);
    let draw = |a: &App, inst: Instant| {
        let mut t = Terminal::new(TestBackend::new(80, 10)).unwrap();
        t.draw(|f| draw_at(f, a, SystemTime::now(), inst, 0))
            .unwrap();
        let buf = t.backend().buffer().clone();
        (0..80)
            .map(|x| buf[(x, 9)].symbol().to_string())
            .collect::<String>()
    };
    let foot = draw(&a, now + std::time::Duration::from_secs(3));
    assert!(foot.contains("Authentication failed"), "{foot}");
    let foot = draw(&a, now + std::time::Duration::from_secs(4));
    assert!(
        !foot.contains("Authentication failed") && foot.contains("update"),
        "{foot}"
    );
}

#[test]
fn done_without_upgraded_list_has_no_count() {
    let mut a = sample();
    a.screen = Screen::Done(DoneState {
        ok: true,
        ..Default::default()
    });
    let t = text(&a, 80, 10);
    assert!(
        t.contains("✓ System updated") && !t.contains("0 packages"),
        "{t}"
    );
}

#[test]
fn popups_have_padding_around_text() {
    let mut a = sample();
    a.popup = Some(Popup::ConfirmUpdate);
    let rows = render(&a, 80, 24);
    let i = rows
        .iter()
        .position(|r| r.contains("Update ") && r.contains("packages?"))
        .unwrap();
    let row = &rows[i];
    let text_col = row.find("Update ").unwrap();
    let border_col = row[..text_col].rfind('│').unwrap();
    // Two blank columns between the left border and the text.
    assert!(
        row[border_col + '│'.len_utf8()..text_col].chars().count() >= 2,
        "{row}"
    );
    // A blank row between the top border and the text.
    let above = &rows[i - 1];
    let inside: String = above
        .chars()
        .skip(row[..border_col].chars().count() + 1)
        .take(20)
        .collect();
    assert!(
        inside.trim().is_empty(),
        "row above text is not blank: {above:?}"
    );
}

// ---- post-update summary ----

use nichy_core::post::{CacheDry, PostFacts};
use nichy_proto::PacnewAction;
use nichy_tui::summary::{ItemKind, ItemState, PostState};

fn post_app(facts: PostFacts, services: Vec<&str>) -> App {
    let mut a = sample();
    let mut post = PostState {
        facts: Some(facts),
        services: Some(services.into_iter().map(String::from).collect()),
        ..Default::default()
    };
    post.rebuild_items();
    a.screen = Screen::Done(DoneState {
        ok: true,
        upgraded: vec![Planned {
            name: "x".into(),
            old: None,
            new: "2".into(),
            download_size: 1,
        }],
        post,
        ..Default::default()
    });
    a
}

fn full_facts() -> PostFacts {
    PostFacts {
        kernel_reboot: true,
        hook_installed: false,
        pacnew: Ok(vec!["/etc/a.pacnew".into(), "/etc/b.pacnew".into()]),
        cache: Ok(CacheDry {
            candidates: 12,
            bytes: 3 * 1024 * 1024,
        }),
        new_orphans: vec!["foo".into(), "bar".into()],
    }
}

fn post_mut(a: &mut App) -> &mut PostState {
    match &mut a.screen {
        Screen::Done(d) => &mut d.post,
        _ => unreachable!(),
    }
}

#[test]
fn summary_lists_items_with_exact_text() {
    let a = post_app(full_facts(), vec!["sshd.service", "cups.service"]);
    let t = text(&a, 130, 30);
    assert!(t.contains("✓ System updated: 1 packages"), "{t}");
    assert!(t.contains(" After the update "), "{t}");
    assert!(t.contains("⟳ Reboot to start the new kernel"), "{t}");
    assert!(
        t.contains("⚙ 2 services use old files: sshd.service, cups.service"),
        "{t}"
    );
    assert!(t.contains("≡ 2 .pacnew files to review"), "{t}");
    assert!(
        t.contains("⌫ Package cache: 3.0 MiB can be freed (12 packages)"),
        "{t}"
    );
    assert!(
        t.contains("ⓘ No longer needed by anything: foo, bar"),
        "{t}"
    );
    assert!(
        t.contains("⚑ Install kernel-modules-hook so the next kernel update doesn't break drivers until you reboot"),
        "{t}"
    );
    let mut a = a;
    post_mut(&mut a).set_state(ItemKind::Cache, ItemState::Done("Cache cleaned".into()));
    post_mut(&mut a).set_state(ItemKind::Reboot, ItemState::Busy);
    post_mut(&mut a).set_state(ItemKind::Orphans, ItemState::Failed("nope".into()));
    let t = text(&a, 130, 30);
    assert!(t.contains("(12 packages) · Cache cleaned"), "{t}");
    assert!(t.contains("new kernel · working…"), "{t}");
    assert!(t.contains("bar · nope"), "{t}");
    let mut f = full_facts();
    f.pacnew = Err("oops".into());
    f.cache = Err("bad".into());
    let a = post_app(f, vec![]);
    let t = text(&a, 130, 30);
    assert!(t.contains("≡ .pacnew check failed: oops"), "{t}");
    assert!(t.contains("⌫ Package cache check failed: bad"), "{t}");
}

#[test]
fn network_units_shown_as_after_reboot() {
    let mut a = post_app(
        full_facts(),
        vec![
            "sshd.service",
            "NetworkManager.service",
            "bluetooth.service",
        ],
    );
    let t = text(&a, 150, 30);
    assert!(
        t.contains(
            "⚙ 3 services use old files: sshd.service, NetworkManager.service, bluetooth.service"
        ),
        "{t}"
    );
    assert!(
        t.contains("NetworkManager.service, bluetooth.service apply after reboot"),
        "{t}"
    );
    assert!(
        t.contains("Restarting these mid-session can leave you without wifi or Bluetooth, so they pick up the update when you reboot."),
        "{t}"
    );
    a.popup = Some(Popup::ServicesPick {
        units: vec!["sshd.service".into(), "cups.service".into()],
        checked: vec![true, false],
        sel: 0,
    });
    let t = text(&a, 120, 30);
    assert!(t.contains("[x] sshd.service"), "{t}");
    assert!(t.contains("[ ] cups.service"), "{t}");
    assert!(t.contains("(after reboot) NetworkManager.service"), "{t}");
    assert!(t.contains("(after reboot) bluetooth.service"), "{t}");
    assert!(
        t.contains("space toggle  a all  enter restart  esc close"),
        "{t}"
    );
}

#[test]
fn sensitive_confirm_shows_warning() {
    let mut a = post_app(full_facts(), vec![]);
    a.popup = Some(Popup::ConfirmPacnew {
        path: "/etc/pacman.conf.pacnew".into(),
        action: PacnewAction::Replace,
        sensitive: true,
    });
    let t = text(&a, 120, 30);
    assert!(
        t.contains("Replace /etc/pacman.conf with the new version?"),
        "{t}"
    );
    assert!(
        t.contains(
            "This file matters for booting, logging in, networking or pacman. Check the diff first."
        ),
        "{t}"
    );
    a.popup = Some(Popup::ConfirmPacnew {
        path: "/etc/x.pacnew".into(),
        action: PacnewAction::Remove,
        sensitive: false,
    });
    let t = text(&a, 120, 30);
    assert!(
        t.contains("Delete /etc/x.pacnew and keep your version?"),
        "{t}"
    );
    assert!(!t.contains("matters for booting"), "{t}");
    a.popup = Some(Popup::ConfirmCache);
    assert!(text(&a, 120, 30).contains("Remove 12 old package files and free 3.0 MiB?"));
    a.popup = Some(Popup::ConfirmReboot);
    assert!(text(&a, 120, 30).contains("Reboot now?"));
    a.popup = Some(Popup::ConfirmModulesHook);
    assert!(text(&a, 140, 30).contains(
        "Install kernel-modules-hook? It keeps the running kernel's modules available until you reboot."
    ));
    a.popup = Some(Popup::PacnewList {
        sel: 1,
        diff: Some("-old line\n+new line".into()),
    });
    let t = text(&a, 120, 30);
    assert!(
        t.contains("/etc/a.pacnew") && t.contains("/etc/b.pacnew"),
        "{t}"
    );
    assert!(t.contains("+new line"), "{t}");
}

#[test]
fn service_results_render() {
    let mut a = post_app(full_facts(), vec!["sshd.service", "cups.service"]);
    post_mut(&mut a).service_results = vec![
        ("sshd.service".into(), true, "active".into()),
        ("cups.service".into(), false, "failed".into()),
    ];
    let t = text(&a, 130, 30);
    assert!(t.contains("✓ sshd.service active"), "{t}");
    assert!(t.contains("✗ cups.service failed"), "{t}");
}

#[test]
fn restart_results_stay_when_no_service_is_left() {
    let mut a = post_app(full_facts(), vec![]);
    let p = post_mut(&mut a);
    p.service_results = vec![("sshd.service".into(), true, "active".into())];
    p.rebuild_items();
    p.set_state(
        ItemKind::Services,
        ItemState::Done("Restarted 1 service(s)".into()),
    );
    let t = text(&a, 130, 30);
    assert!(
        t.contains("⚙ No services use old files now · Restarted 1 service(s)"),
        "{t}"
    );
    assert!(t.contains("✓ sshd.service active"), "{t}");
}

#[test]
fn nothing_else_to_do() {
    let a = post_app(
        PostFacts {
            kernel_reboot: false,
            hook_installed: true,
            pacnew: Ok(vec![]),
            cache: Ok(CacheDry::default()),
            new_orphans: vec![],
        },
        vec![],
    );
    let t = text(&a, 100, 20);
    assert!(t.contains("Nothing else to do."), "{t}");
}

#[test]
fn summary_renders_at_20x5() {
    let mut a = post_app(full_facts(), vec!["sshd.service", "iwd.service"]);
    assert!(text(&a, 20, 5).contains('⟳'));
    post_mut(&mut a).sel = 1;
    assert!(text(&a, 20, 5).contains('⚙'));
    for p in [
        Popup::ServicesPick {
            units: vec!["a".into()],
            checked: vec![false],
            sel: 0,
        },
        Popup::PacnewList {
            sel: 0,
            diff: Some("x".repeat(100)),
        },
        Popup::ConfirmPacnew {
            path: "/etc/x.pacnew".into(),
            action: PacnewAction::Replace,
            sensitive: true,
        },
        Popup::ConfirmCache,
        Popup::ConfirmReboot,
        Popup::ConfirmModulesHook,
    ] {
        a.popup = Some(p);
        let _ = render(&a, 20, 5);
    }
}

#[test]
fn network_note_wraps_instead_of_truncating() {
    let a = post_app(
        full_facts(),
        vec![
            "sshd.service",
            "NetworkManager.service",
            "bluetooth.service",
        ],
    );
    let t = text(&a, 80, 30);
    for w in "Restarting these mid-session can leave you without wifi or Bluetooth, so they pick up the update when you reboot."
        .split_whitespace()
    {
        assert!(t.contains(w), "missing {w:?}\n{t}");
    }
    assert!(
        t.contains("NetworkManager.service, bluetooth.service apply after reboot"),
        "{t}"
    );
}

#[test]
fn selected_block_stays_in_view() {
    let mut a = post_app(full_facts(), vec!["sshd.service", "cups.service"]);
    post_mut(&mut a).service_results = (0..5)
        .map(|i| (format!("unit{i}.service"), true, "active".to_string()))
        .collect();
    post_mut(&mut a).sel = 1;
    let t = text(&a, 80, 14);
    for i in 0..5 {
        assert!(t.contains(&format!("✓ unit{i}.service active")), "{t}");
    }
    // Later item selected on a short screen: its line is visible and the clipped rest is flagged.
    post_mut(&mut a).sel = 5;
    let t = text(&a, 80, 8);
    assert!(t.contains("kernel-modules-hook"), "{t}");
    post_mut(&mut a).sel = 0;
    let t = text(&a, 80, 8);
    assert!(t.contains("↓") && t.contains("more"), "{t}");
}

#[test]
fn more_than_three_services_show_remainder() {
    let a = post_app(
        full_facts(),
        vec![
            "a.service",
            "b.service",
            "c.service",
            "d.service",
            "e.service",
        ],
    );
    let t = text(&a, 130, 30);
    assert!(
        t.contains("⚙ 5 services use old files: a.service, b.service, c.service, (+2)"),
        "{t}"
    );
}

#[test]
fn pacnew_diff_scrolls_to_the_end() {
    let mut a = post_app(full_facts(), vec![]);
    let diff: String = (0..200).map(|i| format!("+line{i}\n")).collect();
    a.popup = Some(Popup::PacnewList {
        sel: 0,
        diff: Some(diff),
    });
    let t = text(&a, 80, 24);
    assert!(t.contains("+line0") && !t.contains("+line199"), "{t}");
    for _ in 0..40 {
        a.handle_key(key(crossterm::event::KeyCode::PageDown));
        let _ = render(&a, 80, 24);
    }
    assert!(text(&a, 80, 24).contains("+line199"));
    a.handle_key(key(crossterm::event::KeyCode::Esc));
    assert!(matches!(
        a.popup,
        Some(Popup::PacnewList { diff: None, .. })
    ));
}
