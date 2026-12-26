//! The wizard driven by keys, drawn on an in-memory terminal.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::bail;
use ratatui::backend::TestBackend;

use super::*;
use crate::registry::Credentials;
use crate::setup::tests::{ubuntu, zone};

const TOKEN: &str = "cf-secret-token";
const PASSWORD: &str = "correct horse battery";

fn zones(token: &str) -> Result<Vec<Zone>> {
    match token {
        "two" => Ok(vec![
            zone(),
            Zone {
                id: "z2".into(),
                name: "example.org".into(),
                account_id: "a1".into(),
            },
        ]),
        TOKEN => Ok(vec![zone()]),
        "none" => Ok(Vec::new()),
        _ => bail!("Cloudflare does not accept this token"),
    }
}

fn succeed(plan: Plan, emit: &(dyn Fn(Event) + Send + Sync)) -> Outcome {
    for step in plan.steps() {
        emit(Event::Started(step));
        emit(Event::Log(step, "working\ton it".into()));
        emit(Event::Finished(step));
    }
    let outcome = Outcome {
        ok: true,
        registry_credentials: plan.registry.map(|_| Credentials {
            username: "ci".into(),
            password: "shown-only-once".into(),
        }),
        notes: vec!["Restart the server to finish installing updates: sudo reboot".into()],
    };
    emit(Event::Done(outcome.clone()));
    outcome
}

fn stumble(plan: Plan, emit: &(dyn Fn(Event) + Send + Sync)) -> Outcome {
    let step = plan.steps()[0];
    emit(Event::Started(step));
    emit(Event::Failed(step, "could not reach the mirror".into()));
    let outcome = Outcome {
        notes: vec!["Setup stopped.".into()],
        ..Outcome::default()
    };
    emit(Event::Done(outcome.clone()));
    outcome
}

fn wizard(start: Start, dry_run: bool) -> Wizard {
    Wizard::new(
        ubuntu(),
        AppConfig::default(),
        start,
        dry_run,
        Backend {
            verify: zones,
            execute: succeed,
        },
    )
}

