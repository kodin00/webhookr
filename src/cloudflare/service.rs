//! Hostnames and local services: what may be published, and what must not be.

use super::connector::METRICS_PORT;
use crate::config::{listen_port, AppConfig};
use crate::setup::WEB_PORT;
use anyhow::{bail, Context, Result};
use reqwest::Url;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

/// Lowercase a hostname and check its shape.
pub fn normalize_hostname(value: &str) -> Result<String> {
    let hostname = value.trim().trim_end_matches('.').to_ascii_lowercase();
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    if hostname.len() > 253 || !hostname.contains('.') || !hostname.split('.').all(label_ok) {
        bail!("enter a hostname such as app.example.com, without https:// or a path");
    }
    Ok(hostname)
}

pub fn in_zone(hostname: &str, zone: &str) -> bool {
    hostname == zone
        || hostname
            .strip_suffix(zone)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Cloudflare's free certificate covers `example.com` and `*.example.com`
/// only, so a deeper name fails in the browser even though routing works.
pub fn certificate_warning(hostname: &str, zone: &str) -> Option<String> {
    let label = hostname.strip_suffix(zone)?.strip_suffix('.')?;
    label.contains('.').then(|| {
        format!(
            "{hostname} is more than one level below {zone}; Cloudflare's free certificate does not cover it, so browsers will show an error unless you add an advanced certificate"
        )
    })
}

/// Check a service address and return it as `scheme://host:port`.
///
/// The parsed form is what gets sent, so an odd spelling of an address
/// (`http://127.1:9001`) cannot mean one thing to the check below and another
/// to cloudflared.
pub fn normalize_service(value: &str) -> Result<String> {
    let url = parse(value)?;
    let (host, port) = host_port(&url)?;
    Ok(format!("{}://{host}:{port}", url.scheme()))
}

/// A service as people type it: a bare port means this machine, and the scheme
/// may be left out.
pub fn parse_service(value: &str) -> Result<String> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return match value.parse::<u16>() {
            Ok(port) if port > 0 => Ok(format!("http://localhost:{port}")),
            _ => bail!("{value} is not a port (1-65535)"),
        };
    }
    // Without a scheme the port has to be there: `app` alone is more likely a
    // slip than a server on port 80.
    match value.rsplit_once(':') {
        Some((_, port))
            if !value.contains("://")
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            normalize_service(&format!("http://{value}"))
        }
        _ => normalize_service(value),
    }
}

fn parse(value: &str) -> Result<Url> {
    const EXPECTED: &str = "enter a service such as http://localhost:3000";
    let url = Url::parse(value.trim()).context(EXPECTED)?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("{EXPECTED}; only http:// and https:// are supported");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("{EXPECTED}, without a username or password");
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        bail!("{EXPECTED}, without a path; the tunnel forwards the visitor's path unchanged");
    }
    host_port(&url)?;
    Ok(url)
}

fn host_port(url: &Url) -> Result<(&str, u16)> {
    let host = url.host_str().context("the service has no host")?;
    let port = url
        .port_or_known_default()
        .filter(|p| *p != 0)
        .context("the service has no port")?;
    Ok((host, port))
}

/// Refuse services that must never be public.
///
/// The admin UI can run arbitrary commands, so publishing it without a
/// password would hand the server to anyone who finds the hostname.
pub fn check_exposure(cfg: &AppConfig, service: &str) -> Result<()> {
    let url = parse(service)?;
    let (_, port) = host_port(&url)?;
    let admin_port = listen_port(&cfg.web.listen_addr);
    if port == WEB_PORT && reaches_this_host(&url, true) {
        bail!("port {WEB_PORT} is webhookr's setup wizard and cannot be published");
    }
    if port == METRICS_PORT && reaches_this_host(&url, true) {
        bail!("port {METRICS_PORT} is the tunnel's own diagnostics and cannot be published");
    }
    if port == admin_port && cfg.web.password_hash.is_empty() && reaches_this_host(&url, true) {
        bail!(
            "port {admin_port} is the webhookr admin UI, which has no password yet. Anyone who opened it could run commands on this server. Set an admin password first"
        );
    }
    if reaches_this_host(&url, true) && open_admin_ui(service) == Some(true) {
        bail!(
            "a webhookr admin UI answers at {service} without a login. Anyone who opened it could run commands on this server. Set an admin password as the account webhookr runs as, restart webhookr, and try again"
        );
    }
    Ok(())
}

