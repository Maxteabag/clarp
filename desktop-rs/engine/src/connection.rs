//! Connecting to a Host (the Qt controller's `connectToServer`, `pairDevice`
//! and `forgetCredential`). Device tokens live in the desktop keyring; with
//! `Config::keyring` off (checks, tests) it is never touched.

use clarp_core::json::Object;
use clarp_core::settings::normalized_base_url;
use serde_json::{Value, json};
use url::Url;

use crate::{Change, Engine, Message};
use clarp_core::tr;

// i18n-screen: pairing

impl Engine {
    /// A fresh desktop may probe the default address before the user has
    /// installed anything. Pairing refusals and saved connections still
    /// report their own errors.
    pub fn waiting_for_first_setup(&self) -> bool {
        self.error_source == "server-info"
            && self.error_is_transport
            && self.connection_state == "offline"
            && clarp_core::settings::is_loopback_url(&self.base_url)
            && !self.has_stored_credential
            && self.roster().agents().is_empty()
            && self.saved_hosts().is_empty()
    }

    pub fn has_stored_credential(&self) -> bool {
        self.has_stored_credential
    }

    /// The Hosts this desktop has connected to, most recent first.
    pub fn saved_hosts(&self) -> Vec<clarp_core::hosts::SavedHost> {
        clarp_core::hosts::list(&self.settings)
    }

    /// Leaves a Host out of the saved list. Its device token stays in the
    /// keyring, and the Host in use stays connected.
    pub fn forget_saved_host(&mut self, url: &str) {
        clarp_core::hosts::forget(&mut self.settings, url);
        self.changes.push(Change::Hosts);
    }

    /// Points the engine at another Host: its roster, rooms and chats go.
    pub fn set_base_url(&mut self, url: &str) {
        let normalized = normalized_base_url(url);
        if self.base_url == normalized {
            return;
        }
        self.reset_transient_state();
        self.updates.clear_transient_caches();
        self.reset_narrator();
        self.reset_outage();
        self.sse.stop();
        self.reset_live();
        self.base_url = normalized.clone();
        self.cache_key = normalized.clone();
        self.notifications = Default::default();
        self.server_name.clear();
        self.server_version.clear();
        self.server_contract = None;
        let empty = serde_json::Map::from_iter([("agents".to_owned(), Value::Array(Vec::new()))]);
        self.mutate_roster(|r| r.apply_snapshot(&empty));
        self.reset_archive_state();
        self.rooms.clear();
        self.conversations.clear();
        self.conversation_lru.clear();
        self.cache_saved_version.clear();
        if !self.selected.is_empty() {
            self.selected.clear();
            self.changes.push(Change::Selection);
        }
        self.settings.set("connection/baseUrl", normalized);
        self.changes.extend([Change::Roster, Change::Archive, Change::Rooms, Change::ServerInfo]);
        // Another primary: the Host it was may be read as a peer now, and
        // the one it is no longer.
        self.restart_peers();
    }

    /// Connects with `token`, or without one the stored device token (then
    /// the local admin token for a loopback Host).
    pub fn connect_to_server(&mut self, url: &str, token: &str) {
        if clarp_core::endpoint::is_pairing_link_scheme(url) {
            self.pair_device(url, "");
            return;
        }
        self.set_base_url(url);
        self.token = token.trim().to_owned();
        if !self.token.is_empty() {
            self.reconnect();
            return;
        }
        self.look_up_credential();
    }

    /// Adds and connects to a Managed Host provisioned by an Organization,
    /// persisting its `host_mode = "managed"` metadata and session token.
    pub fn connect_managed_host(&mut self, url: &str, token: &str, name: &str, org_name: &str) {
        let normalized = normalized_base_url(url);
        if normalized.is_empty() {
            return;
        }
        clarp_core::hosts::remember_with_mode(&mut self.settings, &normalized, name, "managed", org_name);
        self.changes.push(Change::Hosts);
        self.set_base_url(&normalized);
        self.token = token.trim().to_owned();
        if !self.token.is_empty() {
            self.store_credential(self.token.clone());
            self.reconnect();
        } else {
            self.look_up_credential();
        }
    }

    pub(crate) fn look_up_credential(&mut self) {
        let base = self.base_url.clone();
        if !self.keyring {
            self.credential_looked_up(&base, String::new());
            return;
        }
        let backend = clarp_net::credentials::Backend::from_settings(&self.settings);
        let (sender, wake) = (self.sender.clone(), self.wake.clone());
        self.runtime.spawn(async move {
            let token = backend.lookup(&base).await;
            if sender.send(Message::Credential { base, token }).is_ok() {
                wake();
            }
        });
    }

