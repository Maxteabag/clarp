use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::goals::{GoalBook, Plan};

use super::*;

impl Artifact {
    /// The most recently accepted submission of a reusable HTML form.
    pub fn latest_html_submission(&self) -> Option<&forms::Submission> {
        self.submissions.last().filter(|_| self.kind == "html_form")
    }

    /// The artifact as it is shown: its own fields, what of its payload its kind shows, and
    /// its request or its plan.
    pub fn public(&self, persona: &str, goals: &GoalBook, now: i64) -> Value {
        let mut item = json!({
            "artifact_id": self.artifact_id,
            "agent_id": self.agent_id,
            "session": self.session,
            "type": self.kind,
            "title": self.title,
            "summary": self.summary,
            "status": self.status,
            "reference_id": self.reference_id,
            "payload_version": 1,
            "source_message_id": "",
            "source_trace_id": self.source_trace_id,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "completed_at": self.completed_at,
            "deleted_at": self.deleted_at,
            "archived_at": self.archived_at,
            "pinned_at": self.pinned_at,
            "agent_name": persona,
            "pinned": self.pinned_at.is_some(),
            "payload": self.payload,
        });
        // A render spec's row is its columns alone: whoever answers with it adds what the
        // client may see ([`render_spec::marked`], [`render_spec::opened`]).
        if self.kind == render_spec::KIND {
            if let Some(fields) = item.as_object_mut() {
                fields.remove("payload");
                if let Some((action, label)) = render_spec::answered_button(self) {
                    fields.insert("answered_action".to_string(), json!(action));
                    fields.insert("answered_label".to_string(), json!(label));
                }
                if let Some(until) = render_spec::held_answer(self).and_then(|h| h.undo_until()) {
                    fields.insert("undoable".to_string(), json!(true));
                    fields.insert("undo_until".to_string(), json!(until));
                }
            }
            return item;
        }
        for key in PUBLIC_FIELDS {
            if let Some(value) = self
                .payload
                .get(key)
                .filter(|value| shown_as_it_is(key, value))
            {
                item[key] = value.clone();
            }
        }
        // A report's page is not here: whoever answers with this row puts it back, or says
        // what was left out ([`reports::with_page`], [`reports::without_page`]).
        if let Some(page) = &self.page {
            item[reports::PAGE] = json!(page);
        }
        match self.kind.as_str() {
            "decision" | "question" => {
                item["decision"] = match &self.decision {
                    Some(decision) => decision.public(self),
                    None => Value::Null,
                };
            }
            "plan" if !self.reference_id.is_empty() => {
                item["plan"] = goals.get(&self.reference_id, now).unwrap_or(Value::Null);
            }
            _ => {}
        }
        item
    }

    pub(super) fn listed(&self) -> bool {
        self.deleted_at.is_none() && !RETIRED.contains(&self.kind.as_str())
    }
}

