//! What a Host tells an agent's tool beside the user's own words.
//!
//! Three things. Who the agent is: its name and how it speaks, for as long as it is that
//! (the tool's standing instruction). What holds for every turn that comes through the Host:
//! to use the Host's own tools where they fit, and whose turn this is. And, for a turn whose
//! answer is spoken, how to speak: which part is read aloud, how human it sounds at the
//! agent's level, how much it says while it works.
//!
//! The texts are the Python Host's, carried as data (`told-texts.json`), and so is the way
//! they are put together (`plugin/hooks/pwa_source_flag.py` for Claude Code, which is told
//! by a hook with each prompt; `server/lib/voice_preamble.py` for the tools that are told in
//! the words before the user's). Both are held to what that Host says for agents and
//! settings made up for it (`tests/fixtures/told-vectors.json`, written by
//! `server-rs/tools/told-vectors.py`).
//!
//! How much an agent says while it works is told to every tool. The Python Host's hook for
//! Claude Code left that clause out until 17 Nov 2026 (reference defect R21, mended there);
//! since then the two Hosts say the same to every tool.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use clarp_speech::listen::strip;
use serde_json::{Map, Value, json};

fn texts() -> &'static Value {
    static TEXTS: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!("told-texts.json")).unwrap_or(Value::Null)
    });
    &TEXTS
}

fn text(key: &str) -> &'static str {
    texts()[key].as_str().unwrap_or("")
}

/// The least and the most human a voice can be asked to sound, and how human one sounds
/// that nobody set a level for: the way every agent spoke before there was a setting.
pub const HUMANNESS_LEAST: i64 = 0;
pub const HUMANNESS_MOST: i64 = 10;
pub const HUMANNESS_USUAL: i64 = 5;
/// The most an agent can be asked to say while it works. The least, 0, is one line when it
/// begins and one when it is done.
pub const NARRATION_MOST: i64 = 3;

/// Where the owner's settings keep how human voices sound: the Host's level, and the levels
/// of single agents as JSON, by name.
pub const HUMANNESS_KEY: &str = "voice.humanness";
pub const HUMANNESS_OF_AGENTS_KEY: &str = "voice.agent_humanness";
/// Where they keep whether agents are told how they speak at all.
pub const PERSONALITIES_KEY: &str = "personalities.enabled";

/// Who an agent is, as its tool is told for as long as it is that: its name, and how it
/// speaks. `own` is the way of speaking the agent was made with; an agent made without one
/// speaks as the persona of its name does. `personalities` is the owner's setting: without
/// it an agent is told its name and nothing more. Nobody is told nothing.
pub fn who(persona: &str, own: &str, personalities: bool) -> Option<String> {
    let persona = strip(persona);
    if persona.is_empty() {
        return None;
    }
    let speaks = match strip(own) {
        _ if !personalities => "",
        "" => crate::personas::personality(persona),
        own => own,
    };
    Some(match speaks {
        "" => format!("You are {persona}."),
        speaks => format!("You are {persona}. {speaks}"),
    })
}

/// Whose turn this is, said with every prompt: a conversation that was copied from another
/// agent's carries that agent's words, and the tool has to know it is not that agent.
pub fn whose(persona: &str, session: &str) -> String {
    let session = strip(session);
    if session.is_empty() {
        return String::new();
    }
    let who = match strip(persona) {
        "" => format!("Clarp session {session}"),
        persona => format!("{persona} (Clarp session {session})"),
    };
    format!(
        "This turn belongs to {who}. That is who you are now, even where earlier conversation \
         history says otherwise: a fork or a copied conversation keeps its source's history. \
         Clarp tools act as you; where one asks for --from, it is {session}."
    )
}

/// How an agent's spoken answers sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sound {
    /// How human, from 0 to 10.
    pub humanness: i64,
    /// Whether the engine that speaks for it acts out tags of emotion. Gemini's does; any
    /// other would read them aloud.
    pub tags: bool,
    /// How much it says while it works, from 0 to 3.
    pub narration: i64,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            humanness: HUMANNESS_USUAL,
            tags: false,
            narration: 0,
        }
    }
}

