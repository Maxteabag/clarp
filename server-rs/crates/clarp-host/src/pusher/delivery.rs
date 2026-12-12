//! Push notification payload construction, live-ring dispatch, and target delivery.

use super::*;

/// The generic payload builder retains the old wire fixtures. Give it
/// the current product name only when there is no agent name to display.
fn notification_name(persona: &str) -> &str {
    match persona.trim() {
        "" => "Pod",
        name => name,
    }
}

/// Pushes a ring that begins to ring as an incoming call to the phones that are to have it,
/// one after the other, and says what became of it as the one who rang is told
/// (`apns.send_agent_ring_voip`). Without a key of the Host's own nothing is pushed.
pub(super) fn called(works: &Works, rung: &Rung) -> Value {
    let key = works.direct.key();
    let Some(key) = key.filter(|_| rung.calls_asked) else {
        return push::calls_counted(false, &[]);
    };
    let ring = &rung.ring;
    let said = push::Rung {
        ring_id: &ring.ring_id,
        session: &ring.session,
        persona: notification_name(&ring.persona),
        reason: &ring.reason,
        expires_at: ring.expires_at,
        show_reason: rung.show_reason,
        server_instance_id: &works.server_id,
        ..push::Rung::default()
    };
    let payload = push::call(&said, &ring.conversation_mode);
    let collapse_id = push::ring_notification_id(&ring.ring_id);
    let push = clarp_kernel::direct_push::Push {
        payload: &payload,
        push_type: "voip",
        priority: "10",
        collapse_id: &collapse_id,
        expiration: Some(push::call_expires(ring.expires_at)),
    };
    let mut answers = Vec::new();
    for (token, environment) in &rung.calls {
        let pushed = works.direct.push(&key, (token, environment), &push);
        let answer = match works.runtime.block_on(pushed) {
            Ok((status, reason, _)) => {
                if status != 200 {
                    let reason = reason.as_str().unwrap_or("");
                    eprintln!(
                        "clarp-host: push ring {}: a phone was not rung ({status} {reason})",
                        ring.ring_id
                    );
                }
                Some(status)
            }
            Err(crate::direct::Unsent(why)) => {
                eprintln!(
                    "clarp-host: push ring {}: a phone was not rung: {why}",
                    ring.ring_id
                );
                None
            }
        };
        answers.push(answer);
    }
    push::calls_counted(true, &answers)
}

/// The payload of a job, and the name it goes by in what the Host says of it. `face` is
/// the face it shows of its agent, for the phone it goes to: an address, and whether it is
/// a picture of the agent's own.
pub(super) fn payload<'a>(job: &'a Job, server_id: &str, face: (&str, bool)) -> (Value, &'a str) {
    let (avatar_url, avatar_custom) = face;
    let (mut value, id): (Value, &str) = match job {
        Job::Turn(told, _) => {
            let mut payload = push::turn_done(&Told {
                persona: notification_name(&told.persona),
                title: &told.title,
                session: &told.session,
                body: &told.preview,
                avatar_url,
                avatar_custom,
                notification_id: &told.notification_id,
                server_instance_id: server_id,
                needs_response: told.needs_response,
                event: told.event.id(),
                message_id: &told.message_id,
                agent_id: &told.agent_id,
                category: &told.category,
                title_loc: told.title_loc.as_ref(),
                body_loc: told.body_loc.as_ref(),
            });
            for (key, value) in &told.extra {
                payload[key.as_str()] = value.clone();
            }
            (payload, &told.notification_id)
        }
        Job::Request(asked) => (
            push::decision(&Asked {
                persona: notification_name(&asked.persona),
                session: &asked.session,
                title: &asked.title,
                question: &asked.question,
                decision_id: &asked.decision_id,
                artifact_id: &asked.artifact_id,
                time_sensitive: asked.time_sensitive,
                text_input: asked.text_input,
                revision: asked.revision,
                expires_at: asked.expires_at,
                avatar_url,
                avatar_custom,
                server_instance_id: server_id,
                agent_id: &asked.agent_id,
                response_type: &asked.response_type,
                options: &asked.options,
                title_loc: asked.title_loc.as_ref(),
                body_loc: asked.body_loc.as_ref(),
            }),
            &asked.decision_id,
        ),
        Job::BadgeWake => (push::badge_wake(server_id), "badge-sync"),
        Job::Read(read) => (
            push::read(&read.session, server_id, &read.decision_id),
            &read.session,
        ),
        Job::Ring(rung, _) => (
            push::ring(&push::Rung {
                ring_id: &rung.ring.ring_id,
                state: &rung.ring.state,
                session: &rung.ring.session,
                persona: notification_name(&rung.ring.persona),
                reason: &rung.ring.reason,
                opening_line: &rung.ring.opening_line,
                opening_audio_url: &rung.ring.opening_audio_url,
                expires_at: rung.ring.expires_at,
                kind: rung.kind,
                show_reason: rung.show_reason,
                avatar_url,
                avatar_custom,
                server_instance_id: server_id,
            }),
            &rung.ring.ring_id,
        ),
    };
    match job {
        Job::Turn(done, _) => stamp_order_event(done.order, &mut value),
        Job::Request(asked) => stamp_order_event(asked.order, &mut value),
        Job::Read(read) if read.decision_id.is_empty() => {
            stamp_order_boundary(read.order, &mut value);
        }
        _ => {}
    }
    (value, id)
}

