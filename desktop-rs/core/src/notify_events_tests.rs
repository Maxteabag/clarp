use super::*;

fn object(value: Value) -> Object {
    value.as_object().cloned().unwrap()
}

fn document() -> Settings {
    Settings::parse(&object(json!({
        "events": [
            {"id": "reply", "message_key": "notify.event.reply", "default": true, "on": true},
            {"id": "job_done", "message_key": "notify.event.job_done", "default": false, "on": false},
            {"id": "update", "default": true, "on": false},
        ],
        "agents": {
            "a1": {"muted": false, "events": {"job_done": true, "reply": false}},
            "a2": {"muted": true, "events": {"reply": true}},
        },
        "version": 7,
    })))
}

#[test]
fn the_contact_wins_then_the_global_choice_then_on() {
    let settings = document();
    assert!(!settings.effective("a1", "reply"));
    assert!(settings.effective("a1", "job_done"));
    assert!(!settings.effective("a1", "update"));
    assert!(settings.effective("other", "reply"));
    assert!(!settings.effective("other", "job_done"));
    assert!(settings.effective("other", "unknown"));
    assert_eq!(settings.version, 7);
    assert_eq!(settings.event("update").unwrap().message_key, "notify.event.update");
}

#[test]
fn muted_wins_over_everything() {
    assert!(!document().effective("a2", "reply"));
}

#[test]
fn a_choice_changes_here_and_says_what_the_host_takes() {
    let mut settings = document();
    assert_eq!(settings.set_global("update", true), json!({"events": {"update": true}}));
    assert!(settings.effective("other", "update"));
    assert_eq!(settings.set_agent("a1", "reply", None), json!({"agent": "a1", "events": {"reply": null}}));
    assert_eq!(settings.agent_choice("a1", "reply"), None);
    assert!(settings.effective("a1", "reply"));
    settings.set_agent("a3", "update", Some(false));
    assert_eq!(settings.agent_choice("a3", "update"), Some(false));
}

#[test]
fn presets_are_sets_of_the_contacts_choices() {
    let mut settings = document();
    assert_eq!(settings.preset("a1", false), Preset::Custom);
    assert_eq!(settings.preset("a2", false), Preset::Muted);
    assert_eq!(settings.preset("other", false), Preset::All);
    assert_eq!(settings.preset("other", true), Preset::Muted);
    let body = settings.set_preset("other", Preset::NeedsMe).unwrap();
    assert_eq!(body["events"], json!({"reply": false, "job_done": false, "update": false}));
    // The document here names no needs_you or failed: only its events count.
    assert_eq!(settings.preset("other", false), Preset::NeedsMe);
    assert_eq!(settings.set_preset("other", Preset::NeedsMe), None);
    let body = settings.set_preset("a1", Preset::All).unwrap();
    assert_eq!(body["events"]["job_done"], Value::Null);
    assert_eq!(settings.preset("a1", false), Preset::All);
    assert_eq!(settings.set_preset("a1", Preset::All), None);
    assert_eq!(settings.set_preset("a1", Preset::Muted), None);
    for preset in Preset::ALL {
        assert_eq!(Preset::from_index(preset.index()), preset);
        assert!(!preset.label().starts_with("notify."));
    }
}

#[test]
fn an_older_host_alerts_as_before() {
    let old = Incoming::parse(&object(json!({"session": "s", "preview": "hi", "source_message_id": "m1", "unread": true})));
    assert_eq!(old.event, "reply");
    assert_eq!(old.alert, None);
    assert_eq!(old.message_id, "m1");
    assert!(old.alerts(false));
    assert!(!old.alerts(true));
}

#[test]
fn alert_decides_and_an_older_hosts_read_stays_quiet() {
    let off = Incoming::parse(&object(json!({"event": "reply", "alert": false})));
    assert!(!off.alerts(false));
    // A question alerts without marking the chat unread.
    let asked = Incoming::parse(&object(json!({"event": "needs_you", "alert": true, "unread": false})));
    assert!(asked.alerts(false));
    assert!(!asked.alerts(true), "never from a quiet contact");
    let read = Incoming::parse(&object(json!({"preview": "older Host", "unread": false})));
    assert!(!read.alerts(false));
    let on = Incoming::parse(&object(json!({"event": "failed", "alert": true, "unread": true, "body": "You hit the usage limit."})));
    assert!(on.alerts(false));
    assert_eq!(on.preview, "You hit the usage limit.", "the Host's English fallback when there is no preview");
}

