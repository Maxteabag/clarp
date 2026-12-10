use std::time::Instant;

use clarp_core::json::{self, Object};
use clarp_core::tr;
use clarp_core::update_feeds;
use clarp_net::SseSignal;
use serde_json::Value;

use crate::{Change, Engine, Message};
use super::{FIRST_UPDATES_DELAY, Feed, StatusTone};

impl Engine {
    pub(crate) fn updates_json(&mut self, tag: &str, object: &Object) -> bool {
        if let Some(current) = self.current_list(tag) {
            let Some(feed) = current else { return true };
            let mut stale = false;
            match feed {
                Feed::Attention => {
                    let incoming = object.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
                    if self.updates.attention_items.as_slice() != incoming {
                        self.updates.attention_items = incoming.to_vec();
                        self.updates.data_version += 1;
                    }
                }
                Feed::Jobs => self.apply_job_list(object),
                Feed::Artifacts => stale = self.apply_artifact_list(object),
            }
            self.finish_list(feed);
            if stale {
                self.request_list(feed, false);
            }
        } else if let Some(artifact_id) = tag.strip_prefix("artifact-item:") {
            self.question_card_read(artifact_id, object);
            let mut item = object.get("artifact").cloned().unwrap_or(Value::Null);
            if !self.updates.plain_artifacts {
                update_feeds::flatten(&mut item);
            }
            if item.is_object() {
                let item = self.summarize_item(item);
                self.patch_artifact(artifact_id, Some(item));
            } else {
                eprintln!("Updates: artifact {artifact_id} came without an artifact; reloading the list");
                self.request_list(Feed::Artifacts, false);
            }
            self.finish_item(artifact_id);
        } else if let Some(job_id) = tag.strip_prefix("job-detail:") {
            self.updates.put_job_detail(job_id.to_owned(), Ok(object.clone()));
            self.changes.push(Change::Processes);
        } else if let Some(action) = tag.strip_prefix("update-action:") {
            self.updates.pending_actions.remove(action);
            if let Some(job_id) = action.strip_prefix("job:") {
                // i18n: processes, outcome beside a background job after Stop: it had already ended, or it is now stopped (past participle)
                let outcome = if object.get("changed") == Some(&Value::Bool(false)) { tr!("Already stopped") } else { tr!("job" => "Stopped") };
                self.updates.put_job_outcome(job_id.to_owned(), outcome);
                self.changes.push(Change::Processes);
            }
            self.changes.push(Change::Updates);
            self.load_updates();
        } else if let Some(rest) = tag.strip_prefix("decision-answer:") {
            let (artifact, decision) = rest.split_once('|').unwrap_or((rest, ""));
            self.updates.pending_actions.remove(&format!("decision:{decision}"));
            self.updates.remove_artifact_status(artifact);
            self.changes.push(Change::Updates);
            self.load_updates();
        } else if let Some(artifact_id) = tag.strip_prefix("artifact-discard:") {
            self.updates.pending_actions.remove(&format!("artifact-discard:{artifact_id}"));
            self.updates.remove_artifact_status(artifact_id);
            self.patch_artifact(artifact_id, None);
            self.remove_publication_artifact(artifact_id);
            self.changes.push(Change::Updates);
            self.load_updates();
        } else if let Some(rest) = tag.strip_prefix("form-submit:") {
            let mut parts = rest.splitn(3, '|');
            let (artifact, submission, version) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
            let echoed = object.get("accepted").and_then(Value::as_bool) == Some(true)
                && json::string(object, "submission_id") == submission
                && json::string(object, "artifact_id") == artifact
                && object.get("version").map(Value::to_string).as_deref() == Some(version);
            let status = if echoed {
                // i18n: card status after sending answers: the Host took them
                (tr!("Answers accepted"), StatusTone::Success)
            } else {
                // i18n: card status: refused because the Host's receipt differs from the answers sent
                (tr!("Not sent: the Host's receipt did not match these answers"), StatusTone::Danger)
            };
            self.updates.put_artifact_status(artifact.to_owned(), status);
            self.changes.push(Change::Updates);
        } else if tag.starts_with("save-artifact:") {
            if let Some(artifact) = object.get("artifact").cloned()
                && let Some(id) = artifact.get("artifact_id").and_then(Value::as_str).map(str::to_owned)
            {
                self.patch_artifact(&id, Some(artifact));
            }
            self.request_list(Feed::Artifacts, true);
            self.changes.push(Change::Updates);
        } else {
            return false;
        }
        true
    }

