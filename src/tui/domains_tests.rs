//! The Domains screen, and the config updates the TUI makes.

use std::path::PathBuf;
use std::sync::MutexGuard;

use ratatui::backend::TestBackend;
use ratatui::Terminal;

use super::*;
use crate::config::{self, ProjectConfig, TunnelConfig};
use crate::tui::{save_project, Wizard};
use crate::util;

/// Points the config at an empty directory for as long as it lives.
struct TempConfig {
    dir: PathBuf,
    previous: Option<std::ffi::OsString>,
    _guard: MutexGuard<'static, ()>,
}

impl TempConfig {
    fn new() -> Self {
        let guard = util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("webhookr-domains-{}", util::new_run_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let previous = std::env::var_os("WEBHOOKR_CONFIG_DIR");
        // Safety: serialized under CONFIG_DIR_TEST_LOCK for the test binary.
        unsafe { std::env::set_var("WEBHOOKR_CONFIG_DIR", &dir) };
        Self {
            dir,
            previous,
            _guard: guard,
        }
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        // Safety: as above; the lock is still held.
        match self.previous.take() {
            Some(value) => unsafe { std::env::set_var("WEBHOOKR_CONFIG_DIR", value) },
            None => unsafe { std::env::remove_var("WEBHOOKR_CONFIG_DIR") },
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn project(id: &str) -> ProjectConfig {
    ProjectConfig::new(
        id.into(),
        id.to_uppercase(),
        // A project is only valid with a path that exists.
        "/usr".into(),
        "main".into(),
        "./deploy.sh".into(),
        "old-secret".into(),
        "github".into(),
    )
}

fn route(name: &str, port: u16) -> Route {
    Route {
        hostname: format!("{name}.example.com"),
        service: format!("http://localhost:{port}"),
        project_id: String::new(),
    }
}

fn connected() -> AppConfig {
    AppConfig {
        projects: vec![project("api"), project("site")],
        domain: Some("hooks.example.com".into()),
        cloudflare_tunnel: Some(TunnelConfig {
            zone_name: "example.com".into(),
            routes: vec![route("hooks", 9000)],
            ..TunnelConfig::default()
        }),
        ..AppConfig::default()
    }
}

const CALLS: Calls = Calls {
    status: || {
        (
            cloudflare::Status {
                token_stored: true,
                connector_running: true,
                ddns_ip: Some("203.0.113.7".into()),
                ..Default::default()
            },
            registry::Status {
                installed: true,
                address: Some("registry.example.com:5443".into()),
                cert_expires: Some("2027-03-01T00:00:00Z".into()),
                ..Default::default()
            },
        )
    },
    add: |route, force| {
        if route.hostname == "taken.example.com" && !force {
            bail!("taken.example.com already has a DNS record that webhookr did not create");
        }
        config::update_config(|config| {
            config
                .cloudflare_tunnel
                .as_mut()
                .unwrap()
                .routes
                .push(route);
            Ok(())
        })
    },
    remove: |hostname| {
        config::update_config(|config| {
            let tunnel = config.cloudflare_tunnel.as_mut().unwrap();
            tunnel.routes.retain(|r| r.hostname != hostname);
            Ok(())
        })
    },
};

/// The app on the Domains screen, over a saved config.
fn open(config: AppConfig) -> App {
    config::save_config(&config).unwrap();
    let mut app = App::new(config);
    app.screen = Screen::Domains(Domains::with(CALLS));
    app
}

fn press(app: &mut App, key: KeyCode) {
    assert!(!app.on_key(key).unwrap());
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c));
    }
}

/// Let background work finish.
fn settle(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.tick();
        let Screen::Domains(domains) = &app.screen else {
            panic!("the screen closed");
        };
        if domains.asking.is_none() && !matches!(domains.mode, Mode::Working(_)) {
            return;
        }
        assert!(Instant::now() < deadline, "background work never finished");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn shows(app: &mut App, texts: &[&str]) {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| app.render(f)).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .chunks(80)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>() + "\n")
        .collect();
    if std::env::var_os("SHOW_SCREENS").is_some() {
        println!("{screen}");
    }
    for text in texts {
        assert!(screen.contains(text), "missing {text:?}:\n{screen}");
    }
}

#[test]
fn without_a_connection_it_points_at_init() {
    let _config = TempConfig::new();
    let mut app = open(AppConfig::default());
    shows(
        &mut app,
        &["Not connected to Cloudflare", "webhookr init", "esc back"],
    );
    press(&mut app, KeyCode::Char('a'));
    shows(&mut app, &["Not connected to Cloudflare"]);
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.screen, Screen::Home));
}