#[test]
fn a_question_brings_its_answers_and_rings() {
    let asked = Incoming::parse(&object(json!({
        "event": "needs_you", "alert": true, "decision_id": "d1", "response_type": "single_choice",
        "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}, {"id": "", "label": "x"},
                    {"id": "c", "label": "C"}, {"id": "d", "label": "D"}, {"id": "e", "label": "E"}],
    })));
    assert_eq!(asked.options.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c", "d"]);
    assert!(asked.sound(true));
    assert!(!asked.sound(false));
    assert!(!Incoming::parse(&object(json!({"event": "reply", "alert": true}))).sound(true));
    assert!(Incoming::parse(&object(json!({"preview": "older Host"}))).sound(true));
}

#[test]
fn a_failure_brings_its_key_time_and_action() {
    let failed = Incoming::parse(&object(json!({
        "event": "failed", "alert": true, "error_code": "usage_limit", "body_loc_key": "error.usage_limit_until",
        "body_loc_args": ["Claude", 1795800000000i64], "time_ms": 1795800000000i64, "body": "Your Claude account is out of usage.",
        "primary_action": {"id": "retry_at", "at_ms": 1795800000000i64}, "message_id": "m9",
    })));
    let failure = failed.failure.clone().unwrap();
    assert_eq!(failure.body_loc_key, "error.usage_limit_until");
    assert_eq!(failure.body_loc_args, ["Claude", "1795800000000"]);
    assert_eq!((failure.time_ms, failure.action.as_str(), failure.action_at_ms), (Some(1795800000000), "retry_at", Some(1795800000000)));
    assert!(failure.retries());
    assert_eq!(failed.preview, "Your Claude account is out of usage.");
    let plain = Incoming::parse(&object(json!({"event": "failed", "error_code": "auth", "primary_action": "sign_in"})));
    assert!(!plain.failure.unwrap().retries());
    assert_eq!(Incoming::parse(&object(json!({"event": "reply"}))).failure, None);
}

#[test]
fn a_failure_reads_as_its_card_does() {
    let failure = Incoming::parse(&object(json!({
        "event": "failed", "error_code": "usage_limit", "body_loc_key": "error.usage_limit_until",
        "body_loc_args": ["Claude", "1795800000000"], "time_ms": 1795800000000i64, "primary_action": "retry_at",
        "body": "Your Claude account is out of usage.",
    })))
    .failure
    .unwrap();
    let error = failure.turn_error("m9", "Your Claude account is out of usage.");
    assert_eq!(error.params.get("backend"), Some(&json!("Claude")));
    assert_eq!(error.params.get("time_ms"), Some(&json!(1795800000000i64)));
    assert_eq!((error.message_id.as_str(), error.actions.len()), ("m9", 1));
    // retry_at with no time of its own retries at the reset.
    assert_eq!(error.retry_body("s", &error.actions[0]), Some(json!({"session": "s", "message_id": "m9", "at_ms": 1795800000000i64})));
    let sentence = error.sentence_in("en", 1795790000000);
    assert!(sentence.starts_with("Your Claude account is out of usage until ") && !sentence.contains('{'), "{sentence}");
    // A key the catalog lacks: the Host's English.
    let unknown = Failure { body_loc_key: "error.brand_new".into(), action: "copy_details".into(), ..Failure::default() };
    let error = unknown.turn_error("m1", "Something new broke.");
    assert_eq!(error.sentence_in("en", 0), "Something new broke.");
    assert!(error.actions.is_empty(), "no Copy diagnostics in a popup");
}

