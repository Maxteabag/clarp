//! The owner CLI for one-time device pairing.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde_json::{Value, json};
use url::{Host, Url};

use crate::artifact_tool::{Parsed, parse};
use crate::edge::{self, ApiError, App, IssueRequest};
use crate::owner::{OwnerFile, text_at};
use crate::pairing::DEFAULT_TTL_SECONDS;
use crate::tools::ToolAnswer;

const CREATE: &str = "usage: clarp-admin pair create [-h] [--url URL] [--relay] [--name NAME] \
    [--scope {full,limited}] [--ttl TTL] [--allow-local] [--allow-loopback] [--json]";
const LIST: &str = "usage: clarp-admin pair list [-h] [--all]";
const REVOKE: &str = "usage: clarp-admin pair revoke [-h] device_id";
const VALID_URL: &str = "pairing requires a valid http:// or https:// Host URL";

/// Reachable and local URLs discovered for this Host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostUrls {
    pub primary: String,
    pub local: String,
    pub public: Option<String>,
    pub relay: Option<String>,
    pub tailscale: Option<String>,
    pub listen: SocketAddr,
    pub reachable: bool,
}

pub(crate) fn resolved_urls(app: &App) -> HostUrls {
    let listen = app.config.listen;
    let port = listen.port();
    let own = crate::config::host_config_file();
    let public = [own, app.config.speech_keys.clone()]
        .into_iter()
        .find_map(|file| {
            OwnerFile::new(file)
                .read()
                .and_then(|table| text_at(&table, &["server", "public_base_url"]))
        });
    let relay = app.connector.pairing_url();
    let tailscale = detect_tailscale_serve_url(port);
    let local_addr = if listen.ip().is_unspecified() {
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)
    } else {
        listen
    };
    let local = format!("http://{local_addr}");
    let primary = public
        .clone()
        .or_else(|| relay.clone())
        .or_else(|| tailscale.clone())
        .unwrap_or_else(|| local.clone());
    let reachable =
        public.is_some() || relay.is_some() || tailscale.is_some() || !listen.ip().is_loopback();
    HostUrls {
        primary,
        local,
        public,
        relay,
        tailscale,
        listen,
        reachable,
    }
}

pub(crate) fn render_qr(text: &str) -> String {
    use qrcode::render::unicode::Dense1x2;
    qrcode::QrCode::new(text.as_bytes()).map_or_else(
        |_| String::new(),
        |matrix| {
            let qr = matrix
                .render::<Dense1x2>()
                .dark_color(Dense1x2::Light)
                .light_color(Dense1x2::Dark)
                .build();
            format!("{qr}\n")
        },
    )
}

pub(crate) async fn run(app: &App, args: &[String], owner_token: bool) -> ToolAnswer {
    if !owner_token {
        return ToolAnswer::said(1, "clarp-admin pair: owner token required");
    }
    match args.split_first() {
        Some((command, rest)) if command == "create" => create(app, rest).await,
        Some((command, rest)) if command == "list" => {
            let parsed = match parse(rest, &[], &["--all"], &[]) {
                Ok(parsed) => parsed,
                Err(why) => return usage(LIST, "list", &why),
            };
            let devices = if parsed.flags.contains("--all") {
                match app.fleet.paired_device_history().await {
                    Ok(devices) => devices,
                    Err(_) => return ToolAnswer::said(1, "could not read paired devices"),
                }
            } else {
                edge::active_devices(app)
            };
            printed_json(&edge::public_devices(devices))
        }
        Some((command, rest)) if command == "revoke" => {
            let parsed = match parse(rest, &[], &[], &["device_id"]) {
                Ok(parsed) => parsed,
                Err(why) => return usage(REVOKE, "revoke", &why),
            };
            let id = &parsed.positional[0];
            match edge::revoke_pairing(app, id, None).await {
                Ok(()) => ToolAnswer::printed(0, format!("revoked: {id}")),
                Err(why) => refused(&why),
            }
        }
        _ => ToolAnswer::said(2, "usage: clarp-admin pair [-h] {create,list,revoke} ..."),
    }
}

fn usage(line: &str, command: &str, why: &str) -> ToolAnswer {
    ToolAnswer::said(
        2,
        format!("{line}\nclarp-admin pair {command}: error: {why}"),
    )
}

