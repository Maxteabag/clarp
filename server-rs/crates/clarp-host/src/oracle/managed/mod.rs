//! Billing authority for Gemini Live. Resolve once before claiming a call.
//! A managed selection is never retried as a different billable transport.

mod transport;
mod wire;

use crate::config::{EffectiveGateway, HostMode};
use crate::edge::App;
use crate::fleet::Directory;
use crate::org::{EffectivePolicy, PolicyBundle, ToolDecision};
use crate::owner::OwnerFile;
use crate::voice::central::LiveLease;
use clarp_kernel::oracle::VOICE_KEY;
use serde_json::{Value, json};
use url::{Host, Url};

pub(super) use wire::Input;

pub(super) const BILLING: &str = "oracle.gemini_billing";
pub(super) const MODEL: &str = "gemini-live-2.5-flash-native-audio";

pub(super) enum Access {
    Personal,
    Denied,
    Unavailable,
    Live(Lease),
}

#[derive(PartialEq, Eq)]
enum Account {
    Org,
    Computer(LiveLease),
}

#[derive(PartialEq, Eq)]
pub(super) struct Lease {
    account: Account,
    origin: String,
    signature: Option<String>,
}

fn allowed_origin(raw: &str, policy: Option<&EffectivePolicy>) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if raw != url.origin().ascii_serialization()
        || policy.is_some_and(|p| p.is_domain_denied(url.host_str().unwrap_or_default()))
    {
        return false;
    }
    match (url.scheme(), url.host()) {
        ("https", Some(Host::Domain(name))) => {
            name.contains('.') && !name.ends_with('.') && !name.ends_with(".localhost")
        }
        ("http", Some(Host::Ipv4(ip))) => ip.is_loopback(),
        ("http", Some(Host::Ipv6(ip))) => ip.is_loopback(),
        _ => false,
    }
}

// The owner pins the gateway at startup. Rotating or removing its configuration
// invalidates an active call. A policy can restrict the pin, never move its key.
fn settings(app: &App) -> Option<bool> {
    let mut subscribed = true;
    let mut seen = false;
    let pin = &app.config.gateway;
    let primary = app
        .config
        .config_dir
        .as_ref()
        .map(|p| p.join(crate::config::CONFIG_FILE));
    for path in [primary, app.config.speech_keys.clone()]
        .into_iter()
        .flatten()
    {
        let owner = OwnerFile::new(Some(path));
        let Some(doc) = owner.read_shared() else {
            if owner.unreadable().is_some() {
                return None;
            }
            continue;
        };
        if let Some(flag) = doc.get("oracle").and_then(|o| o.get("use_subscription")) {
            subscribed &= flag.as_bool()?;
        }
        if let Some(gateway) = doc.get("gateway").filter(|_| !seen) {
            seen = true;
            let text = |name: &str| {
                gateway
                    .get(name)
                    .and_then(toml::Value::as_str)
                    .unwrap_or("")
                    .trim()
            };
            let flag = |name: &str| {
                gateway
                    .get(name)
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false)
            };
            let raw = text("base_url");
            if raw.strip_suffix('/').unwrap_or(raw) != pin.base_url
                || text("api_key") != pin.api_key()
                || flag("managed_mode") != pin.managed_mode
                || flag("enabled") != pin.enabled
            {
                return None;
            }
        }
    }
    (seen || (!pin.managed_mode && pin.api_key().is_empty())).then_some(subscribed)
}

fn policy(bundle: Option<&PolicyBundle>) -> Result<Option<EffectivePolicy>, ()> {
    let policy = bundle.map(EffectivePolicy::from_bundle);
    if policy.as_ref().is_some_and(|p| !p.cloud_speech_allowed()) {
        return Err(());
    }
    Ok(policy)
}

