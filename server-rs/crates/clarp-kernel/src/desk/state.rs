//! Hotseat desk state machine, tool answer parsing, and request gating.

use super::*;

// ---- what the tool answered ------------------------------------------------------------------

/// What one asking of the tool came to: what it printed, read; or how it failed.
pub type Answer = Result<Value, Failed>;

/// Reads what the tool printed for one asking, and how it ended (`_run_json`). A tool that
/// printed nothing said an empty thing.
pub fn answer(exit: Option<i32>, printed: &str) -> Answer {
    if exit != Some(0) {
        return Err(Failed::DidNotRun);
    }
    let printed = if printed.is_empty() { "{}" } else { printed };
    match serde_json::from_str::<Value>(printed) {
        Ok(read) if read.is_object() => Ok(read),
        _ => Err(Failed::NotReadable),
    }
}

/// What the tool answered to its three askings.
pub struct Answers {
    pub desk: Answer,
    pub list: Answer,
    pub work: Answer,
    /// What is said of a Clarp Host's agents and stopped work in the place of what the
    /// list says of them ([`of_this_host`]). `None`: what the list says, as the Python Host
    /// takes it.
    pub agents: Option<Value>,
}

/// What became of a live read that was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A read ran and made a desk.
    Read,
    /// A read ran and made none.
    Failed,
    /// None was allowed yet, and nothing ran.
    Held,
}

impl Outcome {
    /// As the Python Host's desk names it.
    pub fn word(self) -> &'static str {
        match self {
            Self::Read => "ok",
            Self::Failed => "failed",
            Self::Held => "throttled",
        }
    }
}

/// An asking of an app, and what the Host knows at that moment.
pub struct Asked {
    pub served_at: i64,
    /// Whether the owner's tool is to be found on this machine.
    pub installed: bool,
    /// Whether a live read is under way.
    pub reading: bool,
    /// What became of the live read this asking asked for, where it asked for one.
    pub outcome: Option<Outcome>,
    /// When this Host, since it started, last began a live read; 0 where it began none.
    pub last_attempt_ms: i64,
}

// ---- the desk that is kept -------------------------------------------------------------------

/// What is kept of the desk: the desk the last live read that worked made, and how the last
/// live read failed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Desk {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<Value>,
    /// How the last read failed; nothing when it worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<Failed>,
    /// Failures of the last live attempt, even if the desk still shows an older snapshot.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    source_errors: BTreeMap<String, Failed>,
}

impl Desk {
    /// Update the slots the last full inventory established. A provider read cannot
    /// create an account with switching capabilities that only the TUI reports.
    pub fn absorb(&mut self, tool: &str, payload: &Value, at: i64) {
        let Some(read) = self.read.as_mut() else {
            return;
        };
        let Some(list) = payload["accounts"].as_array() else {
            return;
        };
        let agents = read["clarp_agents"].clone();
        let Some(rows) = read["accounts"].as_array_mut() else {
            return;
        };
        for old in rows.iter_mut().filter(|r| r["provider"] == tool) {
            let Some(source) = list.iter().find(|r| r["alias"] == old["alias"]) else {
                continue;
            };
            let usage = &source["usage"];
            let claude = tool == "claude";
            let failure = if claude {
                &source["error"]
            } else {
                &usage["error"]
            };
            if !usage.is_object() && (!claude || !python::truthy(failure)) {
                continue;
            }
            let mut raw = old.clone();
            raw["active"] = json!(source["is_active"] == true);
            raw["error"] = failure.clone();
            raw["cached"] = json!(false);
            raw["checked_at"] = json!(if python::truthy(failure) {
                0.0
            } else {
                at as f64 / 1000.0
            });
            raw["limited"] =
                json!(claude && (usage["limited"] == true || usage["status"] == "rejected"));
            raw["no_reset_reason"] = if claude {
                json!("")
            } else {
                usage["no_reset_reason"].clone()
            };
            let mut windows = Vec::new();
            if !python::truthy(failure) {
                if claude {
                    for (label, used, reset) in [
                        ("All models · 5-hour", "used_5h", "reset_5h"),
                        ("All models · weekly", "used_7d", "reset_7d"),
                    ] {
                        if usage[used].is_number() {
                            windows.push(
                                json!({"label":label,"used":usage[used],"reset":usage[reset]}),
                            );
                        }
                    }
                    for w in items(&usage["scoped"]) {
                        if let Some(model) = w["model"].as_str().filter(|s| !s.trim().is_empty()) {
                            windows.push(json!({"label":format!("{model} · weekly"),"used":w["used"],"reset":w["reset"]}));
                        }
                    }
                } else {
                    windows.extend(
                        items(&usage["windows"])
                            .iter()
                            .filter(|w| w.is_object())
                            .cloned(),
                    );
                }
            }
            raw["windows"] = json!(windows);
            if let Some(mut fresh) = account(&raw, Some(source), &agents) {
                if fresh["last_good_checked_at"].is_null() {
                    fresh["last_good_checked_at"] = old["last_good_checked_at"].clone();
                }
                *old = fresh;
            }
        }
        if tool == "claude" {
            read["observed_at"] = json!(at);
            read["sources"]["list"] = json!("ok");
            self.error = None;
            self.source_errors.remove("list");
        }
    }

