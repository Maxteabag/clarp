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

/// What a turn's tool is told when Host prompt ingress captured a tracked intention for it.
pub fn intention_note(id: &str) -> String {
    let id = strip(id);
    if id.is_empty() {
        return String::new();
    }
    format!(
        "[Intention captured: {id}] Keep this intention updated as you work: \
         `clarp-admin intention checkpoint {id} --status active --text \"...\"`, \
         mark done with evidence via `clarp-admin intention complete {id} --evidence-kind <commit|build|note> --evidence-label \"...\" --checkpoint \"...\"`, \
         or run `clarp-admin intention dismiss {id}` if this message is not an actionable task."
    )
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
    /// The Host-captured intention id for this turn's prompt, when ingress captured one.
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
        if let Some(note) = self
            .intention
            .as_deref()
            .map(intention_note)
            .filter(|note| !note.is_empty())
        {
            append_section(&mut instruction, &note);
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
mod tests {
    use super::*;

    #[test]
    fn messages_that_waited_together_are_numbered_in_order_and_one_is_its_own_words() {
        assert_eq!(together(&["only"]), "only");
        let prompt = together(&["first", "second\nline", "third"]);
        assert!(prompt.starts_with(TOGETHER));
        let body = &prompt[TOGETHER.len()..];
        assert_eq!(body, "\n\n[1]\nfirst\n\n[2]\nsecond\nline\n\n[3]\nthird");
    }

    #[test]
    fn a_users_words_are_read_back_without_the_record_before_them() {
        // What has no record is as it was, to the last space.
        assert_eq!(without_restored("  Plain words.  "), "  Plain words.  ");
        assert_eq!(without_restored(""), "");
        // What `restored` put before a message is taken away again.
        let told = restored(
            "Antigravity",
            &[(true, "The word is heron.")],
            "What was it?",
        );
        assert_ne!(told, "What was it?");
        assert_eq!(without_restored(&told), "What was it?");
        // Twice, and with words of the user's before it.
        let twice = format!("Before. {told} and {told}");
        assert_eq!(
            without_restored(&twice),
            "Before. \n\nWhat was it? and \n\nWhat was it?"
        );
        // A record that was cut off takes what follows its beginning with it.
        let cut = format!("Kept.  {RESTORED_OPEN}\nUser: and then nothing");
        assert_eq!(without_restored(&cut), "Kept.");
    }

    #[test]
    fn a_conversation_its_tool_let_go_of_is_told_again_before_the_message() {
        // Nothing was said, or nothing that is anything: the message is itself.
        assert_eq!(restored("Antigravity", &[], "Go on"), "Go on");
        assert_eq!(
            restored("Antigravity", &[(true, "   "), (false, "\n")], "Go on"),
            "Go on"
        );
        // What was said, the oldest first, each by who said it, between the marks; then the
        // message. What is for the ear only is told as it is shown.
        let said = [
            (true, "The word is heron."),
            (false, "<speak>Kept.</speak>"),
            (true, "  "),
            (true, "And the bird is grey."),
        ];
        let told = restored("Antigravity", &said, "What was the word?");
        let kept = clarp_speech::markup::clean_for_display("<speak>Kept.</speak>", false);
        assert!(!kept.contains('<'), "{kept}");
        assert_eq!(
            told,
            format!(
                "--- Clarp restored conversation ---\n[Antigravity no longer has this \
                 conversation (it prunes old ones), so it continues in a new one. Below is \
                 Clarp's record of it, most recent last; carry on from it. The new message \
                 follows the record.]\n\nUser: The word is heron.\n\nAssistant: {kept}\n\n\
                 User: And the bird is grey.\n--- End Clarp restored conversation ---\n\n\
                 What was the word?"
            )
        );
        // Of one long thing both ends are kept, and what was between them is marked.
        let long = format!(
            "{}{}{}",
            "a".repeat(3_000),
            "m".repeat(3_000),
            "z".repeat(3_000)
        );
        let told = restored("Antigravity", &[(false, &long)], "Go on");
        let ends = format!(
            "Assistant: {}\n[\u{2026}]\n{}\n{RESTORED_CLOSE}",
            "a".repeat(2_000),
            "z".repeat(2_000)
        );
        assert!(told.contains(&ends));
        assert!(!told.contains("mm"));
        // More than a command line carries: the most recent is kept, in whole things only.
        // Twenty of 3,993 signs each, 60,000 bytes in all: the newest fourteen (worked out
        // with the Python Host's own loop).
        let many: Vec<(bool, String)> = (0..20)
            .map(|n| (n % 2 == 0, format!("{n:02} {}", "x".repeat(3_990))))
            .collect();
        let many: Vec<(bool, &str)> = many
            .iter()
            .map(|(by_user, text)| (*by_user, text.as_str()))
            .collect();
        let told = restored("Antigravity", &many, "Go on");
        assert_eq!(
            told.matches("\n\nUser: ").count() + told.matches("\n\nAssistant: ").count(),
            14
        );
        assert!(told.contains("]\n\nUser: 06 x"), "the oldest that is kept");
        assert!(!told.contains("Assistant: 05 "));
        assert!(told.contains("Assistant: 19 x"));
        assert!(told.ends_with(&format!("x\n{RESTORED_CLOSE}\n\nGo on")));
        // It is bytes that are counted, not signs: of the same twenty in signs of two bytes
        // each, the newest seven.
        let many: Vec<(bool, String)> = (0..20)
            .map(|n| (n % 2 == 0, format!("{n:02} {}", "\u{e9}".repeat(3_990))))
            .collect();
        let many: Vec<(bool, &str)> = many
            .iter()
            .map(|(by_user, text)| (*by_user, text.as_str()))
            .collect();
        let told = restored("Antigravity", &many, "Go on");
        assert_eq!(
            told.matches("\n\nUser: ").count() + told.matches("\n\nAssistant: ").count(),
            7
        );
        assert!(
            told.contains("]\n\nAssistant: 13 \u{e9}"),
            "the oldest that is kept"
        );
        assert!(!told.contains("User: 12 "));
    }

    #[test]
    fn the_texts_are_there() {
        for key in [
            "guidance",
            "head",
            "split",
            "speak_by_hook",
            "speak_at_head",
            "neutral",
            "light",
            "conversational",
            "human",
            "gemini_tags",
            "tail",
        ] {
            assert!(!text(key).is_empty(), "{key}");
        }
        assert_eq!(narration(0), "");
        assert!(narration(1).starts_with("Narration level: milestones."));
        assert_eq!(narration(-7), narration(0));
        assert_eq!(narration(40), narration(3));
        assert_eq!(narration_options()[3]["label"], "Running commentary");
    }

    #[test]
    fn nobody_is_told_nothing_and_a_name_is_told_with_how_it_speaks() {
        assert_eq!(who("  ", "Personality: any.", true), None);
        assert_eq!(
            who(" Zed ", "", true).as_deref(),
            Some("You are Zed."),
            "a name no persona has"
        );
        assert_eq!(
            who("Zed", " Personality: dry. ", true).as_deref(),
            Some("You are Zed. Personality: dry.")
        );
        assert_eq!(
            who("Zed", "Personality: dry.", false).as_deref(),
            Some("You are Zed.")
        );
        assert!(
            who("Mike", "", true)
                .unwrap()
                .starts_with("You are Mike. Personality: ")
        );
        assert_eq!(whose("Zed", " "), "");
        assert!(whose("", "zed-1").starts_with("This turn belongs to Clarp session zed-1. "));
    }

    #[test]
    fn a_prompt_is_headed_and_read_without_its_head() {
        let prompt = headed("the guidance", Some("You are Zed."), "Hello.");
        assert_eq!(
            prompt,
            "[voice-mode] the guidance\n\nYou are Zed.\n\n--- user message ---\nHello."
        );
        assert_eq!(unheaded(&prompt), "Hello.");
        assert_eq!(unheaded(&format!("\"{prompt}\"")), "Hello.");
        assert_eq!(unheaded("Hello."), "Hello.");
        assert_eq!(
            unheaded("[voice-mode] and no end"),
            "[voice-mode] and no end"
        );
        assert_eq!(unheaded("\""), "\"");
        assert_eq!(unheaded(""), "");
    }

    #[test]
    fn a_level_of_an_agents_own_is_found_by_any_of_its_names() {
        let setting = Humanness::stored(
            Some("7"),
            Some(r#"{"mike": 2, " Zed-01 ": 0, "x": 11, "y": true}"#),
        );
        assert_eq!(setting.usual, 7);
        assert_eq!(setting.of(&["Mike", "mike-1a2b"]), 2);
        assert_eq!(setting.of(&["Zed", "ZED-01"]), 0);
        assert_eq!(
            setting.of(&["x", "y", ""]),
            7,
            "what is no level is not kept"
        );
        assert_eq!(
            Humanness::stored(Some("many"), Some("[]")),
            Humanness::default()
        );
        assert_eq!(Humanness::stored(Some("99"), None).usual, 10);
        let (usual, of_agents) = setting.kept();
        assert_eq!(
            (usual.as_str(), of_agents.as_str()),
            ("7", r#"{"mike":2,"zed-01":0}"#)
        );
        assert_eq!(Humanness::stored(Some(&usual), Some(&of_agents)), setting);
    }

    #[test]
    fn a_moved_answer_keeps_its_tool_blocks_whole_where_a_restored_one_is_cut() {
        let answer = format!(
            "Looked.\n\n[Tool call: Read]\nResult:\n> {}",
            "a".repeat(9_000)
        );
        let said = [(true, "Read it."), (false, answer.as_str())];
        let moved = carried("Codex", "Claude Code", &said, "Next?");
        assert!(moved.contains(&answer), "carried whole");
        assert!(moved.contains("moved from Claude Code to Codex"));
        assert!(moved.ends_with("\n\nNext?"));
        let kept = restored("Codex", &said, "Next?");
        assert!(
            !kept.contains(&answer),
            "a restored one keeps both ends of 4,000 signs"
        );
    }

    #[test]
    fn a_carried_opening_keeps_its_head_whole_and_the_newest_within_its_room() {
        let older = "o".repeat(30_000);
        let newer = "n".repeat(30_000);
        let said = [(true, older.as_str()), (false, newer.as_str())];
        let head = format!("[Clarp: summary]\n{}", "s".repeat(20_000));
        let opening =
            carried_opening("Antigravity", "Claude Code", Some(&head), &said, 40_000).unwrap();
        assert!(opening.starts_with(RESTORED_OPEN));
        assert!(opening.ends_with(RESTORED_CLOSE));
        assert!(opening.contains(&head), "the head is never cut");
        let head_at = opening.find("[Clarp: summary]").unwrap();
        // The newest fits beside the head; the older does not. Each is cut to both its ends.
        assert!(opening.contains("Assistant: nnn"));
        assert!(!opening.contains("User: ooo"));
        assert!(head_at < opening.find("Assistant: ").unwrap());
        assert_eq!(
            opened(Some(&opening), "Next?"),
            format!("{opening}\n\nNext?")
        );
        assert_eq!(opened(None, "Next?"), "Next?");
        assert_eq!(carried_opening("A", "B", None, &[], 60_000), None);
    }

    #[test]
    fn turn_includes_intention_note_only_when_captured() {
        assert_eq!(intention_note(""), "");
        assert_eq!(intention_note("   "), "");

        let plain = Turn {
            persona: "Mike".to_string(),
            spoken: None,
            call: None,
            text_ack: false,
            intention: None,
            ..Turn::default()
        };
        assert_eq!(plain.beside("mike"), beside("Mike", "mike", None));
        assert_eq!(plain.at_head("mike"), at_head("Mike", "mike", None));
        assert!(!plain.beside("mike").contains("[Intention captured:"));
        assert!(!plain.at_head("mike").contains("[Intention captured:"));

        let blank = Turn {
            intention: Some("   ".to_string()),
            ..plain.clone()
        };
        assert_eq!(blank.beside("mike"), plain.beside("mike"));
        assert_eq!(blank.at_head("mike"), plain.at_head("mike"));

        let captured = Turn {
            intention: Some("int-abc123".to_string()),
            ..plain
        };
        for rendered in [captured.beside("mike"), captured.at_head("mike")] {
            assert!(
                rendered.contains("[Intention captured: int-abc123]"),
                "{rendered}"
            );
            assert!(
                rendered.contains("clarp-admin intention checkpoint int-abc123 --status active"),
                "{rendered}"
            );
            assert!(
                rendered.contains("clarp-admin intention complete int-abc123 --evidence-kind"),
                "{rendered}"
            );
            assert!(
                rendered.contains("clarp-admin intention dismiss int-abc123"),
                "{rendered}"
            );
        }

        let in_voice_call = Turn {
            call: Some("[Group call] You are Mike.".to_string()),
            ..captured
        };
        let rendered = in_voice_call.beside("mike");
        assert!(rendered.contains("[Intention captured: int-abc123]"));
        assert!(rendered.ends_with("\n\n[Group call] You are Mike."));
    }

    #[test]
    fn primed_turn_omits_static_boilerplate_and_suppresses_empty_head() {
        let turn1 = Turn {
            persona: "Mike".to_string(),
            ..Turn::default()
        };
        let t1_beside = turn1.beside("mike-1234");
        let t1_head = turn1.at_head("mike-1234");
        assert!(t1_beside.starts_with("You are running inside Clarp."));
        assert!(t1_beside.contains("This turn belongs to Mike (Clarp session mike-1234)."));
        assert_eq!(t1_beside, t1_head);

        // Primed plain text turn: zero repeated guidance or whose, zero wrapper.
        let turn2 = Turn {
            persona: "Mike".to_string(),
            include_guidance: false,
            include_whose: false,
            ..Turn::default()
        };
        assert_eq!(turn2.beside("mike-1234"), "");
        assert_eq!(turn2.at_head("mike-1234"), "");
        assert_eq!(
            headed(&turn2.at_head("mike-1234"), None, "Hello."),
            "Hello."
        );

        // 30-turn plain text conversation saves >95% of boilerplate bytes.
        let old_30 = t1_beside.len() * 30;
        let new_30 = t1_beside.len() + turn2.beside("mike-1234").len() * 29;
        assert!(
            new_30 * 4 <= old_30,
            "expected >=75% reduction: old={old_30}, new={new_30}"
        );

        // Persona rename on a primed session emits only `whose` without repeating `guidance`.
        let renamed = Turn {
            persona: "Michael".to_string(),
            include_guidance: false,
            include_whose: true,
            ..Turn::default()
        };
        let renamed_beside = renamed.beside("mike-1234");
        assert!(!renamed_beside.contains("You are running inside Clarp."));
        assert!(
            renamed_beside.starts_with("This turn belongs to Michael (Clarp session mike-1234).")
        );

        // Primed voice turn emits voice directives cleanly without repeated guidance/whose.
        let voice = Turn {
            persona: "Mike".to_string(),
            spoken: Some(Sound::default()),
            include_guidance: false,
            include_whose: false,
            ..Turn::default()
        };
        let voice_beside = voice.beside("mike-1234");
        assert!(!voice_beside.contains("You are running inside Clarp."));
        assert!(!voice_beside.contains("This turn belongs to"));
        assert!(voice_beside.starts_with("This turn arrived via the user's phone over voice."));
        assert!(voice_beside.contains("<speak>"));
        let voice_head = voice.at_head("mike-1234");
        assert!(!voice_head.contains("You are running inside Clarp."));
        assert!(!voice_head.contains("This turn belongs to"));
        assert!(voice_head.starts_with("This reply is read aloud over text-to-speech:"));

        // Primed turn with dynamic directives only has no leading blank lines.
        let with_intention = Turn {
            persona: "Mike".to_string(),
            intention: Some("int-xyz".to_string()),
            include_guidance: false,
            include_whose: false,
            ..Turn::default()
        };
        assert!(
            with_intention
                .beside("mike-1234")
                .starts_with("[Intention captured: int-xyz]")
        );

        let with_call = Turn {
            persona: "Mike".to_string(),
            call: Some("[Group call] You are Mike.".to_string()),
            include_guidance: false,
            include_whose: false,
            ..Turn::default()
        };
        assert_eq!(with_call.beside("mike-1234"), "[Group call] You are Mike.");

        let with_ack = Turn {
            persona: "Mike".to_string(),
            text_ack: true,
            include_guidance: false,
            include_whose: false,
            ..Turn::default()
        };
        let ack_text = with_ack.beside("mike-1234");
        assert!(!ack_text.starts_with('\n'));
        assert!(ack_text.contains(
            "Otherwise, before any other tool, use `clarp-admin tell-user --from mike-1234"
        ));
    }
}
