use clarp_core::render_spec::{Answer, Cell, Column, Form, Reading, Table, Values, read};
use clarp_engine::{FormState, FormView};
use serde_json::json;

use super::*;

fn release_check() -> serde_json::Value {
    json!({
      "version": "v1", "catalog": "clarp.form", "catalog_version": 1,
      "spec": {"root": "root", "elements": {
        "root": {"type": "stack", "props": {}, "children": ["title", "verdict", "pair", "mixed", "echo"]},
        "title": {"type": "heading", "props": {"text": "Build", "level": 1}},
        "verdict": {"type": "card", "props": {"title": "Your call"}, "children": ["decision", "reason"]},
        "decision": {"type": "choice", "props": {"label": "What", "value": {"$bindState": "/decision"},
          "options": [{"value": "ship", "label": "Ship"}, {"value": "hold", "label": "Hold"}]}},
        "reason": {"type": "text_field", "props": {"label": "Reason", "value": {"$bindState": "/reason"}}},
        "pair": {"type": "stack", "props": {"axis": "horizontal"}, "children": ["left", "right"]},
        "left": {"type": "text", "props": {"text": "L"}},
        "right": {"type": "text", "props": {"text": "R"}},
        "mixed": {"type": "stack", "props": {"axis": "horizontal"}, "children": ["note", "notify"]},
        "note": {"type": "text", "props": {"text": "N"}},
        "notify": {"type": "toggle", "props": {"label": "Notify", "value": {"$bindState": "/notify"}}},
        "echo": {"type": "text", "props": {"text": {"$state": "/reason"}}}},
        "state": {}},
      "submit": {"intent": "call", "label": "Send"},
      "answer_schema": {"type": "object", "required": ["decision", "reason"], "properties": {
        "decision": {"type": "string", "enum": ["ship", "hold"]},
        "reason": {"type": "string", "minLength": 5}, "notify": {"type": "boolean"}}}
    })
}

fn deploy_v2() -> Form {
    let payload = json!({
      "version": "deploy-7",
      "catalog": "clarp.form",
      "catalog_version": 2,
      "answer_schema": {
        "type": "object",
        "properties": {
          "action": { "type": "string", "enum": ["ship", "hold"] },
          "note": { "type": "string", "maxLength": 500 }
        },
        "required": ["action"]
      },
      "spec": {
        "root": "root",
        "state": {},
        "elements": {
          "root": { "type": "stack", "props": {}, "children": ["lat", "cmp", "note", "row"] },
          "lat": {
            "type": "chart",
            "props": {
              "kind": "line",
              "title": "p95 latency",
              "unit": "ms",
              "series": [
                { "name": "before", "points": [{ "x": "Mon", "y": 120 }, { "x": "Tue", "y": 118 }] },
                { "name": "after", "points": [{ "x": "Mon", "y": 80 }, { "x": "Tue", "y": 77 }] }
              ]
            },
            "children": []
          },
          "cmp": {
            "type": "table",
            "props": {
              "columns": [
                { "key": "host", "label": "Host" },
                { "key": "ok", "label": "Healthy", "align": "end" }
              ],
              "rows": [
                { "host": "one", "ok": true },
                { "host": "two", "ok": false }
              ]
            },
            "children": []
          },
          "note": { "type": "text_field", "props": { "label": "Note", "value": { "$bindState": "/note" } }, "children": [] },
          "row": { "type": "stack", "props": { "axis": "horizontal" }, "children": ["ship", "hold"] },
          "ship": { "type": "button", "props": { "label": "Ship it", "action": "ship", "style": "primary" }, "children": [] },
          "hold": { "type": "button", "props": { "label": "Hold", "action": "hold", "style": "destructive", "confirm": "Hold the release?" }, "children": [] }
        }
      }
    });
    let Reading::Form(form) = read(&payload) else {
        panic!("expected valid deploy v2 form");
    };
    *form
}

fn rows_for(values: &Values, read_only: bool) -> Vec<Row> {
    let Reading::Form(form) = read(&release_check()) else {
        panic!("form");
    };
    flatten_form(&form, values, read_only, None, None, true, ',')
}

#[test]
fn a_form_flattens_into_rows_in_reading_order() {
    let rows = rows_for(&Values::new(), false);
    let kinds: Vec<&str> = rows
        .iter()
        .map(|r| if r.cells.is_empty() { r.leaf.kind } else { "cells" })
        .collect();
    assert_eq!(
        kinds,
        ["heading", "card", "choice", "field", "cells", "text", "toggle", "text"]
    );
    assert!(rows[1].card_top && rows[1].in_card && !rows[1].card_bottom);
    assert!(rows[3].card_bottom && rows[3].in_card);
    assert!(!rows[4].in_card);
    assert!(rows[2].leaf.required && rows[2].leaf.chosen == -1);
}

#[test]
fn values_and_gaps_show_in_their_rows() {
    let values = Values::from([
        ("decision".to_owned(), Answer::Str("hold".into())),
        ("reason".to_owned(), Answer::Str("no".into())),
        ("notify".to_owned(), Answer::Bool(true)),
    ]);
    let rows = rows_for(&values, false);
    assert_eq!(rows[2].leaf.chosen, 1);
    assert_eq!(rows[3].leaf.value, "no");
    assert_eq!(rows[3].leaf.note, "At least 5 characters.");
    assert!(rows[6].leaf.on);
    assert_eq!(rows[7].leaf.text, "no");
}