    /// A conditional Updates list fetch answered `304 Not Modified`: the
    /// Host's list matches what we already hold, so skip JSON diffing and
    /// reconciliation completely.
    pub(crate) fn updates_not_modified(&mut self, tag: &str) -> bool {
        let Some(current) = self.current_list(tag) else {
            return false;
        };
        let Some(feed) = current else {
            return true;
        };
        if feed == Feed::Artifacts {
            self.updates.item_overrides.clear();
            self.updates.artifacts_not_modified += 1;
        }
        self.finish_list(feed);
        true
    }

    /// An artifact's bytes arrived.
    pub(crate) fn updates_bytes(&mut self, tag: &str, bytes: &[u8]) -> bool {
        if tag.starts_with("transcript-image:") {
            if let Some(reply) = self.updates.transcript_images.get_mut(tag) {
                *reply = Some(Ok(bytes.to_vec()));
                self.changes.push(Change::Updates);
            }
            return true;
        }
        let Some(key) = artifact_bytes_key(tag) else { return false };
        self.updates.put_artifact_bytes(key, Ok(bytes.to_vec()));
        self.changes.push(Change::Updates);
        true
    }

    pub(crate) fn updates_failure(&mut self, tag: &str, detail: &str, status: u16) -> bool {
        if tag.starts_with("transcript-image:") {
            if let Some(reply) = self.updates.transcript_images.get_mut(tag) {
                *reply = Some(Err(detail.to_owned()));
                self.changes.push(Change::Updates);
            }
            return true;
        }
        if let Some(key) = artifact_bytes_key(tag) {
            self.updates.put_artifact_bytes(key, Err(detail.to_owned()));
            self.changes.push(Change::Updates);
            return true;
        }
        let unsupported = update_feeds::is_unsupported_representation(status, detail);
        if let Some(current) = self.current_list(tag) {
            let Some(feed) = current else { return true };
            if feed == Feed::Artifacts && unsupported && !self.updates.plain_artifacts {
                // An older Host: the full representation, at once.
                eprintln!("Updates: the Host refused representation={}; asking for full artifacts", update_feeds::FLAT_REPRESENTATION);
                self.updates.plain_artifacts = true;
                let owed = self.updates.feed(feed).owed;
                self.start_list(feed, Instant::now());
                self.updates.feed(feed).owed = owed;
                return true;
            }
            self.updates.error = detail.to_owned();
            self.finish_list(feed);
        } else if let Some(artifact_id) = tag.strip_prefix("artifact-item:") {
            let artifact_id = artifact_id.to_owned();
            if status == 404 {
                self.patch_artifact(&artifact_id, None);
            } else if unsupported && !self.updates.plain_artifacts {
                eprintln!("Updates: the Host refused representation={} for an artifact; asking in full", update_feeds::FLAT_REPRESENTATION);
                self.updates.plain_artifacts = true;
                self.updates.items_owed.insert(artifact_id.clone());
            } else {
                // The list catches up instead, within its interval.
                eprintln!("Updates: artifact {artifact_id} not read ({detail}); reloading the list");
                self.request_list(Feed::Artifacts, false);
            }
            self.finish_item(&artifact_id);
        } else if let Some(job_id) = tag.strip_prefix("job-detail:") {
            self.updates.put_job_detail(job_id.to_owned(), Err(detail.to_owned()));
            self.changes.push(Change::Processes);
        } else if let Some(action) = tag.strip_prefix("update-action:") {
            self.updates.pending_actions.remove(action);
            self.updates.error = detail.to_owned();
            if let Some(job_id) = action.strip_prefix("job:") {
                // i18n: processes, outcome beside a background job whose Stop failed; {} is the reason
                self.updates.put_job_outcome(job_id.to_owned(), tr!("Not stopped: {}", detail));
                self.changes.push(Change::Processes);
            }
            self.changes.push(Change::Updates);
        } else if let Some(rest) = tag.strip_prefix("decision-answer:") {
            let (artifact, decision) = rest.split_once('|').unwrap_or((rest, ""));
            self.updates.pending_actions.remove(&format!("decision:{decision}"));
            // i18n: card status: the answer or decision was not sent; {} is the reason
            self.updates.put_artifact_status(artifact.to_owned(), (tr!("Not sent: {}", detail), StatusTone::Danger));
            self.changes.push(Change::Updates);
        } else if let Some(artifact_id) = tag.strip_prefix("artifact-discard:") {
            self.updates.pending_actions.remove(&format!("artifact-discard:{artifact_id}"));
            // i18n: card status: the artifact could not be deleted; {} is the reason
            self.updates.put_artifact_status(artifact_id.to_owned(), (tr!("Not deleted: {}", detail), StatusTone::Danger));
            self.updates.error = detail.to_owned();
            self.changes.push(Change::Updates);
        } else if let Some(rest) = tag.strip_prefix("form-submit:") {
            let artifact = rest.split('|').next().unwrap_or_default();
            // i18n: card status: the form's answers were not sent; {} is the reason
            self.updates.put_artifact_status(artifact.to_owned(), (tr!("Not sent: {}", detail), StatusTone::Danger));
            self.changes.push(Change::Updates);
        } else if tag.starts_with("save-artifact:") {
            // i18n: error banner when saving an assistant message as an artifact failed; {} is the reason
            self.report_error(&tr!("Could not save artifact: {}", detail));
            self.changes.push(Change::Updates);
        } else {
            return false;
        }
        true
    }

