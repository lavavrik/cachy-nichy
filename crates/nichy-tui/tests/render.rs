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
        t.contains("Update 2 repo packages?") && t.contains("(held: mesa)"),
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

// ---- AUR and flatpak ----

use nichy_core::aur::{AurInfo, BuildSet, ReviewItem, ReviewKind};
use nichy_core::post::{FlatpakUpdate, ForeignUpdate};
use nichy_tui::review::ReviewState;

fn aur_upd(name: &str) -> ForeignUpdate {
    ForeignUpdate {
        name: name.into(),
        old: "1.0-1".into(),
        new: "1.2-1".into(),
    }
}

fn flat_upd(app: &str) -> FlatpakUpdate {
    FlatpakUpdate {
        app: app.into(),
        branch: "stable".into(),
        origin: "flathub".into(),
        old: "1.0".into(),
        new: "1.1".into(),
        installation: "system".into(),
    }
}

fn aur_info(name: &str) -> AurInfo {
    AurInfo {
        name: name.into(),
        base: name.into(),
        version: "1.2-1".into(),
        desc: Some(format!("{name} from the aur")),
        url: Some(format!("https://aur.example/{name}")),
        depends: vec![],
        make_depends: vec![],
        check_depends: vec![],
        maintainer: Some("alice".into()),
        // 2024-03-05 00:00:00 UTC
        last_modified: 1_709_596_800,
    }
}

fn foreign_app() -> App {
    let mut a = sample();
    a.aur = Some(Ok(vec![
        (aur_upd("yay-thing"), true),
        (aur_upd("paru-bin"), false),
    ]));
    a.flatpak = Some(Ok(vec![(flat_upd("org.gimp.GIMP"), true)]));
    a.aur_info.insert("yay-thing".into(), aur_info("yay-thing"));
    a
}

#[test]
fn aur_and_flatpak_sections() {
    let mut a = foreign_app();
    let t = text(&a, 120, 30);
    assert!(t.contains("── AUR (2) ──"), "{t}");
    assert!(t.contains("── Flatpak (1) ──"), "{t}");
    assert!(t.contains("[x] yay-thing  1.0-1 → 1.2-1"), "{t}");
    assert!(t.contains("[ ] paru-bin  1.0-1 → 1.2-1"), "{t}");
    assert!(t.contains("[x] org.gimp.GIMP (stable)  1.0 → 1.1"), "{t}");
    // Detail pane of the selected AUR row.
    a.sel = 4; // 3 repo + AUR header, then the first AUR row
    let t = text(&a, 120, 30);
    assert!(t.contains("yay-thing  1.0-1 → 1.2-1"), "{t}");
    assert!(t.contains("yay-thing from the aur"), "{t}");
    assert!(t.contains("From the AUR · maintainer alice"), "{t}");
    assert!(t.contains("Last updated 2024-03-05"), "{t}");
    assert!(t.contains("Upstream: https://aur.example/yay-thing"), "{t}");
    // Detail pane of the flatpak row.
    a.sel = 7;
    let t = text(&a, 120, 30);
    assert!(t.contains("org.gimp.GIMP  1.0 → 1.1"), "{t}");
    assert!(
        t.contains("Branch stable · from flathub · system install"),
        "{t}"
    );
}

#[test]
fn orphaned_and_held_aur_rows() {
    let mut a = foreign_app();
    a.holds.held.insert("paru-bin".into());
    let mut info = aur_info("yay-thing");
    info.maintainer = None;
    a.aur_info.insert("yay-thing".into(), info);
    a.sel = 4;
    let t = text(&a, 120, 30);
    assert!(t.contains("⏸ paru-bin  1.0-1 → 1.2-1"), "{t}");
    assert!(t.contains("From the AUR · orphaned"), "{t}");
}

#[test]
fn check_error_in_header() {
    let mut a = sample();
    a.aur = Some(Err("paru exploded".into()));
    a.flatpak = Some(Err("timed out after 60s".into()));
    let t = text(&a, 120, 30);
    assert!(t.contains("── AUR (0) ──"), "{t}");
    assert!(
        t.contains("Couldn't check AUR updates: paru exploded"),
        "{t}"
    );
    assert!(
        t.contains("Couldn't check flatpak updates: timed out after 60s"),
        "{t}"
    );
    // Repo rows still work.
    assert!(t.contains("★ linux-cachyos"), "{t}");
}

fn review_item(base: &str, kind: ReviewKind, files: &[(&str, &str)]) -> ReviewItem {
    ReviewItem {
        base: base.into(),
        commit: "abc123".into(),
        kind,
        files: files
            .iter()
            .map(|(n, t)| (n.to_string(), t.to_string()))
            .collect(),
        warning: None,
    }
}

fn review_app() -> App {
    let mut a = foreign_app();
    let mut r = ReviewState::new();
    let mut bs = BuildSet {
        targets: vec![aur_info("yay-thing")],
        new_deps: vec![aur_info("libdep")],
        needed_by: Default::default(),
        missing: vec![],
    };
    bs.needed_by
        .insert("libdep".into(), vec!["yay-thing".into()]);
    r.set_build_set(bs);
    a.screen = Screen::Review(r);
    a
}

