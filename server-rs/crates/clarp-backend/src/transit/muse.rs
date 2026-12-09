//! Muse Code native session record writer.

use serde_json::{Value, json};

use super::{
    Failed, Place, RESULT_MOST, Role, Said, Writer, Written, cut, lines, spoken, stamp, uuid4,
    uuid7, write_new,
};

// ---- Muse Code ------------------------------------------------------------------------------

/// Muse Code keeps a session as a file of records,
/// `<home>/sessions/<year>/<month>/<day>/<id>/session.jsonl`, and resumes it by that id.
/// The records it reads its conversation back from are the run records: a run begins with
/// the user's words, then what the agent committed (its text, the calls it made and what
/// they gave back), then its end. The records before them say where the session runs and
/// on which provider, as a session Muse Code began itself says.
pub struct MuseWriter;

impl MuseWriter {
    /// The records of a session `session` that holds `said`.
    pub fn rows(said: &[Said], place: &Place, session: &str) -> Result<Vec<Value>, Failed> {
        let first_ms = said.first().map_or(place.now_ms, |one| one.at_ms);
        let mut rows: Vec<Value> = Vec::new();
        let mut sequence = 0i64;
        let mut at_us = first_ms.saturating_mul(1000).saturating_sub(1);
        let mut record = |rows: &mut Vec<Value>,
                          payload_type: &str,
                          schema: u64,
                          at_ms: i64,
                          causation: Option<&str>,
                          payload: Value|
         -> Result<i64, Failed> {
            sequence += 1;
            at_us = at_us.max(at_ms.saturating_mul(1000)).max(at_us + 1);
            rows.push(json!({
                "schema_version": 1,
                "id": uuid7(at_us.div_euclid(1000))?,
                "stream": {"kind": "session", "id": session},
                "sequence": sequence,
                "recorded_at": at_us,
                "record_type": "event",
                "durability": "durable",
                "causation_id": causation,
                "payload_type": payload_type,
                "payload_schema_version": schema,
                "payload": payload,
            }));
            Ok(at_us)
        };
        let metadata = json!({
            "build": {"semver": place.tool_version.clone().unwrap_or_default(), "sha": ""},
            "provider_id": "meta",
            "tool_surface_version": "2",
            "web_search_mode": "client",
            "workflow_authoring_profile": "v1",
            "workspace_root": place.cwd,
        });
        record(
            &mut rows,
            "runtime.session.metadata",
            1,
            first_ms,
            None,
            json!({"kind": "metadata", "record": metadata}),
        )?;
        let tail: String = session
            .chars()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        record(
            &mut rows,
            "runtime.session.route_facts",
            2,
            first_ms,
            None,
            json!({"kind": "route_facts", "record": {
                "cwd": place.cwd, "pid": 0, "terminal_title_identity": tail}}),
        )?;
        let start = uuid7(first_ms)?;
        record(
            &mut rows,
            "runtime.command_intake.received",
            2,
            first_ms,
            Some(&start),
            json!({"kind": "command_intake", "record": {
                "command": {"background_tasks": "keep", "kind": "session_start",
                            "session_metadata": metadata},
                "command_id": start, "kind": "received",
                "session_stream": {"id": session, "kind": "session"}}}),
        )?;
        record(
            &mut rows,
            "session.started",
            1,
            first_ms,
            Some(&start),
            json!({"background_tasks": "keep", "command_id": start,
                   "kind": "session_started", "previous_session_stream": null}),
        )?;
        // One run for each thing the user said and the answers that followed it. Things
        // the user said in a row are one run's prompt, as a run of Muse Code's own
        // always has its answer before the user speaks again.
        let mut runs: Vec<(String, i64, Vec<&Said>)> = Vec::new();
        for one in spoken(said) {
            match one.role {
                Role::User => {
                    if let Some((prompt, _, _)) =
                        runs.last_mut().filter(|(_, _, answers)| answers.is_empty())
                    {
                        if !prompt.is_empty() {
                            prompt.push_str("\n\n");
                        }
                        prompt.push_str(&one.text);
                    } else {
                        runs.push((one.text.clone(), one.at_ms, Vec::new()));
                    }
                }
                Role::Assistant => {
                    if runs.is_empty() {
                        runs.push((String::new(), one.at_ms, Vec::new()));
                    }
                    if let Some((_, _, answers)) = runs.last_mut() {
                        answers.push(one);
                    }
                }
            }
        }
        for (prompt, at_ms, answers) in runs {
            let run = uuid7(at_ms)?;
            // The run's events are named first, with the id and place of the run record
            // each will be carried in: a result batch names its own record so.
            let mut source = 0i64;
            let mut pending: Vec<(i64, String, i64, Value)> = Vec::new();
            let mut mint = || -> Result<(String, i64), Failed> {
                source += 1;
                Ok((uuid4()?, source))
            };
            let (id, at) = mint()?;
            pending.push((at_ms, id, at, json!({"kind": "started", "prompt": prompt})));
            let hex = uuid4()?.replace('-', "");
            let response = format!("resp_{}", &hex[..24]);
            for answer in answers {
                if !answer.text.trim().is_empty() {
                    let (id, at) = mint()?;
                    pending.push((
                        answer.at_ms,
                        id,
                        at,
                        json!({"kind": "assistant_message_committed",
                               "message_id": uuid4()?, "response_id": response,
                               "text": answer.text}),
                    ));
                }
                if !answer.tools.is_empty() {
                    let batch = uuid4()?;
                    let mut calls = Vec::new();
                    let mut results = Vec::new();
                    for (at, used) in answer.tools.iter().enumerate() {
                        let hex = uuid4()?.replace('-', "");
                        // What is charged for a call is its input cut past `RESULT_MOST`
                        // ([`Used::input_text`]): what is written is cut the same, and
                        // stays JSON a reader takes.
                        let args = used.input_object().to_string();
                        let args = if args.len() > RESULT_MOST {
                            json!({"input": cut(&args, RESULT_MOST)}).to_string()
                        } else {
                            args
                        };
                        calls.push(json!({
                            "args": args,
                            "call_id": format!("call_{hex}"),
                            "id": format!("fc_{hex}"),
                            "name": used.tool_name(),
                        }));
                        // A result has no field of its own for having failed: its text
                        // says so, as the model reads it.
                        let text = if used.failed {
                            format!("[The tool call failed.]\n{}", used.result())
                        } else {
                            used.result()
                        };
                        results.push(json!({
                            "estimated_prompt_tokens": 0,
                            "text": text,
                            "tool_call_id": format!("call_{hex}"),
                            "tool_call_index": at,
                        }));
                    }
                    let (id, at) = mint()?;
                    pending.push((
                        answer.at_ms,
                        id,
                        at,
                        json!({"kind": "assistant_tool_calls_committed",
                               "message_id": batch, "response_id": response,
                               "tool_calls": calls}),
                    ));
                    let last = answer.tools.len() - 1;
                    let (id, at) = mint()?;
                    pending.push((
                        answer.at_ms,
                        id.clone(),
                        at,
                        json!({"batch_id": batch, "kind": "tool_result_batch_committed",
                               "last_primary": {"causation_id": null, "id": id,
                                                "recorded_at": answer.at_ms.saturating_mul(1000),
                                                "sequence": at, "tool_call_index": last},
                               "results": results}),
                    ));
                }
            }
            let (id, at) = mint()?;
            pending.push((
                at_ms,
                id,
                at,
                json!({"kind": "terminal", "reason": null, "terminal": "completed"}),
            ));
            for (at_ms, id, at, event) in pending {
                record(
                    &mut rows,
                    "runtime.session",
                    1,
                    at_ms,
                    None,
                    json!({"event": event, "kind": "run", "run_id": run,
                           "source_run_record_id": id,
                           "source_run_record_sequence": at}),
                )?;
            }
        }
        Ok(rows)
    }
}

impl Writer for MuseWriter {
    fn backend(&self) -> &'static str {
        "muse"
    }

    fn write(&self, said: &[Said], place: &Place) -> Result<Written, Failed> {
        let session = uuid4()?;
        let rows = Self::rows(said, place, &session)?;
        // Muse Code files a session under the day it began, on the machine's clock.
        let local = stamp(place.now_ms).to_zoned(jiff::tz::TimeZone::system());
        let dir = place
            .tool_home
            .join("sessions")
            .join(local.strftime("%Y").to_string())
            .join(local.strftime("%m").to_string())
            .join(local.strftime("%d").to_string())
            .join(&session);
        let file = dir.join("session.jsonl");
        write_new(&file, &lines(&rows))?;
        Ok(Written {
            session,
            carried: spoken(said).count(),
            files: vec![file],
            dirs: vec![dir],
            rows: Vec::new(),
        })
    }
}
