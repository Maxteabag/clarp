use std::collections::BTreeMap;

use serde_json::Value;

use crate::tr;

use super::{Answer, Form, Gap, Reading, Values, canonical, hash, read};

// ---- the Host's read -------------------------------------------------------

/// The Host's witness of which spec bytes a row or a read stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub version: String,
    pub bytes: usize,
    pub sha256: String,
}

impl Identity {
    pub fn of(value: Option<&Value>) -> Option<Identity> {
        let object = value?.as_object()?;
        Some(Identity {
            version: object.get("version")?.as_str()?.to_owned(),
            bytes: usize::try_from(object.get("bytes")?.as_u64()?).ok()?,
            sha256: object.get("sha256")?.as_str()?.to_owned(),
        })
    }
}

/// The one accepted submission, as the single read returns it.
#[derive(Debug, Clone, PartialEq)]
pub struct Accepted {
    pub submission_id: String,
    pub version: String,
    pub intent: String,
    pub state: Values,
    pub accepted_at: i64,
    pub delivery_status: String,
}

impl Accepted {
    pub fn of(value: Option<&Value>) -> Option<Accepted> {
        let object = value?.as_object()?;
        let answers = object.get("answers")?.as_object()?;
        let mut state = Values::new();
        for (key, value) in answers.get("state")?.as_object()? {
            state.insert(key.clone(), Answer::from_value(value)?);
        }
        Some(Accepted {
            submission_id: object.get("submission_id")?.as_str()?.to_owned(),
            version: object.get("version")?.as_str()?.to_owned(),
            intent: answers.get("intent")?.as_str()?.to_owned(),
            state,
            accepted_at: object.get("accepted_at")?.as_i64()?,
            delivery_status: object.get("delivery_status")?.as_str()?.to_owned(),
        })
    }
}

/// `GET /artifacts/<id>` for a render spec: the row's fields flat beside the
/// payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Read {
    pub artifact_id: String,
    pub status: String,
    pub updated_at: i64,
    pub reading: Reading,
    pub identity: Option<Identity>,
    pub submission: Option<Accepted>,
}

impl Read {
    /// None when `artifact` is not a render spec's read.
    pub fn of(artifact: &Value) -> Option<Read> {
        if artifact.get("type").and_then(Value::as_str) != Some("render_spec") {
            return None;
        }
        Some(Read {
            artifact_id: artifact.get("artifact_id")?.as_str()?.to_owned(),
            status: artifact.get("status")?.as_str()?.to_owned(),
            updated_at: artifact.get("updated_at")?.as_i64()?,
            identity: Identity::of(artifact.get("content_identity")),
            submission: Accepted::of(artifact.get("submission")),
            reading: read(artifact),
        })
    }

    /// The spec read is the one the Host says it gave: its version, its
    /// canonical size and its hash.
    pub fn matches(&self) -> bool {
        let (Reading::Form(form), Some(identity)) = (&self.reading, &self.identity) else { return false };
        let Some(raw) = canonical(&form.spec) else { return false };
        identity.version == form.version && identity.bytes == raw.len() && identity.sha256 == hash(&raw)
    }
}

// ---- refusals --------------------------------------------------------------

/// What a refusal of the form path means to the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Meaning {
    /// version_mismatch: read the form again, keep what was typed.
    Reopen,
    AlreadyAnswered,
    /// not_open: the form stays readable with Send off.
    Closed,
    /// client_contract: this Host does not let this client answer forms.
    AppTooOld,
    /// state_value, missing_key, answer_size.
    Answer,
    /// catalog_unavailable.
    HostFault,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: String,
    pub path: String,
    pub message: String,
}

impl Refusal {
    /// `{"error": {code, path, message}}` from a refused submission's body.
    pub fn of(body: &str) -> Option<Refusal> {
        let value: Value = serde_json::from_str(body).ok()?;
        let error = value.get("error")?.as_object()?;
        Some(Refusal {
            code: error.get("code")?.as_str()?.to_owned(),
            path: error.get("path").and_then(Value::as_str).unwrap_or_default().to_owned(),
            message: error.get("message").and_then(Value::as_str).unwrap_or_default().to_owned(),
        })
    }

    pub fn meaning(&self) -> Meaning {
        match self.code.as_str() {
            "version_mismatch" => Meaning::Reopen,
            "already_answered" => Meaning::AlreadyAnswered,
            "not_open" => Meaning::Closed,
            "client_contract" => Meaning::AppTooOld,
            "state_value" | "missing_key" | "answer_size" => Meaning::Answer,
            "catalog_unavailable" => Meaning::HostFault,
            _ => Meaning::Other,
        }
    }
}

// ---- the footer's words ----------------------------------------------------

/// The line above Send (iOS's footnote): how the answer went once it was
/// accepted, else the owner's note, else what still holds Send back.
/// `captions` names a text field's key by its label.
pub fn footnote(form: &Form, values: &Values, accepted: Option<&Accepted>, note: &str, closed: bool, captions: &BTreeMap<String, String>, when: &str) -> String {
    if let Some(accepted) = accepted {
        let delivered = accepted.delivery_status == "delivered";
        return match (when.is_empty(), delivered) {
            // i18n: form card footnote after the answer was sent and the agent received it
            (true, true) => tr!("Answered. The agent has it."),
            // i18n: form card footnote after the answer was sent; the agent receives it when its session next runs
            (true, false) => tr!("Answered. The agent gets it when it is next awake."),
            // i18n: form card footnote after the answer was sent and the agent received it; {} is when it was answered (a time)
            (false, true) => tr!("Answered {}. The agent has it.", when),
            // i18n: form card footnote after the answer was sent; the agent receives it when it next runs; {} is when it was answered (a time)
            (false, false) => tr!("Answered {}. The agent gets it when it is next awake.", when),
        };
    }
    if !note.is_empty() || closed {
        return note.to_owned();
    }
    let gaps = form.gaps(values);
    if gaps.contains(&Gap::AnswersTooLarge) {
        // i18n: form card footnote: why Send is held back
        return tr!("The answers are too long to send. Shorten the text.");
    }
    let missing = gaps.iter().filter(|g| matches!(g, Gap::Missing(_))).count();
    if missing == 1 {
        // i18n: form card footnote: why Send is held back
        return tr!("One required answer is missing.");
    }
    if missing > 1 {
        // i18n: form card footnote: why Send is held back; {n} is how many answers are missing (always 2 or more)
        return tr!("{n} required answer is missing." | "{n} required answers are missing." % missing);
    }
    let short = gaps.iter().filter_map(|g| if let Gap::TooShort(key, min) = g { Some((key, *min)) } else { None }).min_by(|a, b| a.0.cmp(b.0));
    if let Some((key, min)) = short {
        // i18n: form card footnote, in place of a text field's label when it has none
        let caption = captions.get(key).cloned().unwrap_or_else(|| tr!("A text"));
        // i18n: form card footnote: a text field's answer is too short; {0} is the field's label, {1} the least number of characters
        return tr!("{0} needs at least {1} characters.", caption, min);
    }
    String::new()
}