#[test]
fn an_approval_answers_yes_or_no_and_keeps_its_revision() {
    let named = Incoming::parse(&object(json!({
        "event": "needs_you", "decision_id": "d2", "response_type": "approval", "revision": 5,
        "options": [{"id": "accepted", "label": "Ship it"}, {"id": "rejected", "label": "Hold"}],
    })));
    assert_eq!(named.options.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["Ship it", "Hold"]);
    assert_eq!(named.revision, Some(5));
    let older = Incoming::parse(&object(json!({"event": "needs_you", "decision_id": "d3", "response_type": "approval"})));
    assert_eq!(older.options, [Choice { id: "accepted".into(), label: "Yes".into() }, Choice { id: "rejected".into(), label: "No".into() }]);
    assert_eq!(older.revision, None);
    let plain = Incoming::parse(&object(json!({"event": "needs_you", "decision_id": "d5", "response_type": "approval",
        "options": [{"id": "accepted", "label": "Yes"}, {"id": "rejected", "label": "No"}]})));
    assert_eq!(plain.options[0].label, text("notify.action.yes"), "the Host's default Yes in the app's words");
    let typed = Incoming::parse(&object(json!({"event": "needs_you", "decision_id": "d4", "response_type": "text_input"})));
    assert!(typed.options.is_empty(), "a text answer has no buttons");
}

#[test]
fn an_id_pops_up_once() {
    let mut recent = Recent::default();
    assert!(recent.first_time("pn-1"));
    assert!(!recent.first_time("pn-1"));
    assert!(recent.first_time(""));
    assert!(recent.first_time(""));
    for i in 0..Recent::KEPT {
        recent.first_time(&format!("x{i}"));
    }
    assert!(recent.first_time("pn-1"));
}

#[test]
fn every_event_has_words() {
    for id in EVENT_IDS {
        assert_ne!(event_label(id), *id, "{id}");
        assert!(!event_about(id).is_empty(), "{id}");
    }
    assert_eq!(event_label("new_kind"), "new kind");
    assert_eq!(host_text("notify.event.reply", &[]).as_deref(), Some("Replies"), "the Host's message_key reads as the title");
}

#[test]
fn a_notification_reads_the_hosts_keys() {
    let failed = Incoming::parse(&object(json!({
        "event": "failed", "title": "Vera couldn't finish", "title_loc_key": "notify.body.failed_title", "title_loc_args": ["Vera"],
        "body_loc_key": "error.auth", "body_loc_args": ["Claude"], "cause_message_id": "m7", "source_message_id": "",
    })));
    assert_eq!(failed.title_text(), "Vera couldn't finish");
    assert_eq!(failed.body_text(), None, "the card's sentence says it");
    assert_eq!(failed.message_id, "m7", "the message the failed turn answered");
    let job = Incoming::parse(&object(json!({"event": "job_done", "body_loc_key": "notify.body.job_failed", "body_loc_args": ["Backup"], "title": "Nightly"})));
    assert_eq!(job.body_text().as_deref(), Some("Failed: Backup"));
    assert_eq!(job.title_text(), "Nightly", "no title key: the Host's English");
    let asked = Incoming::parse(&object(json!({"event": "needs_you", "artifact_id": "q1", "decision_id": "d1"})));
    assert_eq!(asked.artifact_id, "q1");
}

#[test]
fn the_desktop_says_the_hosts_texts_by_key() {
    let args = ["Vera".to_owned()];
    assert_eq!(host_text("notify.body.failed_title", &args).as_deref(), Some("Vera couldn't finish"));
    assert_eq!(host_text("notify.body.job_succeeded", &["Nightly build".to_owned()]).as_deref(), Some("Finished: Nightly build"));
    assert_eq!(host_text("notify.body.done", &[]).as_deref(), Some("Done, your turn"));
    assert_eq!(host_text("notify.body.brand_new", &args), None, "the Host's English stands");
    assert_eq!(host_text("error.auth", &args), None, "a failed turn's sentence is the card's");
    assert_eq!(text("notify.body.done"), "Done, your turn");
    assert_eq!(text("notify.unknown"), "notify.unknown");
    assert_eq!(mute_label("Vera"), "Mute Vera");
    assert_eq!(you_answered("Now"), "You answered Now");
}