    pub fn mark_active(&mut self, tool: &str, alias: &str) {
        let Some(rows) = self
            .read
            .as_mut()
            .and_then(|s| s["accounts"].as_array_mut())
        else {
            return;
        };
        let names = |r: &Value| {
            r["alias"] == alias
                || r["aliases"]
                    .as_array()
                    .is_some_and(|all| all.iter().any(|a| a == alias))
        };
        if rows.iter().any(|r| r["provider"] == tool && names(r)) {
            for r in rows.iter_mut().filter(|r| r["provider"] == tool) {
                r["active"] = json!(names(r));
            }
        }
    }

    /// When the last full live read that worked was made.
    pub fn live_read_at(&self) -> Option<i64> {
        moment(&self.read.as_ref()?["live_read_at"])
    }

    /// The work that stopped, as the kept desk lists it; nothing where no desk was read.
    pub fn stopped_work(&self) -> Option<&Value> {
        self.read.as_ref().map(|read| &read["stopped_work"])
    }

    /// When the kept desk was read.
    pub fn observed_at(&self) -> Option<i64> {
        moment(&self.read.as_ref()?["observed_at"])
    }

    /// When the next live read may begin (`_next_allowed`). The whole interval counts from
    /// the last read that worked, which is kept, so also across a start of the Host; any
    /// attempt of this Host since it started holds the next off for the short wait.
    pub fn next_read_at(&self, last_attempt_ms: i64) -> i64 {
        let after = |since: i64, wait: i64| if since == 0 { 0 } else { since + wait };
        let read = self.live_read_at().unwrap_or(0);
        after(last_attempt_ms, RETRY_AFTER_MS).max(after(read, READ_EVERY_MS))
    }

