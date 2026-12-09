use std::collections::BTreeMap;

use super::*;
use serde_json::json;

/// The iOS app's preview fixture: every component of the catalog once.
pub fn release_check() -> Value {
    json!({
      "version": "preview-1", "catalog": "clarp.form", "catalog_version": 1,
      "spec": {
        "root": "root",
        "elements": {
          "root": {"type": "stack", "props": {}, "children": ["title", "intro", "verdict", "rule", "details", "pair", "echo_head", "echo"]},
          "title": {"type": "heading", "props": {"text": "Build 2968", "level": 1}},
          "intro": {"type": "text", "props": {"text": "The simulator checks passed."}},
          "verdict": {"type": "card", "props": {"title": "Your call"}, "children": ["decision", "reason"]},
          "decision": {"type": "choice", "props": {"label": "What should happen", "value": {"$bindState": "/decision"}, "options": [
            {"value": "ship", "label": "Send it to all testers"},
            {"value": "internal", "label": "Send it to the internal group only"},
            {"value": "hold", "label": "Hold it"},
            {"value": "drop", "label": "Drop this build"}]}},
          "reason": {"type": "text_field", "props": {"label": "Reason", "placeholder": "Why", "multiline": true, "value": {"$bindState": "/reason"}}},
          "rule": {"type": "divider", "props": {}},
          "details": {"type": "card", "props": {}, "children": ["sub", "testers", "notify", "quiet"]},
          "sub": {"type": "heading", "props": {"text": "Details", "level": 2}},
          "testers": {"type": "text_field", "props": {"label": "Tester group", "placeholder": "internal", "value": {"$bindState": "/testers"}}},
          "notify": {"type": "toggle", "props": {"label": "Tell the testers", "value": {"$bindState": "/notify"}}},
          "quiet": {"type": "toggle", "props": {"label": "Skip the release notes", "value": {"$bindState": "/quiet"}}},
          "pair": {"type": "stack", "props": {"axis": "horizontal"}, "children": ["left", "right"]},
          "left": {"type": "text", "props": {"text": "Left"}},
          "right": {"type": "text", "props": {"text": "Right"}},
          "echo_head": {"type": "heading", "props": {"text": "Group as typed", "level": 3}},
          "echo": {"type": "text", "props": {"text": {"$state": "/testers"}}}
        },
        "state": {"notify": true, "testers": "internal"}
      },
      "submit": {"intent": "release_call", "label": "Send my call"},
      "answer_schema": {"type": "object", "required": ["decision", "reason"], "properties": {
        "decision": {"type": "string", "enum": ["ship", "internal", "hold", "drop"]},
        "reason": {"type": "string", "minLength": 10, "maxLength": 400},
        "testers": {"type": "string", "maxLength": 20},
        "notify": {"type": "boolean"}, "quiet": {"type": "boolean"}}}
    })
}

fn form(payload: &Value) -> Form {
    match read(payload) {
        Reading::Form(form) => *form,
        other => panic!("not a form: {other:?}"),
    }
}

#[test]
fn the_header_is_the_strict_form_the_host_reads() {
    assert_eq!(client_header("0.1.0"), "desktop/0.1.0 contract=2");
    assert_eq!(client_header("1.0 beta/x"), "desktop/1.0betax contract=2");
    assert_eq!(client_header(""), "desktop/0 contract=2");
}

#[test]
fn canonical_bytes_are_the_hosts() {
    // The Host's wire vector (tests/fixtures/render_spec/wire.json).
    let value = json!({"\u{e000}": 1, "\u{10000}": "\u{f8}", "text": "e\u{301}"});
    let raw = canonical(&value).unwrap();
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, "7b2274657874223a2265cc81222c22f0908080223a22c3b8222c22ee8080223a317d");
    assert_eq!(hash(&raw), "c1:ed8a90bab40a60e3253c43eefefc99712ef2842050b6e5fa64c34d4f6170a54e");
    assert_eq!(canonical(&json!({"a": "\u{1}\n\"\\"})).unwrap(), br#"{"a":"\u0001\n\"\\"}"#.to_vec());
    assert!(canonical(&json!({"a": 1.5})).is_none());
    assert!(canonical(&json!(9_007_199_254_740_992_i64)).is_none());
}

