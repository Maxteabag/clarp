//! Shared Settings and Organization connector rows. Each surface owns its
//! authenticated client, browser listener and model independently.
use crate::{App, AppWindow, OrgBridge, SettingRow};
use chrono::{DateTime, Local};
use clarp_core::{
    i18n::{self, format},
    tr,
};
use clarp_net::connectors::{Client, Connector, Failure, List};
use clarp_presenter::settings_layout::SettingScope;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    cell::RefCell,
    process::{Command, Stdio},
    sync::Arc,
};
use tokio::task::JoinHandle;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Host,
    Org,
}

thread_local! {
    static HOST: RefCell<Panel> = RefCell::default();
    static ORG: RefCell<Panel> = RefCell::default();
}

#[derive(Default)]
struct Panel {
    client: Option<Arc<Client>>,
    list: List,
    revision: Uuid,
    task: Option<JoinHandle<()>>,
    connecting: Option<String>,
    error: Option<Failure>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

enum Action {
    Refresh,
    Connect(String),
    Disconnect(String),
    Policy(String, bool),
}

// The ordinary link opener can copy links to the clipboard or log errors
// containing the whole URL. Sign-in links must go only to the system browser.
async fn browser(address: &str) -> Result<(), Failure> {
    let mut command = Command::new(crate::platform::OPENER);
    command
        .arg(address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("connector-browser".into())
        .spawn(move || {
            let _ = tx.send(command.status().is_ok_and(|status| status.success()));
        })
        .map_err(|_| Failure::Browser)?;
    if rx.await.unwrap_or(false) {
        Ok(())
    } else {
        Err(Failure::Browser)
    }
}

impl Scope {
    fn panel(self) -> &'static std::thread::LocalKey<RefCell<Panel>> {
        match self {
            Self::Host => &HOST,
            Self::Org => &ORG,
        }
    }

    fn show(self, app: &App, window: &AppWindow) {
        match self {
            Self::Host => crate::settings_view::show(app, window),
            Self::Org => {
                let rows = ORG.with_borrow(|p| p.rows(self));
                window
                    .global::<OrgBridge>()
                    .set_connector_rows(ModelRc::new(VecModel::from(rows)));
            }
        }
    }

    fn run(self, app: &App, action: Action) {
        self.panel().with_borrow_mut(|p| {
            if p.task.is_some() {
                return;
            }
            let Some(client) = p.client.clone().filter(|c| c.current()) else {
                return;
            };
            let revision = Uuid::new_v4();
            p.revision = revision;
            p.error = None;
            p.connecting = match &action {
                Action::Connect(id) => p
                    .list
                    .connectors
                    .iter()
                    .find(|item| item.id == *id)
                    .map(|item| item.name.clone()),
                _ => None,
            };
            p.task = Some(app.engine.borrow().runtime().spawn(async move {
                let result = match action {
                    Action::Refresh => Ok(()),
                    Action::Connect(id) => client.connect(&id, browser).await,
                    Action::Disconnect(id) => client.disconnect(&id).await,
                    Action::Policy(id, required) => client.policy(&id, required).await,
                };
                // Always read the authoritative policy and status again, even
                // when a failed request could have reached the server.
                let list = client.list().await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(app) = crate::app() else { return };
                    let Some(window) = crate::window() else {
                        return;
                    };
                    self.panel().with_borrow_mut(|p| {
                        if revision != p.revision || !client.current() {
                            return;
                        }
                        p.task = None;
                        p.connecting = None;
                        p.error = result.err().or_else(|| list.as_ref().err().copied());
                        p.list = list.unwrap_or_default();
                    });
                    self.show(&app, &window);
                });
            }));
        });
    }

    fn activate(self, app: &App, window: &AppWindow, key: &str) {
        let action = self.panel().with_borrow_mut(|p| p.action(key));
        if let Some(action) = action {
            self.run(app, action);
            self.show(app, window);
        }
    }
}

impl Panel {
    fn select(&mut self, client: Client) -> bool {
        if self
            .client
            .as_ref()
            .is_some_and(|old| old.same_session(&client))
        {
            return false;
        }
        *self = Self::default();
        self.client = Some(Arc::new(client));
        true
    }

    fn key(&self, action: &str) -> String {
        format!("connector:{}:{action}", self.revision)
    }

