//! Peer management, pairing, and relay status CLI commands.

use std::net::ToSocketAddrs;

use serde_json::{Value, json};

use super::{get, post, request};

/// `clarp-host peer`: names another Host for the running Host, lists the ones it knows, or
/// forgets one. Returns what to show.
pub fn peer(
    args: impl Iterator<Item = String>,
    token: &str,
    peer_token: &str,
    json_output: bool,
) -> Result<String, String> {
    peer_command(
        args,
        token,
        peer_token,
        "127.0.0.1:7690".to_string(),
        json_output,
    )
}

pub(super) fn peer_command(
    mut args: impl Iterator<Item = String>,
    token: &str,
    peer_token: &str,
    mut host: String,
    json_output: bool,
) -> Result<String, String> {
    let mut words = Vec::new();
    let (mut code, mut explicit_token, mut device_name) = (None, None, None);
    let mut token_stdin = false;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--host" => host = value()?,
            "--code" if code.is_none() => code = Some(value()?),
            "--device-name" if device_name.is_none() => device_name = Some(value()?),
            "--token" if explicit_token.is_none() => explicit_token = Some(value()?),
            "--token-stdin" if !token_stdin => token_stdin = true,
            flag if flag.starts_with('-') => {
                return Err("unknown or repeated peer option".to_string());
            }
            _ => words.push(arg),
        }
    }
    // A pairing token may go back to this Host only over loopback. Use the resolved
    // address in every request so a later lookup cannot change the destination.
    let host = host.trim_start_matches("http://").trim_end_matches('/');
    let host = host
        .to_socket_addrs()
        .map_err(|_| "invalid local Host address")?
        .find(|address| address.ip().is_loopback())
        .ok_or("the local Host address must be on loopback")?
        .to_string();
    let refused = |status: u16, answer: &Value| {
        let why = answer["error"].as_str().unwrap_or("no reason given");
        format!("the Host refused ({status}): {why}")
    };
    let modes = usize::from(code.is_some())
        + usize::from(explicit_token.is_some())
        + usize::from(token_stdin);
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["add", positions @ ..] if (1..=2).contains(&positions.len()) => {
            let (alias, url) = match positions {
                [name, url] => (name.trim(), *url),
                [url] => ("", *url),
                _ => return Err("say which peer URL to add".to_string()),
            };
            let url = crate::peers::normalize_url(url).ok_or("peer requires an HTTP(S) URL")?;
            if modes > 1 || (modes == 0 && (json_output || peer_token.is_empty())) {
                return Err("give exactly one of --code, --token-stdin or --token".to_string());
            }
            if device_name.is_some() && code.is_none() {
                return Err("--device-name requires --code".to_string());
            }
            // Check local authority before spending a code or reading the other Host.
            let (status, answer) = request("GET", &host, "/peers", token, None)?;
            if status != 200 {
                return Err(refused(status, &answer));
            }
            crate::peers::warn_plain_http(url);
            let paired = code.is_some();
            let identity = if paired {
                crate::peers::identity(url).map_err(|code| format!("peer identity: {code}"))?
            } else if modes > 0 {
                crate::peers::identity(url).unwrap_or_default()
            } else {
                serde_json::Map::new()
            };
            let learned_name = crate::peers::reported(&identity, "name");
            let name = if alias.is_empty() {
                learned_name
                    .as_deref()
                    .ok_or("could not learn the peer's name; give it: peers add NAME URL")?
            } else {
                alias
            };
            let server_id = crate::peers::reported(&identity, "server_id").unwrap_or_default();
            let credential = if let Some(code) = code {
                if code.trim().is_empty() {
                    return Err("--code needs a pairing code".to_string());
                }
                let device_name = match device_name.filter(|name| !name.is_empty()) {
                    Some(name) => name,
                    None => {
                        let info = get(&host, "/server-info", token)?;
                        let name = info["name"]
                            .as_str()
                            .ok_or("the local Host did not report a name")?;
                        format!("{name} (peer Host)")
                    }
                };
                crate::peers::exchange_code(url, &code, &device_name)
                    .map_err(|code| format!("peer pairing: {code}"))?
            } else if token_stdin {
                let mut credential = String::new();
                std::io::stdin()
                    .read_line(&mut credential)
                    .map_err(|_| "could not read peer token")?;
                credential
            } else {
                explicit_token.unwrap_or_else(|| peer_token.to_string())
            };
            let named = json!({
                "name": name, "url": url, "token": credential.trim(), "server_id": server_id,
            });
            match post(&host, "/peers", token, &named)? {
                (200, answer) if json_output => {
                    serde_json::to_string_pretty(&answer).map_err(|error| error.to_string())
                }
                (200, answer) => Ok(format!(
                    "{} is the Host at {}",
                    answer["name"].as_str().unwrap_or(name),
                    answer["url"].as_str().unwrap_or(url)
                )),
                (status, answer) => Err(refused(status, &answer)),
            }
        }
        ["list"] if modes == 0 && device_name.is_none() => {
            let peers = get(&host, "/peers", token)?;
            if json_output {
                return serde_json::to_string_pretty(&peers).map_err(|error| error.to_string());
            }
            let lines: Vec<String> = peers
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|peer| {
                    let off = if peer["enabled"] == false {
                        " (off)"
                    } else {
                        ""
                    };
                    format!(
                        "{} {}{off}",
                        peer["name"].as_str().unwrap_or(""),
                        peer["url"].as_str().unwrap_or("")
                    )
                })
                .collect();
            Ok(lines.join("\n"))
        }
        ["remove", name] if modes == 0 && device_name.is_none() => {
            let mut path =
                url::Url::parse("http://localhost/peers").map_err(|error| error.to_string())?;
            path.path_segments_mut()
                .map_err(|()| "invalid peer route")?
                .push(name);
            match request("DELETE", &host, path.path(), token, None)? {
                (200, _) => Ok(format!("removed peer: {name}")),
                (status, answer) => Err(refused(status, &answer)),
            }
        }
        _ => Err("say what to do: add [NAME] URL, list, or remove NAME".to_string()),
    }
}