#[test]
fn the_preview_reads_with_every_component() {
    let form = form(&release_check());
    assert_eq!(form.version, "preview-1");
    assert_eq!(form.submit_label, "Send my call");
    assert_eq!(form.root.children.len(), 8);
    assert_eq!(form.required, ["decision", "reason"].iter().map(|s| s.to_string()).collect());
    assert_eq!(form.initial.get("notify"), Some(&Answer::Bool(true)));
    assert_eq!(form.initial.get("quiet"), Some(&Answer::Bool(false)), "a toggle without a value starts off");
    assert_eq!(form.initial.get("testers"), Some(&Answer::Str("internal".into())));
    assert!(matches!(form.root.children[2].kind, Kind::Card { title: Some(ref t) } if t == "Your call"));
    assert!(matches!(form.root.children[5].kind, Kind::Stack { horizontal: true }));
    assert_eq!(form.root.children[7].kind, Kind::Text(TextSource::State("testers".into())));
}

#[test]
fn the_hosts_build_decision_reads() {
    let payload: Value = serde_json::from_str(include_str!("../../../../tests/fixtures/render_spec/build-decision.json")).unwrap();
    let form = form(&payload);
    assert_eq!(form.submit_intent, "submit_decision");
    assert!(matches!(form.fields["choice"], Field::Choice(ref v) if v == &["send", "review"]));
}

#[test]
fn send_waits_for_the_required_answers() {
    let form = form(&release_check());
    let mut values = form.initial.clone();
    assert_eq!(form.gaps(&values), vec![Gap::Missing("decision".into()), Gap::Missing("reason".into())]);
    let captions = BTreeMap::from([("reason".to_owned(), "Reason".to_owned())]);
    assert_eq!(footnote(&form, &values, None, "", false, &captions, ""), "2 required answers are missing.");
    values.insert("decision".into(), Answer::Str("hold".into()));
    assert_eq!(footnote(&form, &values, None, "", false, &captions, ""), "One required answer is missing.");
    values.insert("reason".into(), Answer::Str("too short".into()));
    assert_eq!(form.gaps(&values), vec![Gap::TooShort("reason".into(), 10)]);
    assert_eq!(footnote(&form, &values, None, "", false, &captions, ""), "Reason needs at least 10 characters.");
    values.insert("reason".into(), Answer::Str("The crash is not fixed.".into()));
    let Submission::Ready(answers) = form.submission(&values, None) else { panic!("ready") };
    assert_eq!(answers, json!({"intent": "release_call", "state": {
        "decision": "hold", "reason": "The crash is not fixed.", "testers": "internal", "notify": true, "quiet": false}}));
    assert_eq!(footnote(&form, &values, None, "", false, &captions, ""), "");
}

#[test]
fn an_empty_text_and_an_unselected_choice_are_left_out() {
    let form = form(&release_check());
    let mut values = form.initial.clone();
    values.insert("decision".into(), Answer::Str("ship".into()));
    values.insert("reason".into(), Answer::Str("All checks green.".into()));
    values.insert("testers".into(), Answer::Str(String::new()));
    let Submission::Ready(answers) = form.submission(&values, None) else { panic!("ready") };
    assert!(answers["state"].get("testers").is_none());
    values.insert("decision".into(), Answer::Str("other".into()));
    assert_eq!(form.gaps(&values), vec![Gap::Missing("decision".into())], "a value outside the options is no answer");
}

#[test]
fn a_text_is_held_to_its_max_length_in_code_points() {
    let form = form(&release_check());
    assert_eq!(form.held("testers", &"ø".repeat(25)), "ø".repeat(20));
    assert_eq!(form.held("reason", "short"), "short");
}

#[test]
fn typed_values_survive_a_new_version_where_their_key_still_takes_them() {
    let form = form(&release_check());
    let old = Values::from([
        ("reason".to_owned(), Answer::Str("kept".into())),
        ("decision".to_owned(), Answer::Str("gone-option".into())),
        ("unbound".to_owned(), Answer::Str("x".into())),
    ]);
    let carried = form.carrying(&old);
    assert_eq!(carried.get("reason"), Some(&Answer::Str("kept".into())));
    assert_eq!(carried.get("decision"), None);
    assert_eq!(carried.get("unbound"), None);
}