fn refused(why: &ApiError) -> ToolAnswer {
    ToolAnswer::said(1, format!("clarp-admin pair: {}", why.message()))
}

fn printed_json(value: &Value) -> ToolAnswer {
    match serde_json::to_string_pretty(value) {
        Ok(said) => ToolAnswer::printed(0, said),
        Err(_) => ToolAnswer::said(1, "could not print pairing JSON"),
    }
}

async fn create(app: &App, args: &[String]) -> ToolAnswer {
    let parsed = match parse(
        args,
        &["--url", "--name", "--scope", "--ttl"],
        &["--relay", "--allow-local", "--allow-loopback", "--json"],
        &[],
    ) {
        Ok(parsed) => parsed,
        Err(why) => return usage(CREATE, "create", &why),
    };
    if parsed.flags.contains("--relay") && parsed.option("--url").is_some() {
        return usage(CREATE, "create", "use either --url or --relay");
    }
    let scope = match parsed.choice("--scope", &["full", "limited"], "full") {
        Ok(scope) => scope,
        Err(why) => return usage(CREATE, "create", &why),
    };
    let ttl = match parsed.whole("--ttl") {
        Ok(ttl) => ttl.unwrap_or(DEFAULT_TTL_SECONDS),
        Err(why) => return usage(CREATE, "create", &why),
    };
    let url = match address(app, &parsed) {
        Ok(url) => url,
        Err(why) => return ToolAnswer::said(1, why),
    };
    let request = IssueRequest {
        device_name: parsed.option("--name").unwrap_or("iPhone").to_owned(),
        scope,
        ttl_seconds: Some(ttl),
        url: Some(url.clone()),
        relay: false,
    };
    let answer = match edge::issue_pairing(app, request).await {
        Ok(answer) => answer,
        Err(why) => return refused(&why),
    };
    let Some(uri) = answer["uri"].as_str() else {
        return ToolAnswer::said(1, "the Host's answer had no pairing link");
    };
    if parsed.flags.contains("--json") {
        // The one-time code appears only in the URI. TUI reads this URI and expires_at.
        return printed_json(&json!({
            "device_name": answer["device_name"],
            "scope": answer["scope"],
            "created_at": answer["created_at"],
            "expires_at": answer["expires_at"],
            "url": answer["url"],
            "uri": uri,
        }));
    }
    let qr = render_qr(uri);
    let mut output = format!("{qr}{uri}\nExpires in {ttl} seconds; one use only.");
    if let Some(warning) = loopback_lan_warning(app.config.listen, &url) {
        output.push_str("\n\n");
        output.push_str(&warning);
    }
    ToolAnswer::printed(0, output)
}

fn address(app: &App, parsed: &Parsed) -> Result<String, String> {
    let listen = app.config.listen;
    let relay_url = app.connector.pairing_url();
    let relay_configured = relay_url.is_some();
    let allow_local =
        parsed.flags.contains("--allow-local") || parsed.flags.contains("--allow-loopback");
    let raw = if parsed.flags.contains("--relay") {
        relay_url.ok_or_else(|| {
            "managed relay is not configured on this Host. Configure a relay first \
             (see docs/security/relay-authentication.md) or pair over Tailscale/LAN."
                .to_owned()
        })?
    } else if let Some(explicit) = parsed.option("--url").filter(|url| !url.trim().is_empty()) {
        explicit.to_owned()
    } else {
        resolved_urls(app).primary
    };
    checked_url(&raw, allow_local, listen, relay_configured)
}

