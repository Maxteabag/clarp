//! Pure headless presenter for native `render_spec` forms and v2 charts/tables.
//!
//! Flattens recursive `clarp_core::render_spec::Form` trees into deterministic
//! display rows (`Row`/`Leaf`/`TableLeaf`/`chart::Drawn`), formats answered
//! badges and footnotes, and decides button confirmation prompts without any
//! Slint dependency.

pub mod chart;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use clarp_core::render_spec::{
    Accepted, Answer, ButtonStyle, Cell, Element, Form, Gap, Kind, Table, TextSource, Values,
    answered_word, footnote,
};
use clarp_engine::{FormState, FormView};

use self::chart::Drawn;

/// A table as projected for display: columns (`(label, align_end, width_chars)`)
/// and rows of `((cell_text, flag_tri_state), screen_reader_words)`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TableLeaf {
    pub title: String,
    pub columns: Vec<(String, bool, i32)>,
    pub rows: Vec<(Vec<(String, i32)>, String)>,
}

/// Projects a `render_spec` table with column widths clamped to 3..=32 chars.
pub fn table_leaf(table: &Table, separator: char) -> TableLeaf {
    let rows: Vec<(Vec<(String, i32)>, String)> = table
        .rows
        .iter()
        .map(|row| {
            let cells = row
                .iter()
                .zip(&table.columns)
                .map(|(cell, column)| match cell {
                    Cell::Flag(true) => ("✓".to_owned(), 1),
                    Cell::Flag(false) => ("–".to_owned(), 0),
                    other => (Table::words(other, column, separator), -1),
                })
                .collect();
            let words = row
                .iter()
                .zip(&table.columns)
                .filter_map(|(cell, column)| {
                    Some(Table::words(cell, column, separator))
                        .filter(|w| !w.is_empty())
                        .map(|w| format!("{}: {w}", column.label))
                })
                .collect::<Vec<_>>()
                .join(", ");
            (cells, words)
        })
        .collect();
    let columns = table
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let widest = rows
                .iter()
                .map(|(cells, _)| cells[index].0.chars().count())
                .chain([column.label.chars().count()])
                .max()
                .unwrap_or(0);
            (
                column.label.clone(),
                column.align_end,
                widest.clamp(3, 32) as i32,
            )
        })
        .collect();
    TableLeaf {
        title: table.title.clone().unwrap_or_default(),
        columns,
        rows,
    }
}

/// A single projected form leaf element, compared in place before touching UI models.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Leaf {
    pub id: String,
    pub kind: &'static str,
    pub text: String,
    pub level: i32,
    pub placeholder: String,
    pub multiline: bool,
    pub key: String,
    pub value: String,
    pub on: bool,
    pub options: Vec<(String, String)>,
    pub chosen: i32,
    pub required: bool,
    pub note: String,
    pub chart: Drawn,
    pub table: TableLeaf,
    pub style: &'static str,
    pub confirm: String,
    pub enabled: bool,
    pub busy: bool,
}

/// A flattened form row (either a single `leaf` or horizontal `cells`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Row {
    pub leaf: Leaf,
    pub cells: Vec<Leaf>,
    pub in_card: bool,
    pub card_top: bool,
    pub card_bottom: bool,
}

/// Complete toolkit-free projection of a form card's spec fields.
#[derive(Debug, Clone, PartialEq)]
pub struct FormProjection {
    pub state: &'static str,
    pub badge_override: Option<String>,
    pub rows: Vec<Row>,
    pub submit_label: String,
    pub sending: bool,
    pub read_only: bool,
    pub can_send: bool,
    pub footnote: String,
}

/// Confirmation prompt metadata when a form button requires explicit confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ButtonPressOutcome {
    Ignore,
    SendDirectly,
    Confirm {
        question: String,
        destructive: bool,
    },
}

struct Context<'a> {
    form: &'a Form,
    values: &'a Values,
    read_only: bool,
    short: BTreeMap<String, usize>,
    chosen: Option<String>,
    sending: Option<String>,
    pressable: bool,
    separator: char,
}

