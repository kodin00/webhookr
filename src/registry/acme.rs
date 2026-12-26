//! The registry's certificate: lego over DNS-01, and reading its expiry.

use super::docker::tail;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, NaiveDateTime, Utc};

/// Pinned by digest: it is handed the Cloudflare token.
pub const IMAGE: &str =
    "goacme/lego:v5.10.3@sha256:0fa29493509862be957ae838f71b1694dc62f57bd39deedad339b9d62d43bbf3";

/// Where the storage directory is mounted.
const STORE: &str = "/store";

/// Reads the token from stdin into the environment of lego alone. This way it
/// is not in any argument list, not in `docker inspect`, and not on disk.
/// lego's own `CF_DNS_API_TOKEN_FILE=/dev/stdin` does not work: it reads the
/// file twice, and the second read is empty. Its messages go to stdout, but
/// errors are taken from stderr.
const ENTRY: &str =
    r#"IFS= read -r CF_DNS_API_TOKEN; export CF_DNS_API_TOKEN; exec /lego "$@" >&2"#;

/// Which ACME server to use. The default is Let's Encrypt; tests point this at
/// a local one.
#[derive(Default, Clone)]
pub struct Acme {
    pub server: Option<String>,
    /// More `docker run` options, before the image.
    pub docker_args: Vec<String>,
    /// More `lego run` options.
    pub lego_args: Vec<String>,
}

/// Arguments for `docker` that obtain the certificate, or renew it when due.
/// lego works out "due" from the certificate's own lifetime.
pub fn docker_args(
    acme: &Acme,
    store: &str,
    user: &str,
    hostname: &str,
    email: &str,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "-i",
        "--user",
        user,
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--mount",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!("type=bind,source={store},target={STORE}"));
    args.extend(
        [
            "--env",
            "LEGO_LOG_FORMAT=text",
            "--env",
            "CLOUDFLARE_PROPAGATION_TIMEOUT=300",
        ]
        .map(String::from),
    );
    args.extend(acme.docker_args.iter().cloned());
    args.extend(["--entrypoint", "/bin/sh", IMAGE, "-c", ENTRY, "lego"].map(String::from));
    args.extend(
        [
            "run",
            "--accept-tos",
            "--path",
            STORE,
            "--dns",
            "cloudflare",
            // Resolvers may have cached "no such name" from the lookup before
            // the record existed. The CA asks the authoritative servers, and
            // those are still checked.
            "--dns.propagation.disable-rns",
            "--key-type",
            "EC256",
            // The daemon has its own jitter, and in setup someone is waiting.
            "--no-random-sleep",
            "--domains",
            hostname,
        ]
        .map(String::from),
    );
    if !email.is_empty() {
        args.extend(["--email".to_string(), email.to_string()]);
    }
    if let Some(server) = &acme.server {
        args.extend(["--server".to_string(), server.clone()]);
    }
    args.extend(acme.lego_args.iter().cloned());
    args
}

/// Turn a lego failure into something to act on. The token is never expected
/// in the output; it is still removed in case a future version prints it.
pub fn explain(error: &anyhow::Error, token: &str) -> String {
    let text = format!("{error:#}").replace(token, "***");
    let hint = if text.contains("rateLimited") {
        " (Let's Encrypt limits attempts; wait before trying again)"
    } else if text.contains("Authentication error") || text.contains("Invalid access token") {
        " (the Cloudflare token needs Zone / DNS / Edit and Zone / Zone / Read)"
    } else {
        ""
    };
    // lego narrates every step; the reason is in its last error line.
    let reason = text
        .rfind("level=ERROR")
        .and_then(|at| text[at..].split_once("error="))
        .map_or(text.as_str(), |(_, reason)| reason.trim_matches('"'));
    format!("could not get a certificate: {}{hint}", tail(reason, 6))
}

/// The first certificate in a PEM file, as DER: the server's own one.
pub fn leaf(pem: &str) -> Result<Vec<u8>> {
    let body = pem
        .split_once("-----BEGIN CERTIFICATE-----")
        .and_then(|(_, rest)| rest.split_once("-----END CERTIFICATE-----"))
        .map(|(body, _)| body)
        .context("no certificate in the file")?;
    let packed: String = body.split_whitespace().collect();
    STANDARD
        .decode(packed)
        .context("the certificate is not valid PEM")
}