/// How to sound natural at a level, for the part of an answer that is read aloud. Prose
/// does not grow by degrees, so the eleven levels are four ways of speaking, and the number
/// is said too, for the tool to lean by.
pub fn natural(humanness: i64, tags: bool) -> String {
    let level = humanness.clamp(HUMANNESS_LEAST, HUMANNESS_MOST);
    let way = match level {
        ..=0 => "neutral",
        1..=3 => "light",
        4..=6 => "conversational",
        _ => "human",
    };
    let mut parts = vec![format!("Humanness: {level}/10."), text(way).to_string()];
    if tags && level >= 4 {
        parts.push(text("gemini_tags").to_string());
    }
    if level > 0 {
        parts.push(text("tail").to_string());
    }
    parts.join(" ")
}

/// What an agent is told about saying what it does while it works. At the least it is told
/// nothing: the rule of speaking already says to keep quiet, and saying it twice weakens it.
pub fn narration(level: i64) -> &'static str {
    let level = usize::try_from(level.clamp(0, NARRATION_MOST)).unwrap_or(0);
    texts()["narration"][level].as_str().unwrap_or("")
}

/// The levels of saying what one does, with their names, for an app's slider.
pub fn narration_options() -> Value {
    let named = |level: i64| {
        let label = texts()["narration_labels"][usize::try_from(level).unwrap_or(0)].clone();
        json!({ "level": level, "label": label })
    };
    Value::Array((0..=NARRATION_MOST).map(named).collect())
}

/// What a turn is told with its prompt by a tool that can be told beside it. `spoken` is
/// how the answer is to sound, when it is read aloud.
pub fn beside(persona: &str, session: &str, spoken: Option<Sound>) -> String {
    beside_for_turn(persona, session, spoken, false, true, true)
}

fn beside_for_turn(
    persona: &str,
    session: &str,
    spoken: Option<Sound>,
    text_ack: bool,
    include_guidance: bool,
    include_whose: bool,
) -> String {
    let mut parts = Vec::new();
    if include_guidance {
        parts.push(text("guidance").to_string());
    }
    if include_whose {
        let whose = whose(persona, session);
        if !whose.is_empty() {
            parts.push(whose);
        }
    }
    if let Some(sound) = spoken {
        let (input, opening) = if text_ack {
            (text("typed_input_with_speech"), "")
        } else {
            (text("spoken_input"), text("speak_by_hook_opening"))
        };
        let speak = text("speak_by_hook").replace("{opening}", opening);
        parts.push(format!(
            "{input}{speak}{}",
            natural(sound.humanness, sound.tags)
        ));
        let narration = narration(sound.narration);
        if !narration.is_empty() {
            parts.push(narration.to_string());
        }
    }
    parts.join("\n\n")
}

/// The same for a tool that is told in the words before the user's.
pub fn at_head(persona: &str, session: &str, spoken: Option<Sound>) -> String {
    at_head_for_turn(persona, session, spoken, false, true, true)
}

fn at_head_for_turn(
    persona: &str,
    session: &str,
    spoken: Option<Sound>,
    text_ack: bool,
    include_guidance: bool,
    include_whose: bool,
) -> String {
    let mut parts = Vec::new();
    if include_guidance {
        parts.push(text("guidance").to_string());
    }
    if include_whose {
        let whose = whose(persona, session);
        if !whose.is_empty() {
            parts.push(whose);
        }
    }
    if let Some(sound) = spoken {
        let opening = if text_ack {
            ""
        } else {
            text("speak_at_head_opening")
        };
        parts.push(text("speak_at_head").replace("{opening}", opening));
        parts.push(natural(sound.humanness, sound.tags));
        let narration = narration(sound.narration);
        if !narration.is_empty() {
            parts.push(narration.to_string());
        }
    }
    parts.join("\n\n")
}