    /// Exchanges a one-time code for a device token, then connects with it.
    /// Also accepts a `clarp://pair?...` or `pod://pair?...` pairing link in
    /// either field.
    pub fn pair_device(&mut self, url: &str, code: &str) {
        let (url, code) = if let Some(link) = clarp_core::endpoint::parse_pairing_link(url) {
            (link.url, link.code)
        } else if let Some(link) = clarp_core::endpoint::parse_pairing_link(code) {
            (link.url, link.code)
        } else if clarp_core::endpoint::is_pairing_link_scheme(url) || code.contains("://") {
            // i18n: Pairing, a work invitation or an incomplete pairing link is in the wrong field
            self.set_error(&tr!("Check the pairing link. For a work invite, choose Use an invite."));
            return;
        } else {
            (url.to_owned(), code.trim().to_owned())
        };
        if code.is_empty() {
            // i18n: pairing dialog, error: the code field is empty
            self.set_error(&tr!("Enter the one-time pairing code"));
            return;
        }
        // A bad entry should leave the user's current chats and address intact.
        let Some(endpoint) = Url::parse(url.trim().trim_end_matches('/')).ok().filter(|u| {
            matches!(u.scheme(), "http" | "https") && u.host_str().is_some()
                && u.username().is_empty() && u.password().is_none()
        }) else {
            // i18n: Pairing dialog, a code requires the computer's address
            self.set_error(&tr!("Enter your computer’s address above or paste the full pairing link."));
            return;
        };
        self.set_base_url(&url);
        self.token.clear();
        self.sse.stop();
        self.reset_transient_state();
        self.api.set_endpoint(endpoint, "");
        self.set_connecting(true);
        self.set_connection_state("pairing");
        self.set_error("");
        self.api.post_json("pairing", "/pairing/exchange", json!({"code": code, "device_name": "Pod desktop"}), None);
    }

    pub(crate) fn handle_pairing(&mut self, object: &Object) {
        let token = match clarp_net::pairing::device_token(object) {
            Ok(token) => token,
            Err(message) => {
                self.set_connecting(false);
                self.set_connection_state("offline");
                self.set_error(&message);
                return;
            }
        };
        self.token = token.clone();
        self.store_credential(token);
        self.reconnect();
    }

    /// A device token that worked is worth keeping; plain tokens from the
    /// environment or config are not written, nor are read-only backends.
    pub(crate) fn keep_working_token(&mut self) {
        if self.token.starts_with("cld_") {
            let backend = clarp_net::credentials::Backend::from_settings(&self.settings);
            if !backend.supports_store() {
                return;
            }
            let token = self.token.clone();
            self.store_credential(token);
        }
    }

    fn store_credential(&mut self, token: String) {
        let base = self.base_url.clone();
        if !self.keyring {
            eprintln!("Engine: keyring off; not storing the device token for {base}");
            return;
        }
        let backend = clarp_net::credentials::Backend::from_settings(&self.settings);
        let (sender, wake) = (self.sender.clone(), self.wake.clone());
        self.runtime.spawn(async move {
            let result = backend.store(&base, &token).await;
            if sender.send(Message::CredentialStored { base, result }).is_ok() {
                wake();
            }
        });
    }

    pub(crate) fn credential_stored(&mut self, server: &str, result: Result<(), String>) {
        match result {
            Err(message) => {
                eprintln!("Engine: storing the device token failed: {message}");
                if !message.is_empty() {
                    self.set_error(&message);
                }
            }
            Ok(()) if normalized_base_url(server) == self.base_url => self.set_has_stored_credential(true),
            Ok(()) => {}
        }
    }

    /// Removes this Host's device token and disconnects.
    pub fn forget_credential(&mut self) {
        let base = self.base_url.clone();
        if !self.keyring {
            self.credential_removed(&base, Ok(()));
            return;
        }
        let backend = clarp_net::credentials::Backend::from_settings(&self.settings);
        let (sender, wake) = (self.sender.clone(), self.wake.clone());
        self.runtime.spawn(async move {
            let result = backend.remove(&base).await;
            if sender.send(Message::CredentialRemoved { base, result }).is_ok() {
                wake();
            }
        });
    }

    pub(crate) fn credential_removed(&mut self, server: &str, result: Result<(), String>) {
        if let Err(message) = result {
            eprintln!("Engine: forgetting the device token failed: {message}");
            self.set_error(&message);
            return;
        }
        if normalized_base_url(server) != self.base_url {
            return;
        }
        // The Host's chats and agent list cached on this computer go with
        // its sign-in, including any peer-engine cache kept under its
        // server id (`clarp-server:<id>`, issue #955).
        let mut server_ids: Vec<String> = Vec::new();
        if !self.server_id.is_empty() {
            server_ids.push(self.server_id.clone());
        }
        for saved in clarp_core::hosts::list(&self.settings) {
            if saved.url == self.base_url && !saved.server_id.is_empty() && !server_ids.contains(&saved.server_id) {
                server_ids.push(saved.server_id);
            }
        }
        if let Some(cache) = &self.transcript_cache {
            cache.forget_host(&self.base_url);
            if !self.cache_key.is_empty() && self.cache_key != self.base_url {
                cache.forget_host(&self.cache_key);
            }
            for id in &server_ids {
                cache.forget_host(&format!("clarp-server:{id}"));
            }
        }
        self.cache_save_due.clear();
        self.cache_saved_version.clear();
        self.forget_notification_reads(&server_ids);
        self.token.clear();
        self.sse.stop();
        self.api.clear_conditional_etags();
        self.snapshot_applied = false;
        self.changes.push(Change::Endpoint);
        self.set_connecting(false);
        self.set_connection_state("offline");
        self.set_error("");
        self.set_has_stored_credential(false);
    }

    fn set_has_stored_credential(&mut self, stored: bool) {
        if self.has_stored_credential != stored {
            self.has_stored_credential = stored;
            self.changes.push(Change::Connection);
        }
    }
}