#[test]
fn an_unknown_catalog_component_or_property_needs_a_newer_app() {
    let mut payload = release_check();
    payload["catalog_version"] = json!(3);
    assert_eq!(read(&payload), Reading::NeedsNewer);
    let mut payload = release_check();
    payload["spec"]["elements"]["rule"]["type"] = json!("gauge");
    assert_eq!(read(&payload), Reading::NeedsNewer);
    // Version 1 has no chart: the spec names a catalog without it.
    let mut payload = release_check();
    payload["spec"]["elements"]["rule"] = json!({"type": "chart", "props": {"kind": "bar", "series": [{"name": "a", "points": [{"x": "Mon", "y": 1}]}]}});
    assert_eq!(read(&payload), Reading::NeedsNewer);
    let mut payload = release_check();
    payload["spec"]["elements"]["rule"]["props"] = json!({"weight": 2});
    assert_eq!(read(&payload), Reading::NeedsNewer);
}

#[test]
fn a_broken_spec_is_unreadable_at_its_place() {
    let mut payload = release_check();
    payload["spec"]["elements"]["title"]["props"]["level"] = json!(9);
    assert_eq!(read(&payload), Reading::Unreadable("/spec/elements/title/props/level".into()));
    let mut payload = release_check();
    payload["spec"]["elements"]["details"]["children"] = json!(["sub", "testers", "notify", "quiet", "verdict"]);
    assert!(matches!(read(&payload), Reading::Unreadable(_)), "a card in a card, and a shared element");
    let mut payload = release_check();
    payload["spec"]["elements"]["orphan"] = json!({"type": "divider", "props": {}});
    assert_eq!(read(&payload), Reading::Unreadable("/spec/elements".into()));
    let mut payload = release_check();
    payload["answer_schema"]["properties"]["decision"]["enum"] = json!(["ship", "hold"]);
    assert_eq!(read(&payload), Reading::Unreadable("/spec/elements/decision/props/value".into()), "options and enum differ");
    let mut payload = release_check();
    payload["spec"]["state"]["reason"] = json!("short");
    assert_eq!(read(&payload), Reading::Unreadable("/spec/state/reason".into()));
    let mut payload = release_check();
    payload["spec"]["elements"]["reason"]["props"]["value"] = json!({"$bindState": "/decision"});
    assert!(matches!(read(&payload), Reading::Unreadable(_)), "a key bound twice");
    assert!(matches!(read(&json!([])), Reading::Unreadable(_)));
}

#[test]
fn a_read_matches_its_content_identity() {
    let mut artifact = release_check();
    let spec = canonical(&artifact["spec"]).unwrap();
    artifact.as_object_mut().unwrap().extend([
        ("type".into(), json!("render_spec")),
        ("artifact_id".into(), json!("rs1")),
        ("status".into(), json!("completed")),
        ("updated_at".into(), json!(5)),
        ("content_identity".into(), json!({"version": "preview-1", "bytes": spec.len(), "sha256": hash(&spec)})),
        ("submission".into(), json!({"submission_id": "s-0123456789abcdef", "version": "preview-1",
            "answers": {"intent": "release_call", "state": {"decision": "hold", "notify": true}},
            "accepted_at": 1_795_000_000_000_i64, "delivery_status": "pending"})),
    ]);
    let read = Read::of(&artifact).unwrap();
    assert!(read.matches());
    let accepted = read.submission.clone().unwrap();
    assert_eq!(accepted.state.get("decision"), Some(&Answer::Str("hold".into())));
    let form = form(&artifact);
    assert_eq!(footnote(&form, &Values::new(), Some(&accepted), "", false, &BTreeMap::new(), ""), "Answered. The agent gets it when it is next awake.");
    artifact["content_identity"]["sha256"] = json!("c1:00");
    assert!(!Read::of(&artifact).unwrap().matches());
    assert!(Read::of(&json!({"type": "html_form"})).is_none());
}