/// A prompt with what the Host says before it, between a mark that opens it and one that
/// ends it, so that whoever reads the tool's own record can take it off again
/// ([`unheaded`]). `who` is who the agent is, for a tool that has no standing instruction.
/// When both `head` and `who` are empty, returns `prompt` unwrapped.
pub fn headed(head: &str, who: Option<&str>, prompt: &str) -> String {
    let who = who.filter(|who| !who.is_empty());
    match (head.is_empty(), who) {
        (true, None) => prompt.to_string(),
        (true, Some(who)) => format!("{} {who}{}{prompt}", text("head"), text("split")),
        (false, None) => format!("{} {head}{}{prompt}", text("head"), text("split")),
        (false, Some(who)) => format!("{} {head}\n\n{who}{}{prompt}", text("head"), text("split")),
    }
}

/// A prompt without what the Host said before it. What has no such head is itself.
pub fn unheaded(prompt: &str) -> &str {
    let (head, split) = (text("head"), text("split"));
    // One tool keeps the prompt it was given between quotation marks.
    let quoted = prompt.len() > 1 && prompt.starts_with('"') && prompt.ends_with('"');
    let body = match prompt.get(1..prompt.len().saturating_sub(1)) {
        Some(inner) if quoted && inner.starts_with(head) => inner,
        _ => prompt,
    };
    if !body.starts_with(head) {
        return prompt;
    }
    match body.find(split) {
        Some(at) => &body[at + split.len()..],
        None => prompt,
    }
}

/// The marks around the Host's own record of a conversation its tool has let go of, as it
/// is put before a turn's message (the Python Host's `RESTORED_CONTEXT_OPEN` and `_CLOSE`):
/// what stands between them is no part of what the user said.
pub const RESTORED_OPEN: &str = "--- Clarp restored conversation ---";
pub const RESTORED_CLOSE: &str = "--- End Clarp restored conversation ---";
/// How much of the record is carried over, in bytes (it travels on a command line), and
/// how much of one thing that was said, in signs.
pub const RESTORED_MOST: usize = 60_000;
pub const RESTORED_OF_ONE: usize = 4_000;
/// The same for the record of a conversation that moved from another tool ([`carried`]),
/// where an answer comes with the tools it used and what they gave back: room for a few of
/// those in one answer.
pub const CARRIED_MOST: usize = RESTORED_MOST;
pub const CARRIED_OF_ONE: usize = 16_000;

/// A turn's message with the most recent part of its conversation before it, as the Host
/// recorded it: for a tool that no longer has the conversation and continues it in a new
/// one. `said`: what was said, the oldest first, each with whether the user said it. Of
/// one thing that was said both ends are kept, since how a long answer ends matters most;
/// of all of it, what is most recent. Where nothing was said, the message is itself. As
/// the Python Host does it (`backend/agy.py`, `_restore_prompt`), with the tool by its name.
pub fn restored(tool: &str, said: &[(bool, &str)], message: &str) -> String {
    let note = format!(
        "{tool} no longer has this conversation (it prunes old ones), so it continues in a new \
         one. Below is Clarp's record of it, most recent last; carry on from it. The new message \
         follows the record."
    );
    opened(
        record(&note, None, said, RESTORED_OF_ONE, RESTORED_MOST).as_deref(),
        message,
    )
}

/// A turn's message with the most recent part of the conversation before it, for an agent
/// that changed its tool from `from` to `tool` and whose new tool has no session of the
/// conversation: its first turn there opens with the Host's record, as [`restored`] does.
pub fn carried(tool: &str, from: &str, said: &[(bool, &str)], message: &str) -> String {
    opened(
        carried_opening(tool, from, None, said, CARRIED_MOST).as_deref(),
        message,
    )
}

/// What the first turn of such an agent opens with, before its message: the record of the
/// conversation, its newest part within `most` bytes under `head` (what stands for its older
/// part), which is kept whole. `None` where nothing was said.
pub fn carried_opening(
    tool: &str,
    from: &str,
    head: Option<&str>,
    said: &[(bool, &str)],
    most: usize,
) -> Option<String> {
    let note = format!(
        "This conversation moved from {from} to {tool}, which continues it in a new session. \
         Below is Clarp's record of it, most recent last; carry on from it. The new message \
         follows the record."
    );
    record(&note, head, said, CARRIED_OF_ONE, most)
}