impl Access {
    pub(super) fn resolve(app: &App, directory: &Directory) -> Self {
        let bundle = app.org.bundle();
        // An enrolled Host must not race its initial signed policy fetch.
        if app.config.org_url.is_some() && bundle.is_none() {
            return Self::Denied;
        }
        let Ok(policy) = policy(bundle.as_ref()) else {
            return Self::Denied;
        };
        let Some(subscribed) = settings(app) else {
            return Self::Unavailable;
        };
        let pin = &app.config.gateway;
        let gateway = EffectiveGateway::resolve(pin, bundle.as_ref());
        let central = &app.mouth.central;
        let (account, origin) = if gateway.host_mode == HostMode::Managed {
            if !subscribed
                || !gateway.enabled
                || gateway.base_url != pin.base_url
                || app
                    .config
                    .org_url
                    .as_ref()
                    .is_some_and(|url| *url != pin.base_url)
                || pin.api_key().is_empty()
                || pin.api_key().starts_with("cav1.")
                || !pin.api_key().bytes().all(|b| b.is_ascii_graphic())
            {
                return Self::Unavailable;
            }
            (Account::Org, gateway.base_url)
        } else if subscribed && let Some(link) = central.live_lease() {
            let origin = link.origin().to_owned();
            (Account::Computer(link), origin)
        } else if directory.setting(BILLING) == Some("managed")
            || (subscribed && central.live_reserved())
        {
            return Self::Unavailable;
        } else {
            return Self::Personal;
        };
        if !allowed_origin(&origin, policy.as_ref()) {
            return Self::Unavailable;
        }
        // The provider asks for delegate_to_agent. Direct routing then invokes
        // investigate_with_oracle. Neither step can bypass an approval rule.
        let direct_contact = policy.as_ref().is_none_or(|policy| {
            ["delegate_to_agent", "investigate_with_oracle"]
                .iter()
                .all(|name| policy.evaluate_tool(name) == ToolDecision::Allow)
        });
        if !direct_contact {
            return Self::Unavailable;
        }
        Self::Live(Lease {
            account,
            origin,
            signature: bundle.map(|b| b.signature),
        })
    }

    pub(super) fn project(&self, choice: &mut Value) {
        match self {
            Self::Live(lease) => {
                let source = match lease.account {
                    Account::Org => "org",
                    Account::Computer(_) => "audio-central",
                };
                choice["gemini"] = json!({
                    "source": source, "model": MODEL, "voice": "managed",
                    "direct_contact_tools": true,
                    "direct_contact_context": true, "text_input": true
                });
            }
            Self::Denied | Self::Unavailable if choice["selected"] == "gemini" => {
                choice["provider"] = json!("gemini");
                choice["fallback_reason"] = json!("Managed Gemini Live unavailable");
            }
            _ => {}
        }
        if matches!(self, Self::Denied) {
            choice["available"] = json!([]);
        }
    }

    pub(super) fn selected(self, choice: &Value) -> Result<Option<Lease>, ()> {
        match self {
            Self::Denied => Err(()),
            Self::Unavailable if choice["selected"] == "gemini" => Err(()),
            Self::Live(lease) if choice["selected"] == "gemini" => Ok(Some(lease)),
            _ => Ok(None),
        }
    }
}

impl Lease {
    pub(super) fn current(&self, app: &App) -> bool {
        let directory = app.fleet.directory();
        let selected = directory.setting(VOICE_KEY);
        if selected.is_some_and(|v| !v.is_empty() && v != "gemini") {
            return false;
        }
        if selected.is_none_or(str::is_empty) {
            let owner = OwnerFile::new(app.config.speech_keys.clone());
            let value = owner
                .read_shared()
                .and_then(|doc| crate::owner::text_at(&doc, &["oracle", "voice_provider"]));
            if value.is_some_and(|v| !v.eq_ignore_ascii_case("gemini")) {
                return false;
            }
        }
        if !app.org.still_verified(self.signature.as_deref()) || settings(app) != Some(true) {
            return false;
        }
        match &self.account {
            Account::Org => true,
            Account::Computer(link) => link.current(&app.mouth.central),
        }
    }
}