impl Context<'_> {
    fn text(&self, key: &str) -> String {
        match self.values.get(key) {
            Some(Answer::Str(text)) => text.clone(),
            Some(other) if self.read_only => other.words(),
            _ => String::new(),
        }
    }

    fn leaf(&self, element: &Element) -> Leaf {
        let mut leaf = Leaf {
            id: element.id.clone(),
            chosen: -1,
            ..Leaf::default()
        };
        match &element.kind {
            Kind::Heading { text, level } => {
                leaf.kind = "heading";
                leaf.text = text.clone();
                leaf.level = i32::from(*level);
            }
            Kind::Text(TextSource::Literal(text)) => {
                leaf.kind = "text";
                leaf.text = text.clone();
            }
            Kind::Text(TextSource::State(key)) => {
                leaf.kind = "text";
                leaf.text = self.values.get(key).map(Answer::words).unwrap_or_default();
            }
            Kind::TextField {
                label,
                placeholder,
                multiline,
                key,
            } => {
                leaf.kind = "field";
                leaf.text = label.clone();
                leaf.placeholder = placeholder.clone().unwrap_or_default();
                leaf.multiline = *multiline;
                leaf.key = key.clone();
                leaf.value = self.text(key);
                leaf.required = self.form.required.contains(key);
                if let Some(min) = self.short.get(key) {
                    // i18n: form card, note under a text field: its shortest answer; {} is the least number of characters
                    leaf.note = clarp_core::tr!("At least {} characters.", min);
                }
            }
            Kind::Toggle { label, key } => {
                leaf.kind = "toggle";
                leaf.text = label.clone();
                leaf.key = key.clone();
                leaf.on = self.values.get(key) == Some(&Answer::Bool(true));
            }
            Kind::Choice {
                label,
                options,
                key,
            } => {
                leaf.kind = "choice";
                leaf.text = label.clone();
                leaf.key = key.clone();
                leaf.required = self.form.required.contains(key);
                leaf.options = options
                    .iter()
                    .map(|o| (o.value.clone(), o.label.clone()))
                    .collect();
                let chosen = self.values.get(key);
                leaf.chosen = options
                    .iter()
                    .position(|o| chosen == Some(&Answer::Str(o.value.clone())))
                    .map_or(-1, |i| i as i32);
            }
            Kind::Divider => leaf.kind = "divider",
            Kind::Card { title } => {
                leaf.kind = "card";
                leaf.text = title.clone().unwrap_or_default();
            }
            Kind::Chart(c) => {
                leaf.kind = "chart";
                leaf.chart = chart::draw(c, self.separator);
            }
            Kind::Table(table) => {
                leaf.kind = "table";
                leaf.table = table_leaf(table, self.separator);
            }
            Kind::Button(button) => {
                leaf.kind = "button";
                leaf.text = button.label.clone();
                leaf.key = button.action.clone();
                leaf.style = match button.style {
                    ButtonStyle::Primary => "primary",
                    ButtonStyle::Secondary => "secondary",
                    ButtonStyle::Destructive => "destructive",
                };
                leaf.confirm = button.confirm.clone().unwrap_or_default();
                leaf.on = self.chosen.as_deref() == Some(button.action.as_str());
                leaf.busy = self.sending.as_deref() == Some(button.action.as_str());
                leaf.enabled = self.pressable;
            }
            Kind::Stack { .. } => {}
        }
        leaf
    }

    fn rows(&self, element: &Element, in_card: bool, out: &mut Vec<Row>) {
        match &element.kind {
            Kind::Stack { horizontal } => {
                let words = element.children.len() >= 2
                    && (element
                        .children
                        .iter()
                        .all(|c| matches!(c.kind, Kind::Heading { .. } | Kind::Text(_) | Kind::Divider))
                        || element
                            .children
                            .iter()
                            .all(|c| matches!(c.kind, Kind::Button(_))));
                if *horizontal && words {
                    let cells = element.children.iter().map(|c| self.leaf(c)).collect();
                    out.push(Row {
                        cells,
                        in_card,
                        ..Row::default()
                    });
                } else {
                    for child in &element.children {
                        self.rows(child, in_card, out);
                    }
                }
            }
            Kind::Card { title } => {
                let mut inside = Vec::new();
                if title.as_deref().is_some_and(|t| !t.is_empty()) || element.children.is_empty() {
                    inside.push(Row {
                        leaf: self.leaf(element),
                        in_card: true,
                        ..Row::default()
                    });
                }
                for child in &element.children {
                    self.rows(child, true, &mut inside);
                }
                if let Some(first) = inside.first_mut() {
                    first.card_top = true;
                }
                if let Some(last) = inside.last_mut() {
                    last.card_bottom = true;
                }
                out.extend(inside);
            }
            _ => out.push(Row {
                leaf: self.leaf(element),
                in_card,
                ..Row::default()
            }),
        }
    }
}