impl ArtifactBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconstructs an `ArtifactBook` from a persisted list of artifacts.
    pub fn from_artifacts(artifacts: Vec<Artifact>) -> Self {
        let mut map = BTreeMap::new();
        for artifact in artifacts {
            map.insert(artifact.artifact_id.clone(), Arc::new(artifact));
        }
        Self { artifacts: map }
    }

    /// The artifact with this id, also one that was discarded.
    pub fn any(&self, artifact_id: &str) -> Option<&Artifact> {
        self.artifacts.get(artifact_id).map(Arc::as_ref)
    }

    /// The artifact with this id, when it was not discarded.
    pub fn get(&self, artifact_id: &str) -> Option<&Artifact> {
        self.any(artifact_id)
            .filter(|artifact| artifact.deleted_at.is_none())
    }

    pub fn artifacts(&self) -> impl Iterator<Item = &Artifact> {
        self.artifacts.values().map(Arc::as_ref)
    }

    /// What the log keeps of an artifact as a change left it.
    pub fn record(artifact: &Artifact, at_ms: i64) -> ArtifactRecord {
        ArtifactRecord {
            at_ms,
            artifact: artifact.clone(),
        }
    }

    /// Takes a change that is in the log.
    pub fn apply(&mut self, record: &ArtifactRecord) {
        self.artifacts.insert(
            record.artifact.artifact_id.clone(),
            Arc::new(record.artifact.clone()),
        );
    }

    /// Takes an owned change from log replay without cloning its artifact payload.
    pub fn apply_owned(&mut self, record: ArtifactRecord) {
        self.artifacts.insert(
            record.artifact.artifact_id.clone(),
            Arc::new(record.artifact),
        );
    }

    /// Makes an artifact of a plain kind. A request and a plan are made their own way, and
    /// a report that is published under the id it has is revised.
    pub fn create(&self, maker: Maker<'_>, new: &New, ctx: &mut Ctx<'_>) -> Result<Made, Refused> {
        if matches!(
            new.kind.trim().to_lowercase().as_str(),
            "decision" | "question" | "plan"
        ) {
            return refuse(format!(
                "{} must use its dedicated lifecycle endpoint",
                new.kind
            ));
        }
        let (opening, payload) = self.opening(new, ctx)?;
        if opening.kind == "html_form" {
            // A report is published, and published again when it changes. A form is made
            // once.
            if payload.get("read_only") == Some(&Value::Bool(true)) {
                return reports::published(self, maker, new, opening, payload, ctx);
            }
            return forms::made(self, maker, new, opening, payload, ctx);
        }
        self.placed(maker, new, opening, payload, ctx).map(Made::of)
    }

    /// Makes an artifact of any kind: the checks every kind shares, then its own.
    pub(crate) fn make(
        &self,
        maker: Maker<'_>,
        new: &New,
        ctx: &mut Ctx<'_>,
    ) -> Result<Artifact, Refused> {
        let (opening, payload) = self.opening(new, ctx)?;
        self.placed(maker, new, opening, payload, ctx)
    }

    /// What a new artifact is, by what was asked for: its kind, its state, its title, its
    /// id, and its payload as it is kept. Refused in the order the Python Host refuses in.
    fn opening(
        &self,
        new: &New,
        ctx: &mut Ctx<'_>,
    ) -> Result<(Opening, Map<String, Value>), Refused> {
        let kind = new.kind.trim().to_lowercase();
        let status = new.status.trim().to_lowercase();
        let title = strip_hidden_blocks(&new.title).trim().to_string();
        if !TYPES.contains(&kind.as_str()) {
            return refuse("unsupported artifact type");
        }
        if !STATUSES.contains(&status.as_str()) {
            return refuse("unsupported artifact status");
        }
        if title.is_empty() {
            return refuse("artifact title required");
        }
        if new.validate_only {
            return refuse("validate-only requires a render spec");
        }
        let artifact_id = match new.artifact_id.trim() {
            "" => new_id("artifact", ctx),
            given => given.to_string(),
        };
        if !valid_id(&artifact_id) {
            return refuse("invalid artifact id");
        }
        let page = kind == "html_form";
        let payload = if page {
            let filled = new.payload.as_ref().map(reports::normalized).transpose()?;
            payload_as(filled.as_ref(), true)?
        } else {
            payload(new.payload.as_ref())?
        };
        require_payload(&kind, &payload, ctx.published)?;
        let opening = Opening {
            kind,
            status,
            title,
            artifact_id,
        };
        Ok((opening, payload))
    }

    /// Puts a new artifact in its place among the agent's own, when its id and what it
    /// refers to are nobody else's.
    pub(crate) fn placed(
        &self,
        maker: Maker<'_>,
        new: &New,
        opening: Opening,
        payload: Map<String, Value>,
        ctx: &mut Ctx<'_>,
    ) -> Result<Artifact, Refused> {
        let Opening {
            kind,
            status,
            title,
            artifact_id,
        } = opening;
        let reference_id = clip(strip_hidden_blocks(&new.reference_id).trim(), 500);
        if (ctx.taken)(&artifact_id) {
            return taken("artifacts.artifact_id");
        }
        let same_reference = |known: &&Artifact| {
            known.kind == kind && known.reference_id == reference_id && known.deleted_at.is_none()
        };
        if !reference_id.is_empty() && self.artifacts().any(|known| same_reference(&known)) {
            return taken("artifacts.agent_id, artifacts.type, artifacts.reference_id");
        }
        let now = ctx.now_ms;
        Ok(Artifact {
            artifact_id,
            agent_id: maker.agent_id.to_string(),
            session: maker.session.to_string(),
            completed_at: OVER.contains(&status.as_str()).then_some(now),
            kind,
            title: clip(&title, 300),
            summary: clip(strip_hidden_blocks(&new.summary).trim(), 4_000),
            status,
            reference_id,
            payload,
            created_at: now,
            updated_at: now,
            deleted_at: None,
            archived_at: None,
            pinned_at: None,
            decision: None,
            page: None,
            revisions: Vec::new(),
            submissions: Vec::new(),
            taken_back: Vec::new(),
            source_trace_id: new.source_trace_id.clone(),
        })
    }

    /// Changes an artifact of a plain kind: its status, its title and summary, its payload
    /// as a whole or in part. A report whose payload changes is revised.
    pub fn update(
        &self,
        artifact_id: &str,
        data: &Value,
        ctx: &mut Ctx<'_>,
    ) -> Result<Made, Refused> {
        let Some(current) = self.get(artifact_id) else {
            return refuse("artifact not found");
        };
        if matches!(current.kind.as_str(), "decision" | "question" | "plan") {
            return refuse(format!(
                "{} must use its dedicated lifecycle endpoint",
                current.kind
            ));
        }
        let (whole, patch) = (data.get("payload"), data.get("payload_patch"));
        if current.kind == "html_form" && (whole.is_some() || patch.is_some()) {
            return reports::revised(current, data, false, ctx);
        }
        let status = status_asked(current, data)?;
        let new_payload = match (whole, patch) {
            (Some(_), Some(_)) => return refuse("provide payload or payload_patch, not both"),
            (None, Some(patch)) => {
                let mut merged = current.payload.clone();
                merged.extend(payload(Some(patch))?);
                payload(Some(&Value::Object(merged)))?
            }
            (Some(whole), None) => payload(Some(whole))?,
            (None, None) => current.payload.clone(),
        };
        if whole.is_some() || patch.is_some() {
            require_payload(&current.kind, &new_payload, ctx.published)?;
        }
        applied(current, data, status, new_payload, ctx.now_ms).map(Made::of)
    }

    /// Hides an artifact from the inbox, or shows it there again. Answers the artifact and
    /// whether that changed anything.
    pub fn archive(
        &self,
        artifact_id: &str,
        archived: bool,
        expected_updated_at: i64,
        now: i64,
    ) -> Result<(Artifact, bool), Refused> {
        let Some(current) = self.get(artifact_id) else {
            return refuse("artifact not found");
        };
        self::archived(current, archived, expected_updated_at, now)
    }

    /// Takes an artifact out of the library. The record stays; nothing it points at is
    /// touched.
    pub fn discard(
        &self,
        artifact_id: &str,
        expected_updated_at: i64,
        now: i64,
    ) -> Result<(Artifact, bool), Refused> {
        let Some(current) = self.any(artifact_id) else {
            return refuse("artifact not found");
        };
        discarded(current, expected_updated_at, now)
    }

    /// Pins an artifact for its owner, or takes the pin away. A pin is a preference, not an
    /// edit: when the artifact last changed stays what it was.
    pub fn pin(
        &self,
        artifact_id: &str,
        pinned: bool,
        now: i64,
    ) -> Result<(Artifact, bool), Refused> {
        let Some(current) = self.get(artifact_id) else {
            return refuse("artifact not found");
        };
        if current.pinned_at.is_some() == pinned {
            return Ok((current.clone(), false));
        }
        let changed = Artifact {
            pinned_at: pinned.then_some(now),
            ..current.clone()
        };
        Ok((changed, true))
    }

    /// The artifact a plan is shown as, when it has one: also one that was discarded.
    pub fn of_plan(&self, plan_id: &str) -> Option<&Artifact> {
        self.artifacts()
            .find(|artifact| artifact.kind == "plan" && artifact.reference_id == plan_id)
    }

    /// The artifact a plan is shown as, as the plan now stands: made when the plan has none,
    /// and following the plan's state from then on. `title` is the title the plan was
    /// given, for an artifact that is made.
    pub fn plan_synced(
        &self,
        maker: Maker<'_>,
        plan: &Plan,
        title: &str,
        made_now: bool,
        ctx: &mut Ctx<'_>,
    ) -> Result<Artifact, Refused> {
        let current = match self.of_plan(&plan.plan_id) {
            Some(current) => current.clone(),
            None => {
                let new = New {
                    kind: "plan".to_string(),
                    title: title.to_string(),
                    status: "active".to_string(),
                    reference_id: plan.plan_id.clone(),
                    payload: Some(json!({ "plan_id": plan.plan_id })),
                    ..New::default()
                };
                let made = self.make(maker, &new, ctx)?;
                if made_now {
                    return Ok(made);
                }
                made
            }
        };
        let status = match plan.status.as_str() {
            "active" | "paused" => "active",
            "completed" => "completed",
            "blocked" => "failed",
            _ => "cancelled",
        };
        Ok(Artifact {
            status: status.to_string(),
            updated_at: plan.updated_at.max(current.updated_at + 1),
            completed_at: plan.completed_at,
            ..current
        })
    }
}