/// A turn's message after what it opens with.
pub fn opened(opening: Option<&str>, message: &str) -> String {
    match opening {
        Some(opening) if !opening.is_empty() => format!("{opening}\n\n{message}"),
        _ => message.to_string(),
    }
}

fn record(
    note: &str,
    head: Option<&str>,
    said: &[(bool, &str)],
    of_one: usize,
    most: usize,
) -> Option<String> {
    let mut blocks: Vec<String> = Vec::new();
    for (by_user, text) in said {
        let shown = clarp_speech::markup::clean_for_display(text, false);
        let body = crate::python::strip(&shown);
        if body.is_empty() {
            continue;
        }
        let signs = body.chars().count();
        let who = if *by_user { "User" } else { "Assistant" };
        if signs > of_one {
            let half = of_one / 2;
            let begins: String = body.chars().take(half).collect();
            let ends: String = body.chars().skip(signs - half).collect();
            blocks.push(format!("{who}: {begins}\n[\u{2026}]\n{ends}"));
        } else {
            blocks.push(format!("{who}: {body}"));
        }
    }
    let head = head.filter(|head| !head.trim().is_empty());
    let mut kept: Vec<&str> = Vec::new();
    let mut size = head.map_or(0, |head| head.len() + 2);
    for block in blocks.iter().rev() {
        let cost = block.len() + 2;
        if size + cost > most {
            break;
        }
        kept.push(block);
        size += cost;
    }
    if kept.is_empty() && head.is_none() {
        return None;
    }
    kept.extend(head);
    kept.reverse();
    Some(format!(
        "{RESTORED_OPEN}\n[{note}]\n\n{}\n{RESTORED_CLOSE}",
        kept.join("\n\n")
    ))
}

/// A user's words without the Host's own record of a conversation before them: what stands
/// between the two marks was told to the tool and is no part of what the user said. So a
/// conversation that began as the continuation of another is read back from its tool's own
/// transcript. A record without its end takes everything after its beginning with it. As
/// the Python Host does it (`message_text._strip_block`).
pub fn without_restored(text: &str) -> String {
    let mut out = text.to_string();
    while let Some(at) = out.find(RESTORED_OPEN) {
        let (before, rest) = (&out[..at], &out[at + RESTORED_OPEN.len()..]);
        let Some(end) = rest.find(RESTORED_CLOSE) else {
            return before.trim_end_matches(crate::python::blank).to_string();
        };
        let after = &rest[end + RESTORED_CLOSE.len()..];
        out = crate::python::strip(&format!("{before}{after}")).to_string();
    }
    out
}

/// What a Host knows of an agent that its tool is told.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Told {
    /// The agent's name.
    pub persona: String,
    /// Who it is ([`who`]): the tool's standing instruction.
    pub identity: Option<String>,
    /// How its spoken answers sound.
    pub sound: Sound,
    pub coordination_hidden: bool,
}

/// What goes before the user's words when the app says its user began to speak before
/// hearing what the agent last said aloud: the agent is told that those replies went
/// unheard, so that it does not take them for known because they are in its own record
/// (the Python Host's `_with_delivery_context`). The conversation keeps the user's words
/// as they were said.
pub const UNHEARD: &str = concat!(
    "<clarp-delivery-context>\n",
    "The user began a new spoken turn before hearing one or more of your previous synthesized ",
    "replies. Treat those replies as unheard. Carry forward anything still important, but answer ",
    "the user's newest message naturally instead of blindly repeating the old response.\n",
    "</clarp-delivery-context>\n\n",
);

/// A prompt for a turn whose user has not heard what the agent last said aloud.
pub fn unheard(prompt: &str) -> String {
    format!("{UNHEARD}{prompt}")
}