/// Formats an accepted form timestamp into a short local clock label.
pub fn answered_when(accepted: &Accepted) -> String {
    chrono::DateTime::from_timestamp_millis(accepted.accepted_at)
        .map(|at| {
            at.with_timezone(&chrono::Local)
                .format("%b %-d at %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// Flattens a form into display rows directly (useful for tests and headless inspection).
#[allow(clippy::too_many_arguments)]
pub fn flatten_form(
    form: &Form,
    values: &Values,
    read_only: bool,
    chosen: Option<&str>,
    sending: Option<&str>,
    pressable: bool,
    separator: char,
) -> Vec<Row> {
    let short = form
        .gaps(values)
        .iter()
        .filter_map(|g| {
            if let Gap::TooShort(k, m) = g {
                Some((k.clone(), *m))
            } else {
                None
            }
        })
        .collect();
    let context = Context {
        form,
        values,
        read_only,
        short,
        chosen: chosen.map(str::to_owned),
        sending: sending.map(str::to_owned),
        pressable,
        separator,
    };
    let mut rows = Vec::new();
    context.rows(&form.root, false, &mut rows);
    rows
}

/// Projects an optional `FormView` into flat rows, badge override, footnote, and button states.
pub fn project_form(
    view: Option<&FormView>,
    answered_label: Option<&str>,
    separator: char,
) -> FormProjection {
    let initial_badge = answered_label
        .filter(|l| !l.is_empty())
        .map(|l| answered_word(Some(l)));
    let non_form = |state: &'static str| FormProjection {
        state,
        badge_override: initial_badge.clone(),
        rows: Vec::new(),
        submit_label: String::new(),
        sending: false,
        read_only: false,
        can_send: false,
        footnote: String::new(),
    };
    let Some(view) = view else {
        return non_form("loading");
    };
    let form = match &view.state {
        FormState::Loading => return non_form("loading"),
        FormState::NeedsNewer => return non_form("newer"),
        FormState::Unreadable => return non_form("unreadable"),
        FormState::Failed => return non_form("failed"),
        FormState::Form(form) => form,
    };
    let read_only = view.accepted.is_some();
    let values = view.accepted.as_ref().map_or(&view.values, |a| &a.state);
    let gaps = form.gaps(&view.values);
    let chosen = form
        .chosen_button(view.accepted.as_ref())
        .map(|b| b.action.as_str());
    let sending = view.pressed.as_deref().filter(|_| view.sending);
    let pressable = !read_only && !view.sending && !view.closed && gaps.is_empty();
    let rows = flatten_form(form, values, read_only, chosen, sending, pressable, separator);
    let captions: BTreeMap<String, String> = rows
        .iter()
        .flat_map(|r| std::iter::once(&r.leaf).chain(&r.cells))
        .filter(|l| l.kind == "field")
        .map(|l| (l.key.clone(), l.text.clone()))
        .collect();
    let when = view.accepted.as_ref().map(answered_when).unwrap_or_default();
    let note = footnote(
        form,
        &view.values,
        view.accepted.as_ref(),
        &view.note,
        view.closed,
        &captions,
        &when,
    );
    let badge_override = if read_only {
        let label = form
            .chosen_button(view.accepted.as_ref())
            .map(|b| b.label.as_str())
            .or(answered_label);
        Some(answered_word(label))
    } else {
        initial_badge
    };
    FormProjection {
        state: "form",
        badge_override,
        rows,
        submit_label: form.submit_label.clone(),
        sending: view.sending,
        read_only,
        can_send: pressable,
        footnote: note,
    }
}

/// Evaluates whether pressing `action` on `view` should be ignored, sent immediately,
/// or routed through a confirmation overlay.
pub fn evaluate_button_press(view: &FormView, action: &str) -> ButtonPressOutcome {
    let FormState::Form(form) = &view.state else {
        return ButtonPressOutcome::Ignore;
    };
    if view.accepted.is_some()
        || view.sending
        || view.closed
        || !form.gaps(&view.values).is_empty()
    {
        return ButtonPressOutcome::Ignore;
    }
    let Some(button) = form.buttons.iter().find(|b| b.action == action) else {
        return ButtonPressOutcome::Ignore;
    };
    match &button.confirm {
        Some(question) => ButtonPressOutcome::Confirm {
            question: question.clone(),
            destructive: button.style == ButtonStyle::Destructive,
        },
        None => ButtonPressOutcome::SendDirectly,
    }
}

/// Returns `true` when an artifact JSON object is a Host-drawn `render_spec` form.
pub fn drawn(artifact: &serde_json::Value) -> bool {
    artifact.get("type").and_then(|t| t.as_str()) == Some("render_spec")
        && (artifact.get("content_omitted").is_some() || artifact.get("catalog").is_some())
}