    fn action(&mut self, key: &str) -> Option<Action> {
        let action = key.strip_prefix(&self.key(""))?;
        if self.connecting.is_some() && action == "cancel" {
            self.task.take()?.abort();
            self.connecting = None;
            return Some(Action::Refresh);
        }
        if self.task.is_some() {
            return None;
        }
        if action == "refresh" {
            return Some(Action::Refresh);
        }
        let (verb, index) = action.split_once(':')?;
        let item = self.list.connectors.get(index.parse::<usize>().ok()?)?;
        let id = item.id.clone();
        match verb {
            "connect" if !item.connected => Some(Action::Connect(id)),
            "disconnect" if item.connected => Some(Action::Disconnect(id)),
            "policy" if self.list.can_manage => {
                Some(Action::Policy(id, !item.require_approval_for_writes))
            }
            _ => None,
        }
    }

    fn rows(&self, scope: Scope) -> Vec<SettingRow> {
        if self.client.is_none() {
            return vec![];
        }
        let row = |kind: &str, key: &str, label: String, detail: String, description: String| {
            SettingRow {
                kind: kind.into(),
                id: self.key(key).into(),
                label: label.into(),
                detail: detail.into(),
                description: description.into(),
                scope: SettingScope::Host.wire().into(),
                scope_label: SettingScope::Host.badge_label().into(),
                ..Default::default()
            }
        };
        // i18n: Settings and Organization, heading for MCP connections using browser sign-in.
        let title = tr!("MCP Connectors");
        if let Some(name) = &self.connecting {
            let title = format!("{title} · {name}");
            // i18n: Connectors, button to stop waiting for the browser.
            let cancel = tr!("Cancel");
            // i18n: Connectors, prompt while the browser is open.
            let prompt = tr!("Finish signing in using your browser.");
            return vec![row("action", "cancel", title, cancel, prompt)];
        }
        if self.task.is_some() {
            // i18n: Connectors, progress while retrieving or changing server state.
            return vec![row("info", "", title, tr!("Working…"), String::new())];
        }
        let notice = match self.error {
            // i18n: Connectors, request failed. No raw network errors are displayed.
            Some(Failure::Request) => tr!("Connector request failed. Refresh and try again."),
            // i18n: Connectors, loopback or system browser could not start.
            Some(Failure::Browser) => tr!("Could not start browser sign-in."),
            // i18n: Connectors, sign-in refused in browser.
            Some(Failure::Denied) => tr!("Sign-in was declined."),
            // i18n: Connectors, no matching callback before the deadline.
            Some(Failure::Timeout) => tr!("Sign-in timed out. Try again."),
            // i18n: Connectors, empty list on the current server.
            None if self.list.connectors.is_empty() => tr!("No connectors configured."),
            None => String::new(),
        };
        // i18n: Connectors, button to reload the list.
        let mut rows = vec![row("action", "refresh", title, tr!("Refresh"), notice)];
        for (i, item) in self.list.connectors.iter().enumerate() {
            let (verb, button, status) = if item.connected {
                // i18n: Connectors, disconnect button and current connected status.
                ("disconnect", tr!("Disconnect"), tr!("Connected"))
            } else {
                // i18n: Connectors, connect button and current disconnected status.
                ("connect", tr!("Connect"), tr!("Not connected"))
            };
            rows.push(row(
                "action",
                &format!("{verb}:{i}"),
                format!("{} · {status}", item.name),
                button,
                details(item),
            ));
            // i18n: Connectors, policy switch. {} is the connector name.
            let label = tr!("Require approval for writes to {}", item.name);
            let enabled = item.require_approval_for_writes;
            let detail = if scope == Scope::Host && self.list.can_manage {
                String::new()
            } else if enabled {
                // i18n: Connectors, write approval is enabled.
                tr!("On")
            } else {
                // i18n: Connectors, write approval is disabled.
                tr!("Off")
            };
            let kind = if self.list.can_manage {
                "toggle"
            } else {
                "info"
            };
            let mut policy = row(kind, &format!("policy:{i}"), label, detail, String::new());
            policy.on = enabled;
            rows.push(policy);
        }
        rows
    }
}

