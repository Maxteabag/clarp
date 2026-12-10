use super::*;

/// One action on a call: whether it changed anything, what an agent can say of it, and
/// what is noted for whom.
pub(super) fn apply(
    call: &mut Call,
    action: &str,
    target: &Contact,
    now: i64,
) -> Result<(bool, String, Texts), Refused> {
    let (session, persona) = (target.session.as_str(), target.persona.as_str());
    let mut changed = false;
    let mut notices = Texts::new();
    // What is noted when something happens to one agent: `own` for it, `others` for
    // everybody else who is still in the call.
    let told = |call: &Call, own: String, others: String| -> Texts {
        let mut notices: Texts = call
            .others(session)
            .iter()
            .map(|part| (part.session.clone(), others.clone()))
            .collect();
        notices.insert(session.to_string(), own);
        notices
    };
    let mut place = call.place(session);
    if matches!(action, "add" | "switch" | "transfer") {
        match place {
            None => {
                let in_it = call.participants.iter().filter(|part| part.state != LEFT);
                if in_it.count() >= MOST {
                    return Err(refused(409, &format!("a call holds at most {MOST} agents")));
                }
                call.participants.push(Participant {
                    session: session.to_string(),
                    agent_id: target.agent_id.clone(),
                    persona: persona.to_string(),
                    state: INVITED.to_string(),
                    joined_at: now,
                    changed_at: now,
                });
                place = Some(call.participants.len() - 1);
                changed = true;
                let with = names(&call.others(session));
                let with = if with.is_empty() { "the user" } else { &with };
                notices = told(
                    call,
                    format!("you joined the call with {with}."),
                    format!("{persona} joined."),
                );
            }
            Some(at) if matches!(call.participants[at].state.as_str(), LEFT | ON_HOLD) => {
                changed |= call.participants[at].set(ACTIVE, now);
                notices = told(
                    call,
                    "you are back in the call.".to_string(),
                    format!("{persona} is back."),
                );
            }
            Some(_) => {}
        }
    }
    let Some(place) = place else {
        // Not in the call, and asked to leave it, wait or come back: refused before here.
        return Err(refused(409, "not in the call"));
    };
    match action {
        "add" => {
            if call.floor.is_empty() && changed {
                call.give_floor(session);
            }
            let summary = if changed {
                format!("{persona} joined the call.")
            } else {
                format!("{persona} is already in the call.")
            };
            Ok((changed, summary, notices))
        }
        "transfer" => {
            let held = Some(call.floor.clone())
                .filter(|floor| !floor.is_empty() && floor != session)
                .and_then(|floor| call.place(&floor));
            let mut put_on_hold = None;
            if let Some(held) = held {
                call.participants[held].set(ON_HOLD, now);
                let held = &call.participants[held];
                notices.insert(
                    held.session.clone(),
                    format!("you are on hold; the user is talking to {persona}."),
                );
                put_on_hold = Some(held.persona.clone());
                changed = true;
            }
            if call.participants[place].state == INVITED {
                changed |= call.participants[place].set(ACTIVE, now);
            }
            changed |= call.give_floor(session);
            notices
                .entry(session.to_string())
                .or_insert_with(|| "the user is talking to you now.".to_string());
            let summary = match put_on_hold {
                Some(held) => format!("Put {held} on hold and called {persona}."),
                None => format!("You're talking to {persona}."),
            };
            Ok((changed, summary, notices))
        }
        "switch" => {
            if call.participants[place].state == INVITED {
                changed |= call.participants[place].set(ACTIVE, now);
            }
            changed |= call.give_floor(session);
            notices
                .entry(session.to_string())
                .or_insert_with(|| "the user is talking to you now.".to_string());
            let notices = if changed { notices } else { Texts::new() };
            Ok((
                changed,
                format!("You're talking to {persona} now."),
                notices,
            ))
        }
        "resume" => {
            let changed = call.participants[place].set(ACTIVE, now);
            if changed && call.floor.is_empty() {
                call.give_floor(session);
            }
            let notices = told(
                call,
                "you are back in the call.".to_string(),
                format!("{persona} is back."),
            );
            let summary = if changed {
                format!("{persona} is back in the call.")
            } else {
                format!("{persona} is not on hold.")
            };
            Ok((
                changed,
                summary,
                if changed { notices } else { Texts::new() },
            ))
        }
        "hold" => {
            let changed = call.participants[place].set(ON_HOLD, now);
            call.pass_floor();
            let notices = told(
                call,
                "you are on hold.".to_string(),
                format!("{persona} is on hold."),
            );
            let summary = if changed {
                format!("{persona} is on hold.")
            } else {
                format!("{persona} is already on hold.")
            };
            Ok((
                changed,
                summary,
                if changed { notices } else { Texts::new() },
            ))
        }
        _ => {
            let changed = call.participants[place].set(LEFT, now);
            call.pass_floor();
            let notices = told(
                call,
                "you left the call.".to_string(),
                format!("{persona} left."),
            );
            Ok((changed, format!("{persona} left the call."), notices))
        }
    }
}