/// What opens a prompt that holds several of the user's messages: they waited while the agent
/// was busy, and are given to it together, so that it sees all of them before it answers
/// (the owner's word of 23 Nov 2026, of an agent that answered his waiting messages one turn
/// at a time).
pub const TOGETHER: &str = concat!(
    "<clarp-queued-messages>\n",
    "The user sent the messages below while you were busy. They are given to you together, ",
    "numbered in the order they were sent. Read all of them before you answer.\n",
    "</clarp-queued-messages>",
);

/// The prompt of a turn that took the user's waiting messages with its own: each in the order
/// it was sent, numbered and set apart, and nothing else added. One message is its own words.
pub fn together(texts: &[&str]) -> String {
    match texts {
        [] => String::new(),
        [one] => (*one).to_string(),
        many => {
            let mut prompt = TOGETHER.to_string();
            for (index, text) in many.iter().enumerate() {
                prompt.push_str(&format!("\n\n[{}]\n{text}", index + 1));
            }
            prompt
        }
    }
}

fn append_section(target: &mut String, section: &str) {
    if section.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push_str("\n\n");
    }
    target.push_str(section);
}

/// What a turn's tool is told with its prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub persona: String,
    /// How the answer is to sound, when it is read aloud.
    pub spoken: Option<Sound>,
    /// The header of the call the turn is a part of: who else is in it, and what was said
    /// since this agent last spoke (`clarp_kernel::calls`).
    pub call: Option<String>,
    /// The owner enabled the visible acknowledgment for this new text turn.
    pub text_ack: bool,
    /// Retained for struct compatibility; never injected into worker turn prompts.
    /// Intentions are tracked out-of-band so workers pay zero per-turn prompt tax.
    pub intention: Option<String>,
    /// Emit standing Clarp guidance on this turn. True on the first turn of a backend
    /// session (and after reset, compaction, or backend switch); false on subsequent turns
    /// of the same primed session.
    pub include_guidance: bool,
    /// Emit the `This turn belongs to ...` identity line on this turn. True on the first
    /// turn of a backend session, after reset/compaction/fork/adopt, or when the agent's
    /// persona or session name changed since the last primed turn.
    pub include_whose: bool,
}

impl Default for Turn {
    fn default() -> Self {
        Self {
            persona: String::new(),
            spoken: None,
            call: None,
            text_ack: false,
            intention: None,
            include_guidance: true,
            include_whose: true,
        }
    }
}

impl Turn {
    pub fn beside(&self, session: &str) -> String {
        self.finish(session, beside_for_turn)
    }

    pub fn at_head(&self, session: &str) -> String {
        self.finish(session, at_head_for_turn)
    }

    fn finish(
        &self,
        session: &str,
        guidance: fn(&str, &str, Option<Sound>, bool, bool, bool) -> String,
    ) -> String {
        let text_ack = self.text_ack && self.call.is_none();
        let mut instruction = guidance(
            &self.persona,
            session,
            self.spoken,
            text_ack,
            self.include_guidance,
            self.include_whose,
        );
        if text_ack {
            append_section(
                &mut instruction,
                &format!(
                    "For multi-tool work, skip if already acknowledged. \
                     Otherwise, before any other tool, use `clarp-admin tell-user --from {session} --text '...'` \
                     for a 1-line ack. Answer quick questions directly."
                ),
            );
        }
        in_call(instruction, self.call.as_deref())
    }
}

/// What a turn is told, with the header of its call after everything else: where the
/// Python Host puts it, for a tool that is told beside its prompt and for one that is told
/// before it.
pub fn in_call(told: String, call: Option<&str>) -> String {
    match call.filter(|header| !header.is_empty()) {
        Some(header) if told.is_empty() => header.to_string(),
        Some(header) => format!("{told}\n\n{header}"),
        None => told,
    }
}

/// How human voices sound on a Host: its own level, and the levels of single agents, each
/// under a name, a persona or a session name in small letters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Humanness {
    pub usual: i64,
    pub of_agents: BTreeMap<String, i64>,
}