fn review_mut(a: &mut App) -> &mut ReviewState {
    match &mut a.screen {
        Screen::Review(r) => r,
        _ => unreachable!(),
    }
}

#[test]
fn review_screen_diff_colours_and_footer() {
    let mut a = review_app();
    {
        let r = review_mut(&mut a);
        r.set_item(
            "yay-thing",
            Ok(review_item(
                "yay-thing",
                ReviewKind::Diff,
                &[("diff", "@@ -1 +1 @@\n-old line\n+new line\n context")],
            )),
        );
        r.set_item(
            "libdep",
            Ok(review_item(
                "libdep",
                ReviewKind::Full,
                &[("PKGBUILD", "x")],
            )),
        );
        r.approve(1).unwrap();
        r.drop_pkg(0);
    }
    let t = text(&a, 100, 24);
    assert!(t.contains(" Review AUR build files "), "{t}");
    assert!(t.contains("[✗] yay-thing"), "{t}");
    assert!(t.contains("[✓] libdep"), "{t}");
    assert!(t.contains("+new line"), "{t}");
    assert!(
        t.contains("a approve  x drop  A approve all  tab next file  enter build  esc back"),
        "{t}"
    );
    // Colours: `+` lines Ok, `-` lines Err.
    let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
    term.draw(|f| draw_at(f, &a, SystemTime::now(), Instant::now(), 0))
        .unwrap();
    let buf = term.backend().buffer().clone();
    let row_of = |needle: &str| {
        (0..24u16)
            .find(|&y| {
                (0..100u16)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap()
    };
    let col_of = |y: u16, needle: &str| {
        let line: Vec<String> = (0..100u16)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect();
        (0..100usize)
            .find(|&x| line[x..].concat().starts_with(needle))
            .unwrap() as u16
    };
    let (ym, yp) = (row_of("-old line"), row_of("+new line"));
    let fg = |y, n: &str| buf[(col_of(y, n), y)].fg;
    assert_eq!(
        fg(yp, "+new line"),
        a.theme.style(nichy_tui::theme::Token::Ok).fg.unwrap()
    );
    assert_eq!(
        fg(ym, "-old line"),
        a.theme.style(nichy_tui::theme::Token::Err).fg.unwrap()
    );
}

#[test]
fn review_shows_dependency_note() {
    let a = review_app();
    let t = text(&a, 100, 24);
    assert!(t.contains("libdep (new dependency of yay-thing)"), "{t}");
    assert!(t.contains("Fetching build files…"), "{t}");
}

#[test]
fn review_fetch_error_and_unneeded_approved_dep() {
    let mut a = review_app();
    {
        let r = review_mut(&mut a);
        r.set_item("yay-thing", Err("network down".into()));
        r.set_item(
            "libdep",
            Ok(review_item(
                "libdep",
                ReviewKind::Full,
                &[("PKGBUILD", "pkgname=libdep")],
            )),
        );
        r.approve(1).unwrap();
        r.drop_pkg(0);
        // drop_pkg(0) cascades only to dependents; libdep stays approved.
    }
    let t = text(&a, 120, 24);
    // A dim suffix on the same line; it may wrap at the line end.
    assert!(
        t.contains("libdep (new dependency of yay-thing) (approved,"),
        "{t}"
    );
    assert!(t.contains("needs it is being built)"), "{t}");
    review_mut(&mut a).sel = 0;
    let t = text(&a, 120, 24);
    assert!(
        t.contains("Couldn't fetch build files: network down"),
        "{t}"
    );
}

#[test]
fn review_warning_and_file_tabs() {
    let mut a = review_app();
    {
        let r = review_mut(&mut a);
        let mut it = review_item(
            "yay-thing",
            ReviewKind::Full,
            &[
                ("PKGBUILD", "pkgname=yay-thing"),
                ("foo.install", "post_install() {}"),
            ],
        );
        it.warning = Some("This repo has a .gitattributes that changes checkout.".into());
        r.set_item("yay-thing", Ok(it));
        r.file_idx = 1;
    }
    let t = text(&a, 120, 24);
    assert!(t.contains("This repo has a .gitattributes"), "{t}");
    assert!(t.contains("PKGBUILD"), "{t}");
    assert!(t.contains("post_install() {}"), "{t}");
    assert!(!t.contains("pkgname=yay-thing"), "{t}");
}

#[test]
fn review_text_is_sanitised() {
    let mut a = review_app();
    {
        let r = review_mut(&mut a);
        let mut it = review_item(
            "yay-thing",
            ReviewKind::Diff,
            &[("di\x1bff", "+evil \x1b[2J here\x07\n-gone\x1b[31m")],
        );
        it.warning = Some("warn\x1b[2J".into());
        r.set_item("yay-thing", Ok(it));
    }
    a.aur_info.get_mut("yay-thing").unwrap().desc = Some("d\x1b[2Jesc".into());
    let t = text(&a, 100, 24);
    assert!(t.contains("evil"), "{t}");
    assert!(!t.contains('\x1b') && !t.contains('\x07'), "{t:?}");
}

#[test]
fn aur_detail_text_is_sanitised() {
    let mut a = foreign_app();
    let mut info = aur_info("yay-thing");
    info.desc = Some("d\x1b[2Jesc\x07".into());
    info.maintainer = Some("m\x1b[31m".into());
    info.url = Some("u\x1b[0m".into());
    a.aur_info.insert("yay-thing".into(), info);
    a.sel = 4;
    let t = text(&a, 120, 30);
    assert!(t.contains("d [2Jesc"), "{t}");
    assert!(t.contains("maintainer m [31m"), "{t}");
    assert!(!t.contains('\x1b') && !t.contains('\x07'), "{t:?}");
}

#[test]
fn review_long_lines_wrap_not_hide() {
    let mut a = review_app();
    let long = format!("{}TAILMARK", "x".repeat(76));
    review_mut(&mut a).set_item(
        "yay-thing",
        Ok(review_item(
            "yay-thing",
            ReviewKind::Full,
            &[("PKGBUILD", &long)],
        )),
    );
    let t = text(&a, 80, 24);
    assert!(t.contains("TAILMARK"), "{t}");
}

#[test]
fn running_shows_aur_and_flatpak_rows() {
    let mut a = foreign_app();
    let mut rs = RunState::for_run(
        false,
        &["a".to_string(), "b".to_string()],
        &["x//y".to_string()],
    );
    {
        let p = rs.aur.as_mut().unwrap();
        p.done.push("a".into());
        p.current = Some("b".into());
        p.tail.push_back("building b\x1b[2J".into());
    }
    a.screen = Screen::Running(rs);
    let t = text(&a, 100, 30);
    assert!(t.contains("AUR ─ 1/2 ─ building b"), "{t}");
    assert!(t.contains("Flatpak ─ 0/1"), "{t}");
    assert!(t.contains("building b"), "{t}");
    assert!(!t.contains('\x1b'), "{t:?}");
    assert!(t.contains("step 5 of 6: building AUR packages"), "{t}");
    // Finished stages get a mark.
    if let Screen::Running(rs) = &mut a.screen {
        rs.aur.as_mut().unwrap().ok = Some(false);
        rs.aur.as_mut().unwrap().current = None;
        rs.flatpak.as_mut().unwrap().ok = Some(true);
        rs.flatpak.as_mut().unwrap().done.push("x".into());
    }
    let t = text(&a, 100, 30);
    assert!(t.contains("✗ AUR build failed"), "{t}");
    assert!(t.contains("Flatpak ─ 1/1 ✓"), "{t}");
}

#[test]
fn running_flatpak_pane_names_the_current_ref_then_the_check() {
    let mut a = foreign_app();
    let mut rs = RunState::for_run(false, &[], &["org.x.App//stable".to_string()]);
    rs.flatpak.as_mut().unwrap().current = Some("org.x.App//stable".into());
    a.screen = Screen::Running(rs);
    let t = text(&a, 100, 30);
    assert!(
        t.contains("Flatpak ─ 0/1 ─ updating org.x.App//stable"),
        "{t}"
    );
    // flatpak has exited; the fresh check runs before the stage ends.
    a.begin_flatpak_check();
    let t = text(&a, 100, 30);
    assert!(
        t.contains("Flatpak ─ 0/1 ─ checking what was updated…"),
        "{t}"
    );
}

#[test]
fn repo_only_run_has_no_foreign_rows() {
    let mut a = sample();
    a.screen = Screen::Running(RunState::new());
    let t = text(&a, 100, 30);
    assert!(!t.contains("AUR ─") && !t.contains("Flatpak ─"), "{t}");
    assert!(t.contains("of 4"), "{t}");
}

#[test]
fn run_paru_item() {
    let mut a = sample();
    let mut post = PostState {
        run_paru: Some(vec!["foo".into(), "bar".into()]),
        ..Default::default()
    };
    post.rebuild_items();
    a.screen = Screen::Done(DoneState {
        ok: true,
        post,
        ..Default::default()
    });
    let t = text(&a, 100, 24);
    assert!(
        t.contains("▶ Run paru in the terminal to finish foo bar"),
        "{t}"
    );
}

#[test]
fn confirm_popup_names_every_source() {
    let mut a = foreign_app();
    a.popup = Some(Popup::ConfirmUpdate);
    let t = text(&a, 100, 24);
    assert!(
        t.contains("Update 2 repo packages, 1 AUR, 1 flatpak?"),
        "{t}"
    );
}

#[test]
fn cant_stop_text_follows_the_stage() {
    let mut rs = RunState::for_run(false, &["a".to_string()], &["x//y".to_string()]);
    assert_eq!(
        rs.cant_stop_text(),
        "Can't stop now: AUR packages are being built. Wait for this step to finish."
    );
    rs.foreign_stage = Some(nichy_tui::run_state::ForeignStage::Flatpak);
    assert_eq!(
        rs.cant_stop_text(),
        "Can't stop now: flatpaks are being updated. Wait for this step to finish."
    );
    rs.foreign_stage = None;
    assert_eq!(rs.cant_stop_text(), CANT_STOP_MESSAGE);

    let mut a = foreign_app();
    let mut rs = RunState::for_run(false, &["a".to_string()], &[]);
    rs.stage = Stage::Done;
    a.screen = Screen::Running(rs);
    a.popup = Some(Popup::CantStop);
    let t = text(&a, 100, 24);
    assert!(t.contains("AUR packages are being built"), "{t}");
    assert!(!t.contains(CANT_STOP_MESSAGE), "{t}");
}

#[test]
fn renders_small() {
    let mut a = foreign_app();
    for sel in [0, 3, 4, 7] {
        a.sel = sel;
        let _ = render(&a, 20, 5);
        let _ = render(&a, 1, 1);
        let _ = render(&a, 60, 12);
    }
    let mut r = review_app();
    review_mut(&mut r).set_item(
        "yay-thing",
        Ok(review_item(
            "yay-thing",
            ReviewKind::Full,
            &[("PKGBUILD", "a\nb\nc")],
        )),
    );
    for (w, h) in [(20, 5), (1, 1), (60, 12), (30, 8), (120, 40)] {
        let _ = render(&r, w, h);
    }
    let mut rs = RunState::for_run(true, &["a".to_string()], &["x//y".to_string()]);
    rs.aur.as_mut().unwrap().current = Some("a".into());
    a.screen = Screen::Running(rs);
    for (w, h) in [(20, 5), (1, 1), (60, 12), (100, 40)] {
        let _ = render(&a, w, h);
    }
}

#[test]
fn done_screen_shows_aur_and_flatpak_failures() {
    use nichy_tui::run_state::StageProg;
    let mut a = post_app(full_facts(), vec![]);
    let failed = |lines: &[&str]| StageProg {
        total: 1,
        ok: Some(false),
        tail: lines.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    if let Screen::Done(d) = &mut a.screen {
        d.aur = Some(failed(&["error: build\x1b[2J broke"]));
        d.flatpak = Some(failed(&["error: no space left"]));
    }
    let t = text(&a, 100, 30);
    assert!(t.contains("✗ AUR build failed"), "{t}");
    assert!(t.contains("error: build [2J broke"), "{t}");
    assert!(!t.contains('\x1b'), "{t:?}");
    assert!(t.contains("✗ Flatpak update failed"), "{t}");
    assert!(t.contains("error: no space left"), "{t}");
    // The summary still shows.
    assert!(t.contains(".pacnew"), "{t}");
}

#[test]
fn review_keys_switch_files_and_scroll_clamps() {
    use crossterm::event::KeyCode;
    let mut a = review_app();
    let body: String = (0..60).map(|i| format!("line{i}\n")).collect();
    review_mut(&mut a).set_item(
        "yay-thing",
        Ok(review_item(
            "yay-thing",
            ReviewKind::Full,
            &[("PKGBUILD", &body), ("second.install", "second file text")],
        )),
    );
    let _ = text(&a, 100, 20);
    for _ in 0..10 {
        a.handle_key(key(KeyCode::PageDown));
        let _ = text(&a, 100, 20);
    }
    let t = text(&a, 100, 20);
    assert!(t.contains("line59"), "{t}");
    assert!(!t.contains("line0\n") && !t.contains("line1 "), "{t}");
    assert!(review_mut(&mut a).scroll <= review_mut(&mut a).max_scroll.get());
    a.handle_key(key(KeyCode::Tab));
    let t = text(&a, 100, 20);
    assert!(t.contains("second file text"), "{t}");
    assert!(!t.contains("line59"), "{t}");
    assert_eq!(review_mut(&mut a).scroll, 0);
}

#[test]
fn done_failure_tail_is_capped_and_keeps_indentation() {
    use nichy_tui::run_state::StageProg;
    let mut a = post_app(full_facts(), vec![]);
    let mut tail: Vec<String> = (0..19).map(|i| format!("log line {i}")).collect();
    tail.push("   |     ^^^^ expected".into());
    if let Screen::Done(d) = &mut a.screen {
        d.aur = Some(StageProg {
            total: 1,
            ok: Some(false),
            tail: tail.into(),
            ..Default::default()
        });
    }
    let t = text(&a, 80, 16);
    assert!(t.contains("✗ AUR build failed"), "{t}");
    assert!(t.contains("earlier lines (l shows the full log)"), "{t}");
    assert!(t.contains("   |     ^^^^ expected"), "{t}");
    assert!(!t.contains("log line 0 "), "{t}");
    for s in ["Reboot to start", ".pacnew", "Package cache"] {
        assert!(t.contains(s), "{s} {t}");
    }
}

fn both_failed_app(facts: PostFacts) -> App {
    use nichy_tui::run_state::StageProg;
    let mut a = post_app(facts, vec![]);
    let stage = |tag: &str| StageProg {
        total: 1,
        ok: Some(false),
        error: Some(format!("{tag} stage error")),
        tail: (0..20).map(|i| format!("{tag} log {i}")).collect(),
        ..Default::default()
    };
    if let Screen::Done(d) = &mut a.screen {
        d.aur = Some(stage("aur"));
        d.flatpak = Some(stage("flat"));
        d.error = Some("run error one\nrun error two".into());
    }
    a
}

fn kernel_only() -> PostFacts {
    PostFacts {
        kernel_reboot: true,
        hook_installed: true,
        pacnew: Ok(vec![]),
        cache: Ok(CacheDry {
            candidates: 0,
            bytes: 0,
        }),
        new_orphans: vec![],
    }
}

#[test]
fn both_failures_never_squeeze_the_summary() {
    for h in [6u16, 7, 8, 10, 12, 16, 24] {
        let a = both_failed_app(kernel_only());
        let rows = render(&a, 80, h);
        let t = rows.join("\n");
        // Title row and footer row surround the body.
        let body = usize::from(h) - 2;
        let first = rows
            .iter()
            .position(|r| r.contains("System updated") || r.contains("Update failed"))
            .unwrap();
        let summary_at = rows
            .iter()
            .position(|r| r.contains("After the update") || r.contains("Reboot to start"))
            .unwrap_or_else(|| panic!("no summary at h={h}\n{t}"));
        assert!(
            rows[summary_at..]
                .iter()
                .any(|r| r.contains("Reboot to start")),
            "h={h}\n{t}"
        );
        assert!(
            summary_at - first <= body / 2 + usize::from(summary_at - first == 0),
            "h={h} block {} > {}\n{t}",
            summary_at - first,
            body / 2
        );
    }
}

#[test]
fn both_failures_block_layout_at_80x16() {
    let a = both_failed_app(kernel_only());
    let rows = render(&a, 80, 16);
    let body: Vec<&str> = rows[1..].iter().map(|r| r.trim_end()).collect();
    let t = body.join("\n");
    // Body 14, B = 7: head, then 6 shared rows: 2 headers, 2 stage errors, 2 run
    // errors (priority order); the tails get nothing; the summary pane follows.
    assert_eq!(body[0], " ✓ System updated: 1 packages", "{t}");
    assert_eq!(body[1], " run error one", "{t}");
    assert_eq!(body[2], " run error two", "{t}");
    assert_eq!(body[3], " ✗ AUR build failed", "{t}");
    assert_eq!(body[4], " aur stage error", "{t}");
    assert_eq!(body[5], " ✗ Flatpak update failed", "{t}");
    assert_eq!(body[6], " flat stage error", "{t}");
    assert!(body[7].starts_with("┌ After the update"), "{t}");
    assert!(t.contains("Reboot to start"), "{t}");
}

#[test]
fn skipped_aur_stage_is_info_not_failure() {
    use nichy_tui::run_state::StageProg;
    let msg = "Nothing left to build: every picked AUR package was dropped.";
    let skipped = StageProg {
        total: 1,
        ok: Some(true),
        skipped: Some(msg.into()),
        ..Default::default()
    };
    let mut a = foreign_app();
    let mut rs = RunState::for_run(false, &["d".to_string()], &[]);
    rs.aur = Some(skipped.clone());
    a.screen = Screen::Running(rs);
    let t = text(&a, 100, 30);
    assert!(t.contains("AUR ─ skipped"), "{t}");
    assert!(t.contains("Nothing left to build"), "{t}");
    assert!(!t.contains('✗'), "{t}");

    a.screen = Screen::Done(DoneState {
        ok: true,
        aur: Some(skipped),
        notes: vec![msg.into()],
        ..Default::default()
    });
    let t = text(&a, 100, 30);
    assert!(t.contains(msg), "{t}");
    assert!(!t.contains("AUR build failed") && !t.contains('✗'), "{t}");
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| draw_at(f, &a, SystemTime::now(), Instant::now(), 0))
        .unwrap();
    let buf = term.backend().buffer().clone();
    let y = (0..30u16)
        .find(|&y| {
            (0..100u16)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .contains("Nothing left")
        })
        .unwrap();
    let x = (0..100u16).find(|&x| buf[(x, y)].symbol() == "N").unwrap();
    assert_eq!(
        buf[(x, y)].fg,
        a.theme.style(nichy_tui::theme::Token::Info).fg.unwrap()
    );
}

#[test]
fn confirm_stop_popup_texts() {
    use nichy_tui::run_state::ForeignStage;
    let mut a = foreign_app();
    a.screen = Screen::Running(RunState::for_run(
        false,
        &["a".to_string()],
        &["x//y".to_string()],
    ));
    a.popup = Some(Popup::ConfirmStop {
        stage: ForeignStage::Aur,
    });
    let t = text(&a, 100, 24);
    assert!(
        t.contains("Stop the AUR build? Packages already installed stay installed."),
        "{t}"
    );
    assert!(t.contains("y yes") && t.contains("esc no"), "{t}");
    a.popup = Some(Popup::ConfirmStop {
        stage: ForeignStage::Flatpak,
    });
    let t = text(&a, 100, 24);
    assert!(t.contains("Stop the flatpak update?"), "{t}");
    let _ = render(&a, 20, 5);
}

#[test]
fn held_aur_package_pulled_in_as_a_dependency_is_marked() {
    let mut a = review_app();
    a.holds.held.insert("libdep".into());
    a.holds.held.insert("yay-thing".into());
    let t = text(&a, 120, 24);
    assert!(
        t.contains("libdep (held) (new dependency of yay-thing)"),
        "{t}"
    );
    // Only a dependency gets the mark; a picked target's hold is the user's own call.
    assert!(!t.contains("yay-thing (held)"), "{t}");
}

#[test]
fn suggestions_render_in_list() {
    let mut a = post_app(full_facts(), vec![]);
    post_mut(&mut a).pacnew_suggest = [
        (
            "/etc/a.pacnew".to_string(),
            "keep yours: it is generated by foo".to_string(),
        ),
        ("/etc/b.pacnew".to_string(), "review the diff".to_string()),
    ]
    .into();
    post_mut(&mut a)
        .changed_this_session
        .insert("/etc/a".to_string());
    a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
    let t = text(&a, 120, 30);
    assert!(
        t.contains("/etc/a.pacnew  — keep yours: it is generated by foo"),
        "{t}"
    );
    assert!(t.contains("/etc/b.pacnew  — review the diff"), "{t}");
    // /etc/a is changed but its .pacnew is still pending: listed once, undo on that row.
    assert!(!t.contains("Changed this session"), "{t}");
    assert!(t.contains("u undo"), "{t}");
    a.popup = Some(Popup::PacnewList { sel: 1, diff: None });
    assert!(!text(&a, 120, 30).contains("u undo"));
}

#[test]
fn changed_section_renders_and_is_selectable() {
    let mut a = post_app(full_facts(), vec![]);
    post_mut(&mut a)
        .changed_this_session
        .insert("/etc/z".to_string());
    a.popup = Some(Popup::PacnewList { sel: 2, diff: None });
    let t = text(&a, 120, 30);
    assert!(t.contains("Changed this session"), "{t}");
    assert!(t.contains("/etc/z  — changed (u to undo)"), "{t}");
    assert!(t.contains("u undo"), "{t}");
    // Only the keys that do something on a changed row.
    for k in ["j/k move", "d diff", "r replace", "x delete", "m merge"] {
        assert!(!t.contains(k), "{k}: {t}");
    }
    assert!(t.contains("esc close"), "{t}");
}

// ---- cleanup view ----

use nichy_core::cleanup::{Candidate, CleanupFacts};

fn cand(name: &str, cascade: &[&str], optional_for: &[&str], protected: bool) -> Candidate {
    Candidate {
        name: name.into(),
        desc: format!("{name} desc"),
        size: 2048,
        cascade: cascade.iter().map(|s| s.to_string()).collect(),
        cascade_size: 1024 * cascade.len() as u64,
        optional_for: optional_for.iter().map(|s| s.to_string()).collect(),
        protected,
        blocked_by: None,
    }
}

fn cleanup_app() -> App {
    let mut a = App::new(
        Theme::detect(ThemeChoice::Dark, &|_| None),
        Holds::default(),
    );
    a.set_updates(vec![]);
    a.handle_key(key(crossterm::event::KeyCode::Char('c')));
    a.set_cleanup_facts(CleanupFacts {
        orphans: vec![
            cand("alpha", &["libx", "liby"], &[], false),
            cand("beta", &[], &[], false),
            cand("linux-firmware", &[], &[], true),
        ],
        optional_only: vec![cand("gamma", &[], &["foo", "bar"], false)],
        cache: Ok(CacheDry {
            candidates: 3,
            bytes: 5 * 1024 * 1024,
        }),
        flatpak_unused: Some(Ok(vec!["org.a.Runtime".into(), "org.b.Runtime".into()])),
        sizes: Default::default(),
    });
    a
}

fn cleanup_mut(a: &mut App) -> &mut nichy_tui::cleanup::CleanupState {
    match &mut a.screen {
        Screen::Cleanup(c) => c,
        _ => panic!("not cleanup"),
    }
}

#[test]
fn rows_render_with_markers() {
    let mut a = cleanup_app();
    cleanup_mut(&mut a).selected.insert("beta".into());
    let t = text(&a, 100, 30);
    assert!(t.contains("[ ] alpha  2.0 KiB  alpha desc"), "{t}");
    assert!(t.contains("[x] beta"), "{t}");
    // The test buffer pads the wide glyph with a blank cell.
    let lock = t.lines().find(|l| l.contains("linux-firmware")).unwrap();
    let alpha = t.lines().find(|l| l.contains("[ ] alpha")).unwrap();
    assert!(lock.starts_with("│ 🔒"), "{lock}");
    // Drop the blank cell the buffer adds after the wide glyph, then compare columns.
    let norm = lock.replacen("🔒  ", "🔒 ", 1);
    let col = |l: &str, n: &str| unicode_width::UnicodeWidthStr::width(&l[..l.find(n).unwrap()]);
    assert_eq!(col(&norm, "linux-firmware"), col(alpha, "alpha"), "{t}");
    assert!(t.contains("[ ] gamma"), "{t}");
    assert!(t.contains(" · optional for foo, bar"), "{t}");
    assert!(t.contains("⌫ 5.0 MiB can be freed (3 packages)"), "{t}");
    assert!(
        t.contains("2 runtimes no app uses: org.a.Runtime, org.b.Runtime"),
        "{t}"
    );
    assert!(t.contains("space select"), "{t}");
    assert!(t.contains("k keep"), "{t}");
}

#[test]
fn cascade_detail() {
    let mut a = cleanup_app();
    let t = text(&a, 100, 30);
    assert!(
        t.contains("Removing it also removes: libx, liby (4.0 KiB)"),
        "{t}"
    );
    cleanup_mut(&mut a).sel = 2; // beta
    let t = text(&a, 100, 30);
    assert!(t.contains("Nothing else goes with it."), "{t}");
    assert!(!t.contains("libx"), "{t}");
}

#[test]
fn blocked_row_renders_like_protected() {
    let mut a = cleanup_app();
    let c = cleanup_mut(&mut a);
    let mut f = c.facts.take().unwrap();
    f.orphans[1].blocked_by = Some("sudo\x1b".into());
    c.set_facts(f);
    cleanup_mut(&mut a).sel = 2; // beta
    let t = text(&a, 100, 30);
    let row = t.lines().find(|l| l.contains("beta")).unwrap();
    assert!(row.starts_with("│ 🔒"), "{t}");
    assert!(
        t.contains("Removing it would also take sudo , which is protected."),
        "{t}"
    );
    assert!(!t.contains('\x1b'));
    // Not selectable: no space hint; keeping it is still fine.
    let f = footer(&a);
    assert!(!f.contains("space select") && f.contains("k keep"), "{f}");
}

#[test]
fn failed_scan_replaces_the_loading_line() {
    let mut a = App::new(
        Theme::detect(ThemeChoice::Dark, &|_| None),
        Holds::default(),
    );
    a.set_updates(vec![]);
    a.handle_key(key(crossterm::event::KeyCode::Char('c')));
    assert!(text(&a, 100, 30).contains("Looking for things to clean up…"));
    a.set_cleanup_scan_error("bad\x1b[31m db".into());
    let t = text(&a, 100, 30);
    assert!(
        t.contains("Couldn't scan for things to clean up: bad [31m db"),
        "{t}"
    );
    assert!(!t.contains("Looking for things"), "{t}");
    assert!(!t.contains('\x1b'));
    assert!(footer(&a).contains("r retry"), "{}", footer(&a));
}

#[test]
fn cant_stop_on_cleanup_names_the_removal() {
    let mut a = cleanup_app();
    a.popup = Some(Popup::CantStop);
    let t = text(&a, 140, 30);
    assert!(t.contains("packages are being removed"), "{t}");
    assert!(!t.contains(CANT_STOP_MESSAGE), "{t}");
}

#[test]
fn confirm_remove_lists_all() {
    let mut a = cleanup_app();
    a.popup = Some(Popup::ConfirmRemove {
        names: vec!["alpha".into()],
        all: vec!["alpha".into(), "libx".into(), "liby".into()],
        size: 4096,
        size_exact: true,
        optional: vec![("liby".into(), vec!["foo\x1b".into(), "bar".into()])],
    });
    let t = text(&a, 100, 30);
    assert!(t.contains("Remove 3 packages (4.0 KiB)?"), "{t}");
    assert!(t.contains("liby is optional for foo , bar"), "{t}");
    assert!(!t.contains('\x1b'));
    for n in ["alpha", "libx", "liby"] {
        assert!(t.contains(n), "{n}: {t}");
    }
    assert!(
        t.contains("A snapshot is taken first if snap-pac is installed."),
        "{t}"
    );
    a.popup = Some(Popup::ConfirmRemove {
        names: vec![],
        all: vec!["alpha".into()],
        size: 4096,
        size_exact: false,
        optional: vec![],
    });
    let t = text(&a, 100, 30);
    assert!(t.contains("Remove 1 packages (at least 4.0 KiB)?"), "{t}");
    a.popup = Some(Popup::ConfirmFlatpakUnused {
        ids: vec!["org.a.Runtime".into()],
    });
    let t = text(&a, 100, 30);
    assert!(t.contains("org.a.Runtime"), "{t}");
}

#[test]
fn busy_line_and_untrusted_text() {
    let mut a = cleanup_app();
    cleanup_mut(&mut a).op = Some(nichy_tui::cleanup::CleanupOp::Cache);
    assert!(text(&a, 100, 30).contains("Cleaning the cache…"));
    cleanup_mut(&mut a).op = Some(nichy_tui::cleanup::CleanupOp::Flatpak);
    assert!(text(&a, 100, 30).contains("Removing unused flatpaks…"));
    let mut a = cleanup_app();
    if let Some(f) = &mut cleanup_mut(&mut a).facts {
        f.orphans[1].desc = "bad\x1b[31mred".into();
    }
    let t = text(&a, 100, 30);
    assert!(!t.contains('\x1b'), "{t:?}");
}

#[test]
fn updates_footer_has_cleanup() {
    let a = sample();
    assert!(text(&a, 100, 30).contains("c cleanup"));
}

#[test]
fn cleanup_renders_small() {
    let mut a = cleanup_app();
    for (w, h) in [(20, 5), (1, 1), (40, 8), (60, 12)] {
        render(&a, w, h);
    }
    a.popup = Some(Popup::ConfirmRemove {
        names: vec![],
        all: (0..50).map(|i| format!("pkg{i}")).collect(),
        size: 1,
        size_exact: true,
        optional: vec![],
    });
    render(&a, 20, 5);
    render(&a, 50, 12);
}

fn footer(a: &App) -> String {
    render(a, 100, 30).last().unwrap().clone()
}

fn count_text(a: &App) -> String {
    text(a, 100, 30)
}

#[test]
fn scan_errors_are_shown_and_block_empty_state() {
    let mut a = cleanup_app();
    if let Some(f) = &mut cleanup_mut(&mut a).facts {
        f.orphans.clear();
        f.optional_only.clear();
        f.cache = Err("pacman\x1b broke".into());
        f.flatpak_unused = Some(Err("no flatpak".into()));
    }
    let c = cleanup_mut(&mut a);
    let f = c.facts.take().unwrap();
    c.set_facts(f);
    let t = count_text(&a);
    assert!(
        t.contains("Couldn't check the package cache: pacman  broke"),
        "{t}"
    );
    assert!(
        t.contains("Couldn't check unused flatpaks: no flatpak"),
        "{t}"
    );
    assert!(!t.contains("Nothing to clean up."), "{t}");
    let warn = t.find("Couldn't check the package cache").unwrap();
    assert!(
        warn < t.find("Couldn't check unused flatpaks").unwrap(),
        "{t}"
    );
    assert!(!t.contains('\x1b'));
    // No failure and nothing found: the empty state.
    let c = cleanup_mut(&mut a);
    let mut f = c.facts.take().unwrap();
    f.cache = Ok(CacheDry {
        candidates: 0,
        bytes: 0,
    });
    f.flatpak_unused = None;
    c.set_facts(f);
    assert!(count_text(&a).contains("Nothing to clean up."));
}

#[test]
fn selected_row_stays_visible_in_long_list() {
    let mut a = cleanup_app();
    let c = cleanup_mut(&mut a);
    let mut f = c.facts.take().unwrap();
    f.orphans = (0..30)
        .map(|i| cand(&format!("pkg{i:02}"), &[], &[], false))
        .collect();
    f.cache = Err("x".into());
    c.set_facts(f);
    let c = cleanup_mut(&mut a);
    c.sel = c
        .rows
        .iter()
        .position(|r| matches!(r, nichy_tui::cleanup::Row::Orphan(29)))
        .unwrap();
    for h in [8, 5] {
        let t = text(&a, 100, h);
        assert!(t.contains("pkg29"), "{h}: {t}");
    }
    assert!(!text(&a, 100, 8).contains("pkg00"));
}

#[test]
fn cleanup_footer_follows_the_row() {
    let mut a = cleanup_app();
    let at = |a: &mut App, i: usize| cleanup_mut(a).sel = i;
    at(&mut a, 3); // protected
    let f = footer(&a);
    assert!(
        !f.contains("space select") && !f.contains("k keep") && f.contains("esc back"),
        "{f}"
    );
    at(&mut a, 7); // cache
    let f = footer(&a);
    assert!(f.contains("enter remove") && !f.contains("space"), "{f}");
    cleanup_mut(&mut a).kept_this_session.insert("zed".into());
    cleanup_mut(&mut a).rebuild();
    let c = cleanup_mut(&mut a);
    c.sel = c.rows.len() - 1;
    let f = footer(&a);
    assert!(f.contains("u undo") && !f.contains("enter"), "{f}");
    at(&mut a, 1);
    assert!(!footer(&a).contains("enter remove"));
    cleanup_mut(&mut a).selected.insert("alpha".into());
    let f = footer(&a);
    assert!(
        f.contains("enter remove") && f.contains("(1 selected)"),
        "{f}"
    );
}

#[test]
fn busy_line_remove_and_keep() {
    use nichy_tui::cleanup::CleanupOp;
    let mut a = cleanup_app();
    cleanup_mut(&mut a).op = Some(CleanupOp::Remove(vec!["alpha".into()]));
    assert!(text(&a, 100, 30).contains("Removing…"));
    cleanup_mut(&mut a).op = Some(CleanupOp::Keep(vec!["alpha".into()]));
    assert!(text(&a, 100, 30).contains("Keeping…"));
}

#[test]
fn scan_errors_come_before_the_first_group() {
    let mut a = cleanup_app();
    let c = cleanup_mut(&mut a);
    let mut f = c.facts.take().unwrap();
    f.cache = Err("boom".into());
    f.flatpak_unused = Some(Err("nope".into()));
    c.set_facts(f);
    let t = text(&a, 100, 30);
    let header = t.find("No longer needed").unwrap();
    assert!(
        t.find("Couldn't check the package cache: boom").unwrap() < header,
        "{t}"
    );
    assert!(
        t.find("Couldn't check unused flatpaks: nope").unwrap() < header,
        "{t}"
    );
}
