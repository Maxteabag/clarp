use serde_json::{Value, json};

use super::*;

impl super::super::Rings {
    pub fn opening_records(&self) -> impl Iterator<Item = &super::super::Ring> {
        self.rings
            .iter()
            .chain(self.archived.iter())
            .filter(|r| !r.opening.is_null())
    }

    pub fn forget_opening(&mut self, id: &str) {
        if let Some(ring) = self.rings.iter_mut().find(|r| r.ring_id == id) {
            ring.opening = Value::Null;
        }
    }

    pub fn attach_opening(&mut self, ring: super::super::Ring) {
        self.archived.push(ring);
    }

    pub fn detach_openings(&mut self) -> Vec<super::super::Ring> {
        std::mem::take(&mut self.archived)
    }

    pub fn by_opening_token(&self, token: &Value) -> Option<&super::super::Ring> {
        let token = token.as_str().filter(|s| s.starts_with("opn_"))?;
        self.opening_records().find(|r| r.opening["token"] == token)
    }

    /// A refusal may itself change the opening (e.g. an identity breach).
    /// Apply and persist those changes before returning the refusal.
    pub fn change_opening<T>(
        &mut self,
        id: &str,
        now: i64,
        out: &mut super::super::Effects,
        apply: impl FnOnce(&mut super::super::Ring, &mut Effects) -> T,
    ) -> Option<(T, Effects)> {
        let archived = self.archived.iter().any(|r| r.ring_id == id);
        let ring = self
            .rings
            .iter_mut()
            .chain(self.archived.iter_mut())
            .find(|r| r.ring_id == id && !r.opening.is_null())?;
        let mut changed = Effects::default();
        let answer = apply(ring, &mut changed);
        if changed.dirty {
            ring.opening["updated_at"] = json!(now);
            out.changed.rings = true;
        }
        if changed.announce && !archived {
            out.events.push(ring.event(now));
        }
        Some((answer, changed))
    }

    pub fn opening_audit(
        &mut self,
        id: &str,
        claim: &str,
        principal: &str,
        route: Option<&str>,
        now: i64,
        out: &mut super::super::Effects,
    ) {
        let mut event = json!({"outcome":"opening","ring_id":id,"claim":claim,"by":principal});
        if let Some(route) = route {
            event["route"] = json!(route);
        }
        self.write(event, now, out);
    }
}

pub fn header(op: &Value) -> String {
    let cause=match op["intent"]["cause"].as_str(){
        Some("silence")=>format!("They answered and have not spoken within about {} seconds of listening.",op["silence_ms"].as_i64().unwrap_or(1250) as f64/1000.0),
        Some("no_mic")=>"They answered, but their microphone is unavailable, so they cannot speak to you yet; they may reply by text.".into(),
        Some("not_ready")=>"They answered, but their microphone could not start.".into(),
        _=>"They answered and started to speak, but nothing usable was captured.".into()
    };
    format!(
        "<clarp-call-opening>\n[Group call] You called the user about: {}.\n{cause}\nOpen the conversation briefly in your own words; do not assume what they said.\n</clarp-call-opening>",
        op["reason"].as_str().unwrap_or("")
    )
}

/// Adopt only an admission written for the call with its own trace. A row
/// from an ordinary client remains that client's, even under a reserved id.
/// The Host may have committed the intent immediately before its actor append.
pub fn admit(
    op: &mut Value,
    admission: &Value,
    recover: bool,
    w: &World<'_>,
    fx: &mut Effects,
) -> &'static str {
    if op.is_null() || identity(op, w, fx).is_some() {
        return "fenced";
    }
    let intent = &op["intent"];
    if !(intent["state"] == "intended" || recover && intent["state"] == "admitted")
        || !op["retired"].is_null()
    {
        return "fenced";
    }
    if let Some(reason) = w.fence {
        retire(op, reason, w, fx);
        return "fenced";
    }
    let trace = &intent["trace_id"];
    fx.dirty = true;
    if !admission.is_null() && (admission["channel"] != "call" || &admission["trace_id"] != trace)
        || !w.queue.is_null() && &w.queue["trace_id"] != trace
    {
        op["intent"]["state"] = json!("unknown");
        op["state"] = json!("unknown");
        return "fenced";
    }
    op["intent"]["state"] = json!("admitted");
    if admission.is_null() {
        "admitted"
    } else {
        "adopted"
    }
}

/// A generation breach preserves terminal history, even during retirement.
pub fn retire_current(op: &mut Value, reason: &str, w: &World<'_>, effects: &mut Effects) -> bool {
    let previous = op["retired"].clone();
    if identity(op, w, effects).is_some() {
        if effects.dirty && previous.is_null() {
            op["retired"]["reason"] = json!(reason);
        }
        return effects.dirty;
    }
    retire(op, reason, w, effects)
}