    /// A live read ended, having begun at `began_ms`: the tool's answers are made into the
    /// desk, and its list is handed to the seats' status as a read of the switcher would
    /// be. Whether it made a desk: where the tool's own desk did not answer, none is made,
    /// the desk before stays, and how it failed is kept.
    pub fn read(&mut self, seats: &mut Seats, answers: Answers, began_ms: i64) -> bool {
        self.source_errors = [
            ("tui", &answers.desk),
            ("list", &answers.list),
            ("work", &answers.work),
        ]
        .into_iter()
        .filter_map(|(source, answer)| {
            answer
                .as_ref()
                .err()
                .map(|error| (source.to_owned(), *error))
        })
        .collect();
        let desk = match answers.desk {
            Ok(desk) => desk,
            Err(how) => {
                self.error = Some(how);
                return false;
            }
        };
        let (list, work) = (answers.list.ok(), answers.work.ok());
        if let Some(list) = &list {
            seats.read("claude", list, began_ms);
            if list["codex"].is_object() {
                seats.read("codex", &list["codex"], began_ms);
            }
        }
        let of_the_host = match (&answers.agents, &list) {
            (Some(own), _) => Some(own),
            (None, Some(list)) => Some(&list["extensions"]["clarp"]),
            (None, None) => None,
        };
        let mut made = built(&desk, list.as_ref(), of_the_host, work.as_ref(), began_ms);
        // Which of the three askings this desk is made of answered. Without the list the
        // accounts lack their clocks of signing in, their blocked models and their typed
        // errors and there is no stopped work; without the work there is no recent work.
        let answered = |one: bool| if one { "ok" } else { "failed" };
        made["sources"] = json!({
            "tui": "ok", "list": answered(list.is_some()), "work": answered(work.is_some()),
        });
        made["live_read_at"] = json!(began_ms);
        // An account whose check failed this time was last known good when the desk before
        // says it was (`_carry_last_good`).
        let nothing = Value::Null;
        let before = self
            .read
            .as_ref()
            .map_or(&nothing, |read| &read["accounts"]);
        for account in made["accounts"].as_array_mut().into_iter().flatten() {
            if account["last_good_checked_at"].is_null() {
                let same = |known: &&Value| {
                    known["provider"] == account["provider"] && known["alias"] == account["alias"]
                };
                let known = items(before).iter().rfind(same);
                account["last_good_checked_at"] =
                    json!(known.and_then(|known| moment(&known["last_good_checked_at"])));
            }
        }
        self.read = Some(made);
        self.error = None;
        true
    }

    fn provider_reads(&self, status: &Value) -> Vec<Value> {
        let list_error = self.source_errors.get("list");
        items(&status["providers"])
            .iter()
            .filter_map(|provider| {
                let name = provider["provider"].as_str()?;
                let failed = list_error.filter(|_| crate::seats::READ_PROVIDERS.contains(&name));
                let inventory = if failed.is_some() || provider["read_state"] == "failed" {
                    json!("unavailable")
                } else {
                    provider["inventory"].clone()
                };
                let read_state = if failed.is_some() {
                    json!("failed")
                } else {
                    provider["read_state"].clone()
                };
                let error_code = match failed {
                    Some(error) => json!(error),
                    // A disabled switcher is not a failure to read the desk.
                    None if provider["error_code"] == "disabled" => {
                        json!((provider["read_state"] == "failed").then_some("provider_error"))
                    }
                    None => provider["error_code"].clone(),
                };
                Some(json!({
                    "provider": name,
                    "inventory": inventory,
                    "read_state": read_state,
                    "error_code": error_code,
                }))
            })
            .collect()
    }