/// Freeze ownership at submission; revalidate it when a queued ring is sent.
pub fn live_rows(
    directory: &crate::fleet::Directory,
    without: &[String],
    ring: &clarp_kernel::rings::Ring,
) -> Vec<(String, String)> {
    if ring.conversation_mode != "agent_live_v1" || ring.of_the_user().is_some() {
        return Vec::new();
    }
    directory
        .push
        .active()
        .filter(|row| {
            clarp_push::is_live_ring_eligible_row(
                &row.provider,
                &row.platform,
                &row.principal,
                directory.can_receive(&row.principal),
                without,
                &row.supported_conversation_modes,
            )
        })
        .map(|r| (r.token.clone(), r.principal.clone()))
        .collect()
}

/// Sends one job to every row of the register that is to have it. Answers what became of it.
pub(super) fn live_rings(rx: mpsc::Receiver<Rung>, works: &Works) {
    let mut queued = std::collections::VecDeque::<Rung>::new();
    let mut rings = clarp_kernel::fcm::LiveRings::default();
    while let Some(rung) = queued.pop_front().or_else(|| rx.recv().ok()) {
        queued.extend(rx.try_iter());
        if !works.android.configured() {
            continue;
        }
        // A ring that begins to ring reaches only phones the owner lets this agent ring; what
        // became of one goes to the phones it was pushed to ([`LiveRings::targets`]).
        if rung.kind == "ring" && !calls_on(works, &rung.ring.agent_id) {
            continue;
        }
        let current = live_rows(&works.fleet.directory(), &rung.without, &rung.ring);
        let rows = rung
            .live_rows
            .iter()
            .filter(|row| current.contains(row))
            .map(|(token, _)| token.clone())
            .collect();
        let later = queued
            .iter()
            .any(|next| next.ring.ring_id == rung.ring.ring_id);
        let targets = rings.targets(
            &rung.ring.ring_id,
            rung.kind,
            rung.ring.expires_at,
            works.clock.now_ms(),
            later,
            rows,
        );
        if !targets.is_empty() {
            deliver(
                works,
                &Job::Ring(Box::new(rung), None),
                Targets::Live(&targets),
            );
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Targets<'a> {
    Apple,
    Android(&'a [(String, String)]),
    Live(&'a [String]),
}

pub(super) fn deliver(works: &Works, job: &Job, targets: Targets<'_>) -> Counted {
    let (mode, key) = works.direct.alert_settings();
    let relay = works.relay.as_deref();
    let mut routes = Routes::new(
        &mode,
        relay.is_some(),
        relay.is_some_and(Relay::has_credential),
        key.is_some(),
    );
    let android = !matches!(targets, Targets::Apple) && works.android.configured();
    if !routes.enabled() && !android {
        return Counted::default();
    }
    let directory = works.fleet.directory();
    let now = works.clock.now_ms();
    let (_, name) = payload(job, &works.server_id, ("", false));
    // The agent it is about: what the address of its own picture carries, when it has one,
    // and the picture this Host ships for it. A push for nobody by name shows no face.
    let (session, persona) = match job {
        Job::Turn(told, _) => (told.session.as_str(), told.persona.as_str()),
        Job::Request(asked) => (asked.session.as_str(), asked.persona.as_str()),
        Job::Ring(rung, _) => (rung.ring.session.as_str(), rung.ring.persona.as_str()),
        Job::Read(read) => (read.session.as_str(), ""),
        Job::BadgeWake => ("", ""),
    };
    let about = directory.by_session(session).map(|member| &member.record);
    let own = about.and_then(|record| record.avatar.as_deref());
    let own = own.map(clarp_kernel::personas::version);
    let agent_id = about.map_or("", |record| record.agent_id.as_str());
    let shipped = match about {
        Some(record) if !persona.trim().is_empty() => {
            works.faces.of(&record.persona, &record.backend)
        }
        _ => String::new(),
    };
    let face_for = |row: &PushRow| -> Option<(String, bool)> {
        if persona.trim().is_empty() {
            return None;
        }
        let signed_by = (works.secret.as_str(), now / 1_000);
        clarp_kernel::portraits::face_for_push(&row.base_url, (agent_id, own), &shipped, signed_by)
    };
    // A user who sits at a desk with the app open sees it there. A ring goes to the phones
    // all the same: an agent calling is the interruption its user chose to allow.
    let desk_can_suppress = match job {
        Job::Turn(..) => true,
        Job::Request(asked) => !asked.escalated,
        _ => false,
    };
    let at_a_desk = desk_can_suppress
        && works
            .desks
            .lock()
            .is_ok_and(|desks| desks.active(now, &|owner| directory.can_receive(owner)));
    let mut counted = Counted {
        enabled: true,
        ..Counted::default()
    };
    // The owner's choice for this event of this agent (`notify_events`). A muted agent pages
    // nobody. Rings are switched in the pusher's loop ([`RingAlerts`]), so that what became of
    // a ring follows it.
    let switched = match job {
        Job::Turn(told, _) => Some((told.event, about.is_some_and(|record| record.muted))),
        Job::Request(_) => Some((Event::NeedsYou, about.is_some_and(|record| record.muted))),
        Job::Ring(..) | Job::BadgeWake | Job::Read(_) => None,
    };
    if let Some((event, muted)) = switched {
        let agent = match job {
            // A janitor's notice names it: it is no member a session finds.
            Job::Turn(told, _) if !told.agent_id.is_empty() => told.agent_id.as_str(),
            _ => agent_id,
        };
        let settings = Settings::stored(directory.setting(clarp_kernel::notify_events::KEY));
        if !settings.alerts(event, agent, muted, true) {
            eprintln!(
                "clarp-host: push {name}: not sent, {} is switched off",
                event.id()
            );
            return counted;
        }
    }
    if at_a_desk {
        eprintln!("clarp-host: push {name}: not sent, a desktop is active");
        return counted;
    }
    // A revoked device's rows are stopped when it is revoked; this is for any that outlived
    // that. Phones that are reached through another push service are not reached yet.
    let left_out = |row: &PushRow| match job {
        Job::Ring(rung, _) => !row.principal.is_empty() && rung.without.contains(&row.principal),
        _ => false,
    };
    let rows: Vec<&PushRow> = directory
        .push
        .active()
        .filter(|row| directory.can_receive(&row.principal))
        .filter(|row| match targets {
            Targets::Apple => {
                routes.enabled()
                    && row.provider != "fcm"
                    && (!matches!(job, Job::BadgeWake | Job::Read(_)) || row.platform == "ios")
            }
            Targets::Android(named) => {
                android
                    && row.provider == "fcm"
                    && named
                        .iter()
                        .any(|(t, o)| t == &row.token && o == &row.principal)
            }
            Targets::Live(named) => android && row.provider == "fcm" && named.contains(&row.token),
        })
        .filter(|row| !left_out(row))
        .collect();
    if rows.is_empty() {
        return counted;
    }
    let (mut sent, mut failed, mut disabled) = (0, 0, 0);
    for row in rows {
        let current = works.fleet.directory();
        if !current.can_receive(&row.principal)
            || !current
                .push
                .active()
                .any(|r| r.token == row.token && r.principal == row.principal)
        {
            continue;
        }
        if desk_can_suppress
            && works
                .desks
                .lock()
                .is_ok_and(|d| d.active(works.clock.now_ms(), &|owner| current.can_receive(owner)))
        {
            break;
        }
        // The face is fetched from where this phone reaches the Host.
        let face = face_for(row);
        let face = face
            .as_ref()
            .map_or(("", false), |(address, own)| (address.as_str(), *own));
        let (mut payload, _) = payload(job, &works.server_id, face);
        if matches!(targets, Targets::Live(_)) {
            payload["conversation_mode"] = serde_json::json!("agent_live_v1");
        }
        let background = matches!(job, Job::BadgeWake | Job::Read(_));
        let collapse_id = match job {
            Job::BadgeWake => clarp_push::BADGE_SYNC_COLLAPSE_ID.into(),
            Job::Read(read) => push::read_collapse_id(&read.session, &read.decision_id),
            _ => push::collapse_id(&payload),
        };
        let meta = clarp_push::frame_meta(background, collapse_id);
        let push = Push {
            payload: &payload,
            collapse_id: &meta.collapse_id,
            push_type: meta.push_type.as_str(),
            priority: meta.priority.as_str(),
        };
        let delivery = if row.provider == "fcm" {
            let mut context = serde_json::json!({"agent_id":agent_id});
            if let Job::Turn(told, _) = job {
                context["badge"] = serde_json::json!(told.badge);
                context["unread"] = serde_json::json!(told.unread);
            }
            clarp_kernel::alert_routes::Delivery {
                outcome: works.android.push(
                    &row.token,
                    &payload,
                    &context,
                    meta.priority.as_str(),
                    &meta.collapse_id,
                    false,
                ),
                grant_revoked: false,
            }
        } else {
            routes.send(!row.push_grant.is_empty(), |path| match path {
                Path::Grant => relay.map_or(Outcome::NoPath, |relay| {
                    relay.to_grant(&row.push_grant, &push)
                }),
                Path::Account => relay.map_or(Outcome::NoPath, |relay| {
                    relay.to_token(&row.token, &row.environment, &push)
                }),
                Path::Direct => key.as_ref().map_or(Outcome::NoPath, |key| {
                    let request = clarp_kernel::direct_push::Push {
                        push_type: push.push_type,
                        payload: push.payload,
                        priority: push.priority,
                        collapse_id: push.collapse_id,
                        expiration: None,
                    };
                    match works.runtime.block_on(works.direct.push(
                        key,
                        (&row.token, &row.environment),
                        &request,
                    )) {
                        Ok((200, _, _)) => Outcome::Sent,
                        Ok((status, reason, _)) => {
                            let reason = reason.as_str().unwrap_or("");
                            if status == 410
                                || clarp_kernel::direct_push::GONE_FOR_GOOD.contains(&reason)
                            {
                                Outcome::Dead(reason.to_string())
                            } else {
                                Outcome::Refused {
                                    status,
                                    reason: reason.to_string(),
                                }
                            }
                        }
                        Err(crate::direct::Unsent(why)) => Outcome::Down(why),
                    }
                }),
            })
        };
        if delivery.grant_revoked {
            works.fleet.pushed(row.token.clone(), Pushed::GrantRevoked);
        }
        let shown = clarp_push::token_preview(&row.token);
        match delivery.outcome {
            Outcome::Sent => {
                sent += 1;
                works.fleet.pushed(row.token.clone(), Pushed::Sent);
            }
            Outcome::Dead(why) => {
                disabled += 1;
                eprintln!("clarp-host: push {name}: token {shown}… is gone ({why})");
                works.fleet.pushed(row.token.clone(), Pushed::Dead);
            }
            Outcome::GrantRevoked => {
                disabled += 1;
                eprintln!(
                    "clarp-host: push {name}: the phone of token {shown}… took its grant back"
                );
                works.fleet.pushed(row.token.clone(), Pushed::Dead);
            }
            Outcome::Refused { status, reason } => {
                failed += 1;
                eprintln!(
                    "clarp-host: push {name}: refused for token {shown}… ({status} {reason})"
                );
            }
            Outcome::Down(why) => {
                failed += 1;
                eprintln!("clarp-host: push {name}: not sent to token {shown}…: {why}");
            }
            Outcome::NoPath => {
                failed += 1;
                eprintln!(
                    "clarp-host: push {name}: no way to token {shown}…: it gave no grant and \
                     this Host has no credential at the relay"
                );
            }
        }
    }
    eprintln!("clarp-host: push {name}: sent {sent}, failed {failed}, disabled {disabled}");
    (counted.sent, counted.failed, counted.disabled) = (sent, failed, disabled);
    counted
}