    /// Watches the stream; the engine's own handling runs after.
    pub(crate) fn updates_sse(&mut self, signal: &SseSignal) {
        match signal {
            SseSignal::Connected(true) => {
                // It may be a newer Host: ask for flat artifacts again.
                self.updates.plain_artifacts = false;
                self.after(FIRST_UPDATES_DELAY, Message::UpdatesDue);
            }
            SseSignal::Event(event) => match event.get("type").and_then(Value::as_str).unwrap_or("") {
                "background-job-updated" => {
                    // Apply the event's job at once so rows and the header
                    // change without waiting for the refetch; the list stays
                    // authoritative.
                    if self.updates.jobs.loaded() && self.updates.jobs.apply_event(event) {
                        self.jobs_changed();
                    }
                    // Attention and artifacts did not change.
                    self.request_list(Feed::Jobs, false);
                }
                "attention-updated" => {
                    if self.needs_artifacts_and_attention_feed() {
                        self.request_list(Feed::Attention, false);
                    }
                }
                // The Host names the artifact: read it alone. Before the
                // first list there is nothing to patch; that list has it.
                "artifact-updated" => {
                    if !self.needs_artifacts_and_attention_feed() {
                        return;
                    }
                    match event.get("artifact_id").and_then(Value::as_str).unwrap_or("") {
                        "" => self.request_list(Feed::Artifacts, false),
                        // Before the first list only an open question's card is
                        // read (its popup closes once it is answered elsewhere).
                        id if self.updates.feeds[Feed::Artifacts as usize].generation == 0 => {
                            if self.question_popup_on(id) {
                                self.fetch_artifact(id);
                            }
                        }
                        id => self.fetch_artifact(id),
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    pub(crate) fn updates_due(&mut self) {
        if self.connected {
            self.load_updates();
        }
    }
}

/// "purpose:artifact" from an `artifact-bytes:purpose:artifact:nonce` tag.
pub(super) fn artifact_bytes_key(tag: &str) -> Option<String> {
    let rest = tag.strip_prefix("artifact-bytes:")?;
    let (key, _nonce) = rest.rsplit_once(':')?;
    Some(key.to_owned())
}

