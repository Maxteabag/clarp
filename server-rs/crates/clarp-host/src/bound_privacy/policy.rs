use std::sync::Arc;

use axum::http::StatusCode;
pub use clarp_privacy::policy::{ASKED, Asked, Binding, Change, ReadersChange};
use serde_json::{Value, json};

use super::Reader;
use crate::edge::App;
use crate::fleet::{AgentRecord, Member};

/// What this desk keeps, declared once (`kept.rs`): a question per card it made, read when a
/// card is answered or an agent asks again.
pub(crate) const KEPT: &[crate::kept::Kind] =
    &[
        crate::kept::Kind::book(ASKED, crate::kept::Key::Plain, crate::kept::fits::<Asked>)
            .when_read(),
    ];

/// Projects an agent record into its pure [`Binding`].
pub fn binding_of(record: &AgentRecord) -> Binding {
    Binding {
        codex_home: record.codex_home.clone(),
        codex_provider: record.codex_provider.clone(),
        agy_home: record.agy_home.clone(),
        agy_provider: record.agy_provider.clone(),
        cloud_speech: record.cloud_speech,
    }
}

/// Whether this reader must ask the owner before `bound`'s binding becomes `to`.
pub fn must_ask(reader: &Reader, bound: &AgentRecord, to: &Binding) -> bool {
    clarp_privacy::must_ask(reader, bound.bound(), &binding_of(bound), to)
}

/// Lets these agents read `bound`, or stops them (`add` false), as `reader` asks.
pub async fn change_readers(
    app: &App,
    reader: &Reader,
    bound: &AgentRecord,
    agents: &[AgentRecord],
    add: bool,
) -> Result<ReadersChange, (StatusCode, Value)> {
    if *reader == Reader::Owner {
        let ids: Vec<&str> = agents.iter().map(|a| a.agent_id.as_str()).collect();
        let readers = clarp_privacy::apply_reader_list(&bound.readers, &ids, add);
        set_readers(app, bound, readers.clone()).await?;
        return Ok(ReadersChange::Done(readers));
    }
    if !add {
        let why = "Only the owner stops an agent reading a bound agent.";
        return Err((
            StatusCode::FORBIDDEN,
            json!({"error": "owner_only", "message": why}),
        ));
    }
    let asker = asker_of(app, reader, "An agent asks for a reader from its own turn.")?;
    let mut asked = Vec::new();
    for agent in agents {
        if bound.readers.contains(&agent.agent_id) {
            continue;
        }
        let change = Change::Reader {
            reader_id: agent.agent_id.clone(),
        };
        let card = clarp_privacy::reader_card(
            &asker.record.session,
            &asker.record.persona,
            &bound.persona,
            &agent.persona,
            agent.bound_provider_name(),
        );
        let made = ask_owner(app, &asker, bound, change, card).await?;
        asked.push(json!({
            "reader": agent.session,
            "artifact_id": made["artifact_id"],
            "decision_id": made["decision"]["decision_id"],
        }));
    }
    Ok(ReadersChange::Asked(asked))
}

fn asker_of(app: &App, reader: &Reader, why: &str) -> Result<Arc<Member>, (StatusCode, Value)> {
    let asker_id = reader.agent_id().unwrap_or_default();
    let directory = app.fleet.directory();
    let mut members = directory.members.iter();
    members
        .find(|member| !asker_id.is_empty() && member.record.agent_id == asker_id)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                json!({"error": "owner_only", "message": why}),
            )
        })
}

fn unkept(why: &crate::agent::Unavailable) -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": "card_not_made", "message": why.0}),
    )
}

async fn ask_owner(
    app: &App,
    asker: &Member,
    bound: &AgentRecord,
    change: Change,
    card: Value,
) -> Result<Value, (StatusCode, Value)> {
    let kept = app
        .fleet
        .kept_listed(ASKED)
        .await
        .map_err(|why| unkept(&why))?;
    let same: Vec<String> = kept
        .into_iter()
        .filter_map(|(id, bytes)| {
            let asked: Asked = serde_json::from_slice(&bytes).ok()?;
            let same = asked.asker_id == asker.record.agent_id
                && asked.bound_id == bound.agent_id
                && asked.change == change;
            same.then_some(id)
        })
        .collect();
    let waiting = crate::library::decisions_of(app, &asker.record.session)
        .into_iter()
        .find(|made| {
            let decision = &made["decision"];
            decision["status"] == "pending"
                && decision["decision_id"]
                    .as_str()
                    .is_some_and(|id| same.iter().any(|kept| kept == id))
        });
    if let Some(made) = waiting {
        return Ok(made);
    }
    let fields = card.as_object().cloned().unwrap_or_default();
    let made = crate::library::asked_of(app, asker, &fields)
        .await
        .map_err(|why| {
            let message = why.message().to_string();
            (
                why.status(),
                json!({"error": "card_not_made", "message": message}),
            )
        })?;
    let decision_id = made["decision"]["decision_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let asked = Asked {
        decision_id: decision_id.clone(),
        asker_id: asker.record.agent_id.clone(),
        bound_id: bound.agent_id.clone(),
        change,
    };
    let row = (
        ASKED,
        decision_id,
        serde_json::to_vec(&asked).unwrap_or_default(),
    );
    let gone = same.into_iter().map(|id| (ASKED, id)).collect();
    app.fleet
        .change_together(vec![row], gone)
        .await
        .map_err(|why| unkept(&why))?;
    Ok(made)
}