/// `notAfter` of a DER certificate. Reading one field does not justify an
/// X.509 dependency; nothing here is a trust decision.
pub fn not_after(der: &[u8]) -> Result<DateTime<Utc>> {
    let (_, certificate, _) = element(der)?;
    let (_, tbs, _) = element(certificate)?;
    let mut rest = tbs;
    // [0] version is optional; then serial, signature algorithm and issuer.
    if element(rest)?.0 == 0xA0 {
        rest = element(rest)?.2;
    }
    for _ in 0..3 {
        rest = element(rest)?.2;
    }
    let (_, validity, _) = element(rest)?;
    let (_, _, after) = element(validity)?;
    let (tag, value, _) = element(after)?;
    let text = std::str::from_utf8(value).context("bad certificate date")?;
    let full = match tag {
        // UTCTime has a two-digit year; RFC 5280 splits the century at 50.
        0x17 => {
            let year: u32 = text
                .get(..2)
                .and_then(|y| y.parse().ok())
                .context("bad certificate date")?;
            format!("{}{text}", if year < 50 { "20" } else { "19" })
        }
        0x18 => text.to_string(),
        _ => bail!("bad certificate date"),
    };
    Ok(NaiveDateTime::parse_from_str(&full, "%Y%m%d%H%M%SZ")
        .context("bad certificate date")?
        .and_utc())
}

/// Split one DER element off the front: tag, contents, and what follows.
fn element(data: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let bad = || anyhow::anyhow!("the certificate is damaged");
    let (&tag, rest) = data.split_first().ok_or_else(bad)?;
    let (&first, mut rest) = rest.split_first().ok_or_else(bad)?;
    let mut length = first as usize;
    if first & 0x80 != 0 {
        let count = (first & 0x7F) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            return Err(bad());
        }
        length = rest[..count]
            .iter()
            .fold(0, |sum, byte| (sum << 8) | *byte as usize);
        rest = &rest[count..];
    }
    if rest.len() < length {
        return Err(bad());
    }
    let (value, rest) = rest.split_at(length);
    Ok((tag, value, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Self-signed, `notAfter` 2030-01-02T03:04:05Z.
    const PEM: &str = include_str!("testdata/cert.pem");

    #[test]
    fn expiry_is_read_from_a_real_certificate() {
        let der = leaf(PEM).unwrap();
        assert_eq!(
            not_after(&der).unwrap().to_rfc3339(),
            "2030-01-02T03:04:05+00:00"
        );
    }

    #[test]
    fn damaged_certificates_are_errors_not_panics() {
        let der = leaf(PEM).unwrap();
        for length in 0..der.len() {
            // Any prefix: must return, whatever it returns.
            let _ = not_after(&der[..length]);
        }
        assert!(not_after(&[0x30, 0x84, 0xFF, 0xFF, 0xFF, 0xFF]).is_err());
        assert!(leaf("nothing").is_err());
    }

    #[test]
    fn the_command_has_no_token_and_defaults_to_the_production_ca() {
        let args = docker_args(
            &Acme::default(),
            "/srv/lego",
            "1000:1000",
            "registry.example.com",
            "",
        );
        assert!(!args.iter().any(|a| a == "--server" || a == "--email"));
        assert!(args.iter().any(|a| a == "registry.example.com"));
        // The name of the variable only, inside the script.
        assert!(!args.iter().any(|a| a.starts_with("CF_DNS_API_TOKEN")));
    }

    #[test]
    fn failures_never_repeat_the_token() {
        let error = anyhow::anyhow!("request with s3cret failed: Authentication error");
        let text = explain(&error, "s3cret");
        assert!(!text.contains("s3cret"));
        assert!(text.contains("DNS / Edit"));
    }

    #[test]
    fn the_reason_is_picked_out_of_the_log() {
        let error = anyhow::anyhow!(
            r#"docker run failed: time=x level=INFO msg="Use solver."; time=x level=ERROR msg=Error error="obtain certificate: no such zone""#
        );
        assert_eq!(
            explain(&error, "s3cret"),
            "could not get a certificate: obtain certificate: no such zone"
        );
    }
}