fn details(item: &Connector) -> String {
    let lang = i18n::current();
    let mut parts = vec![];
    if !item.scopes.is_empty() {
        // i18n: Connectors, list of access scopes granted to this connector.
        parts.push(tr!("Scopes: {}", format::and_list(lang, &item.scopes)));
    }
    if let Some(at) = item.expires_at.and_then(|s| DateTime::from_timestamp(s, 0)) {
        let local = at.with_timezone(&Local);
        let date = format::date(lang, local.date_naive());
        let time = format::time(lang, local.time(), format::Clock::H24);
        // i18n: Connectors, expiration shown in local time. {0} is a date and {1} is a time.
        parts.push(tr!("Expires {0} at {1}", date, time));
    }
    if let Ok(mut url) = url::Url::parse(&item.url) {
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        if matches!(url.scheme(), "http" | "https") {
            parts.push(url.to_string());
        }
    }
    parts.join(" · ")
}

pub fn host_rows(app: &App) -> Vec<SettingRow> {
    HOST.with_borrow(|p| {
        if p.client.as_ref().is_some_and(|c| c.current())
            && app.engine.borrow().host_mode_info().oauth_connectors
        {
            p.rows(Scope::Host)
        } else {
            vec![]
        }
    })
}

pub fn sync_host(app: &App, refresh: bool) {
    let client = app.engine.borrow().connector_client();
    let load = HOST.with_borrow_mut(|p| {
        let Some(client) = client else {
            *p = Panel::default();
            return false;
        };
        p.select(client) || refresh
    });
    if load {
        Scope::Host.run(app, Action::Refresh);
    }
}

pub fn host_action(app: &App, window: &AppWindow, key: &str) {
    sync_host(app, false);
    Scope::Host.activate(app, window, key);
}

pub fn reset_host() {
    HOST.set(Panel::default());
}

pub fn reset_org(window: &AppWindow) {
    ORG.set(Panel::default());
    window
        .global::<OrgBridge>()
        .set_connector_rows(Default::default());
}

pub fn refresh_org(window: &AppWindow) {
    let Some(app) = crate::app() else { return };
    let Some(client) = crate::org_view::connector_client(window) else {
        reset_org(window);
        return;
    };
    ORG.with_borrow_mut(|p| p.select(client));
    Scope::Org.run(&app, Action::Refresh);
    Scope::Org.show(&app, window);
}

pub fn org_action(key: &str) {
    let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
        return;
    };
    if window.get_surface() != "organization"
        || window.global::<OrgBridge>().get_active_tab() != "connectors"
    {
        return;
    }
    let Some(client) = crate::org_view::connector_client(&window) else {
        reset_org(&window);
        return;
    };
    if ORG.with_borrow(|p| {
        p.client
            .as_ref()
            .is_some_and(|old| old.same_session(&client))
    }) {
        Scope::Org.activate(&app, &window, key);
    } else {
        reset_org(&window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connectors_rows_respect_policy_and_reject_stale_or_mismatched_actions() {
        let client = clarp_net::org::OrgHttpClient::new("https://org.test", "fixture")
            .connectors()
            .unwrap();
        let mut panel = Panel::default();
        assert!(panel.select(client));
        panel.list.connectors.push(Connector {
            id: "a".into(),
            name: "Notes".into(),
            url: "https://name:pass@mcp.test/tools?private=1#fragment".into(),
            connected: false,
            scopes: vec!["read".into()],
            expires_at: Some(1234567890),
            require_approval_for_writes: true,
        });
        for scope in [Scope::Host, Scope::Org] {
            let rows = panel.rows(scope);
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[2].kind, "info");
            assert!(rows[1].description.contains("read"));
            assert!(rows[1].description.contains("https://mcp.test/tools"));
            assert!(
                !rows[1].description.contains("private") && !rows[1].description.contains("pass")
            );
            assert!(panel.action(&rows[2].id).is_none());
            assert!(matches!(panel.action(&rows[1].id), Some(Action::Connect(id)) if id=="a"));
            panel.list.can_manage = true;
            panel.list.connectors[0].connected = true;
            assert!(panel.action(&rows[1].id).is_none());
            let rows = panel.rows(scope);
            assert_eq!(rows[2].kind, "toggle");
            assert!(rows[2].on);
            assert!(matches!(
                panel.action(&rows[2].id),
                Some(Action::Policy(_, false))
            ));
            assert!(matches!(
                panel.action(&rows[1].id),
                Some(Action::Disconnect(_))
            ));
            panel.revision = Uuid::new_v4();
            assert!(panel.action(&rows[2].id).is_none());
            panel.list.can_manage = false;
            panel.list.connectors[0].connected = false;
        }
    }
}