    /// The desk as it is kept, said at this moment (`HotseatDesk.payload`). `status`: what
    /// `GET /hotseat/status` says at the same moment ([`Seats::served`]): its switcher, and,
    /// where no desk was ever read, its accounts.
    pub fn served(&self, status: &Value, asked: &Asked) -> Value {
        let now = asked.served_at;
        let error = self.error;
        let sources = self.read.as_ref().map(|read| &read["sources"]);
        let sources = sources.filter(|sources| sources.is_object());
        let partial = sources.is_none_or(|sources| {
            ["tui", "list", "work"]
                .iter()
                .any(|asking| sources[*asking] != "ok")
        });
        let mut said = match &self.read {
            Some(read) => {
                let observed_at = moment(&read["observed_at"]);
                let stale = observed_at.is_none_or(|at| now - at > STALE_MS) || error.is_some();
                let agents = match &read["clarp_agents"] {
                    Value::Object(agents) if !agents.is_empty() => read["clarp_agents"].clone(),
                    _ => no_agents(),
                };
                json!({
                    "observed_at": observed_at,
                    "stale": stale,
                    "accounts": served_accounts(items(&read["accounts"]), now, stale),
                    "sessions": count(&read["sessions"]),
                    "errors": items(&read["errors"]),
                    "clarp_agents": agents,
                    "stopped_work": items(&read["stopped_work"]),
                    "recent_work": items(&read["recent_work"]),
                })
            }
            None => {
                let (accounts, observed_at) = of_the_status(status);
                json!({
                    "observed_at": observed_at, "stale": true, "accounts": accounts,
                    "sessions": 0, "errors": [], "clarp_agents": no_agents(),
                    "stopped_work": [], "recent_work": [],
                })
            }
        };
        let mut switcher = match &status["switcher"] {
            Value::Object(switcher) => switcher.clone(),
            _ => Map::new(),
        };
        switcher.insert("actions".to_string(), json!(items(&status["actions"])));
        let more = json!({
            "schema": SCHEMA,
            "served_at": now,
            // When the last full live read was made; nothing when none is kept.
            "live_read_at": self.live_read_at(),
            "refreshing": asked.reading,
            // True only when the live read THIS asking asked for ran and all three of the
            // tool's askings answered: a complete, new desk.
            "refreshed": asked.outcome == Some(Outcome::Read) && !partial,
            "refresh_throttled": asked.outcome == Some(Outcome::Held),
            "next_refresh_at": self.next_read_at(asked.last_attempt_ms),
            "sources": sources,
            "partial": partial,
            "source_errors": self.source_errors,
            "providers": self.provider_reads(status),
            "installed": asked.installed,
            "error": error,
            "switcher": switcher,
            "switches": [],
        });
        if let (Some(said), Some(more)) = (said.as_object_mut(), more.as_object()) {
            said.extend(more.clone());
        }
        said
    }
}

/// The accounts of a kept desk as they are served at a moment (`_serve_accounts`). A window
/// also ages on its own, and one nobody can date is not served as current. A window whose
/// time to begin anew has passed since it was read is served without its number; an account
/// that was used up, of which such a window has passed and none of its own is at its limit
/// any more, is no longer said to be used up.
fn served_accounts(kept: &[Value], served_at: i64, desk_stale: bool) -> Vec<Value> {
    let mut served = Vec::new();
    for account in kept.iter().filter(|one| one.is_object()) {
        let mut account = account.clone();
        let never_anew = python::truthy(&account["no_reset_reason"]);
        let mut windows = Vec::new();
        let mut passed = false;
        for window in items(&account["windows"])
            .iter()
            .filter(|one| one.is_object())
        {
            let mut window = window.clone();
            let mut used = ratio(&window["used_ratio"]);
            let anew_at = moment(&window["resets_at"]);
            let observed = moment(&window["observed_at"]);
            let mut stale = python::truthy(&window["stale"])
                || desk_stale
                || observed.is_none_or(|at| served_at - at > STALE_MS);
            let began_anew = anew_at
                .is_some_and(|anew| anew <= served_at && observed.is_none_or(|at| at < anew));
            if !never_anew && began_anew {
                used = None;
                stale = true;
                passed = true;
            }
            window["used_ratio"] = json!(used);
            window["remaining_ratio"] = left(used);
            window["resets_at"] = json!(anew_at);
            window["stale"] = json!(stale);
            windows.push(window);
        }
        if account["state"] == "exhausted" && passed && !at_its_limit(&windows) {
            account["state"] = json!("unknown");
            account["error_code"] = Value::Null;
            account["limited"] = json!(false);
        }
        account["windows"] = json!(windows);
        served.push(account);
    }
    served
}

