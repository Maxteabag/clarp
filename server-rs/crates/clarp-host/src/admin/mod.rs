//! What the administrator does from the command line, by asking the Host that is running.
//!
//! Commands normally ask the Host over HTTP with the administrator's token. Paired-device
//! migration is performed against the destination fleet store before the Host starts.


use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::Value;

mod commands;
mod import;
mod import_devices;
mod import_jobs;
mod import_settings;
mod offline_import;
mod tool;
#[cfg(test)]
mod tests;

pub use commands::{network, pair, peer};
pub(crate) use import::movable;
pub use import::import;
pub use tool::{ToolOutcome, tool};

pub const PAIR_USAGE: &str =
    "usage: clarp-host pair --url URL | --relay [--name DEVICE] [--scope full|limited] \
[--ttl SECONDS] [--host ADDR:PORT]
URL is the address the device will reach this Host at; with --relay it is the relay's address
for this Host. The administrator's token is read from CLARP_HOST_TOKEN.";

pub const NETWORK_USAGE: &str = "usage: clarp-host network relay status [--host ADDR:PORT]
Says whether this Host is reached through the connection relay, how the connection stands, and
the address a phone is paired with through it. The administrator's token is read from
CLARP_HOST_TOKEN.";

pub const PEER_USAGE: &str =
    "usage: clarp-host peers add [NAME] URL --code CODE [--device-name NAME]
       clarp-host peers add [NAME] URL --token-stdin
       clarp-host peers list | peers remove NAME
Use --host ADDR:PORT to name this Host on loopback. It takes the administrator's token from
CLARP_HOST_TOKEN. A named peer can receive clarp-admin prompt --server NAME.";

pub const IMPORT_USAGE: &str =
    "usage: clarp-host import --from ADDR:PORT --session NAME [--host ADDR:PORT] [--files]
                         [--files-from ADDR:PORT]
       clarp-host import --back --from ADDR:PORT --session NAME [--host ADDR:PORT]
       clarp-host import --devices --from-db PATH --data DIR
       clarp-host import --settings --from-db PATH --data DIR [--dry-run]
       clarp-host import --jobs --from-db PATH --data DIR [--dry-run]
Stop the Python Host before reading its database. Run a writing import before starting the
Rust Host, and for --jobs stop the Rust Host first. --dry-run prints the same plan without
updating the destination. PATH is the Python state.sqlite and DIR is the Rust Host's --data
directory with fleet.db. --jobs carries each running background job of an agent that has moved
here, as it stands, so that its worker, which keeps running, goes on reporting to this Host; a
job whose worker is gone, or that this Host already has, is left.
Reads the agent NAME, its conversation, its library, its plans and goals and the files it
published or shows from the Host at --from and gives them to this Host. With --files only
the files are given, for an agent that is here already: a move whose files did not all
arrive is finished that way. A file that answers 404 at --from is asked for at
--files-from: a conversation that came from another Host names files that stayed there.
With --back, hold the imported agent here and take back the source Host's move mark.
The other Host's token is read from CLARP_SOURCE_TOKEN, this Host's from CLARP_HOST_TOKEN,
and the token of the Host at --files-from from CLARP_FILES_TOKEN.";

/// How many rows of a conversation are asked for at a time.
const PAGE: usize = 1_000;

/// Sends one request to the Host at `address` and returns the status with the body as JSON.
fn request(
    method: &str,
    address: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
) -> Result<(u16, Value), String> {
    marked_request(method, address, path, token, false, body)
}

/// [`request`], saying that the administrator's token is the owner's on purpose where it is
/// ([`crate::OWNER_MODE_HEADER`]).
fn marked_request(
    method: &str,
    address: &str,
    path: &str,
    token: &str,
    owner_mode: bool,
    body: Option<&Value>,
) -> Result<(u16, Value), String> {
    let address = address.trim_start_matches("http://").trim_end_matches('/');
    let mut stream = TcpStream::connect(address)
        .map_err(|error| format!("no Host answers at {address}: {error}"))?;
    let timeout = Some(Duration::from_secs(120));
    stream
        .set_read_timeout(timeout)
        .and_then(|()| stream.set_write_timeout(timeout))
        .map_err(|error| error.to_string())?;
    let body = body.map(Value::to_string).unwrap_or_default();
    let authorization = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    let authorization = if owner_mode && !token.is_empty() {
        format!("{authorization}{}: 1\r\n", crate::OWNER_MODE_HEADER)
    } else {
        authorization
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{authorization}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()))
        .map_err(|error| error.to_string())?;
    let mut answer = String::new();
    stream
        .read_to_string(&mut answer)
        .map_err(|error| error.to_string())?;
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("the Host's answer was not an HTTP response")?;
    Ok((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

/// One request whose body and answer are bytes: a file on its way from one Host to another.
/// Returns the status, the answer's declared type and its body.
fn exchange(
    method: &str,
    address: &str,
    path: &str,
    token: &str,
    said: &[(&str, String)],
    body: &[u8],
) -> Result<(u16, String, Vec<u8>), String> {
    let address = address.trim_start_matches("http://").trim_end_matches('/');
    let mut stream = TcpStream::connect(address)
        .map_err(|error| format!("no Host answers at {address}: {error}"))?;
    let timeout = Some(Duration::from_secs(120));
    stream
        .set_read_timeout(timeout)
        .and_then(|()| stream.set_write_timeout(timeout))
        .map_err(|error| error.to_string())?;
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !token.is_empty() {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in said {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .map_err(|error| error.to_string())?;
    let mut answer = Vec::new();
    stream
        .read_to_end(&mut answer)
        .map_err(|error| error.to_string())?;
    let end = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("the Host's answer was not an HTTP response")?;
    let head = String::from_utf8_lossy(&answer[..end]).into_owned();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("the Host's answer was not an HTTP response")?;
    let declared = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-type"))
        .map_or("", |(_, value)| value.trim())
        .to_string();
    Ok((status, declared, answer.split_off(end + 4)))
}

pub fn post(address: &str, path: &str, token: &str, body: &Value) -> Result<(u16, Value), String> {
    request("POST", address, path, token, Some(body))
}

/// Asks a Host for something and returns it. Anything but a 200 is an error that says what.
fn get(address: &str, path: &str, token: &str) -> Result<Value, String> {
    match request("GET", address, path, token, None)? {
        (200, answer) => Ok(answer),
        (status, answer) => Err(format!(
            "the Host at {address} answered {status} to {path}: {}",
            answer["error"].as_str().unwrap_or("no reason given")
        )),
    }
}