#[test]
fn a_v2_form_draws_its_chart_table_and_buttons_side_by_side() {
    let form = deploy_v2();
    let rows = flatten_form(&form, &Values::new(), false, None, None, true, ',');
    let kinds: Vec<&str> = rows
        .iter()
        .map(|r| if r.cells.is_empty() { r.leaf.kind } else { "cells" })
        .collect();
    assert_eq!(kinds, ["chart", "table", "field", "cells"]);
    assert_eq!(rows[0].leaf.chart.kind, "line");
    assert_eq!(rows[0].leaf.chart.keys.len(), 2);
    assert_eq!(
        rows[1].leaf.table.columns,
        [
            ("Host".to_owned(), false, 4),
            ("Healthy".to_owned(), true, 7)
        ]
    );
    assert_eq!(
        rows[1].leaf.table.rows[0],
        (
            vec![("one".to_owned(), -1), ("✓".to_owned(), 1)],
            "Host: one, Healthy: Yes".to_owned()
        )
    );
    assert_eq!(rows[1].leaf.table.rows[1].0[1], ("–".to_owned(), 0));
    let buttons = &rows[3].cells;
    assert_eq!(
        buttons
            .iter()
            .map(|b| (b.kind, b.text.as_str(), b.key.as_str(), b.style))
            .collect::<Vec<_>>(),
        [
            ("button", "Ship it", "ship", "primary"),
            ("button", "Hold", "hold", "destructive")
        ]
    );
    assert!(buttons.iter().all(|b| b.enabled && !b.on && !b.busy));
    assert_eq!(buttons[1].confirm, "Hold the release?");
}

#[test]
fn a_pressed_button_is_busy_and_the_chosen_one_marked_once_answered() {
    let form = deploy_v2();
    let rows = flatten_form(&form, &Values::new(), false, None, Some("ship"), false, ',');
    assert!(rows[3].cells[0].busy && !rows[3].cells[1].busy);
    assert!(rows[3].cells.iter().all(|b| !b.enabled));
    let rows = flatten_form(&form, &Values::new(), true, Some("ship"), None, false, ',');
    assert!(rows[3].cells[0].on && !rows[3].cells[1].on);
    assert!(rows[3].cells.iter().all(|b| !b.enabled));
}

#[test]
fn a_table_cell_shows_numbers_in_the_device_separator_without_grouping() {
    let table = Table {
        title: None,
        columns: vec![Column {
            key: "v".into(),
            label: "Value".into(),
            align_end: true,
            decimals: 1,
        }],
        rows: vec![
            vec![Cell::Number(125)],
            vec![Cell::Number(125_000)],
            vec![Cell::Empty],
        ],
    };
    let leaf = table_leaf(&table, ',');
    assert_eq!(
        leaf.rows.iter().map(|r| r.0[0].0.as_str()).collect::<Vec<_>>(),
        ["12,5", "12500,0", ""]
    );
    assert_eq!(leaf.rows[2].1, "");
    assert_eq!(leaf.columns[0], ("Value".to_owned(), true, 7));
}

#[test]
fn project_form_handles_loading_newer_unreadable_and_failed_states() {
    assert_eq!(project_form(None, None, '.').state, "loading");
    let make = |state| FormView {
        state,
        values: Values::new(),
        accepted: None,
        sending: false,
        pressed: None,
        note: String::new(),
        closed: false,
    };
    assert_eq!(project_form(Some(&make(FormState::Loading)), None, '.').state, "loading");
    assert_eq!(project_form(Some(&make(FormState::NeedsNewer)), None, '.').state, "newer");
    assert_eq!(project_form(Some(&make(FormState::Unreadable)), None, '.').state, "unreadable");
    assert_eq!(project_form(Some(&make(FormState::Failed)), Some("Ship it"), '.').state, "failed");
    assert!(project_form(Some(&make(FormState::Failed)), Some("Ship it"), '.').badge_override.is_some());
}

#[test]
fn evaluate_button_press_distinguishes_confirm_direct_and_ignore() {
    let view = FormView {
        state: FormState::Form(Box::new(deploy_v2())),
        values: Values::new(),
        accepted: None,
        sending: false,
        pressed: None,
        note: String::new(),
        closed: false,
    };
    assert_eq!(evaluate_button_press(&view, "ship"), ButtonPressOutcome::SendDirectly);
    assert_eq!(
        evaluate_button_press(&view, "hold"),
        ButtonPressOutcome::Confirm {
            question: "Hold the release?".into(),
            destructive: true,
        }
    );
    assert_eq!(evaluate_button_press(&view, "unknown"), ButtonPressOutcome::Ignore);

    let mut closed = view.clone();
    closed.closed = true;
    assert_eq!(evaluate_button_press(&closed, "ship"), ButtonPressOutcome::Ignore);
}

#[test]
fn drawn_detects_render_spec_markers_and_ignores_plain_artifacts() {
    assert!(drawn(&json!({"type": "render_spec", "content_omitted": true})));
    assert!(drawn(&json!({"type": "render_spec", "catalog": "clarp.form"})));
    assert!(!drawn(&json!({"type": "render_spec"})));
    assert!(!drawn(&json!({"type": "report", "content_omitted": true})));
}
