//! `/background-jobs`: what runs and what ended within a day, one job, and cancelling one.

use super::*;

/// The routes of this group, merged into the Host's router by `edge::router`.
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/background-jobs", get(background_jobs))
        .route(
            "/background-jobs/{job_id}",
            get(background_job).delete(cancel_background_job),
        )
}

/// Every job the Host knows that is worth showing, with the agent it belongs to.
async fn shown_jobs(
    app: &App,
    now: i64,
) -> Result<Vec<(Option<Arc<Member>>, Job, bool)>, ApiError> {
    let directory = app.fleet.directory();
    let mut jobs: Vec<(Option<Arc<Member>>, Job, bool)> = Vec::new();
    for member in &directory.members {
        let view = member.agent.view();
        if view.jobs.is_empty() {
            continue;
        }
        for job in &view.jobs {
            jobs.push((
                Some(member.clone()),
                job.clone(),
                view.mirrored_provider(&job.id),
            ));
        }
    }
    jobs.extend(
        app.fleet
            .computer_jobs()
            .await?
            .into_iter()
            .filter(|job| {
                job.status.is_active() || job.updated_at_ms >= now - crate::agent::JOB_SHOWN_FOR_MS
            })
            .map(|job| (None, job, false)),
    );
    // What runs first, then what ended; within each, the last changed first.
    jobs.sort_by_key(|(_, job, _)| {
        (
            job.status.is_terminal(),
            std::cmp::Reverse(job.updated_at_ms),
        )
    });
    Ok(jobs)
}

#[derive(Debug, Default, Deserialize)]
struct BackgroundJobsQuery {
    after_revision: Option<u64>,
}

/// `GET /background-jobs`: what runs, and what ended within a day.
async fn background_jobs(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<BackgroundJobsQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let now = app.clock.now_ms();
    let owner_reader = is_owner_reader(&principal, &headers);
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let revision = app.revisions.latest();
    let directory = app.fleet.directory();
    if owner_reader && query.after_revision.is_none() {
        let hit = {
            let entries = app
                .snapshot_cache
                .background_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .iter()
                .find(|entry| {
                    entry.limited == limited
                        && entry.snapshot_revision == revision
                        && weak_arc_eq(&entry.directory, &directory)
                        && now >= entry.cached_at_ms
                        && now - entry.cached_at_ms < entry.ttl_ms
                })
                .map(|entry| (Arc::clone(&entry.etag), entry.exact_digest, entry.body.clone()))
        };
        if let Some((etag, exact_digest, body)) = hit {
            if if_none_match_hits(&headers, &etag) {
                return Ok(crate::tagged::not_modified(&etag));
            }
            return Ok(cached_snapshot_response(&etag, exact_digest, body));
        }
    }
    let jobs = shown_jobs(&app, now).await?;
    let (active, ended): (Vec<_>, Vec<_>) =
        jobs.iter().partition(|(_, job, _)| job.status.is_active());
    let has_active = !active.is_empty();
    let ttl_ms = if has_active {
        BG_JOBS_TTL_ACTIVE_MS
    } else {
        let mut ttl = BG_JOBS_TTL_QUIET_MS;
        for (_, job, _) in &ended {
            let expires_at = job
                .updated_at_ms
                .saturating_add(crate::agent::JOB_SHOWN_FOR_MS);
            ttl = ttl.min(expires_at.saturating_sub(now).max(0));
            if ttl == 0 {
                break;
            }
        }
        ttl
    };
    let listed: Vec<Value> = active
        .iter()
        .chain(ended.iter().take(100))
        .filter(|(_, _, hidden)| !hidden)
        .map(|(member, job, _)| project_job(member.as_deref(), &app.server_id, job, now))
        .collect();
    let after_revision = app.revisions.latest();
    let delta_key = format!("jobs:{limited}");
    let digest_refs = job_digests(&listed);
    if let Some(after_rev) = query.after_revision {
        let outcome = app
            .snapshot_cache
            .jobs_delta
            .diff(&delta_key, &digest_refs, after_rev);
        let body = job_delta_body(outcome, &listed, after_revision, now);
        return Ok(Json(body).into_response());
    }
    let delta_rev = app
        .snapshot_cache
        .jobs_delta
        .observe(&delta_key, &digest_refs);
    let body = json!({
        "jobs": listed,
        "revision": delta_rev,
        "snapshot_revision": after_revision,
        "observed_at": now,
    });
    if owner_reader && let Ok(serialized) = serde_json::to_vec(&body) {
        let caller = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited,
        };
        let etag: Arc<str> = Arc::from(tag_ignoring_json_fields(
            &caller,
            &serialized,
            &[
                b"\"observed_at\":",
                b"\"elapsed_ms\":",
                b"\"heartbeat_age_ms\":",
            ],
        ));
        let exact_digest = crate::tagged::body_exact_digest(&serialized);
        let bytes = axum::body::Bytes::from(serialized);
        if ttl_ms > 0 && after_revision == revision {
            let mut entries = app
                .snapshot_cache
                .background_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.retain(|entry| entry.limited != limited);
            if entries.len() >= BG_JOBS_CACHE_MAX {
                entries.remove(0);
            }
            entries.push(CachedBackgroundJobs {
                limited,
                snapshot_revision: revision,
                directory: Arc::downgrade(&directory),
                etag: Arc::clone(&etag),
                exact_digest,
                body: bytes.clone(),
                cached_at_ms: now,
                ttl_ms,
            });
        }
        if if_none_match_hits(&headers, &etag) {
            return Ok(crate::tagged::not_modified(&etag));
        }
        return Ok(cached_snapshot_response(&etag, exact_digest, bytes));
    }
    Ok(Json(body).into_response())
}