#[test]
fn a_refusal_is_read_by_its_code() {
    let refusal = Refusal::of(r#"{"error": {"code": "version_mismatch", "path": "/version", "message": "The form changed."}}"#).unwrap();
    assert_eq!(refusal.meaning(), Meaning::Reopen);
    assert_eq!(Refusal::of(r#"{"error": {"code": "client_contract", "path": ""}}"#).unwrap().meaning(), Meaning::AppTooOld);
    assert_eq!(Refusal::of(r#"{"error": {"code": "state_value"}}"#).unwrap().meaning(), Meaning::Answer);
    assert!(Refusal::of("HTTP 502").is_none());
}

// ---- version 2 (issue 673) ------------------------------------------

fn deploy() -> Value {
    serde_json::from_str(include_str!("../../../../tests/fixtures/render_spec/deploy-v2.json")).unwrap()
}

fn element<'f>(form: &'f Form, id: &str) -> &'f Element {
    fn find<'e>(element: &'e Element, id: &str) -> Option<&'e Element> {
        if element.id == id {
            return Some(element);
        }
        element.children.iter().find_map(|c| find(c, id))
    }
    find(&form.root, id).expect("element")
}

fn unreadable_at(payload: &Value) -> String {
    match read(payload) {
        Reading::Unreadable(pointer) => pointer,
        other => panic!("readable: {other:?}"),
    }
}

#[test]
fn numbers_are_the_integer_over_ten_to_the_decimals_never_grouped() {
    assert_eq!(number_text(125, 1, ','), "12,5");
    assert_eq!(number_text(125, 2, ','), "1,25");
    assert_eq!(number_text(120, 1, ','), "12,0", "exactly `decimals` digits");
    assert_eq!(number_text(12_500, 0, ','), "12500", "no thousands grouping");
    assert_eq!(number_text(1_234_567, 2, '.'), "12345.67");
    assert_eq!(number_text(5, 3, '.'), "0.005");
    assert_eq!(number_text(-5, 2, ','), "-0,05");
    assert_eq!(number_text(-125, 1, ','), "-12,5");
    assert_eq!(number_text(0, 0, ','), "0");
    assert_eq!(number_text(7, 6, ','), "0,000007");
    assert_eq!(number_text(INTEGER_LIMIT, 6, '.'), "9007199254.740991", "exact at the contract's limit");
    assert_eq!(number_text(i64::MIN, 0, '.'), "-9223372036854775808");
}

#[test]
fn the_separator_is_the_numeric_locales() {
    assert_eq!(decimal_separator("nb_NO.UTF-8"), ',');
    assert_eq!(decimal_separator("nn_NO"), ',');
    assert_eq!(decimal_separator("de_DE@euro"), ',');
    assert_eq!(decimal_separator("de_CH.UTF-8"), '.');
    assert_eq!(decimal_separator("en_US.UTF-8"), '.');
    assert_eq!(decimal_separator("en-GB"), '.');
    assert_eq!(decimal_separator("es_MX.UTF-8"), '.');
    assert_eq!(decimal_separator("es_ES.UTF-8"), ',');
    assert_eq!(decimal_separator("ja_JP.UTF-8"), '.');
    assert_eq!(decimal_separator("C"), '.');
    assert_eq!(decimal_separator("POSIX"), '.');
    assert_eq!(decimal_separator(""), '.');
}

#[test]
fn the_hosts_v2_example_reads_with_chart_table_and_buttons() {
    let form = form(&deploy());
    assert_eq!(form.catalog_version, 2);
    assert_eq!(form.submit_intent, BUTTON_INTENT);
    assert!(form.submit_label.is_empty(), "a button form has no footer submit");
    assert_eq!(form.buttons.iter().map(|b| b.action.as_str()).collect::<Vec<_>>(), ["ship", "hold"]);
    let Kind::Chart(chart) = &element(&form, "lat").kind else { panic!("chart") };
    assert_eq!(chart.kind, ChartKind::Line);
    assert!(!chart.scaled_x(), "string x on a line are categories");
    assert!(chart.legend(), "two series have a legend");
    assert_eq!(chart.categories(), [X::Category("Mon".into()), X::Category("Tue".into())]);
    assert_eq!(chart.summary(','), "p95 latency. Line chart. before: Mon 120 ms, Tue 118 ms. after: Mon 80 ms, Tue 77 ms");
    let Kind::Table(table) = &element(&form, "cmp").kind else { panic!("table") };
    assert_eq!(table.rows, [vec![Cell::Text("one".into()), Cell::Flag(true)], vec![Cell::Text("two".into()), Cell::Flag(false)]]);
    assert!(table.columns[1].align_end && !table.columns[0].align_end);
    let Kind::Button(hold) = &element(&form, "hold").kind else { panic!("button") };
    assert_eq!(hold.style, ButtonStyle::Destructive);
    assert_eq!(hold.confirm.as_deref(), Some("Hold the release?"));
    let mut payload = deploy();
    payload["spec"]["elements"]["ship"]["props"].as_object_mut().unwrap().remove("style");
    let plain = self::form(&payload);
    let Kind::Button(ship) = &element(&plain, "ship").kind else { panic!("button") };
    assert_eq!(ship.style, ButtonStyle::Secondary, "secondary by default");
}

#[test]
fn a_button_sends_its_action_with_intent_button_once_the_values_are_there() {
    let mut payload = deploy();
    payload["answer_schema"]["required"] = json!(["action", "note"]);
    let form = form(&payload);
    let mut values = form.initial.clone();
    assert_eq!(form.gaps(&values), vec![Gap::Missing("note".into())], "every button waits for the required values");
    assert_eq!(footnote(&form, &values, None, "", false, &BTreeMap::new(), ""), "One required answer is missing.");
    values.insert("note".into(), Answer::Str("Looks good".into()));
    assert!(form.gaps(&values).is_empty());
    assert_eq!(form.submission(&values, None), Submission::Blocked(vec![Gap::Missing(ACTION_KEY.into())]), "no button, no answer");
    assert_eq!(form.submission(&values, Some("drop")), Submission::Blocked(vec![Gap::Missing(ACTION_KEY.into())]), "not a button of the form");
    let Submission::Ready(answers) = form.submission(&values, Some("ship")) else { panic!("ready") };
    assert_eq!(answers, json!({"intent": "button", "state": {"action": "ship", "note": "Looks good"}}));
    let accepted = Accepted { submission_id: "s".into(), version: "deploy-7".into(), intent: "button".into(),
        state: Values::from([("action".to_owned(), Answer::Str("ship".into()))]), accepted_at: 0, delivery_status: "pending".into() };
    assert_eq!(form.chosen_button(Some(&accepted)).map(|b| b.label.as_str()), Some("Ship it"));
    assert_eq!(answered_word(form.chosen_button(Some(&accepted)).map(|b| b.label.as_str())), "Answered · Ship it");
    assert_eq!(answered_word(None), "Answered");
    assert_eq!(form.chosen_button(None), None);
}

#[test]
fn a_button_form_keeps_the_v2_button_rules() {
    let mut payload = deploy();
    payload["submit"] = json!({"intent": "go", "label": "Go"});
    assert_eq!(unreadable_at(&payload), "/submit", "no submit beside a button");
    let mut payload = deploy();
    payload["answer_schema"]["properties"]["action"]["enum"] = json!(["ship"]);
    assert_eq!(unreadable_at(&payload), "/answer_schema/properties/action");
    let mut payload = deploy();
    payload["answer_schema"]["required"] = json!([]);
    assert_eq!(unreadable_at(&payload), "/answer_schema/properties/action", "the action is required");
    let mut payload = deploy();
    payload["spec"]["elements"]["hold"]["props"]["action"] = json!("ship");
    assert!(matches!(read(&payload), Reading::Unreadable(_)), "each button its own action");
    let mut payload = deploy();
    payload["spec"]["elements"]["note"]["props"]["value"] = json!({"$bindState": "/action"});
    assert!(matches!(read(&payload), Reading::Unreadable(_)), "no element binds the action");
    let mut payload = deploy();
    payload["spec"]["elements"]["ship"]["props"]["style"] = json!("loud");
    assert_eq!(unreadable_at(&payload), "/spec/elements/ship/props/style");
}

fn with_chart(chart: Value) -> Value {
    let mut payload = deploy();
    payload["spec"]["elements"]["lat"]["props"] = chart;
    payload
}

fn points(n: usize) -> Value {
    Value::Array((0..n).map(|i| json!({"x": format!("c{i}"), "y": i})).collect())
}

#[test]
fn a_chart_keeps_the_catalogs_limits() {
    let at = "/spec/elements/lat/props";
    let ok = form(&with_chart(json!({"kind": "bar", "decimals": 1, "series": [{"name": "a", "points": points(60)}]})));
    let Kind::Chart(chart) = &element(&ok, "lat").kind else { panic!("chart") };
    assert_eq!(chart.decimals, 1);
    assert_eq!(chart.value_text(125, ','), "12,5");
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "bar", "series": [{"name": "a", "points": points(61)}]}))), format!("{at}/series/0/points"), "60 per bar series");
    let four: Vec<Value> = (0..4).map(|i| json!({"name": format!("s{i}"), "points": points(151)})).collect();
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "line", "series": four}))), format!("{at}/series"), "600 in all");
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "line", "series": [{"name": "a", "points": points(201)}]}))), format!("{at}/series/0/points"));
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "pie", "series": [{"name": "a", "points": points(2)}, {"name": "b", "points": points(2)}]}))), format!("{at}/series"), "a pie has one series");
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "pie", "series": [{"name": "a", "points": points(13)}]}))), format!("{at}/series/0/points"));
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "pie", "series": [{"name": "a", "points": [{"x": "a", "y": -1}]}]}))), format!("{at}/series/0/points/0/y"));
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "line", "series": [{"name": "a", "points": [{"x": 1, "y": 1}]}, {"name": "b", "points": [{"x": "Mon", "y": 1}]}]}))), format!("{at}/series/1/points/0/x"), "mixed x");
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "line", "series": [{"name": "a", "points": [{"x": 2, "y": 1}, {"x": 1, "y": 1}]}]}))), format!("{at}/series/0/points/1/x"), "numeric x rises");
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "bar", "series": [{"name": "a", "points": [{"x": "a", "y": 1}, {"x": "a", "y": 2}]}]}))), format!("{at}/series/0/points/1/x"), "x unique in a series");
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "bar", "series": [{"name": "a", "points": points(1)}, {"name": "a", "points": points(1)}]}))), format!("{at}/series/1/name"), "series names unique");
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "bar", "decimals": 7, "series": [{"name": "a", "points": points(1)}]}))), format!("{at}/decimals"));
    assert_eq!(unreadable_at(&with_chart(json!({"kind": "bar", "series": [{"name": "a", "points": [{"x": "a", "y": 1.5}]}]}))), "/spec", "a fraction is not canonical JSON: the spec is refused whole");
    let line = form(&with_chart(json!({"kind": "line", "series": [{"name": "a", "points": [{"x": 1, "y": 1}, {"x": 5, "y": 2}]}]})));
    let Kind::Chart(chart) = &element(&line, "lat").kind else { panic!("chart") };
    assert!(chart.scaled_x() && !chart.legend(), "a numeric line draws x to scale; one series has no legend");
    let bar = form(&with_chart(json!({"kind": "bar", "series": [{"name": "a", "points": [{"x": 1, "y": 1}, {"x": 5, "y": 2}]}]})));
    let Kind::Chart(chart) = &element(&bar, "lat").kind else { panic!("chart") };
    assert!(!chart.scaled_x(), "a bar takes numeric x as categories");
}

