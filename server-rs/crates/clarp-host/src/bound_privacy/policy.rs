use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::Reader;
use crate::edge::App;
use crate::fleet::{AgentRecord, Member};

// ---- who the owner lets read, and the binding he keeps ------------------------------------

/// What a request to change who may read a bound agent became.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadersChange {
    /// The owner asked: done.
    Done(Vec<String>),
    /// An agent asked: a card asks the owner (by its artifact's id), one a reader.
    Asked(Vec<Value>),
}

/// What the Host keeps of a question it asked its owner on an agent's behalf: under the id of
/// the decision it made, and nowhere on the card. A card's payload and reference are the
/// asking agent's to write, so the Host acts on no card but one it keeps a question for.
pub(crate) const ASKED: &str = "bound-privacy-asked";

/// What this desk keeps, declared once (`kept.rs`): a question per card it made, read when a
/// card is answered or an agent asks again.
pub(crate) const KEPT: &[crate::kept::Kind] =
    &[
        crate::kept::Kind::book(ASKED, crate::kept::Key::Plain, crate::kept::fits::<Asked>)
            .when_read(),
    ];

/// A question the Host asked its owner: whether an agent may read a bound agent, or whether
/// a bound agent's binding may change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Asked {
    /// The decision the Host made for it.
    pub decision_id: String,
    /// The agent in whose chat it asked, the one that asked.
    pub asker_id: String,
    /// The bound agent it is about.
    pub bound_id: String,
    /// What is asked.
    pub change: Change,
}

/// What the owner is asked to allow.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    /// That this agent (by id) may read the bound agent.
    Reader { reader_id: String },
    /// That its binding becomes this one.
    Binding {
        #[serde(default)]
        home: String,
        #[serde(default)]
        provider: String,
        #[serde(default)]
        agy_home: String,
        #[serde(default)]
        agy_provider: String,
        cloud_speech: Option<bool>,
    },
}

/// The card that asks the owner whether `reader` may read what `bound` says, in the chat of
/// the agent that asked (its answer is that agent's to read).
fn reader_card(asker: &AgentRecord, bound: &AgentRecord, reader: &AgentRecord) -> Value {
    let reader_provider = reader.bound_provider_name();
    json!({
        "session": asker.session,
        "title": format!("Let {} read {}'s conversation?", reader.persona, bound.persona),
        "question": format!(
            "{} asks that {} may read what {} says. {} is bound to a model provider of its own; \
             {} runs on {}.",
            asker.persona,
            reader.persona,
            bound.persona,
            bound.persona,
            reader.persona,
            if reader_provider.is_empty() {
                "the machine's own provider".to_string()
            } else {
                format!("the provider {reader_provider}")
            }
        ),
        "context": "Yes adds it to the agents that may read this agent's conversation, its \
            messages and its team updates. It can be taken back with clarp-admin agent \
            provider --no-reader. Only your own answer counts: one given on your behalf by \
            an agent is not taken.",
    })
}

/// Lets these agents read `bound`, or stops them (`add` false), as `reader` asks: the owner's
/// word is done at once; an agent's adding is a card to the owner, one a reader not yet let
/// in (an agent asked again is answered the card that still waits); an agent cannot stop one.
pub async fn change_readers(
    app: &App,
    reader: &Reader,
    bound: &AgentRecord,
    agents: &[AgentRecord],
    add: bool,
) -> Result<ReadersChange, (StatusCode, Value)> {
    if *reader == Reader::Owner {
        let mut readers = bound.readers.clone();
        for agent in agents {
            readers.retain(|id| *id != agent.agent_id);
            if add {
                readers.push(agent.agent_id.clone());
            }
        }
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
        let card = reader_card(&asker.record, bound, agent);
        let made = ask_owner(app, &asker, bound, change, card).await?;
        asked.push(json!({
            "reader": agent.session,
            "artifact_id": made["artifact_id"],
            "decision_id": made["decision"]["decision_id"],
        }));
    }
    Ok(ReadersChange::Asked(asked))
}

/// The agent whose turn asks, where a turn asks; refused (`owner_only`, in these words) for
/// any other caller that is not the owner.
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

/// Asks the owner `change` about `bound` on a card in the asker's chat, and keeps the question
/// under the decision's id. A card the Host asked the same question on and that still waits
/// for him is answered again; nothing an agent wrote on a card of its own is taken for one.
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
    // Questions that no longer wait are let go with it: one a card a question.
    let gone = same.into_iter().map(|id| (ASKED, id)).collect();
    app.fleet
        .change_together(vec![row], gone)
        .await
        .map_err(|why| unkept(&why))?;
    Ok(made)
}