fn job_delta_body(
    outcome: crate::delta::DeltaOutcome,
    listed: &[Value],
    after_revision: u64,
    now: i64,
) -> Value {
    match outcome {
        crate::delta::DeltaOutcome::Delta {
            revision: delta_rev,
            changed,
            removed,
        } => {
            let changed_jobs: Vec<&Value> = changed.into_iter().map(|i| &listed[i]).collect();
            json!({
                "jobs": changed_jobs,
                "removed": removed,
                "revision": delta_rev,
                "delta": true,
                "full": false,
                "snapshot_revision": after_revision,
                "observed_at": now,
            })
        }
        crate::delta::DeltaOutcome::Full {
            revision: delta_rev,
        } => json!({
            "jobs": listed,
            "removed": [],
            "revision": delta_rev,
            "delta": false,
            "full": true,
            "snapshot_revision": after_revision,
            "observed_at": now,
        }),
    }
}

fn job_digests(listed: &[Value]) -> Vec<(&str, [u8; 32])> {
    listed
        .iter()
        .map(|row| {
            let id = row["job_id"].as_str().unwrap_or_default();
            (id, crate::delta::digest_job_value(row))
        })
        .collect()
}

fn project_job(member: Option<&Member>, computer_id: &str, job: &Job, now: i64) -> Value {
    match member {
        Some(member) => wire::job(&member.record, job, now),
        None => wire::computer_job(computer_id, job, now),
    }
}

/// The agent a job belongs to, with the job as it stands.
async fn job_and_owner(app: &App, job_id: &str) -> Result<Option<(Arc<Member>, Job)>, ApiError> {
    let Some(agent_id) = app.fleet.job_owner(job_id.to_string()).await? else {
        return Ok(None);
    };
    let directory = app.fleet.directory();
    let Some(member) = directory
        .named(&agent_id)
        .filter(|member| member.record.agent_id == agent_id)
    else {
        return Ok(None);
    };
    let job = member.agent.job_record(job_id.to_owned()).await?;
    Ok(job.map(|job| (member.clone(), job)))
}

/// `GET /background-jobs/<id>`: one job with its timeline, its progress and the end of its log.
async fn background_job(
    State(app): State<App>,
    Path(job_id): Path<String>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    let (member, job, timeline) = if let Some((member, job)) = job_and_owner(&app, &job_id).await? {
        let timeline = member.agent.job_timeline(job.id.clone(), 200).await?;
        (Some(member), job, timeline)
    } else if let Some(row) = app.fleet.computer_job(job_id).await? {
        (None, row.job, row.timeline)
    } else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "job not found"));
    };
    let now = app.clock.now_ms();
    let owner = member.as_ref().map(|m| &m.record);
    // A log may hold anything its worker printed: a device with limited scope is shown the
    // timeline and the progress, not the file.
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let log = if limited {
        joblog::forbidden()
    } else if job.provider_owned() {
        joblog::provider_output(&job.metadata)
    } else {
        let roots = joblog::roots(&job.worker_cwd, owner.map_or("", |r| &r.cwd));
        joblog::tail(&job.log_path, &roots, joblog::TAIL_BYTES)
    };
    Ok(Json(json!({
        "job": project_job(member.as_deref(), &app.server_id, &job, now),
        "handle": job.handle(),
        "is_process": true,
        "owner_session": owner.map_or("", |r| r.session.as_str()),
        "owner_agent_id": owner.map_or("", |r| r.agent_id.as_str()),
        "started_trace_id": job.started_trace_id,
        "helper_session": "",
        "progress": { "text": job.progress_text, "at": job.progress_at_ms },
        "timeline": wire::job_timeline(&timeline),
        "log": log,
    })))
}