/// Whether a webhookr admin UI answers at `service` without asking for a login.
/// `None` when nothing answers. The config says what the daemon should do; this
/// says what the one running now does, which may be an older version, not
/// restarted yet, or another account's. Blocking.
pub fn open_admin_ui(service: &str) -> Option<bool> {
    let url = parse(service).ok()?;
    let response = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?
        .get(url)
        .send()
        .ok()?;
    if !response.status().is_success() {
        return Some(false);
    }
    let mut page = Vec::new();
    // The title is near the top of every version's page.
    let _ = response.take(64 * 1024).read_to_end(&mut page);
    Some(String::from_utf8_lossy(&page).contains(" - webhookr</title>"))
}

/// Whether a service is the given port on this machine. Does no lookups.
pub fn reaches_port(service: &str, port: u16) -> bool {
    parse(service).is_ok_and(|url| {
        url.port_or_known_default() == Some(port) && reaches_this_host(&url, false)
    })
}

/// Whether a service is the admin UI. Does no lookups, so it is safe to call
/// often; a name that is neither an address nor localhost counts as elsewhere.
pub fn is_admin_service(cfg: &AppConfig, service: &str) -> bool {
    reaches_port(service, listen_port(&cfg.web.listen_addr))
}

/// Whether `host`, a request's Host header, is a name this server's tunnel
/// publishes.
pub fn is_published(cfg: &AppConfig, host: &str) -> bool {
    let name = host
        .rsplit_once(':')
        .map_or(host, |(name, _)| name)
        .trim_end_matches('.');
    cfg.cloudflare_tunnel
        .iter()
        .flat_map(|tunnel| &tunnel.routes)
        .any(|route| route.hostname.eq_ignore_ascii_case(name))
}

/// Routes that lead to an admin UI without a password. [`check_exposure`]
/// stops new ones; this catches a password removed, or the admin UI moved to a
/// routed port, afterwards.
pub fn exposed_admin_routes(cfg: &AppConfig) -> Vec<String> {
    if !cfg.web.password_hash.is_empty() {
        return Vec::new();
    }
    cfg.cloudflare_tunnel
        .iter()
        .flat_map(|tunnel| &tunnel.routes)
        .filter(|route| is_admin_service(cfg, &route.service))
        .map(|route| route.hostname.clone())
        .collect()
}

/// Whether a service address ends up on this machine. Errs towards yes: a name
/// that does not resolve now may later, and a public address may be this
/// server's own behind NAT.
fn reaches_this_host(url: &Url, resolve: bool) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        return is_this_host(ip);
    }
    let name = host.trim_end_matches('.');
    if name == "localhost" || name.ends_with(".localhost") {
        return true;
    }
    if !resolve {
        return false;
    }
    match (name, 0u16).to_socket_addrs() {
        Ok(mut addrs) => addrs.any(|addr| is_this_host(addr.ip())),
        Err(_) => true,
    }
}

fn is_this_host(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    if matches!(ip, IpAddr::V4(v4) if is_public_v4(v4)) {
        return true;
    }
    // Only an address of this machine can be bound.
    UdpSocket::bind((ip, 0)).is_ok()
}