/// A binding a bound agent is asked to change to: its Codex or Antigravity home and provider
/// (all empty to let it go) and its choice of cloud speech.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub codex_home: String,
    pub codex_provider: String,
    pub agy_home: String,
    pub agy_provider: String,
    pub cloud_speech: Option<bool>,
}

impl Binding {
    /// The binding an agent has now.
    pub fn of(record: &AgentRecord) -> Self {
        Binding {
            codex_home: record.codex_home.clone(),
            codex_provider: record.codex_provider.clone(),
            agy_home: record.agy_home.clone(),
            agy_provider: record.agy_provider.clone(),
            cloud_speech: record.cloud_speech,
        }
    }

    pub fn is_unbound(&self) -> bool {
        self.codex_home.is_empty()
            && self.codex_provider.is_empty()
            && self.agy_home.is_empty()
            && self.agy_provider.is_empty()
    }
}

/// Whether this reader must ask the owner before `bound`'s binding becomes `to`: any change
/// of the binding of an agent bound to a provider of its own, asked by anyone but the owner.
/// Letting it go would carry its conversation to the machine's provider, another home or
/// provider to another, and cloud speech on to a speech provider in the cloud.
pub fn must_ask(reader: &Reader, bound: &AgentRecord, to: &Binding) -> bool {
    *reader != Reader::Owner && bound.bound() && Binding::of(bound) != *to
}

/// Asks the owner, on a card in the asking agent's chat, to change `bound`'s binding to `to`
/// ("Unbind B from its provider?" where it lets it go); his yes changes it
/// ([`answered`]). Answers the card as `asked` lists it.
pub async fn ask_binding(
    app: &App,
    reader: &Reader,
    bound: &AgentRecord,
    to: &Binding,
) -> Result<Value, (StatusCode, Value)> {
    let why = "Only the owner changes the binding of an agent bound to a provider of its own; \
        an agent asks him from its own turn.";
    let asker = asker_of(app, reader, why)?;
    let unbinds = to.is_unbound();
    let title = if unbinds {
        format!("Unbind {} from its provider?", bound.persona)
    } else {
        format!("Change {}'s provider?", bound.persona)
    };
    let speech = match to.cloud_speech {
        None => "as its kind has it",
        Some(true) => "on",
        Some(false) => "off",
    };
    let question = if unbinds {
        format!(
            "{} asks to let {} go from the model provider {}. Its next turn would run on the \
             machine's own provider, with its conversation. Cloud speech: {speech}.",
            asker.record.persona,
            bound.persona,
            bound.bound_provider_name()
        )
    } else if !to.agy_provider.is_empty() || !to.agy_home.is_empty() {
        format!(
            "{} asks to run {} on the provider {} in the Antigravity profile {}. Cloud speech: {speech}.",
            asker.record.persona, bound.persona, to.agy_provider, to.agy_home
        )
    } else {
        format!(
            "{} asks to run {} on the provider {} in the Codex home {}. Cloud speech: {speech}.",
            asker.record.persona, bound.persona, to.codex_provider, to.codex_home
        )
    };
    let card = json!({
        "session": asker.record.session,
        "title": title,
        "question": question,
        "context": "Yes changes it as asked; its conversation goes where its binding points. \
            Only your own answer counts: one given on your behalf by an agent is not taken.",
    });
    let change = Change::Binding {
        home: to.codex_home.clone(),
        provider: to.codex_provider.clone(),
        agy_home: to.agy_home.clone(),
        agy_provider: to.agy_provider.clone(),
        cloud_speech: to.cloud_speech,
    };
    let made = ask_owner(app, &asker, bound, change, card).await?;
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

/// What the Host does when a card is answered (`changed`: the answer changed it; a resolve
/// sent again changes nothing and does nothing here). Only a card the Host keeps a question
/// for counts ([`ASKED`]): what it asked is read from there, never from the card. Its owner's
/// own yes does what was asked; an answer given on his behalf by any agent is not taken. Once
/// answered, the question is let go.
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

/// Whether the Host keeps the question of this card: one of its own, which does what it
/// asked the moment its owner answers.
pub async fn asks(app: &App, decision_id: &str) -> bool {
    let kept = app.fleet.kept_book(ASKED, decision_id.to_string()).await;
    matches!(kept, Ok(Some(_)))
}

/// Lets go of the question the Host kept for a card that was withdrawn or dismissed
/// (`changed`: it was so now). A card it kept none for changes nothing.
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

/// Does what the owner allowed: a reader let in, or a binding changed (where its home still
/// defines its provider).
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

