//! Pure headless presenter for the Updates surface and Report HTML/Markdown projection.

use clarp_core::json::{self, Object};
use clarp_core::tr;
use serde_json::Value;

use crate::artifacts::card_label;
use crate::ports::{Presenter, UpdatesDataPort};
use crate::processes::{is_active_job, status_word};

// i18n-screen: updates

pub type ReportCacheKey = (String, bool, u64, usize);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportFingerprint {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub kind: String,
    pub html: bool,
    pub raw_source: String,
    pub body: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttentionVm {
    pub id: String,
    pub pending: bool,
    pub title: String,
    pub question: String,
    pub context: String,
    pub meta: String,
    pub no_label: String,
    pub yes_label: String,
    pub revision: i32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpdateJobVm {
    pub id: String,
    pub pending: bool,
    pub title: String,
    pub detail: String,
    pub active: bool,
    pub failed: bool,
    pub status: String,
    pub progress: f32,
    pub can_cancel: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateArtifactVm {
    pub id: String,
    pub kind: String,
    pub failed: bool,
    pub outcome: String,
    pub title: String,
    pub summary: String,
    pub progress: String,
    pub countdown: String,
    pub readable: bool,
    pub session: String,
    pub form: bool,
    pub can_delete: bool,
    pub confirm_delete: bool,
    pub deleting: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoryBubbleVm {
    pub session: String,
    pub name: String,
    pub initial: String,
    pub unseen: bool,
    pub count: i32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpdatesSurfaceVm {
    pub attention_count: i32,
    pub stories: Vec<StoryBubbleVm>,
    pub attention: Vec<AttentionVm>,
    pub jobs: Vec<UpdateJobVm>,
    pub artifacts: Vec<UpdateArtifactVm>,
    pub loading: bool,
    pub error: String,
}

/// Stateless presenter projecting [`UpdatesSurfaceVm`] from an [`UpdatesDataPort`].
#[derive(Debug, Default, Clone, Copy)]
pub struct UpdatesPresenter;

impl<'a, P: UpdatesDataPort + ?Sized> Presenter<(&'a P, Option<&'a str>), UpdatesSurfaceVm>
    for UpdatesPresenter
{
    fn project(&self, (port, armed_delete): (&'a P, Option<&'a str>)) -> UpdatesSurfaceVm {
        project_updates_surface(port, armed_delete)
    }
}

fn text(object: &Object, key: &str) -> String {
    json::js_string(object.get(key))
}

fn first(object: &Object, keys: &[&str], fallback: &str) -> String {
    keys.iter()
        .map(|k| text(object, k))
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

pub fn report_cache_key(id: &str, convert_html: bool, body: &str) -> ReportCacheKey {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    (id.to_owned(), convert_html, hasher.finish(), body.len())
}

/// The artifacts the Updates surface lists. CI runs stay in their chat.
pub fn updates_listed(values: &[Value]) -> impl Iterator<Item = &Object> {
    values
        .iter()
        .filter_map(Value::as_object)
        .filter(|artifact| text(artifact, "type") != "workflow_run")
}

/// The web links of a Markdown body, in order, once each.
pub fn extract_markdown_links(markdown: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for (at, _) in markdown.match_indices("](") {
        let rest = &markdown[at + 2..];
        let Some(end) = rest.find(')') else { continue };
        let url = rest[..end].trim();
        if (url.starts_with("https://") || url.starts_with("http://"))
            && !found.iter().any(|f| f == url)
        {
            found.push(url.to_owned());
        }
    }
    found
}

pub fn project_attention(port: &(impl UpdatesDataPort + ?Sized), item: &Object) -> AttentionVm {
    let id = text(item, "decision_id");
    AttentionVm {
        pending: port.update_action_pending("decision", &id),
        // i18n: updates, a decision without a title (noun)
        title: first(item, &["title"], &tr!("Decision")),
        question: first(item, &["question", "summary"], ""),
        context: text(item, "context"),
        meta: match text(item, "host") {
            host if host.is_empty()
                && clarp_core::all_hosts::is_peer_session(&text(item, "session")) =>
            {
                text(item, "agent_name")
            }
            host if host.is_empty() => {
                format!("{}  ·  {}", text(item, "agent_name"), text(item, "session"))
            }
            host => format!("{}  ·  {host}", text(item, "agent_name")),
        },
        // i18n: decision card, answer button that declines, when the agent names none
        no_label: first(item, &["no_label"], &tr!("answer" => "No")),
        // i18n: decision card, answer button that approves, when the agent names none
        yes_label: first(item, &["yes_label"], &tr!("answer" => "Yes")),
        revision: json::js_number(item.get("revision")) as i32,
        id,
    }
}

pub fn project_update_job(port: &(impl UpdatesDataPort + ?Sized), job: &Object) -> UpdateJobVm {
    let id = text(job, "job_id");
    let status = text(job, "status");
    UpdateJobVm {
        pending: port.update_action_pending("job", &id),
        // i18n: chat list and processes, title of a background job that has none of its own (noun)
        title: first(job, &["title", "kind"], &tr!("Background job")),
        detail: text(job, "detail"),
        active: is_active_job(&status),
        failed: status == "failed",
        status: status_word(&status).to_uppercase(),
        progress: port.background_job_progress(job) as f32,
        can_cancel: job.get("can_cancel") != Some(&Value::Bool(false)),
        id,
    }
}

pub fn project_update_artifact(
    port: &(impl UpdatesDataPort + ?Sized),
    artifact: &Object,
    armed_delete: Option<&str>,
) -> UpdateArtifactVm {
    let kind = first(artifact, &["type"], "item");
    let outcome = first(artifact, &["conclusion", "status"], "unknown");
    let plan = json::object(artifact, "plan");
    let count = |object: &Object, key: &str| json::js_number(object.get(key)).max(0.0) as i64;
    let (total, completed) = if kind == "plan" {
        (count(&plan, "total_count"), count(&plan, "completed_count"))
    } else {
        (
            count(artifact, "total_steps"),
            count(artifact, "completed_steps"),
        )
    };
    let progress = match kind.as_str() {
        // i18n: plan or workflow card: steps finished of all; {0} finished, {1} in all
        "plan" | "workflow_run" if total > 0 => tr!("{0} / {1} completed", completed, total),
        // i18n: plan or workflow card: work under way
        "plan" | "workflow_run" if outcome == "active" => tr!("In progress"),
        _ => String::new(),
    };
    let countdown = if kind == "countdown" {
        let zone = text(artifact, "time_zone");
        let at = match chrono::DateTime::parse_from_rfc3339(&text(artifact, "target_at")) {
            Ok(target) => {
                let tag = clarp_core::i18n::current();
                let (day, time) = (
                    clarp_core::i18n::format::date(tag, target.date_naive()),
                    clarp_core::i18n::format::time(
                        tag,
                        target.time(),
                        clarp_core::i18n::format::Clock::H24,
                    ),
                );
                // i18n: countdown card, the target as a date and time ("Nov 26, 2026 at 14:05"); {0} is the date, {1} the time
                tr!("{0} at {1}", day, time)
            }
            Err(_) => text(artifact, "target_at"),
        };
        if zone.is_empty() {
            at
        } else {
            format!("{at} · {zone}")
        }
    } else {
        String::new()
    };
    let artifact_id = text(artifact, "artifact_id");
    let can_delete = !artifact_id.is_empty() && !matches!(kind.as_str(), "decision" | "question");
    let confirm_delete = armed_delete == Some(artifact_id.as_str());
    let deleting = port.update_action_pending("artifact-discard", &artifact_id);
    UpdateArtifactVm {
        id: artifact_id,
        kind: card_label(&kind),
        failed: matches!(
            outcome.as_str(),
            "failed" | "failure" | "timed_out" | "action_required"
        ),
        outcome: match outcome.as_str() {
            // i18n: updates, a successful artifact outcome
            "success" => tr!("Successful"),
            // i18n: updates, a failed artifact outcome
            "failure" => tr!("Failed"),
            other => status_word(other),
        },
        // i18n: Updates, default title for a shared item without its own name
        title: first(artifact, &["file_name", "title"], &tr!("Artifact")),
        summary: text(artifact, "summary"),
        progress,
        countdown,
        readable: port.artifact_is_viewable_report(artifact),
        session: text(artifact, "session"),
        form: kind == "html_form",
        can_delete,
        confirm_delete,
        deleting,
    }
}

pub fn project_updates_surface(
    port: &(impl UpdatesDataPort + ?Sized),
    armed_delete: Option<&str>,
) -> UpdatesSurfaceVm {
    let stories = port
        .story_groups()
        .into_iter()
        .map(|g| StoryBubbleVm {
            initial: crate::profile::initial_of(&g.agent_name),
            session: g.session,
            name: g.agent_name,
            unseen: g.unseen_count > 0,
            count: g.slides.len() as i32,
        })
        .collect();
    let attention = port
        .attention_items()
        .iter()
        .filter_map(Value::as_object)
        .map(|item| project_attention(port, item))
        .collect();
    let jobs = port
        .background_jobs()
        .iter()
        .filter_map(Value::as_object)
        .map(|job| project_update_job(port, job))
        .collect();
    let artifacts = updates_listed(port.update_artifacts())
        .map(|artifact| project_update_artifact(port, artifact, armed_delete))
        .collect();
    UpdatesSurfaceVm {
        attention_count: port.attention_count() as i32,
        stories,
        attention,
        jobs,
        artifacts,
        loading: port.updates_loading(),
        error: port.updates_error().to_owned(),
    }
}

/// Sanitized report HTML as Markdown: headings, paragraphs, lists, emphasis,
/// code and links survive; scripts, styles and everything else become plain text.
pub fn html_markdown(html: &str) -> String {
    fn attribute(tag: &str, name: &str) -> String {
        let lower = tag.to_ascii_lowercase();
        let Some(at) = lower.find(&format!("{name}=")) else {
            return String::new();
        };
        let value = tag[at + name.len() + 1..].trim_start();
        match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or_default().to_owned(),
            _ => value
                .split(|c: char| c.is_whitespace() || c == '>')
                .next()
                .unwrap_or_default()
                .to_owned(),
        }
    }
    fn decode(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('&') {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            let end = tail.find(';').filter(|&e| e <= 10);
            let entity = end.map(|e| &tail[1..e]).unwrap_or_default();
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ => entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            match (decoded, end) {
                (Some(c), Some(e)) => {
                    out.push(c);
                    rest = &tail[e + 1..];
                }
                _ => {
                    out.push('&');
                    rest = &tail[1..];
                }
            }
        }
        out + rest
    }
    let mut out = String::new();
    let mut rest = html;
    let mut skip: Option<String> = None;
    let mut pre = false;
    let mut links: Vec<String> = Vec::new();
    loop {
        let (text, next) = match rest.find('<') {
            Some(at) => (&rest[..at], Some(at)),
            None => (rest, None),
        };
        if skip.is_none() {
            let text = decode(text);
            if pre {
                out.push_str(&text);
            } else {
                let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !collapsed.is_empty() {
                    if text.starts_with(char::is_whitespace) && !out.ends_with(char::is_whitespace) {
                        out.push(' ');
                    }
                    out.push_str(&collapsed);
                    if text.ends_with(char::is_whitespace) {
                        out.push(' ');
                    }
                }
            }
        }
        let Some(at) = next else { break };
        let tail = &rest[at..];
        if let Some(comment) = tail.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |e| &comment[e + 3..]);
            continue;
        }
        let Some(end) = tail.find('>') else { break };
        let tag = &tail[1..end];
        rest = &tail[end + 1..];
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if let Some(skipped) = &skip {
            if closing && name == *skipped {
                skip = None;
            }
            continue;
        }
        match name.as_str() {
            "script" | "style" | "head" | "title" | "template" if !closing => skip = Some(name),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                out.push_str("\n\n");
                if !closing {
                    let level = name[1..].parse::<usize>().unwrap_or(1);
                    out.push_str(&"#".repeat(level));
                    out.push(' ');
                }
            }
            "pre" => {
                pre = !closing;
                out.push_str(if closing { "\n```\n\n" } else { "\n\n```\n" });
            }
            "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "table" | "ul"
            | "ol" | "blockquote" | "hr" => out.push_str("\n\n"),
            "br" | "tr" => out.push('\n'),
            "li" if !closing => out.push_str("\n- "),
            "td" | "th" if !closing => out.push(' '),
            "strong" | "b" => out.push_str("**"),
            "em" | "i" => out.push('*'),
            "code" if !pre => out.push('`'),
            "a" if !closing => {
                let href = attribute(tag, "href");
                if !href.is_empty() {
                    out.push('[');
                }
                links.push(href);
            }
            "a" => {
                if let Some(href) = links.pop().filter(|h| !h.is_empty()) {
                    out.push_str(&format!("]({href})"));
                }
            }
            _ => {}
        }
    }
    let mut tidy = String::new();
    let mut blank = true;
    let mut fenced = false;
    for line in out.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        let line = if fenced { line.trim_end() } else { line.trim() };
        if line.is_empty() {
            if !blank {
                tidy.push('\n');
            }
            blank = true;
            continue;
        }
        blank = false;
        tidy.push_str(line);
        tidy.push('\n');
    }
    tidy.trim_end().to_owned()
}