/// An address the internet can reach: not private, CGNAT, or reserved.
pub fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that sends one fixed answer, as many times as asked.
    fn answering(response: &'static str) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 2048]);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{address}")
    }

    #[test]
    fn what_the_running_admin_ui_does_counts_not_what_the_config_says() {
        const OPEN: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n\
             <html><head><title>Projects - webhookr</title></head></html>";
        const LOGIN: &str =
            "HTTP/1.1 303 See Other\r\nlocation: /login\r\nconnection: close\r\n\r\n";
        const APP: &str =
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n<title>My shop</title>";
        // Set in this config, which the daemon that answers may never read, and
        // on another port than this config knows.
        let mut cfg = AppConfig::default();
        cfg.web.password_hash = "set".into();
        let open = answering(OPEN);
        assert_eq!(open_admin_ui(&open), Some(true));
        assert!(check_exposure(&cfg, &open).is_err());
        for fine in [LOGIN, APP] {
            let service = answering(fine);
            assert_eq!(open_admin_ui(&service), Some(false));
            check_exposure(&cfg, &service).unwrap();
        }
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap();
        assert_eq!(open_admin_ui(&format!("http://{closed}")), None);
    }
    use crate::config::{Route, TunnelConfig};

    #[test]
    fn hostnames_are_normalized_and_checked() {
        assert_eq!(
            normalize_hostname(" App.Example.com. ").unwrap(),
            "app.example.com"
        );
        for bad in [
            "https://a.example.com",
            "localhost",
            "-a.example.com",
            "a..com",
            "*.example.com",
            "a.example.com/x",
        ] {
            assert!(normalize_hostname(bad).is_err(), "{bad}");
        }
        assert!(in_zone("example.com", "example.com"));
        assert!(in_zone("a.b.example.com", "example.com"));
        assert!(!in_zone("badexample.com", "example.com"));
        assert!(certificate_warning("a.example.com", "example.com").is_none());
        assert!(certificate_warning("example.com", "example.com").is_none());
        assert!(certificate_warning("a.b.example.com", "example.com").is_some());
    }

    #[test]
    fn services_are_normalized() {
        for (given, expected) in [
            ("http://localhost:3000/", "http://localhost:3000"),
            ("HTTP://LocalHost", "http://localhost:80"),
            ("https://10.0.0.2", "https://10.0.0.2:443"),
            ("http://127.1:9001", "http://127.0.0.1:9001"),
            ("http://[::1]:9001", "http://[::1]:9001"),
        ] {
            assert_eq!(normalize_service(given).unwrap(), expected);
        }
        for bad in [
            "localhost:3000",
            "ssh://localhost:22",
            "http://u:p@localhost:1",
            "http://localhost:1/x",
            "http://localhost:0",
            "",
        ] {
            assert!(normalize_service(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_service("3000").unwrap(), "http://localhost:3000");
        assert_eq!(parse_service("10.0.0.5:80").unwrap(), "http://10.0.0.5:80");
        for bad in ["0", "70000", "", "app", ":80", "localhost:0", "a/b"] {
            assert!(parse_service(bad).is_err(), "{bad}");
        }
    }

    fn check(cfg: &AppConfig, service: &str) -> Result<()> {
        check_exposure(cfg, &normalize_service(service).unwrap())
    }

    #[test]
    fn the_admin_port_needs_a_password_however_it_is_spelled() {
        let mut cfg = AppConfig::default();
        let own = UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
            .and_then(|s| s.local_addr())
            .map(|a| format!("http://{}:9001", a.ip()))
            .unwrap_or("http://127.0.0.1:9001".into());
        let spellings = [
            "http://localhost:9001",
            "http://LOCALHOST.:9001",
            "http://admin.localhost:9001",
            "https://localhost:9001",
            "http://127.0.0.1:9001",
            "http://127.9.9.9:9001",
            "http://127.1:9001",
            "http://2130706433:9001",
            "http://0x7f.1:9001",
            "http://0.0.0.0:9001",
            "http://0:9001",
            "http://[::1]:9001",
            "http://[::]:9001",
            "http://[::ffff:127.0.0.1]:9001",
            "http://8.8.8.8:9001",
            "http://does-not-exist.invalid:9001",
            own.as_str(),
        ];
        for service in spellings {
            let error = check(&cfg, service).expect_err(service);
            assert!(error.to_string().contains("password"), "{service}: {error}");
        }
        check(&cfg, "http://localhost:3000").unwrap();

        // Default ports count too.
        cfg.web.listen_addr = "127.0.0.1:80".into();
        assert!(check(&cfg, "http://localhost").is_err());
        cfg.web.listen_addr = "0.0.0.0:443".into();
        assert!(check(&cfg, "https://localhost").is_err());

        cfg.web.listen_addr = "127.0.0.1:9001".into();
        cfg.web.password_hash = "$2b$12$x".into();
        for service in spellings {
            check(&cfg, service).unwrap();
        }
    }

    #[test]
    fn the_wizard_and_diagnostics_are_never_published() {
        let mut cfg = AppConfig::default();
        cfg.web.password_hash = "$2b$12$x".into();
        assert!(check(&cfg, "http://localhost:29992").is_err());
        assert!(check(&cfg, "http://[::1]:29992").is_err());
        assert!(check(&cfg, "http://127.0.0.1:29993").is_err());
    }

    #[test]
    fn a_password_removed_later_is_noticed() {
        let mut cfg = AppConfig {
            cloudflare_tunnel: Some(TunnelConfig {
                routes: vec![
                    Route {
                        hostname: "admin.example.com".into(),
                        service: "http://localhost:9001".into(),
                        ..Default::default()
                    },
                    Route {
                        hostname: "app.example.com".into(),
                        service: "http://localhost:3000".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(exposed_admin_routes(&cfg), ["admin.example.com"]);
        cfg.web.password_hash = "$2b$12$x".into();
        assert!(exposed_admin_routes(&cfg).is_empty());
    }

    #[test]
    fn only_routable_addresses_are_public() {
        for bad in [
            "10.1.1.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "203.0.113.5",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!is_public_v4(bad.parse().unwrap()), "{bad}");
        }
        for good in ["8.8.8.8", "100.63.0.1", "100.128.0.1", "172.32.0.1"] {
            assert!(is_public_v4(good.parse().unwrap()), "{good}");
        }
    }
}