/// The accounts of a desk that was never read, from what the seats' status says of them,
/// and when the newest of that was read (`_fallback_accounts_from_status`).
fn of_the_status(status: &Value) -> (Vec<Value>, Option<i64>) {
    let mut accounts = Vec::new();
    let mut newest: Option<i64> = None;
    for of_tool in items(&status["providers"])
        .iter()
        .filter(|one| one.is_object())
    {
        let tool = said(&[&of_tool["provider"]]);
        newest = newest.max(moment(&of_tool["observed_at"]));
        for account in items(&of_tool["accounts"])
            .iter()
            .filter(|one| one.is_object())
        {
            let alias = said(&[&account["alias"], &json!("account")]);
            let mut windows = Vec::new();
            for window in items(&account["windows"])
                .iter()
                .filter(|one| one.is_object())
            {
                let kind = said(&[&window["kind"]]);
                let label = said(&[&window["label"], &json!(kind)]);
                windows.push(json!({
                    "kind": kind,
                    "label": label,
                    "short_label": window_kind(&tool, &label).1,
                    "used_ratio": ratio(&window["used_ratio"]),
                    "remaining_ratio": ratio(&window["remaining_ratio"]),
                    "resets_at": moment(&window["resets_at"]),
                    "observed_at": moment(&window["observed_at"]),
                    "stale": python::truthy(&window["stale"]),
                }));
            }
            let plan_code = said(&[&account["plan"]]).to_lowercase();
            let plan_code = (!plan_code.is_empty()).then_some(plan_code);
            let good = moment(&account["last_good_observed_at"]);
            accounts.push(json!({
                "provider": tool, "alias": alias, "display_alias": alias, "aliases": [alias],
                "email": "", "workspace": "",
                "plan": said(&[&account["label"], &account["plan"]]),
                "plan_code": plan_code,
                "rate_limit_tier": "",
                "active": python::truthy(&account["active_default"]),
                "saved": true, "can_switch": false, "can_launch": false,
                "limited": account["state"] == "exhausted",
                "cached": true,
                "state": said(&[&account["state"], &json!("unknown")]),
                "error_code": account["error_code"],
                "error": "", "warning": "", "profile_notes": [], "no_reset_reason": "",
                "checked_at": good, "last_good_checked_at": good,
                "reset_credits": null, "reset_credits_error": "",
                "access_expires_at": null, "access_hours_left": null, "refresh_expires_at": null,
                "signin_days_left": null, "signin_due_soon": null, "token_expires_at": null,
                "token_hours_left": null, "api_key_present": null, "blocked_models": [],
                "extra_usage_enabled": null, "extra_usage_reason": "",
                "live_sessions": 0, "would_use_sessions": 0,
                "windows": windows,
            }));
        }
    }
    (accounts, newest)
}

/// What the doors of the desk (`GET /hotseat/desk`, `POST /hotseat/switch`, `POST
/// /hotseat/resume`) answer before the desk is asked anything.
#[derive(Debug, Clone, PartialEq)]
pub enum Gate {
    /// The desk is turned off: the plain 404 of any route that is not there.
    Off,
    /// No desk to ask: 503 with these words.
    Unavailable,
    /// What was sent is no JSON object: 400 with these words.
    NoObject,
    /// The desk is asked, with what was sent (an empty body is an empty object).
    Asked(Value),
}

/// The words of a desk that is not there, and of a body that is no JSON object.
pub const UNAVAILABLE: &str = "hotseat desk unavailable";
pub const NO_OBJECT: &str = "bad json";

/// The gate of the desk's doors, in the Python Host's order (`_hotseat_desk`, then the body
/// of `_handle_hotseat_switch` and `_handle_hotseat_resume`): whether the owner turned it
/// off (`[hotseat] desk = false`), whether it is there, and for a door that changes
/// something (`body` given), whether the body is a JSON object as that Host reads one.
pub fn gate(on: bool, there: bool, body: Option<&[u8]>) -> Gate {
    if !on {
        return Gate::Off;
    }
    if !there {
        return Gate::Unavailable;
    }
    let Some(body) = body else {
        return Gate::Asked(Value::Object(Map::new()));
    };
    if body.is_empty() {
        return Gate::Asked(Value::Object(Map::new()));
    }
    match crate::artifacts::render_spec::json::read(body).map(|read| read.to_value()) {
        Some(asked @ Value::Object(_)) => Gate::Asked(asked),
        _ => Gate::NoObject,
    }
}

/// Whether the owner's own setting turns the desk off: only a `desk` that is `false` in the
/// table `[hotseat]` does (`config.hotseat_desk_enabled`).
pub fn turned_off(desk: Option<&Value>) -> bool {
    desk == Some(&Value::Bool(false))
}
