//! `clarp-admin transcription agent [--session SESSION] [--language CODES] [--engines
//! ENGINES]`: shows or sets how one agent is heard, its own language (one code, or up to
//! three the speaker moves between) and its own engines in the order they are tried (issue
//! 764). With no session, the agent that calls. `default` takes the agent's own setting away,
//! so it is heard like every agent of this Host.
//!
//! The change is the one an app makes with `POST /transcription-providers`, through the same
//! rules and the same words of refusal; an agent may set another agent's hearing as it may set
//! its model (`clarp-admin model --session`). The entry is kept under the agent's session, and
//! the Host keeps it under the agent's id beside it.

use axum::body::Bytes;
use axum::extract::State;
use clarp_backend::SESSION_ENV;
use clarp_kernel::languages;
use clarp_kernel::said::Who;
use serde_json::{Map, Value, json};

use crate::artifact_tool::parse;
use crate::edge::App;
use crate::fleet::Member;
use crate::tools::{ToolAnswer, ToolCall};

pub(crate) const USAGE: &str = "usage: clarp-admin transcription agent [-h] [--session SESSION] \
     [--language LANGUAGE] [--engines ENGINES]";
const DISCOVER_USAGE: &str = "usage: clarp-admin transcription discover [-h] [--json]";

pub(crate) async fn discover(app: &App, args: &[String]) -> ToolAnswer {
    let parsed = match parse(args, &[], &["--json"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => {
            return ToolAnswer::said(
                2,
                format!("{DISCOVER_USAGE}\nclarp-admin transcription discover: error: {why}"),
            );
        }
    };
    if let Some(extra) = parsed.positional.first() {
        return ToolAnswer::said(
            2,
            format!(
                "{DISCOVER_USAGE}\nclarp-admin transcription discover: error: unrecognized arguments: {extra}"
            ),
        );
    }
    let report = super::discover::discover_for_app(app).await;
    if parsed.flags.contains("--json") {
        return match serde_json::to_string_pretty(&report) {
            Ok(text) => ToolAnswer::printed(0, text),
            Err(error) => ToolAnswer::said(1, format!("clarp-admin transcription discover: {error}")),
        };
    }
    ToolAnswer::printed(0, format_discovery_report(&report))
}

pub(crate) fn format_discovery_report(report: &clarp_heard::DiscoveryReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Speech-to-text providers ({} ready, {} detected of {} in catalog):",
        report.ready_count, report.detected_count, report.catalog_size
    );
    if let Some(rec) = &report.recommended {
        let engine = rec.clarp_engine_id.as_deref().unwrap_or(&rec.default_model);
        let _ = writeln!(
            out,
            "Recommended: {} [{}] ({})",
            rec.name,
            tier_label(rec.tier),
            engine
        );
    }
    let interesting: Vec<_> = report
        .providers
        .iter()
        .filter(|p| p.detected || p.recommended || p.one_click_installable)
        .collect();
    for provider in &interesting {
        let mark = if provider.recommended { "*" } else { " " };
        let engine = provider
            .clarp_engine_id
            .as_deref()
            .unwrap_or(&provider.default_model);
        let scope = if provider.privacy_local {
            "local"
        } else {
            "cloud"
        };
        let hints = if provider.source_hints.is_empty() {
            String::new()
        } else {
            format!(" ({})", provider.source_hints.join(", "))
        };
        let _ = writeln!(
            out,
            "{mark} {} — {} [{scope}, {engine}]{hints}",
            provider.name,
            tier_label(provider.tier)
        );
    }
    if report.ready_count == 0 {
        out.push_str(
            "\nNo transcription engine is ready yet. Install a local model in Settings -> Voice & Transcription, \
             or set a cloud API key (e.g. DEEPGRAM_API_KEY, ELEVEN_API_KEY, CARTESIA_API_KEY, or OPENAI_API_KEY) \
             in ~/.config/clarp-host/env.",
        );
    }
    out.trim_end().to_owned()
}

fn tier_label(tier: clarp_heard::ReadinessTier) -> &'static str {
    use clarp_heard::ReadinessTier;
    match tier {
        ReadinessTier::LocalReady => "ready (local)",
        ReadinessTier::CloudConfigured => "ready (cloud)",
        ReadinessTier::OsNativeFallback => "ready (OS native)",
        ReadinessTier::OneClickLocalInstall => "installable (1-click local)",
        ReadinessTier::AvailableToConfigure => "available",
    }
}

