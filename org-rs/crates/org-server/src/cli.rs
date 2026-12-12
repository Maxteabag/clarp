//! Org client commands. Do not initialize a server, sign a bundle, inspect
//! conversations, follow redirects or put a bearer in the process arguments.
mod commands;
use org_core::ApiError;
use reqwest::{Client, Method, Url};
use serde_json::{json, Value};
use std::net::IpAddr;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "\
Set POD_ORG_URL and POD_ORG_TOKEN. Append --json for machine-readable output.
pod-org-host skill-draft --name NAME --scope SCOPE --file FILE --consent [--version 1.0.0] [--description TEXT]
pod-org-host skill-draft redact --file FILE
pod-org-host skill-draft list
pod-org-host skill-draft approve|reject|withdraw PROPOSAL_ID
pod-org-host skill-draft subscribe|unsubscribe --scope SCOPE
pod-org-host skill-draft subscriptions
pod-org-host front-desk register DESK --group GROUP [--owner USER_ID] --source ARTIFACT_ID [--source ...]
pod-org-host front-desk list|inbox
pod-org-host front-desk accept|remove DESK
pod-org-host front-desk ask DESK --question TEXT [--read-only|--escalate]
pod-org-host front-desk status DESK APPROVAL_ID
pod-org-host front-desk approve|reject APPROVAL_ID
Use - for FILE or TEXT to read stdin. SCOPE is personal, group:<slug> or org.
Questions requesting judgment go to the designated owner unless --read-only is set.";

enum Command {
    Local(Value),
    Request(Method, String, Option<Value>),
}

pub fn handles(args: &[String]) -> bool {
    matches!(
        args.iter().find(|s| *s != "--json").map(String::as_str),
        Some("skill-draft" | "front-desk")
    )
}

pub async fn run(args: &[String]) -> ExitCode {
    let words = args
        .iter()
        .map(String::as_str)
        .filter(|s| *s != "--json")
        .collect::<Vec<_>>();
    let json_output = args.len() != words.len();
    if matches!(&words[..], [_, "--help" | "-h"]) {
        if json_output {
            println!("{}", json!({"help":HELP}));
        } else {
            println!("{HELP}");
        }
        return ExitCode::SUCCESS;
    }
    let result = match commands::parse(&words) {
        Ok(Command::Local(data)) => Ok(data),
        Ok(Command::Request(method, path, body)) => send(method, &path, body).await,
        Err(err) => Err(err),
    };
    match result {
        Ok(value) => {
            if json_output {
                println!("{value}");
            } else if let Some(answer) = value["answer"].as_str() {
                println!(
                    "{}\nSource: {} ({})",
                    printable(answer),
                    value["source"]["title"],
                    value["source"]["artifact_id"]
                );
            } else if value["local_only"] == true {
                println!(
                    "{}",
                    printable(value["content"].as_str().unwrap_or_default())
                );
            } else {
                println!("{value:#}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if json_output {
                println!(
                    "{}",
                    json!({"error":err.code,"message":err.message,"status":err.status.as_u16()})
                );
            } else {
                eprintln!("{} ({})", printable(&err.message), printable(&err.code));
                if err.code == "usage" {
                    eprintln!("{HELP}");
                }
            }
            ExitCode::FAILURE
        }
    }
}

fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn destination(base: &str, path: &str) -> Result<Url, ApiError> {
    let invalid =
        || ApiError::bad_request("invalid_url", "set POD_ORG_URL to the Org HTTPS origin");
    let url = Url::parse(base).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(invalid)?;
    let local = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || url.scheme() == "http" && local)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    Url::parse(&format!("{}{path}", url.as_str().trim_end_matches('/'))).map_err(|_| invalid())
}

async fn send(method: Method, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
    let url = destination(&std::env::var("POD_ORG_URL").unwrap_or_default(), path)?;
    let token = std::env::var("POD_ORG_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| ApiError::unauthorized("missing_token", "set POD_ORG_TOKEN"))?;
    let transport =
        |_| ApiError::internal("Org request failed. Check the queue before retrying a write.");
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(transport)?;
    let mut req = client.request(method, url).bearer_auth(token.trim());
    if let Some(value) = body {
        req = req.json(&value);
    }
    let response = req.send().await.map_err(transport)?;
    let status = response.status();
    let value = response.json::<Value>().await.map_err(|_| {
        ApiError::new(
            status,
            "invalid_response",
            "expected a JSON response from the Org Host",
        )
    })?;
    if !status.is_success() {
        return Err(ApiError::new(
            status,
            value["error"].as_str().unwrap_or("request_failed"),
            value["message"].as_str().unwrap_or("Org request refused"),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_nonlocal_cleartext_credentials_fragments_and_query_parameters() {
        for url in [
            "http://intranet",
            "https://name:secret@example.test",
            "https://example.test/?token=value",
            "https://example.test/#fragment",
            "file:///tmp",
        ] {
            assert!(destination(url, "/v1/skills/proposals").is_err());
        }
        for url in [
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
            "https://org.example.test/pod",
        ] {
            assert_eq!(
                destination(url, "/v1/front-desk").unwrap().as_str(),
                format!("{url}/v1/front-desk")
            );
        }
    }
}