fn detect_tailscale_serve_url(listen_port: u16) -> Option<String> {
    let output = crate::child::command("tailscale")
        .args(["serve", "status", "--json"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    parse_tailscale_serve_url(&stdout, listen_port)
}

/// Parse `tailscale serve status --json` and return the HTTPS URL proxying `listen_port`, if any.
fn parse_tailscale_serve_url(raw_json: &str, listen_port: u16) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw_json).ok()?;
    let web = parsed.get("Web")?.as_object()?;
    let mut fallback: Option<String> = None;
    for (host_port, entry) in web {
        let Some(handlers) = entry.get("Handlers").and_then(Value::as_object) else {
            continue;
        };
        for (mount, handler) in handlers {
            let Some(proxy) = handler.get("Proxy").and_then(Value::as_str) else {
                continue;
            };
            if !proxy_targets_port(proxy, listen_port) {
                continue;
            }
            let Some(base) = format_tailscale_https_url(host_port) else {
                continue;
            };
            if mount == "/" {
                return Some(base);
            }
            if fallback.is_none() {
                let suffix = mount.trim_end_matches('/');
                fallback = Some(if suffix.is_empty() {
                    base
                } else {
                    format!("{base}{suffix}")
                });
            }
        }
    }
    fallback
}

fn proxy_targets_port(proxy: &str, listen_port: u16) -> bool {
    let trimmed = proxy.trim();
    if let Ok(url) = Url::parse(trimmed) {
        return url.port_or_known_default() == Some(listen_port);
    }
    if let Ok(url) = Url::parse(&format!("http://{trimmed}")) {
        return url.port() == Some(listen_port);
    }
    false
}

fn format_tailscale_https_url(host_port: &str) -> Option<String> {
    let trimmed = host_port.trim();
    let (host, port) = match trimmed.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (trimmed, None),
    };
    let host = host.trim_end_matches('.');
    if host.is_empty() || !host.contains('.') {
        return None;
    }
    match port {
        None | Some("443") => Some(format!("https://{host}")),
        Some(p) => Some(format!("https://{host}:{p}")),
    }
}

fn local_url_help(listen: SocketAddr, relay_configured: bool) -> String {
    let port = listen.port();
    let loopback_note = if listen.ip().is_loopback() {
        format!(
            "\nNote: this Host is currently bound to {listen} (loopback only), so phones on \
             your LAN cannot reach it directly until you expose it via Tailscale Serve or \
             restart the Host bound to LAN (`--listen 0.0.0.0:{port}`).\n"
        )
    } else {
        String::new()
    };
    let lan_step = if listen.ip().is_loopback() {
        format!(
            "Same Wi-Fi (LAN):\n\
             \x20 1. Restart the Host with `--listen 0.0.0.0:{port}` (or pass `--listen 0.0.0.0:{port}` to `install-host`).\n\
             \x20 2. Run: clarp-admin pair create --url http://<lan-ip>:{port} --allow-local\n\
             \x20    (`--allow-local` / `--allow-loopback` allows private LAN or loopback URLs.)"
        )
    } else {
        format!(
            "Same Wi-Fi (LAN):\n\
             \x20 clarp-admin pair create --url http://<lan-ip>:{port} --allow-local\n\
             \x20 (`--allow-local` / `--allow-loopback` allows private LAN or loopback URLs.)"
        )
    };
    let relay_step = if relay_configured {
        "Relay:\n  clarp-admin pair create --relay".to_owned()
    } else {
        "Relay (no relay configured yet):\n\
         \x20 Configure a managed relay first (see docs/security/relay-authentication.md), then run:\n\
         \x20 clarp-admin pair create --relay"
            .to_owned()
    };
    format!(
        "pairing URL is local or tailnet-only; pass --url with an address your phone can reach.\n\
         {loopback_note}\
         \n\
         Recommended (Tailscale):\n\
         \x20 tailscale serve --bg {port}\n\
         \x20 clarp-admin pair create\n\
         \x20 (or: clarp-admin pair create --url https://<your-machine>.<your-tailnet>.ts.net)\n\
         \n\
         {lan_step}\n\
         \n\
         {relay_step}"
    )
}

fn loopback_lan_warning(listen: SocketAddr, pairing_url: &str) -> Option<String> {
    if !listen.ip().is_loopback() {
        return None;
    }
    let parsed = Url::parse(pairing_url).ok()?;
    let is_lan_ip = match parsed.host()? {
        Host::Ipv4(ip) => ip.is_private() || ip.is_link_local(),
        Host::Ipv6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
        Host::Domain(name) => name.trim_end_matches('.').ends_with(".local"),
    };
    if !is_lan_ip {
        return None;
    }
    let port = listen.port();
    Some(format!(
        "Warning: this Host is currently listening on {listen} (loopback only), so {pairing_url} \
         will refuse connections from other devices until the Host is restarted with \
         `--listen 0.0.0.0:{port}` (or exposed with `tailscale serve --bg {port}`)."
    ))
}