impl Default for Humanness {
    fn default() -> Self {
        Self {
            usual: HUMANNESS_USUAL,
            of_agents: BTreeMap::new(),
        }
    }
}

/// A level as a setting may have it: a whole number from 0 to 10. A truth value is none.
fn level(value: &Value) -> Option<i64> {
    let level = match value {
        Value::Number(number) if !number.is_f64() => number.as_i64()?,
        _ => return None,
    };
    (HUMANNESS_LEAST..=HUMANNESS_MOST)
        .contains(&level)
        .then_some(level)
}

/// A name as the levels are kept under it.
fn keyed(name: &str) -> String {
    strip(name).to_lowercase()
}

impl Humanness {
    /// The setting as the owner's settings keep it: the Host's level as a number in text,
    /// the agents' as JSON. What cannot be read counts as not set.
    pub fn stored(usual: Option<&str>, of_agents: Option<&str>) -> Self {
        let usual = usual
            .and_then(|stored| stored.trim().parse::<i64>().ok())
            .map_or(HUMANNESS_USUAL, |level| {
                level.clamp(HUMANNESS_LEAST, HUMANNESS_MOST)
            });
        let kept: Value = of_agents
            .and_then(|stored| serde_json::from_str(stored).ok())
            .unwrap_or(Value::Null);
        let of_agents = kept
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| Some((keyed(name), level(value)?)))
            .filter(|(name, _)| !name.is_empty())
            .collect();
        Self { usual, of_agents }
    }

    /// What is kept for it under [`HUMANNESS_KEY`] and [`HUMANNESS_OF_AGENTS_KEY`].
    pub fn kept(&self) -> (String, String) {
        let of_agents: Map<String, Value> = self
            .of_agents
            .iter()
            .map(|(name, level)| (name.clone(), json!(level)))
            .collect();
        (
            self.usual.to_string(),
            crate::python::compact_ascii(&Value::Object(of_agents)),
        )
    }

    /// The setting as an app is told it.
    pub fn told(&self) -> Value {
        json!({
            "default": self.usual,
            "agents": self.of_agents,
            "min": HUMANNESS_LEAST,
            "max": HUMANNESS_MOST,
        })
    }

    /// The level of an agent: its own, by the first of its names that has one, else the
    /// Host's.
    pub fn of(&self, names: &[&str]) -> i64 {
        names
            .iter()
            .map(|name| keyed(name))
            .filter(|name| !name.is_empty())
            .find_map(|name| self.of_agents.get(&name).copied())
            .unwrap_or(self.usual)
    }

    /// The setting after a change an app asks for: `{"default"?: level, "agents"?: {name:
    /// level or nothing}}`. Nothing for an agent takes its own level away. A change that
    /// cannot be made changes nothing, and says why in the Python Host's words.
    pub fn changed(&self, given: &Value) -> Result<Self, String> {
        let Some(given) = given.as_object() else {
            return Err("object required".to_string());
        };
        let range = format!("{HUMANNESS_LEAST}-{HUMANNESS_MOST}");
        let mut after = self.clone();
        if let Some(usual) = given.get("default") {
            after.usual =
                level(usual).ok_or_else(|| format!("default must be an integer {range}"))?;
        }
        match given.get("agents") {
            None | Some(Value::Null) => {}
            Some(Value::Object(agents)) => {
                for (name, value) in agents {
                    let name = keyed(name);
                    if name.is_empty() {
                        return Err("agents keys must be agent names".to_string());
                    }
                    let nothing = value.is_null() || value.as_str() == Some("");
                    if nothing {
                        after.of_agents.remove(&name);
                    } else {
                        let level = level(value).ok_or_else(|| {
                            format!("level for {name} must be an integer {range}")
                        })?;
                        after.of_agents.insert(name, level);
                    }
                }
            }
            Some(_) => return Err("agents must be an object of agent -> level".to_string()),
        }
        Ok(after)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "told_tests.rs"]
mod tests;