fn press(w: &mut Wizard, code: KeyCode) -> Option<Exit> {
    w.on_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl_c(w: &mut Wizard) -> Option<Exit> {
    w.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
}

fn enter(w: &mut Wizard) {
    assert!(press(w, KeyCode::Enter).is_none(), "the wizard ended");
}

fn type_text(w: &mut Wizard, text: &str) {
    for c in text.chars() {
        assert!(press(w, KeyCode::Char(c)).is_none());
    }
}

/// Let background work finish.
fn settle(w: &mut Wizard) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.checking.is_some() || w.page == Page::Running {
        assert!(Instant::now() < deadline, "background work never finished");
        w.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn draw(w: &mut Wizard, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| w.render(f)).unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .chunks(width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>() + "\n")
        .collect()
}

/// Every one of `texts` is on the screen at 80x24.
fn shows(w: &mut Wizard, texts: &[&str]) -> String {
    let screen = draw(w, 80, 24);
    if std::env::var_os("SHOW_SCREENS").is_some() {
        println!("{screen}");
    }
    for text in texts {
        assert!(screen.contains(text), "missing {text:?}:\n{screen}");
    }
    screen
}

/// Answer everything up to the review, installing all parts.
fn to_review(w: &mut Wizard) {
    enter(w); // updates and Docker
    type_text(w, TOKEN);
    enter(w);
    settle(w);
    enter(w); // hooks.example.com
    type_text(w, PASSWORD);
    enter(w);
    type_text(w, PASSWORD);
    enter(w);
    type_text(w, "admin");
    enter(w);
    type_text(w, " ");
    for _ in 0..5 {
        press(w, KeyCode::Tab);
    }
    assert_eq!(w.page, Page::Registry);
    enter(w);
    assert_eq!(w.page, Page::Review, "{:?}", w.error);
}

#[test]
fn every_page_fits_80_by_24() {
    let mut w = wizard(Start::Chooser { port: 29992 }, false);
    shows(
        &mut w,
        &["Browser", "127.0.0.1:29992", "Terminal", "enter continue"],
    );
    type_text(&mut w, "t");
    shows(
        &mut w,
        &[
            "Step 1 of 6",
            "Ubuntu 24.04 LTS",
            "[x] Install all system updates now",
            "[x] Install Docker",
            "[x] Install security updates automatically",
            "[ ] Restart the server by itself",
        ],
    );
    for _ in 0..3 {
        press(&mut w, KeyCode::Tab);
    }
    type_text(&mut w, " ");
    shows(&mut w, &["Restart time", "04:00", "space toggle"]);
    enter(&mut w);

    shows(
        &mut w,
        &[
            "Step 2 of 6",
            "Cloudflare Tunnel > Edit",
            "Zone > DNS > Edit",
            "Zone > Zone > Read",
            TOKEN_URL,
            "blank to skip",
            "API token",
        ],
    );
    type_text(&mut w, TOKEN);
    let screen = shows(&mut w, &["•••••"]);
    assert!(!screen.contains(TOKEN));
    enter(&mut w);
    shows(&mut w, &["Checking the token", "esc cancel"]);
    settle(&mut w);

    shows(&mut w, &["Step 3 of 6", "hooks.example.com"]);
    enter(&mut w);
    shows(&mut w, &["Step 4 of 6", "Password again", "Public address"]);
    type_text(&mut w, PASSWORD);
    let screen = shows(&mut w, &["•••••"]);
    assert!(!screen.contains(PASSWORD));
    enter(&mut w);
    type_text(&mut w, PASSWORD);
    enter(&mut w);
    type_text(&mut w, "admin");
    enter(&mut w);

    shows(&mut w, &["Step 5 of 6", "[ ] Install a registry"]);
    type_text(&mut w, " ");
    shows(
        &mut w,
        &[
            "registry.example.com",
            "5443",
            "Email",
            "[x] Follow this server's IP address",
            "Updates the DNS record",
        ],
    );
    for _ in 0..5 {
        press(&mut w, KeyCode::BackTab);
    }
    enter(&mut w);

    let screen = shows(
        &mut w,
        &[
            "Step 6 of 6",
            "Update the operating system",
            "https://hooks.example.com",
            "https://admin.example.com",
            "registry.example.com:5443",
            "Press Enter to start",
        ],
    );
    assert!(!screen.contains(TOKEN) && !screen.contains(PASSWORD));

    enter(&mut w);
    shows(&mut w, &["Setting up", "Output", "Install Docker"]);
    settle(&mut w);
    shows(
        &mut w,
        &[
            "This server is set up",
            "registry.example.com:5443",
            "shown-only-once",
            "Save this password now",
            "sudo reboot",
        ],
    );
}

#[test]
fn every_page_draws_in_a_tiny_terminal() {
    for (width, height) in [(1, 1), (12, 4), (40, 10), (200, 60)] {
        let mut w = wizard(Start::Chooser { port: 1 }, true);
        for page in [
            Page::Chooser,
            Page::System,
            Page::Token,
            Page::Zone,
            Page::Hooks,
            Page::Admin,
            Page::Registry,
            Page::Review,
        ] {
            w.go(page);
            w.registry = true;
            draw(&mut w, width, height);
        }
        let mut w = wizard(Start::Questions, false);
        to_review(&mut w);
        enter(&mut w);
        draw(&mut w, width, height);
        w.leaving = true;
        draw(&mut w, width, height);
        settle(&mut w);
        draw(&mut w, width, height);
    }
}

#[test]
fn the_chooser_leads_to_the_browser_or_the_questions() {
    let mut w = wizard(Start::Chooser { port: 1 }, false);
    assert!(matches!(press(&mut w, KeyCode::Enter), Some(Exit::Browser)));
    let mut w = wizard(Start::Chooser { port: 1 }, false);
    press(&mut w, KeyCode::Down);
    enter(&mut w);
    assert_eq!(w.page, Page::System);
    press(&mut w, KeyCode::Esc);
    assert_eq!(w.page, Page::Chooser);
    assert!(matches!(press(&mut w, KeyCode::Esc), Some(Exit::Cancelled)));
}

#[test]
fn everything_optional_can_be_skipped_with_enter() {
    let mut w = wizard(Start::Questions, true);
    for _ in 0..3 {
        enter(&mut w);
    }
    assert_eq!(w.page, Page::Review);
    let Some(Exit::DryRun(plan)) = press(&mut w, KeyCode::Enter) else {
        panic!("a dry run ends at the review");
    };
    assert_eq!(
        plan.steps(),
        [StepId::UpgradeOs, StepId::Docker, StepId::AutoUpdates]
    );
}

#[test]
fn the_answers_become_the_plan() {
    let mut w = wizard(Start::Questions, false);
    to_review(&mut w);
    let plan = w.plan();
    assert!(plan.upgrade_os && plan.install_docker && plan.auto_updates);
    assert_eq!(plan.reboot_at, None);
    let cloudflare = plan.cloudflare.as_ref().unwrap();
    assert_eq!(cloudflare.token, TOKEN);
    assert_eq!(cloudflare.zone, zone());
    assert_eq!(
        cloudflare.hooks_hostname.as_deref(),
        Some("hooks.example.com")
    );
    let admin = plan.admin.as_ref().unwrap();
    assert_eq!(admin.password, PASSWORD);
    // Typed as just "admin".
    assert_eq!(admin.hostname.as_deref(), Some("admin.example.com"));
    let registry = plan.registry.as_ref().unwrap();
    assert_eq!(registry.hostname, "registry.example.com");
    assert_eq!((registry.port, registry.dynamic_dns), (5443, true));
    plan.check(&ubuntu(), &AppConfig::default()).unwrap();
}

#[test]
fn a_bad_token_explains_itself_and_can_be_corrected() {
    let mut w = wizard(Start::Questions, false);
    enter(&mut w);
    type_text(&mut w, "none");
    enter(&mut w);
    settle(&mut w);
    assert!(w.error.as_deref().unwrap().contains("active domain"));
    type_text(&mut w, "x");
    enter(&mut w);
    settle(&mut w);
    assert_eq!(w.page, Page::Token);
    shows(&mut w, &["does not accept this token"]);

    // Esc abandons a check that takes too long.
    enter(&mut w);
    press(&mut w, KeyCode::Esc);
    assert!(w.checking.is_none());
    assert_eq!(w.page, Page::Token);
}

#[test]
fn several_domains_are_offered() {
    let mut w = wizard(Start::Questions, false);
    enter(&mut w);
    type_text(&mut w, "two");
    enter(&mut w);
    settle(&mut w);
    shows(&mut w, &["Which domain", "example.com", "example.org"]);
    press(&mut w, KeyCode::Down);
    enter(&mut w);
    assert_eq!(w.hooks.value(), "hooks.example.org");
    // Going back and changing the domain moves the suggestions with it.
    press(&mut w, KeyCode::Esc);
    assert_eq!(w.page, Page::Zone);
    press(&mut w, KeyCode::Up);
    enter(&mut w);
    assert_eq!(w.hooks.value(), "hooks.example.com");
}

#[test]
fn a_stored_connection_is_kept_by_leaving_the_token_blank() {
    let mut w = wizard(Start::Questions, false);
    w.saved = Some(Connection {
        token: "stored".into(),
        zone: zone(),
    });
    enter(&mut w);
    shows(&mut w, &["Connected to example.com"]);
    enter(&mut w);
    assert_eq!(w.page, Page::Hooks);
    assert_eq!(w.plan().cloudflare.unwrap().token, "stored");
}

#[test]
fn bad_answers_keep_the_page_and_point_at_the_field() {
    let mut w = wizard(Start::Questions, false);
    enter(&mut w);
    type_text(&mut w, TOKEN);
    enter(&mut w);
    settle(&mut w);
    type_text(&mut w, ".net");
    enter(&mut w);
    assert_eq!(w.page, Page::Hooks);
    shows(&mut w, &["is not in example.com"]);
    for _ in 0..4 {
        press(&mut w, KeyCode::Backspace);
    }
    enter(&mut w);

    type_text(&mut w, "short");
    for _ in 0..3 {
        enter(&mut w);
    }
    assert_eq!((w.page, w.focus), (Page::Admin, 0));
    assert!(w.error.as_deref().unwrap().contains("12 characters"));
    type_text(&mut w, " but now long");
    for _ in 0..3 {
        enter(&mut w);
    }
    assert_eq!((w.page, w.focus), (Page::Admin, 1));
    assert!(w.error.as_deref().unwrap().contains("not the same"));
}

#[test]
fn leaving_during_the_run_asks_first() {
    static HOLD: AtomicBool = AtomicBool::new(true);
    let mut w = wizard(Start::Questions, false);
    w.backend.execute = |plan, emit| {
        emit(Event::Started(plan.steps()[0]));
        while HOLD.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        succeed(plan, emit)
    };
    to_review(&mut w);
    enter(&mut w);
    assert!(ctrl_c(&mut w).is_none());
    shows(&mut w, &["Setup is still running", "Leave anyway?"]);
    press(&mut w, KeyCode::Esc);
    assert!(!w.leaving);
    // Ctrl-C twice is a reflex, not an answer.
    assert!(ctrl_c(&mut w).is_none());
    assert!(ctrl_c(&mut w).is_none());

    // The question goes away once the run is over.
    HOLD.store(false, Ordering::SeqCst);
    settle(&mut w);
    assert!(!w.leaving && w.page == Page::Result);
}

#[test]
fn the_registry_password_stays_until_it_is_acknowledged() {
    let mut w = wizard(Start::Questions, false);
    to_review(&mut w);
    enter(&mut w);
    settle(&mut w);
    for key in [KeyCode::Enter, KeyCode::Esc, KeyCode::Char('q')] {
        assert!(press(&mut w, key).is_none());
        shows(&mut w, &["shown-only-once"]);
    }
    assert!(ctrl_c(&mut w).is_none());
    shows(&mut w, &["Have you saved the registry password?"]);
    press(&mut w, KeyCode::Esc);
    let Some(Exit::Finished(outcome)) = press(&mut w, KeyCode::Char('y')) else {
        panic!("y finishes");
    };
    assert!(outcome.ok);
}

#[test]
fn a_failed_run_can_be_retried_or_changed() {
    let mut w = wizard(Start::Questions, false);
    w.backend.execute = stumble;
    to_review(&mut w);
    enter(&mut w);
    settle(&mut w);
    shows(
        &mut w,
        &[
            "Setup did not finish",
            "could not reach the mirror",
            "r try again",
        ],
    );
    press(&mut w, KeyCode::Char('e'));
    assert_eq!(w.page, Page::Review);
    assert_eq!(w.password.value(), PASSWORD, "answers are kept");
    enter(&mut w);
    settle(&mut w);
    w.backend.execute = succeed;
    press(&mut w, KeyCode::Char('r'));
    settle(&mut w);
    shows(&mut w, &["This server is set up"]);
}

#[test]
fn an_unsupported_system_skips_updates_and_docker() {
    let mut w = wizard(Start::Questions, true);
    let host = HostInfo {
        os: "Fedora Linux 41".into(),
        supported: false,
        docker: Some("27.1".into()),
        compose: true,
        ..HostInfo::default()
    };
    w = Wizard::new(host, w.config, Start::Questions, true, w.backend);
    shows(&mut w, &["Fedora Linux 41", "only be managed on Debian"]);
    for _ in 0..3 {
        enter(&mut w);
    }
    enter(&mut w);
    assert!(w.error.as_deref().unwrap().contains("nothing to do"));
}

#[test]
fn words_wrap_and_long_ones_break() {
    assert_eq!(wrap_words("one two three", 7), ["one two", "three"]);
    assert_eq!(wrap_words("abcdefgh ij", 4), ["abcd", "efgh", "ij"]);
    assert_eq!(wrap_words("a\n\nb", 4), ["a", "", "b"]);
}