pub(crate) async fn agent(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let valued = ["--session", "--language", "--engines"];
    let parsed = match parse(args, &valued, &[], &[]) {
        Ok(parsed) => parsed,
        Err(why) => {
            return ToolAnswer::said(
                2,
                format!("{USAGE}\nclarp-admin transcription agent: error: {why}"),
            );
        }
    };
    let own = call.env.get(SESSION_ENV).map_or("", String::as_str);
    let session = parsed.option("--session").unwrap_or(own).trim().to_string();
    if session.is_empty() {
        return ToolAnswer::said(
            1,
            "no session: pass --session (CLAUDE_PWA_SESSION is unset)",
        );
    }
    let Some(member) = app.member(&session) else {
        return ToolAnswer::said(1, format!("no such agent session: {session}"));
    };
    let mut change = Map::new();
    for (option, key) in [
        ("--language", "agent_languages"),
        ("--engines", "agent_engines"),
    ] {
        if let Some(said) = parsed.option(option) {
            change.insert(key.to_string(), entry(app, &member, said.trim()));
        }
    }
    let changed = !change.is_empty();
    if changed {
        let body = Bytes::from(Value::Object(change).to_string());
        if let Err(refused) = super::set_providers(State(app.clone()), body).await {
            return ToolAnswer::said(
                1,
                format!(
                    "transcription change refused (HTTP {}): {}",
                    refused.status().as_u16(),
                    refused.message()
                ),
            );
        }
    }
    let mut shown = heard_as(app, &member);
    if changed {
        shown["applies"] = json!("next clip");
    }
    match serde_json::to_string_pretty(&shown) {
        Ok(text) => ToolAnswer::printed(0, text),
        Err(error) => ToolAnswer::said(1, format!("clarp-admin transcription: {error}")),
    }
}

/// One agent's part of a change: its value under its session, or, for `default`, nothing
/// under its session and under its persona too where no other agent of this Host is called
/// so (an app may have kept it there), so that nothing of its own is left.
fn entry(app: &App, member: &Member, said: &str) -> Value {
    let record = &member.record;
    let persona = record.persona.trim().to_lowercase();
    let directory = app.fleet.directory();
    let shared = directory.members.iter().any(|other| {
        other.record.agent_id != record.agent_id
            && other.record.persona.trim().to_lowercase() == persona
    });
    clarp_heard::build_agent_hearing_entry(&record.session, &record.persona, shared, said)
}

/// How the agent is heard now: its language and engines, whether each is its own, and the
/// Host's, which it is heard by where it has none of its own.
fn heard_as(app: &App, member: &Member) -> Value {
    let directory = app.fleet.directory();
    let record = &member.record;
    let who = Who {
        agent_id: &record.agent_id,
        name: &record.persona,
        persona: &record.persona,
        session: &record.session,
    };
    let spoken = languages::languages(directory.setting(languages::AGENT_LANGUAGES_KEY));
    let engines = languages::stored(directory.setting(languages::AGENT_ENGINES_KEY));
    let own_language = languages::of_agent(&spoken, who);
    let own_engines = languages::of_agent(&engines, who).map(languages::engines);
    let host_language = languages::selected(
        directory.setting(languages::LANGUAGE_KEY),
        &app.ears.language,
    );
    clarp_heard::build_heard_as_view(
        &record.session,
        &record.agent_id,
        own_language,
        own_engines,
        &host_language,
        &app.ears.default_engine(&directory),
    )
}

#[cfg(test)]
mod tests {
    use clarp_heard::{ProbeSignal, SignalKind, rank_discovered_providers};

    use super::format_discovery_report;

    #[test]
    fn discovery_formatter_shows_guidance_when_no_provider_is_ready() {
        let report = rank_discovered_providers(&[]);
        let rendered = format_discovery_report(&report);
        assert!(rendered.contains("0 ready"));
        assert!(rendered.contains("faster-whisper"));
        assert!(rendered.contains("No transcription engine is ready yet"));
        assert!(rendered.contains("DEEPGRAM_API_KEY"));
    }

    #[test]
    fn discovery_formatter_highlights_ready_local_and_cloud_providers() {
        let report = rank_discovered_providers(&[
            ProbeSignal::present("deepgram", SignalKind::CloudApiKeyPresent, "env:DEEPGRAM_API_KEY"),
            ProbeSignal::present(
                "faster-whisper",
                SignalKind::ManagedLocalModel,
                "host:own_worker",
            ),
        ]);
        let rendered = format_discovery_report(&report);
        assert!(rendered.contains("2 ready"));
        assert!(rendered.contains("Recommended: faster-whisper [ready (local)]"));
        assert!(rendered.contains("Deepgram Nova-3"));
        assert!(rendered.contains("env:DEEPGRAM_API_KEY"));
        assert!(!rendered.contains("No transcription engine is ready yet"));
    }
}