/// `clarp-host pair`: has the running Host issue a pairing code, and returns what to show.
pub fn pair(mut args: impl Iterator<Item = String>, token: &str) -> Result<String, String> {
    let (mut url, mut name, mut scope, mut ttl) =
        (None, "iPhone".to_string(), "full".to_string(), 600i64);
    let mut host = "127.0.0.1:7690".to_string();
    let mut relay = false;
    while let Some(arg) = args.next() {
        let mut value = |what: &str| args.next().ok_or(format!("{arg} needs {what}"));
        match arg.as_str() {
            "--url" => url = Some(value("an address")?),
            "--relay" => relay = true,
            "--name" => name = value("a name")?,
            "--scope" => scope = value("full or limited")?,
            "--ttl" => {
                ttl = value("a number of seconds")?
                    .parse()
                    .map_err(|_| "--ttl needs a number of seconds".to_string())?;
            }
            "--host" => host = value("an address")?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let mut asked = json!({ "device_name": name, "scope": scope, "ttl_seconds": ttl });
    if relay {
        // The Host knows its relay's address for it: nothing is read here.
        asked["relay"] = json!(true);
    } else {
        let none = "pairing needs --url: the address the device will reach this Host at";
        asked["url"] = json!(url.ok_or(none)?);
    }
    let (status, answer) = post(&host, "/pairing/issue", token, &asked)?;
    if status != 200 {
        let why = answer["error"].as_str().unwrap_or("no reason given");
        return Err(format!("the Host refused ({status}): {why}"));
    }
    let uri = answer["uri"]
        .as_str()
        .ok_or("the Host's answer had no pairing link")?;
    Ok(format!(
        "{uri}\nOpen this link on the device. It expires in {ttl} seconds and works once."
    ))
}

/// `clarp-host network relay status`: how the running Host stands with its relay, as the
/// Python Host's own command shows it.
pub fn network(mut args: impl Iterator<Item = String>, token: &str) -> Result<String, String> {
    let asked = (args.next(), args.next());
    if asked != (Some("relay".to_string()), Some("status".to_string())) {
        return Err("say what to show: relay status".to_string());
    }
    let mut host = "127.0.0.1:7690".to_string();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => host = args.next().ok_or("--host needs an address")?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let mut status = get(&host, "/network/relay", token)?;
    if status.is_object() && status.get("configured").is_none() {
        status["configured"] = json!(false);
    }
    serde_json::to_string_pretty(&status).map_err(|error| error.to_string())
}
