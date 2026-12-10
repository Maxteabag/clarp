//! Thin Slint bridge for native forms (`render_spec`, issue 428).
//!
//! Pure form flattening, table/chart geometry, badge/footnote projection, and
//! button confirmation logic live in [`clarp_presenter::forms`]; this module
//! keeps only the in-place Slint `VecModel<FormRow>` cache and bridge callbacks.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use clarp_core::render_spec::Answer;
use clarp_engine::{Change, FormView};
use clarp_presenter::forms::chart::Drawn;
use clarp_presenter::forms::{
    self as presenter, ButtonPressOutcome, Leaf, Row, TableLeaf,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

pub use clarp_presenter::forms::drawn;

use crate::{
    App, AppWindow, ArtifactBridge, ArtifactItem, ArtifactOption, FormChart, FormChartDot,
    FormChartKey, FormChartMark, FormChartTick, FormLeaf, FormRow, FormTable, FormTableCell,
    FormTableColumn, FormTableRow,
};

/// The overlay a button's question opens.
pub const CONFIRM: &str = "form-confirm";

fn separator() -> char {
    thread_local! {
        static SEPARATOR: char = clarp_core::render_spec::device_decimal_separator();
    }
    SEPARATOR.with(|s| *s)
}

struct Shown {
    model: Rc<VecModel<FormRow>>,
    rows: Vec<Row>,
}

impl Shown {
    fn new() -> Self {
        Shown {
            model: Rc::new(VecModel::default()),
            rows: Vec::new(),
        }
    }
}

fn model_of(id: &str) -> ModelRc<FormRow> {
    SHOWN.with(|shown| {
        ModelRc::from(
            shown
                .borrow_mut()
                .entry(id.to_owned())
                .or_insert_with(Shown::new)
                .model
                .clone(),
        )
    })
}

thread_local! {
    /// Each form card's rows, by artifact.
    static SHOWN: RefCell<HashMap<String, Shown>> = RefCell::default();
    /// The button whose question is open: (card, action).
    static PENDING: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn form_chart(chart: &Drawn) -> FormChart {
    FormChart {
        kind: chart.kind.into(),
        title: chart.title.clone().into(),
        marks: model(
            chart
                .marks
                .iter()
                .map(|m| FormChartMark {
                    commands: m.commands.clone().into(),
                    color: m.color,
                    fill: m.fill,
                })
                .collect(),
        ),
        dots: model(
            chart
                .dots
                .iter()
                .map(|d| FormChartDot {
                    x: d.x,
                    y: d.y,
                    color: d.color,
                })
                .collect(),
        ),
        x_ticks: model(
            chart
                .x_ticks
                .iter()
                .map(|t| FormChartTick {
                    at: t.at,
                    text: t.text.clone().into(),
                })
                .collect(),
        ),
        y_ticks: model(
            chart
                .y_ticks
                .iter()
                .map(|t| FormChartTick {
                    at: t.at,
                    text: t.text.clone().into(),
                })
                .collect(),
        ),
        keys: model(
            chart
                .keys
                .iter()
                .map(|k| FormChartKey {
                    label: k.label.clone().into(),
                    color: k.color,
                })
                .collect(),
        ),
        x_label: chart.x_label.clone().into(),
        y_label: chart.y_label.clone().into(),
        summary: chart.summary.clone().into(),
    }
}

fn form_table(table: &TableLeaf) -> FormTable {
    FormTable {
        title: table.title.clone().into(),
        columns: model(
            table
                .columns
                .iter()
                .map(|(label, end, chars)| FormTableColumn {
                    label: label.into(),
                    end: *end,
                    chars: *chars,
                })
                .collect(),
        ),
        rows: model(
            table
                .rows
                .iter()
                .map(|(cells, words)| FormTableRow {
                    cells: model(
                        cells
                            .iter()
                            .map(|(text, flag)| FormTableCell {
                                text: text.into(),
                                flag: *flag,
                            })
                            .collect(),
                    ),
                    words: words.into(),
                })
                .collect(),
        ),
        chars: table.columns.iter().map(|c| c.2).sum(),
    }
}

fn form_leaf(leaf: &Leaf) -> FormLeaf {
    let options: Vec<ArtifactOption> = leaf
        .options
        .iter()
        .map(|(value, label)| ArtifactOption {
            id: value.into(),
            label: label.into(),
            ..ArtifactOption::default()
        })
        .collect();
    FormLeaf {
        id: leaf.id.clone().into(),
        kind: leaf.kind.into(),
        text: leaf.text.clone().into(),
        level: leaf.level,
        placeholder: leaf.placeholder.clone().into(),
        multiline: leaf.multiline,
        key: leaf.key.clone().into(),
        value: leaf.value.clone().into(),
        on: leaf.on,
        options: ModelRc::new(VecModel::from(options)),
        chosen: leaf.chosen,
        required: leaf.required,
        note: leaf.note.clone().into(),
        chart: form_chart(&leaf.chart),
        table: form_table(&leaf.table),
        style: leaf.style.into(),
        confirm: leaf.confirm.clone().into(),
        enabled: leaf.enabled,
        busy: leaf.busy,
    }
}

fn form_row(row: &Row) -> FormRow {
    FormRow {
        leaf: form_leaf(&row.leaf),
        cells: ModelRc::new(VecModel::from(
            row.cells.iter().map(form_leaf).collect::<Vec<_>>(),
        )),
        in_card: row.in_card,
        card_top: row.card_top,
        card_bottom: row.card_bottom,
    }
}

fn rows_model(id: &str, rows: Vec<Row>) -> ModelRc<FormRow> {
    SHOWN.with(|shown| {
        let mut shown = shown.borrow_mut();
        let entry = shown.entry(id.to_owned()).or_insert_with(Shown::new);
        let same_shape = entry.rows.len() == rows.len()
            && entry
                .rows
                .iter()
                .zip(&rows)
                .all(|(a, b)| a.leaf.id == b.leaf.id && a.cells.len() == b.cells.len());
        if !same_shape {
            entry
                .model
                .set_vec(rows.iter().map(form_row).collect::<Vec<_>>());
        } else {
            for (index, (old, new)) in entry.rows.iter().zip(&rows).enumerate() {
                if old != new {
                    entry.model.set_row_data(index, form_row(new));
                }
            }
        }
        entry.rows = rows;
        ModelRc::from(entry.model.clone())
    })
}

/// Populates a card's form fields from `clarp_presenter::forms::project_form`.
pub fn spec_fields(item: &mut ArtifactItem, view: Option<FormView>, answered_label: Option<&str>) {
    let projected = presenter::project_form(view.as_ref(), answered_label, separator());
    if let Some(badge) = projected.badge_override {
        item.badge = badge.into();
    }
    item.spec_state = projected.state.into();
    if projected.state != "form" {
        return;
    }
    item.spec_rows = rows_model(&item.id, projected.rows);
    item.spec_send = projected.submit_label.into();
    item.spec_sending = projected.sending;
    item.spec_read_only = projected.read_only;
    item.spec_can_send = projected.can_send;
    item.spec_footnote = projected.footnote.into();
}

fn press(id: &str, action: &str) {
    let Some(app) = crate::app() else { return };
    let outcome = {
        let engine = app.engine.borrow();
        let Some(view) = engine.render_spec(id) else {
            return;
        };
        presenter::evaluate_button_press(&view, action)
    };
    match outcome {
        ButtonPressOutcome::Ignore => {}
        ButtonPressOutcome::SendDirectly => with_engine(|e| e.press_render_spec_button(id, action)),
        ButtonPressOutcome::Confirm {
            question,
            destructive,
        } => {
            let Some(window) = crate::window() else { return };
            PENDING.with(|p| *p.borrow_mut() = Some((id.to_owned(), action.to_owned())));
            let bridge = window.global::<ArtifactBridge>();
            bridge.set_confirm_text(question.into());
            bridge.set_confirm_ok("OK".into());
            bridge.set_confirm_destructive(destructive);
            bridge.set_editing(false);
            crate::commands::open_overlay(&app, &window, CONFIRM);
        }
    }
}

fn confirmed(ok: bool) {
    let pending = PENDING.with(|p| p.borrow_mut().take());
    if let (Some(app), Some(window)) = (crate::app(), crate::window())
        && *app.overlay.borrow() == CONFIRM
    {
        crate::commands::close_overlay(&app, &window);
    }
    if let (true, Some((id, action))) = (ok, pending) {
        with_engine(|e| e.press_render_spec_button(&id, &action));
    }
}

/// Asks the engine to read every form among `artifacts` its card shows.
pub fn want(app: &App, artifacts: &[serde_json::Value]) {
    let mut engine = app.engine.borrow_mut();
    for artifact in artifacts.iter().filter(|a| drawn(a)) {
        let id = artifact
            .get("artifact_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let updated = artifact
            .get("updated_at")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        engine.want_render_spec(id, updated);
    }
}

fn with_engine(change: impl FnOnce(&mut clarp_engine::Engine)) {
    if let Some(app) = crate::app() {
        change(&mut app.engine.borrow_mut());
        app.refresh(&[Change::Updates]);
        crate::pump_now(&app);
    }
}

pub fn bind(window: &AppWindow) {
    let bridge = window.global::<ArtifactBridge>();
    bridge.on_form_text(|id, key, text| {
        with_engine(|e| e.set_render_spec_value(&id, &key, Answer::Str(text.to_string())))
    });
    bridge.on_form_toggle(|id, key, on| {
        with_engine(|e| e.set_render_spec_value(&id, &key, Answer::Bool(on)))
    });
    bridge.on_form_choose(|id, key, value| {
        with_engine(|e| e.set_render_spec_value(&id, &key, Answer::Str(value.to_string())))
    });
    bridge.on_form_send(|id| with_engine(|e| e.send_render_spec(&id)));
    bridge.on_form_rows(|id| model_of(&id));
    bridge.on_form_retry(|id| with_engine(|e| e.retry_render_spec(&id)));
    bridge.on_form_press(|id, action| press(&id, &action));
    bridge.on_form_confirm_answer(confirmed);
}
