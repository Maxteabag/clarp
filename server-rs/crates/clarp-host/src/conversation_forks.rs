//! Which agents may answer their user through a conversation fork (issue 718): the owner's
//! setting, read anew at each message it could apply to, as the experience watcher reads its
//! own. Enabled by default for all agents on compatible backends in Conversation view unless
//! opted out (`enabled = false`) or restricted to an explicit `agents` allowlist.
//!
//! ```toml
//! [conversation_forks]
//! enabled = true
//! # Optional: restrict to specific agent sessions or ids, or use ["*"] for all.
//! # agents = ["agent-1"]
//! ```

use clarp_kernel::chat_view::View;

/// The owner's `[conversation_forks]` setting, read once for a whole answer.
pub(crate) struct Named(Option<toml::Value>);

impl Named {
    pub(crate) fn read() -> Self {
        let path = crate::config::host_config_file();
        let table = crate::owner::OwnerFile::new(path).read_shared();
        Self(table.and_then(|table| table.get("conversation_forks").cloned()))
    }

    /// Whether this agent may fork: a backend that supports conversation forks (Claude, Codex,
    /// OpenCode, DeepSeek, Grok; issue 891), and permitted by `[conversation_forks]` (on by
    /// default unless `enabled = false` or narrowed by `agents`). What the apps are told per
    /// agent (`conversation_fork` in the snapshot).
    pub(crate) fn allows(&self, backend: &str, agent_id: &str, session: &str) -> bool {
        clarp_backend::supports_conversation_fork(backend)
            && allows_agent(self.0.as_ref(), agent_id, session)
    }

    /// Whether a message of the user's to this agent may go to its fork under this setting:
    /// a compatible backend, Conversation view (Session view is the one session, and is never
    /// forked), and permitted by `[conversation_forks]`.
    pub(crate) fn may_fork(&self, backend: &str, view: View, agent_id: &str, session: &str) -> bool {
        view == View::Conversation && self.allows(backend, agent_id, session)
    }
}

fn allows_agent(section: Option<&toml::Value>, agent_id: &str, session: &str) -> bool {
    let Some(section) = section else {
        return true;
    };
    if let Some(enabled) = section.as_bool() {
        return enabled;
    }
    let Some(table) = section.as_table() else {
        return false;
    };
    if table.get("enabled").and_then(toml::Value::as_bool) == Some(false) {
        return false;
    }
    let Some(agents) = table.get("agents") else {
        return true;
    };
    let Some(list) = agents.as_array() else {
        return false;
    };
    list.iter()
        .filter_map(toml::Value::as_str)
        .map(str::trim)
        .any(|entry| entry == "*" || (!entry.is_empty() && (entry == session || entry == agent_id)))
}

/// Whether a message of the user's to this agent may go to its fork: a backend that supports
/// conversation forks, the chat seen in Conversation view (Session view is the one session, and
/// is never forked), and permitted by the owner's `[conversation_forks]` setting (enabled by
/// default). Whether its own turn works for other agents is the actor's to say
/// ([`clarp_actor::Actor::fork_take`]).
pub(crate) fn may_fork(backend: &str, view: View, agent_id: &str, session: &str) -> bool {
    Named::read().may_fork(backend, view, agent_id, session)
}