#[test]
fn routes_are_listed_added_and_removed() {
    let _config = TempConfig::new();
    let mut app = open(connected());
    settle(&mut app);
    shows(
        &mut app,
        &[
            "● running",
            "203.0.113.7",
            "✕ not running",
            "registry.example.com:5443",
            "Cert until 2027-03-01",
            "hooks.example.com",
            "webhooks",
        ],
    );

    press(&mut app, KeyCode::Char('a'));
    type_text(&mut app, "app");
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Enter);
    type_text(&mut app, "3000");
    shows(
        &mut app,
        &["https://app.example.com", "‹ SITE ›", "3000", "[ ] Replace"],
    );
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Enter);
    settle(&mut app);
    shows(
        &mut app,
        &["app.example.com now goes to http://localhost:3000", "SITE"],
    );
    let saved = config::load_config().unwrap().cloudflare_tunnel.unwrap();
    assert_eq!(saved.routes[1].project_id, "site");

    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char('d'));
    shows(&mut app, &["Remove app.example.com?"]);
    // Enter is not enough.
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('y'));
    settle(&mut app);
    shows(&mut app, &["Removed app.example.com"]);
    assert_eq!(routes(&app.config).len(), 1);

    press(&mut app, KeyCode::Char('d'));
    shows(&mut app, &["pushes no longer deploy"]);
}

#[test]
fn a_refused_route_returns_to_the_form_and_can_take_over() {
    let _config = TempConfig::new();
    let mut app = open(connected());
    press(&mut app, KeyCode::Char('a'));
    type_text(&mut app, "taken");
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Tab);
    type_text(&mut app, "3000");
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Enter);
    settle(&mut app);
    shows(&mut app, &["did not create", "taken", "3000"]);
    press(&mut app, KeyCode::Up);
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(routes(&app.config).len(), 2);
}

#[test]
fn addresses_are_read_as_ports_or_urls() {
    assert_eq!(service("3000").unwrap(), "http://localhost:3000");
    assert_eq!(service("10.0.0.2:80").unwrap(), "http://10.0.0.2:80");
    assert_eq!(
        service("https://localhost:8443/").unwrap(),
        "https://localhost:8443"
    );
    for bad in ["", "0", "70000", "app", "ftp://x:1", ":80"] {
        assert!(service(bad).is_err(), "{bad}");
    }
}

// ----- saving next to other writers -----------------------------------------

/// What another process writes while the TUI is open.
fn meanwhile() {
    config::update_config(|config| {
        config
            .cloudflare_tunnel
            .get_or_insert_default()
            .routes
            .push(route("new", 4000));
        config.registry = Some(Default::default());
        if let Some(site) = config.get_mut("site") {
            site.git_token = "new-token".into();
            site.path = "/tmp".into();
        }
        Ok(())
    })
    .unwrap();
}

fn assert_kept() {
    let saved = config::load_config().unwrap();
    let tunnel = saved.cloudflare_tunnel.unwrap();
    assert!(tunnel
        .routes
        .iter()
        .any(|r| r.hostname == "new.example.com"));
    assert!(saved.registry.is_some());
}

#[test]
fn every_save_keeps_what_others_wrote_meanwhile() {
    use crate::tui::{Ask, ServerSettings};
    let _config = TempConfig::new();

    let start = || {
        config::save_config(&connected()).unwrap();
        let app = App::new(connected());
        meanwhile();
        app
    };

    let mut app = start();
    app.confirmed(Ask::RotateSecret, 1).unwrap();
    assert_kept();
    let site = |c: &AppConfig| c.get("site").unwrap().clone();
    assert_ne!(site(&app.config).secret, "old-secret");
    assert_eq!(site(&app.config).git_token, "new-token");

    let mut app = start();
    let mut settings = ServerSettings::new(&app.config, 0);
    settings.listen_addr = Input::new("9100");
    app.save_server_settings(&settings).unwrap();
    assert_kept();
    assert_eq!(app.config.listen_addr, "0.0.0.0:9100");

    // Editing one field leaves the others as they are stored now.
    let mut app = start();
    let mut form = Wizard::new_edit(&app.config.projects[1], 1);
    form.branch = Input::new("release");
    save_project(&form).unwrap();
    app.reload_config();
    assert_kept();
    let edited = site(&app.config);
    assert_eq!(edited.branch, "release");
    assert_eq!(edited.path, "/tmp");
    assert_eq!(edited.git_token, "new-token");
}

#[test]
fn adding_never_replaces_and_editing_never_resurrects_a_project() {
    let _config = TempConfig::new();
    config::save_config(&connected()).unwrap();

    let mut form = Wizard::new_add();
    form.name = Input::new("Site");
    form.path = Input::new("/usr");
    form.command = Input::new("./x.sh");
    form.preset = 3;
    let error = save_project(&form).unwrap_err();
    assert!(error.to_string().contains("already exists"));
    form.name = Input::new("Other");
    assert_eq!(save_project(&form).unwrap(), "other");
    let added = config::load_config().unwrap().get("other").cloned();
    assert_eq!(added.unwrap().verify_mode, "github");

    let form = Wizard::new_edit(&project("api"), 0);
    config::update_config(|config| {
        config.remove("api");
        Ok(())
    })
    .unwrap();
    assert!(save_project(&form).is_err());
    assert!(config::load_config().unwrap().get("api").is_none());
}

#[test]
fn the_same_project_stays_selected_when_the_list_changes() {
    let _config = TempConfig::new();
    let mut app = open(connected());
    app.screen = Screen::Home;
    app.list_state.select(Some(1));
    config::update_config(|config| {
        config.remove("api");
        Ok(())
    })
    .unwrap();
    app.reload_config();
    assert_eq!(app.selected_index(), Some(0));
    assert_eq!(app.config.projects[0].id, "site");
}
