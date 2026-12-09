use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::tr;

use super::{
    ACTION_KEY, Accepted, BUTTON_INTENT, INTEGER_LIMIT, MAX_ANSWER_BYTES, canonical_len, length,
    number_text,
};

// ---- the form --------------------------------------------------------------

/// One value an answer key holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Str(String),
    Bool(bool),
    Int(i64),
}

impl Answer {
    pub fn value(&self) -> Value {
        match self {
            Answer::Str(text) => Value::String(text.clone()),
            Answer::Bool(flag) => Value::Bool(*flag),
            Answer::Int(number) => Value::from(*number),
        }
    }

    pub(super) fn from_value(value: &Value) -> Option<Answer> {
        match value {
            Value::String(text) => Some(Answer::Str(text.clone())),
            Value::Bool(flag) => Some(Answer::Bool(*flag)),
            Value::Number(n) => n.as_i64().filter(|n| n.abs() <= INTEGER_LIMIT).map(Answer::Int),
            _ => None,
        }
    }

    /// As the read-only form and a `$state` text show it.
    pub fn words(&self) -> String {
        match self {
            Answer::Str(text) => text.clone(),
            // i18n: form card, a yes/no answer as the read-only form shows it
            Answer::Bool(flag) => if *flag { tr!("answer" => "Yes") } else { tr!("answer" => "No") },
            Answer::Int(number) => number.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opt {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSource {
    Literal(String),
    State(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartKind {
    Bar,
    Line,
    Pie,
}

/// Every x of a chart is a string, or every x a number.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum X {
    Category(String),
    Number(i64),
}

impl X {
    /// As drawn: a category as given, a numeric x the integer given.
    pub fn words(&self) -> String {
        match self {
            X::Category(text) => text.clone(),
            X::Number(number) => number.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Point {
    pub x: X,
    /// Drawn divided by 10^decimals.
    pub y: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Series {
    pub name: String,
    pub points: Vec<Point>,
}

/// A chart to read: bar, line or pie. Its values are not interactive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chart {
    pub kind: ChartKind,
    pub title: Option<String>,
    pub x_label: Option<String>,
    pub y_label: Option<String>,
    pub unit: Option<String>,
    pub decimals: u32,
    pub series: Vec<Series>,
}

impl Chart {
    /// Only a line draws numeric x to scale; bar and pie take every x as a
    /// category, in the order given.
    pub fn scaled_x(&self) -> bool {
        self.kind == ChartKind::Line && self.series.first().and_then(|s| s.points.first()).is_some_and(|p| matches!(p.x, X::Number(_)))
    }

    /// A legend when there is more than one series; a pie's names its points.
    pub fn legend(&self) -> bool {
        self.kind == ChartKind::Pie || self.series.len() > 1
    }

    /// A value as drawn, with the unit after it.
    pub fn value_text(&self, y: i64, separator: char) -> String {
        let number = number_text(y, self.decimals, separator);
        match self.unit.as_deref().filter(|u| !u.is_empty()) {
            Some(unit) => format!("{number} {unit}"),
            None => number,
        }
    }

    /// Categories in the order they first appear, across every series.
    pub fn categories(&self) -> Vec<X> {
        let mut seen = BTreeSet::new();
        self.series.iter().flat_map(|s| &s.points).filter(|p| seen.insert(p.x.clone())).map(|p| p.x.clone()).collect()
    }

    /// What a screen reader says for the whole chart (iOS's summary): its
    /// title and kind, then each series, a short one point by point and a
    /// long one by its range.
    pub fn summary(&self, separator: char) -> String {
        let mut parts = Vec::new();
        if let Some(title) = self.title.as_deref().filter(|t| !t.is_empty()) {
            parts.push(title.to_owned());
        }
        parts.push(match self.kind {
            // i18n: form card, chart's spoken summary (accessibility): the kind of chart (noun)
            ChartKind::Bar => tr!("Bar chart"),
            // i18n: form card, chart's spoken summary (accessibility): the kind of chart (noun)
            ChartKind::Line => tr!("Line chart"),
            // i18n: form card, chart's spoken summary (accessibility): the kind of chart (noun)
            ChartKind::Pie => tr!("Pie chart"),
        });
        if self.kind != ChartKind::Pie {
            if let Some(label) = self.x_label.as_deref().filter(|t| !t.is_empty()) {
                // i18n: form card, chart's spoken summary (accessibility): what the horizontal axis shows; {} is its label
                parts.push(tr!("Across: {}", label));
            }
            if let Some(label) = self.y_label.as_deref().filter(|t| !t.is_empty()) {
                // i18n: form card, chart's spoken summary (accessibility): what the vertical axis shows; {} is its label
                parts.push(tr!("Up: {}", label));
            }
        }
        for series in &self.series {
            // i18n: form card, chart's spoken summary (accessibility): a data series' name before its points; {} is the name
            let name = if self.kind == ChartKind::Pie { String::new() } else { tr!("{}: ", series.name) };
            let points = &series.points;
            if points.len() <= 12 {
                parts.push(name + &points.iter().map(|p| format!("{} {}", p.x.words(), self.value_text(p.y, separator))).collect::<Vec<_>>().join(", "));
            } else if let (Some(low), Some(high), Some(first), Some(last)) =
                (points.iter().min_by_key(|p| p.y), points.iter().max_by_key(|p| p.y), points.first(), points.last())
            {
                // i18n: form card, chart's spoken summary (accessibility) of a long series: {0} how many points, {1} first x, {2} last x, {3} lowest value, {4} its x, {5} highest value, {6} its x
                parts.push(name + &tr!(
                    "{0} points from {1} to {2}, lowest {3} at {4}, highest {5} at {6}",
                    points.len(),
                    first.x.words(),
                    last.x.words(),
                    self.value_text(low.y, separator),
                    low.x.words(),
                    self.value_text(high.y, separator),
                    high.x.words()
                ));
            }
        }
        parts.join(". ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub key: String,
    pub label: String,
    pub align_end: bool,
    pub decimals: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cell {
    Empty,
    Text(String),
    Number(i64),
    Flag(bool),
}

/// A table to read: one cell per column in each row, in column order; a
/// missing key or null is an empty cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub title: Option<String>,
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Cell>>,
}

impl Table {
    /// A cell's words as a screen reader says them (a flag is drawn as a
    /// check or a dash).
    pub fn words(cell: &Cell, column: &Column, separator: char) -> String {
        match cell {
            Cell::Empty => String::new(),
            Cell::Text(text) => text.clone(),
            Cell::Number(number) => number_text(*number, column.decimals, separator),
            // i18n: form card, a yes/no cell in a table
            Cell::Flag(flag) => if *flag { tr!("answer" => "Yes") } else { tr!("answer" => "No") },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonStyle {
    Primary,
    Secondary,
    Destructive,
}

/// A button that submits the form with its action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub label: String,
    pub action: String,
    pub style: ButtonStyle,
    /// Asked (OK / Cancel) before the form is sent.
    pub confirm: Option<String>,
}

/// One element the catalog has, as this client draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Stack { horizontal: bool },
    Card { title: Option<String> },
    Heading { text: String, level: u8 },
    Text(TextSource),
    TextField { label: String, placeholder: Option<String>, multiline: bool, key: String },
    Toggle { label: String, key: String },
    Choice { label: String, options: Vec<Opt>, key: String },
    Divider,
    Chart(Chart),
    Table(Table),
    Button(Button),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub id: String,
    pub kind: Kind,
    pub children: Vec<Element>,
}

/// What an answer key takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    Str { min: usize, max: Option<usize> },
    Choice(Vec<String>),
    Boolean,
    Integer,
}

/// Why a key cannot be sent yet. The words belong to the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gap {
    Missing(String),
    TooShort(String, usize),
    TooLong(String, usize),
    AnswersTooLarge,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Submission {
    /// The `{intent, state}` object the form path takes.
    Ready(Value),
    Blocked(Vec<Gap>),
}

pub type Values = BTreeMap<String, Answer>;

/// A spec this client can draw: every rule of the catalog was checked here.
#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    pub version: String,
    pub catalog_version: i64,
    pub root: Element,
    /// The footer's submit; a form with buttons has none (intent `button`,
    /// label ""): each button submits it.
    pub submit_intent: String,
    pub submit_label: String,
    /// Every button, in element order.
    pub buttons: Vec<Button>,
    pub fields: BTreeMap<String, Field>,
    pub required: BTreeSet<String>,
    /// Declared initial values, plus `false` for every toggle without one.
    pub initial: Values,
    /// Keys a control writes; a key outside it is sent as the spec gave it.
    pub bound: BTreeSet<String>,
    /// The spec as received, for the content identity.
    pub spec: Value,
}

impl Form {
    /// The answers exactly as the form path takes them: `{intent, state}`
    /// with only keys that have a value. An empty text and an unselected
    /// choice are left out; a toggle is always there. A button form is sent
    /// with intent `button` and the action of the button `pressing` in its
    /// state.
    pub fn submission(&self, values: &Values, pressing: Option<&str>) -> Submission {
        let mut state = Map::new();
        let mut gaps = Vec::new();
        let buttons = !self.buttons.is_empty();
        if buttons {
            match pressing.filter(|action| self.buttons.iter().any(|b| b.action == *action)) {
                Some(action) => {
                    state.insert(ACTION_KEY.into(), Value::String(action.to_owned()));
                }
                None => gaps.push(Gap::Missing(ACTION_KEY.into())),
            }
        }
        for (key, field) in &self.fields {
            if buttons && key == ACTION_KEY {
                continue;
            }
            let required = self.required.contains(key);
            match (field, values.get(key)) {
                (Field::Str { min, max }, Some(Answer::Str(text))) => {
                    let count = length(text);
                    if count == 0 {
                        if required {
                            gaps.push(Gap::Missing(key.clone()));
                        }
                    } else if count < *min {
                        gaps.push(Gap::TooShort(key.clone(), *min));
                    } else if max.is_some_and(|max| count > max) {
                        gaps.push(Gap::TooLong(key.clone(), max.unwrap_or_default()));
                    } else {
                        state.insert(key.clone(), Value::String(text.clone()));
                    }
                }
                (Field::Choice(allowed), Some(Answer::Str(chosen))) if allowed.contains(chosen) => {
                    state.insert(key.clone(), Value::String(chosen.clone()));
                }
                (Field::Boolean, Some(Answer::Bool(flag))) => {
                    state.insert(key.clone(), Value::Bool(*flag));
                }
                (Field::Integer, Some(Answer::Int(number))) => {
                    state.insert(key.clone(), Value::from(*number));
                }
                _ => {
                    if required {
                        gaps.push(Gap::Missing(key.clone()));
                    }
                }
            }
        }
        let mut answers = Map::new();
        answers.insert("intent".into(), Value::String(self.submit_intent.clone()));
        answers.insert("state".into(), Value::Object(state));
        let answers = Value::Object(answers);
        if canonical_len(&answers) > MAX_ANSWER_BYTES {
            gaps.push(Gap::AnswersTooLarge);
        }
        if gaps.is_empty() { Submission::Ready(answers) } else { Submission::Blocked(gaps) }
    }

    /// Typed values survive a reload when their key still exists with a
    /// value the new field takes.
    pub fn carrying(&self, old: &Values) -> Values {
        let mut values = self.initial.clone();
        for (key, answer) in old {
            if !self.bound.contains(key) {
                continue;
            }
            let takes = match (self.fields.get(key), answer) {
                (Some(Field::Str { .. }), Answer::Str(_)) | (Some(Field::Boolean), Answer::Bool(_)) => true,
                (Some(Field::Choice(allowed)), Answer::Str(chosen)) => allowed.contains(chosen),
                _ => false,
            };
            if takes {
                values.insert(key.clone(), answer.clone());
            }
        }
        values
    }

    /// A text kept within the key's maxLength, counted as the Host counts.
    pub fn held(&self, key: &str, text: &str) -> String {
        match self.fields.get(key) {
            Some(Field::Str { max: Some(max), .. }) if length(text) > *max => text.chars().take(*max).collect(),
            _ => text.to_owned(),
        }
    }

    /// What holds every button (or the submit) back before one is pressed:
    /// none when it is ready. The required values hold every button alike;
    /// the longest action stands in for the size.
    pub fn gaps(&self, values: &Values) -> Vec<Gap> {
        let probe = self.buttons.iter().max_by_key(|b| b.action.len()).map(|b| b.action.as_str());
        match self.submission(values, probe) {
            Submission::Ready(_) => Vec::new(),
            Submission::Blocked(gaps) => gaps,
        }
    }

    /// The button an accepted submission pressed, if this is a button form.
    pub fn chosen_button(&self, accepted: Option<&Accepted>) -> Option<&Button> {
        let accepted = accepted?;
        if self.buttons.is_empty() || accepted.intent != BUTTON_INTENT {
            return None;
        }
        let Some(Answer::Str(action)) = accepted.state.get(ACTION_KEY) else { return None };
        self.buttons.iter().find(|b| &b.action == action)
    }
}