/// Puts `extra` (Claude Code settings, JSON) into the turn's arguments: into the `--settings`
/// they have already, hook lists joined event by event, or as a `--settings` of its own. Claude
/// Code reads one `--settings`: a fork's turn carries its edit guard there, and the Host's own
/// hooks join it.
pub(crate) fn add_settings(args: &mut Vec<String>, extra: &str) {
    let at = args
        .iter()
        .position(|arg| arg == "--settings")
        .filter(|at| *at + 1 < args.len());
    let Some(at) = at else {
        args.extend(["--settings".to_owned(), extra.to_owned()]);
        return;
    };
    let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
    let (Some(mut had), Some(extra)) = (parse(&args[at + 1]), parse(extra)) else {
        return;
    };
    for (event, entries) in extra["hooks"].as_object().into_iter().flatten() {
        let Some(entries) = entries.as_array() else {
            continue;
        };
        let list = &mut had["hooks"][event];
        if !list.is_array() {
            *list = serde_json::Value::Array(Vec::new());
        }
        if let Some(list) = list.as_array_mut() {
            list.extend(entries.iter().cloned());
        }
    }
    args[at + 1] = had.to_string();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn named_from(text: &str) -> Named {
        let table: toml::Table = toml::from_str(text).unwrap();
        Named(table.get("conversation_forks").cloned())
    }

    #[test]
    fn absent_setting_enables_compatible_backends_in_conversation_view_only() {
        let absent = Named(None);
        for backend in ["claude", "codex", "opencode", "deepseek", "grok"] {
            assert!(absent.allows(backend, "a-1", "oak"), "{backend}");
            assert!(
                absent.may_fork(backend, View::Conversation, "a-1", "oak"),
                "{backend}"
            );
            assert!(
                !absent.may_fork(backend, View::Session, "a-1", "oak"),
                "{backend} must not fork in Session view"
            );
        }
        for backend in ["muse", "agy-acp"] {
            assert!(!absent.allows(backend, "a-1", "oak"), "{backend}");
            assert!(
                !absent.may_fork(backend, View::Conversation, "a-1", "oak"),
                "{backend}"
            );
        }
    }

    #[test]
    fn enabled_false_disables_all_agents() {
        for text in [
            "[conversation_forks]\nenabled = false\n",
            "[conversation_forks]\nenabled = false\nagents = [\"*\"]\n",
            "[conversation_forks]\nenabled = false\nagents = [\"oak\"]\n",
            "conversation_forks = false\n",
        ] {
            let off = named_from(text);
            assert!(!off.allows("claude", "a-1", "oak"), "{text}");
            assert!(
                !off.may_fork("claude", View::Conversation, "a-1", "oak"),
                "{text}"
            );
            assert!(!off.allows("codex", "a-2", "birch"), "{text}");
        }
    }

    #[test]
    fn wildcard_and_enabled_true_enable_all_compatible_backends() {
        for text in [
            "[conversation_forks]\nagents = [\"*\"]\n",
            "[conversation_forks]\nagents = [\" * \"]\n",
            "[conversation_forks]\nenabled = true\n",
            "[conversation_forks]\nenabled = true\nagents = [\"*\"]\n",
            "[conversation_forks]\n",
        ] {
            let all = named_from(text);
            assert!(all.allows("claude", "a-1", "oak"), "{text}");
            assert!(all.allows("codex", "a-2", "birch"), "{text}");
            assert!(
                all.may_fork("claude", View::Conversation, "a-1", "oak"),
                "{text}"
            );
            assert!(
                !all.may_fork("claude", View::Session, "a-1", "oak"),
                "{text}"
            );
            assert!(!all.allows("muse", "a-1", "oak"), "{text}");
            assert!(!all.allows("agy-acp", "a-1", "oak"), "{text}");
        }
    }

    #[test]
    fn explicit_allowlist_restricts_and_empty_list_disables_all() {
        let narrow = named_from("[conversation_forks]\nagents = [\"oak\", \" a-2 \"]\n");
        assert!(narrow.allows("claude", "a-1", "oak"));
        assert!(narrow.may_fork("claude", View::Conversation, "a-1", "oak"));
        assert!(!narrow.may_fork("claude", View::Session, "a-1", "oak"));
        assert!(!narrow.allows("muse", "a-1", "oak"));
        assert!(narrow.allows("claude", "a-2", "other"));
        assert!(!narrow.allows("claude", "a-3", "birch"));
        assert!(!narrow.may_fork("claude", View::Conversation, "a-3", "birch"));

        let empty_list = named_from("[conversation_forks]\nagents = []\n");
        assert!(!empty_list.allows("claude", "a-1", "oak"));
        assert!(!empty_list.may_fork("claude", View::Conversation, "a-1", "oak"));

        let blank_entry = named_from("[conversation_forks]\nagents = [\"\"]\n");
        assert!(!blank_entry.allows("claude", "", ""));

        let wrong_type = named_from("[conversation_forks]\nagents = \"oak\"\n");
        assert!(
            !wrong_type.allows("claude", "a-1", "oak"),
            "a list or nothing"
        );
    }

    #[test]
    fn session_view_and_unsupported_tools_never_fork() {
        assert!(!may_fork("muse", View::Conversation, "a-1", "x"));
        assert!(!may_fork("agy-acp", View::Conversation, "a-1", "x"));
        assert!(!may_fork("claude", View::Session, "a-1", "x"));
        assert!(!may_fork("codex", View::Session, "a-1", "x"));
        assert!(clarp_backend::supports_conversation_fork("claude"));
        assert!(clarp_backend::supports_conversation_fork("codex"));
        assert!(clarp_backend::supports_conversation_fork("opencode"));
        assert!(clarp_backend::supports_conversation_fork("grok"));
        assert!(!clarp_backend::supports_conversation_fork("muse"));
        assert!(!clarp_backend::supports_conversation_fork("agy-acp"));
    }

    #[test]
    fn the_hosts_hooks_join_the_settings_a_fork_brings() {
        let mut args = vec![
            "-p".to_owned(),
            "--settings".to_owned(),
            clarp_actor::fork::edit_guard().to_string(),
        ];
        let host = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[]}]}}"#;
        add_settings(&mut args, host);
        assert_eq!(args.iter().filter(|arg| *arg == "--settings").count(), 1);
        let merged: serde_json::Value = serde_json::from_str(&args[2]).unwrap();
        let matchers: Vec<&str> = merged["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["matcher"].as_str().unwrap())
            .collect();
        assert_eq!(matchers, [clarp_actor::fork::EDIT_TOOLS, "Bash"]);
        let mut plain = vec!["-p".to_owned()];
        add_settings(&mut plain, host);
        assert_eq!(plain, ["-p", "--settings", host]);
    }
}