#[derive(Debug, Deserialize)]
struct CancelQuery {
    expected_generation: Option<String>,
}

/// The largest generation a JSON client can hold exactly.
const MAX_GENERATION: u64 = (1 << 53) - 1;

/// The run a cancel names: in the address, or else in the body. `Err` for one that is no
/// run's number. Absent means "whatever run there is".
fn expected_generation(query: &CancelQuery, body: &[u8]) -> Result<Option<u64>, ()> {
    let in_range = |value: u64| (1..=MAX_GENERATION).contains(&value);
    if let Some(raw) = &query.expected_generation {
        let raw = raw.trim();
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        return raw
            .parse()
            .ok()
            .filter(|v| in_range(*v))
            .map(Some)
            .ok_or(());
    }
    if body.is_empty() {
        return Ok(None);
    }
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return Err(());
    };
    match fields.get("expected_generation") {
        None => Ok(None),
        Some(value) => value.as_u64().filter(|v| in_range(*v)).map(Some).ok_or(()),
    }
}

/// `DELETE /background-jobs/<id>`: the user ends a job. With `expected_generation`, only if it
/// is still that run.
async fn cancel_background_job(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(query): Query<CancelQuery>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let Ok(expected) = expected_generation(&query, &body) else {
        let refused = json!({ "ok": false, "error": "invalid expected_generation" });
        return Ok((StatusCode::BAD_REQUEST, Json(refused)).into_response());
    };
    let owned = job_and_owner(&app, &job_id).await?;
    let is_agent = principal == Principal::Tools;
    let caller_label = if is_agent {
        let caller = crate::turn_identity::presented(&app, turn_of(&headers)).await?;
        let reader = match &caller {
            Some(caller) => crate::bound_privacy::Reader::agent(&caller.record),
            None => crate::bound_privacy::Reader::Unknown,
        };
        if let Some((member, _)) = &owned
            && !crate::bound_privacy::may_read(&reader, &member.record)
        {
            return Err(crate::bound_privacy::words_refused(&member.record.persona));
        }
        let who = caller
            .as_ref()
            .map_or("unattributed", |c| c.record.session.as_str());
        eprintln!("clarp-host: agent ({who}) cancelling background job {job_id}");
        caller
            .as_ref()
            .map_or_else(|| "an agent".to_string(), |c| c.record.session.clone())
    } else {
        "the user".to_string()
    };
    if let Some((member, current)) = &owned
        && current.provider_owned()
    {
        let job = wire::job(&member.record, current, app.clock.now_ms());
        let (status, mut receipt) = clarp_kernel::provider_tasks::cancel_refusal(&job);
        if let Some(wanted) = expected.filter(|generation| *generation != current.generation) {
            receipt["error"] = json!("generation_mismatch");
            receipt["expected_generation"] = json!(wanted);
            receipt["current_generation"] = json!(current.generation);
        }
        return Ok((
            StatusCode::from_u16(status).unwrap_or(StatusCode::CONFLICT),
            Json(receipt),
        )
            .into_response());
    }
    let member = owned.map(|(m, _)| m);
    let command = JobCommand::Cancel {
        id: job_id.clone(),
        expected_generation: expected,
        reason: if is_agent {
            "agent_cancelled"
        } else {
            "user_cancelled"
        }
        .to_string(),
    };
    let change = match &member {
        Some(member) => member
            .agent
            .job(command)
            .await?
            .map_err(|refusal| ApiError::new(StatusCode::BAD_REQUEST, refusal.to_string()))?,
        None => {
            if app.fleet.computer_job(job_id).await?.is_none() {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "job not found"));
            }
            app.ears.installs.cancel(&app, command).await?
        }
    };
    let Some(job) = change.job else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "job not found"));
    };
    let changed = change.record.is_some();
    let now = app.clock.now_ms();
    let mut receipt = json!({
        "changed": changed,
        "job": project_job(member.as_deref(), &app.server_id, &job, now),
        "job_handle": job.handle(),
    });
    let conflict = |receipt: &mut Value, error: String| {
        receipt["ok"] = json!(false);
        receipt["error"] = json!(error);
        (StatusCode::CONFLICT, Json(receipt.clone())).into_response()
    };
    if change.generation_mismatch {
        receipt["expected_generation"] = json!(expected);
        receipt["current_generation"] = json!(job.generation);
        return Ok(conflict(&mut receipt, "generation_mismatch".to_string()));
    }
    if job.status != clarp_kernel::jobs::JobStatus::Cancelled {
        let error = format!("job already {}", job.status.as_str());
        return Ok(conflict(&mut receipt, error));
    }
    if changed {
        app.snapshot_cache
            .background_jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
    if changed && let Some(member) = member {
        // The job is closed for its worker from this moment. The owner is told, so that it
        // can clean up what the worker left; nothing depends on that message arriving.
        let worker_pid = match job.worker.pid {
            0 => "unknown".to_string(),
            pid => pid.to_string(),
        };
        let token = match job.worker.start_token.as_str() {
            "" => "unknown",
            token => token,
        };
        let handle = job.handle();
        let text = format!(
            "{caller_label} cancelled background job {}: {} (handle {handle}; pid={worker_pid} \
             start_token={token}). Before stopping anything, run `pod-agent-bg {} job-cancelled \
             {handle}`. Proceed only if it returns 0 and the target process still matches that \
             exact worker identity; otherwise this cleanup was superseded by a newer generation.",
            job.id, job.title, member.record.session
        );
        let message = Message {
            id: format!("u-{}", ids::uuid()),
            text,
            origin: Origin::Trigger {
                name: "automation".to_string(),
            },
            trace_id: Some(ids::hex(8)),
            sender: None,
            client: None,
            ..Message::default()
        };
        let _ = member.agent.send(message, Admission::Queue).await;
    }
    receipt["ok"] = json!(true);
    Ok(Json(receipt).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::{DeltaOutcome, KeyedDeltaLog};

    fn row(id: &str, title: &str, now: i64) -> Value {
        let job: Job = serde_json::from_value(json!({
            "id": id, "kind": "worker", "title": title, "status": "running",
            "generation": 1, "revision": 2, "started_at_ms": 1, "updated_at_ms": 2,
            "heartbeat_at_ms": 2, "heartbeat_timeout_ms": 60_000,
        }))
        .unwrap();
        project_job(None, "machine", &job, now)
    }

    #[test]
    fn background_job_response_bytes() {
        for count in [1, 2, 10, 100] {
            for update in [false, true] {
                let log = KeyedDeltaLog::default();
                let mut jobs = (0..count)
                    .map(|i| row(&format!("job-{i}"), "Work", 20))
                    .collect::<Vec<_>>();
                let original = job_digests(&jobs);
                let revision = log.observe("test", &original);
                if update {
                    jobs[0]["title"] = json!("Done");
                }
                let current = job_digests(&jobs);
                let diff = log.diff("test", &current, revision);
                let body = job_delta_body(diff, &jobs, 99, 21);
                let bytes = serde_json::to_vec(&body).unwrap();
                let rows = body["jobs"].as_array().unwrap().len();
                assert_eq!(rows, usize::from(update));
                assert_eq!(body["removed"], json!([]));
                assert_eq!(body["full"], false);
                assert_eq!(body["snapshot_revision"], 99);
                println!("JOB_BYTES {count} {update} {rows} {}", bytes.len());
            }
        }
    }

    #[test]
    fn background_job_deltas_follow_the_wire_ids() {
        let log = KeyedDeltaLog::default();
        let diff = |rows: &[Value], revision| {
            let digests = job_digests(rows);
            log.diff("jobs:false", &digests, revision)
        };
        let initial = [row("alpha", "First", 10), row("beta", "Second", 10)];
        assert_eq!(initial[0]["job_id"], "alpha");
        assert_eq!(diff(&initial, 0), DeltaOutcome::Full { revision: 1 });
        let tick = [row("alpha", "First", 11), row("beta", "Second", 11)];
        assert_eq!(
            diff(&tick, 1),
            DeltaOutcome::Delta { revision: 1, changed: vec![], removed: vec![] }
        );
        let changed = [row("alpha", "Renamed", 12), row("beta", "Second", 12)];
        assert_eq!(
            diff(&changed, 1),
            DeltaOutcome::Delta { revision: 2, changed: vec![0], removed: vec![] }
        );
        assert_eq!(
            diff(&changed[1..], 2),
            DeltaOutcome::Delta { revision: 3, changed: vec![], removed: vec!["alpha".into()] }
        );
    }
}