#[test]
fn a_table_draws_every_cell_and_keeps_its_size() {
    let mut payload = deploy();
    payload["spec"]["elements"]["cmp"]["props"] = json!({"columns": [
        {"key": "host", "label": "Host"}, {"key": "cpu", "label": "CPU", "align": "end", "decimals": 2}, {"key": "ok", "label": "OK"}],
        "rows": [{"host": "one", "cpu": 125, "ok": true}, {"host": null, "cpu": 12500}, {}]});
    let form = form(&payload);
    let Kind::Table(table) = &element(&form, "cmp").kind else { panic!("table") };
    assert_eq!(table.rows[1], [Cell::Empty, Cell::Number(12_500), Cell::Empty], "null and a missing key draw empty");
    assert_eq!(table.rows[2], [Cell::Empty, Cell::Empty, Cell::Empty]);
    assert_eq!(Table::words(&table.rows[0][1], &table.columns[1], ','), "1,25");
    assert_eq!(Table::words(&table.rows[1][1], &table.columns[1], ','), "125,00");
    assert_eq!(Table::words(&table.rows[0][2], &table.columns[2], ','), "Yes");
    let mut payload = deploy();
    let columns: Vec<Value> = (0..8).map(|i| json!({"key": format!("c{i}"), "label": "C"})).collect();
    payload["spec"]["elements"]["cmp"]["props"] = json!({"columns": columns, "rows": vec![json!({}); 126]});
    assert_eq!(unreadable_at(&payload), "/spec/elements/cmp/props/rows", "at most 1000 cells");
    let mut payload = deploy();
    payload["spec"]["elements"]["cmp"]["props"]["rows"] = json!([{"host": "one", "cpu": 1}]);
    assert_eq!(unreadable_at(&payload), "/spec/elements/cmp/props/rows/0/cpu", "a row names column keys only");
    let mut payload = deploy();
    payload["spec"]["elements"]["cmp"]["props"]["columns"][1]["key"] = json!("host");
    assert_eq!(unreadable_at(&payload), "/spec/elements/cmp/props/columns/1/key");
}