fn checked_url(
    raw: &str,
    allow_local: bool,
    listen: SocketAddr,
    relay_configured: bool,
) -> Result<String, String> {
    let url = Url::parse(raw.trim()).map_err(|_| VALID_URL.to_owned())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(VALID_URL.to_owned());
    }
    let local = match url.host().ok_or_else(|| VALID_URL.to_owned())? {
        Host::Domain(name) => {
            // A .ts.net name can be public through Tailscale Funnel.
            let name = name.trim_end_matches('.');
            !name.contains('.') || name.ends_with(".localhost") || name.ends_with(".local")
        }
        Host::Ipv4(ip) => private_ip(ip.into()),
        Host::Ipv6(ip) => private_ip(ip.into()),
    };
    if local && !allow_local {
        return Err(local_url_help(listen, relay_configured));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || (first == 100 && (64..=127).contains(&second))
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn tailscale_serve_parser_detects_root_https_proxy_for_host_port() {
        let raw = r#"{
            "TCP": { "443": { "HTTPS": true } },
            "Web": {
                "studio.tail1234.ts.net:443": {
                    "Handlers": {
                        "/": { "Proxy": "http://127.0.0.1:7690" }
                    }
                }
            }
        }"#;
        assert_eq!(
            parse_tailscale_serve_url(raw, 7690).as_deref(),
            Some("https://studio.tail1234.ts.net")
        );
        assert_eq!(parse_tailscale_serve_url(raw, 8080), None);
    }

    #[test]
    fn tailscale_serve_parser_preserves_non_default_https_port() {
        let raw = r#"{
            "Web": {
                "studio.tail1234.ts.net:8443": {
                    "Handlers": {
                        "/": { "Proxy": "http://localhost:7690/" }
                    }
                }
            }
        }"#;
        assert_eq!(
            parse_tailscale_serve_url(raw, 7690).as_deref(),
            Some("https://studio.tail1234.ts.net:8443")
        );
    }

    #[test]
    fn tailscale_serve_parser_ignores_empty_or_malformed_output() {
        assert_eq!(parse_tailscale_serve_url("{}", 7690), None);
        assert_eq!(parse_tailscale_serve_url("not json", 7690), None);
    }

    #[test]
    fn local_url_error_includes_actionable_tailscale_lan_and_relay_commands() {
        let loopback: SocketAddr = "127.0.0.1:7690".parse().unwrap();
        let err = checked_url("http://127.0.0.1:7690", false, loopback, false).unwrap_err();
        assert!(err.contains("local or tailnet-only"));
        assert!(err.contains("loopback only"));
        assert!(err.contains("--listen 0.0.0.0:7690"));
        assert!(err.contains("tailscale serve --bg 7690"));
        assert!(err.contains("clarp-admin pair create --url http://<lan-ip>:7690 --allow-local"));
        assert!(err.contains("--allow-loopback"));
        assert!(err.contains("no relay configured yet"));
        assert!(err.contains("clarp-admin pair create --relay"));

        let lan_bound: SocketAddr = "0.0.0.0:7690".parse().unwrap();
        let err_relay = checked_url("http://192.168.1.5:7690", false, lan_bound, true).unwrap_err();
        assert!(!err_relay.contains("loopback only"));
        assert!(!err_relay.contains("no relay configured yet"));
        assert!(err_relay.contains("clarp-admin pair create --relay"));

        // --allow-local / --allow-loopback permits private LAN/loopback URLs.
        assert_eq!(
            checked_url("http://192.168.1.5:7690/", true, loopback, false).unwrap(),
            "http://192.168.1.5:7690"
        );
        // Warning triggers for LAN IPs when Host is bound to loopback, not for loopback itself.
        assert!(loopback_lan_warning(loopback, "http://192.168.1.5:7690").is_some());
        assert!(loopback_lan_warning(loopback, "http://127.0.0.1:7690").is_none());
        assert!(loopback_lan_warning(lan_bound, "http://192.168.1.5:7690").is_none());
    }
}