/// Asks the owner, on a card in the asking agent's chat, to change `bound`'s binding to `to`.
pub async fn ask_binding(
    app: &App,
    reader: &Reader,
    bound: &AgentRecord,
    to: &Binding,
) -> Result<Value, (StatusCode, Value)> {
    let why = "Only the owner changes the binding of an agent bound to a provider of its own; \
        an agent asks him from its own turn.";
    let asker = asker_of(app, reader, why)?;
    let card = clarp_privacy::binding_card(
        &asker.record.session,
        &asker.record.persona,
        &bound.persona,
        bound.bound_provider_name(),
        to,
    );
    let made = ask_owner(app, &asker, bound, to.to_change(), card).await?;
    Ok(json!({
        "binding": {
            "codex_home": to.codex_home,
            "codex_provider": to.codex_provider,
            "agy_home": to.agy_home,
            "agy_provider": to.agy_provider,
            "cloud_speech": to.cloud_speech,
        },
        "artifact_id": made["artifact_id"],
        "decision_id": made["decision"]["decision_id"],
    }))
}

async fn set_readers(
    app: &App,
    bound: &AgentRecord,
    readers: Vec<String>,
) -> Result<(), (StatusCode, Value)> {
    let change = crate::fleet::Amend::Readers(readers);
    match app.fleet.amend(bound.agent_id.clone(), change).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(why)) => Err((
            StatusCode::CONFLICT,
            json!({"error": "not_changed", "message": format!("{why:?}")}),
        )),
        Err(why) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "not_changed", "message": why.0}),
        )),
    }
}

pub async fn answered(
    app: &App,
    decision_id: &str,
    artifact: &Value,
    changed: bool,
    on_behalf: Option<&str>,
) {
    if !changed || artifact["decision"]["status"] == "pending" {
        return;
    }
    let kept = app.fleet.kept_book(ASKED, decision_id.to_string()).await;
    let Some(asked) = kept
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<Asked>(&bytes).ok())
    else {
        return;
    };
    if artifact["decision"]["resolved_choice"] == "accepted" {
        match on_behalf.map(str::trim).filter(|acting| !acting.is_empty()) {
            Some(acting) => eprintln!(
                "clarp-host: a card of the owner's about a bound agent was answered by {acting} \
                 on his behalf; it is not taken"
            ),
            None => apply(app, &asked).await,
        }
    }
    let gone = vec![(ASKED, asked.decision_id)];
    if let Err(why) = app.fleet.change_together(Vec::new(), gone).await {
        app.fleet.unkept(ASKED, &why.0);
    }
}

pub async fn asks(app: &App, decision_id: &str) -> bool {
    let kept = app.fleet.kept_book(ASKED, decision_id.to_string()).await;
    matches!(kept, Ok(Some(_)))
}

pub async fn let_go(app: &App, decision_id: &str, changed: bool) {
    if !changed {
        return;
    }
    let kept = app.fleet.kept_book(ASKED, decision_id.to_string()).await;
    if !matches!(kept, Ok(Some(_))) {
        return;
    }
    let gone = vec![(ASKED, decision_id.to_string())];
    if let Err(why) = app.fleet.change_together(Vec::new(), gone).await {
        app.fleet.unkept(ASKED, &why.0);
    }
}

async fn apply(app: &App, asked: &Asked) {
    let directory = app.fleet.directory();
    let find = |id: &str| {
        let mut members = directory.members.iter();
        members.find(|member| member.record.agent_id == id).cloned()
    };
    let Some(bound) = find(&asked.bound_id) else {
        return;
    };
    match &asked.change {
        Change::Reader { reader_id } => {
            if find(reader_id).is_none() || bound.record.readers.contains(reader_id) {
                return;
            }
            let mut readers = bound.record.readers.clone();
            readers.push(reader_id.clone());
            if let Err((_, why)) = set_readers(app, &bound.record, readers).await {
                eprintln!("clarp-host: a reader the owner let in was not kept: {why}");
            }
        }
        Change::Binding {
            home,
            provider,
            agy_home,
            agy_provider,
            cloud_speech,
        } => {
            if !home.is_empty()
                || !provider.is_empty()
                || !agy_home.is_empty()
                || !agy_provider.is_empty()
            {
                let backend = bound.record.backend.clone();
                let (codex_home, codex_provider, agy_home, agy_provider) = (
                    home.clone(),
                    provider.clone(),
                    agy_home.clone(),
                    agy_provider.clone(),
                );
                let checked = tokio::task::spawn_blocking(move || {
                    crate::fleet::check_binding(
                        &backend,
                        &codex_home,
                        &codex_provider,
                        &agy_home,
                        &agy_provider,
                    )
                })
                .await;
                if !matches!(checked, Ok(Ok(_))) {
                    eprintln!(
                        "clarp-host: a binding the owner approved can no longer be used; not \
                         changed"
                    );
                    return;
                }
            }
            let change = crate::fleet::Amend::Provider {
                codex_home: home.clone(),
                codex_provider: provider.clone(),
                agy_home: agy_home.clone(),
                agy_provider: agy_provider.clone(),
                cloud_speech: *cloud_speech,
            };
            if !matches!(
                app.fleet.amend(asked.bound_id.clone(), change).await,
                Ok(Ok(_))
            ) {
                eprintln!("clarp-host: a binding the owner approved was not kept");
            }
        }
    }
}