#[derive(Default)]
pub struct Dispatch {
    pub opening: Effects,
    pub release: bool,
    pub withdraw_claimed: bool,
    pub claim: bool,
    pub launched_unknown: bool,
}

/// The dispatcher knows whether a backend was invoked. No operation may infer
/// that a launch was unsent merely from a timeout or a process disappearing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Claim,
    ReleaseUnsent,
    Parked,
    FailedAfterLaunch,
}

pub fn dispatch(
    action: Gate,
    op: &mut Value,
    id: &str,
    trace: &str,
    w: &World<'_>,
    fx: &mut Dispatch,
) -> Value {
    let intent = &op["intent"];
    let status = &w.queue["status"];
    let exact = intent["admission_id"] == id && intent["trace_id"] == trace;
    if w.queue["foreign"] == true && action != Gate::Claim {
        return if action == Gate::Parked {
            json!("unknown")
        } else {
            json!(false)
        };
    }
    match action {
        Gate::Claim => {
            if w.queue["foreign"] == true {
                return json!(true);
            }
            if w.queue.is_null() || !exact || w.queue["trace_id"] != trace {
                fx.opening.withdraw = matches!(status.as_str(), Some("queued" | "parked"));
                return json!(false);
            }
            if identity(op, w, &mut fx.opening).is_some() {
                return json!(false);
            }
            if op["intent"]["state"] == "started" {
                if !matches!(
                    status.as_str(),
                    Some("started" | "done" | "failed" | "interrupted" | "ended" | "unknown")
                ) {
                    if let Some(reason) = w.fence {
                        retire(op, reason, w, &mut fx.opening);
                    }
                    mark_unknown(op, &mut fx.opening);
                }
                return json!(false);
            }
            if op["intent"]["state"] != "admitted" || !op["retired"].is_null() {
                fx.opening.withdraw = matches!(status.as_str(), Some("queued" | "parked"));
                return json!(false);
            }
            if let Some(reason) = w.fence {
                retire(op, reason, w, &mut fx.opening);
                fx.opening.withdraw = matches!(status.as_str(), Some("queued" | "parked"));
                return json!(false);
            }
            if status != "queued" {
                return json!(false);
            }
            fx.claim = true;
            op["intent"]["state"] = json!("started");
            if op["state"] == "initiative_queued" {
                op["state"] = json!("initiative_started");
            }
            fx.opening.dirty = true;
            fx.opening.announce = true;
            json!(true)
        }
        Gate::ReleaseUnsent | Gate::Parked => {
            let refused = if action == Gate::Parked {
                json!("unknown")
            } else {
                json!(false)
            };
            if !exact || intent["state"] != "started" || status != "claimed" {
                return refused;
            }
            if identity(op, w, &mut fx.opening).is_some() {
                return refused;
            }
            if action == Gate::Parked {
                if let Some(reason) = w.fence {
                    retire(op, reason, w, &mut fx.opening);
                    fx.withdraw_claimed = true;
                    op["intent"]["state"] = json!("cancelled");
                    fx.opening.dirty = true;
                    fx.opening.announce = true;
                    return json!("cancelled");
                }
                return json!("launch");
            }
            if !op["retired"].is_null() {
                fx.withdraw_claimed = true;
                op["intent"]["state"] = json!("cancelled");
            } else {
                fx.release = true;
                op["intent"]["state"] = json!("admitted");
                if op["state"] == "initiative_started" {
                    op["state"] = json!("initiative_queued");
                }
            }
            fx.opening.dirty = true;
            fx.opening.announce = true;
            json!(true)
        }
        Gate::FailedAfterLaunch => {
            if !exact || intent["state"] != "started" {
                return json!(false);
            }
            if identity(op, w, &mut fx.opening).is_some() {
                return json!(fx.opening.dirty);
            }
            if let Some(reason) = w.fence {
                retire(op, reason, w, &mut fx.opening);
            }
            op["intent"]["state"] = json!("unknown");
            fx.launched_unknown = true;
            if op["retired"].is_null() {
                op["state"] = json!("unknown");
            }
            fx.opening.dirty = true;
            fx.opening.announce = true;
            json!(true)
        }
    }
}

fn mark_unknown(op: &mut Value, fx: &mut Effects) {
    op["intent"]["state"] = json!("unknown");
    fx.unknown = true;
    fx.dirty = true;
    fx.announce = true;
    if op["retired"].is_null() {
        op["state"] = json!("unknown");
    }
}
