//! Pure headless presenter for the global cross-agent Artifacts Library surface.

use chrono::{DateTime, Utc};
use clarp_core::json::{self, Object};
use clarp_core::tr;
use serde_json::Value;

use crate::artifact_panel::{is_image_file_artifact, is_pdf_artifact};
use crate::artifacts::{card_label, is_report};
use crate::intentions::format_relative_stamp;
use crate::ports::{ArtifactsLibraryDataPort, Presenter};
use crate::processes::status_word;
use crate::updates::updates_listed;

// i18n-screen: artifacts_library

/// Category filter chips on the global Artifacts Library surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ArtifactFilter {
    #[default]
    All,
    Reports,
    Plans,
    Decisions,
    Media,
    Files,
}

impl ArtifactFilter {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "reports" => Self::Reports,
            "plans" | "plans_forms" | "forms" => Self::Plans,
            "decisions" => Self::Decisions,
            "media" => Self::Media,
            "files" => Self::Files,
            _ => Self::All,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Reports => "reports",
            Self::Plans => "plans",
            Self::Decisions => "decisions",
            Self::Media => "media",
            Self::Files => "files",
        }
    }
}

/// View-model for one artifact row/card in the global Artifacts Library.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactLibraryItemVm {
    pub id: String,
    pub kind: String,
    pub raw_kind: String,
    pub category: String,
    pub tone: String,
    pub title: String,
    pub summary: String,
    pub agent_name: String,
    pub session: String,
    pub updated_label: String,
    pub outcome: String,
    pub failed: bool,
    pub progress: String,
    pub can_open: bool,
    pub can_delete: bool,
    pub confirm_delete: bool,
    pub deleting: bool,
}

/// View-model for the full global Artifacts Library surface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactLibrarySurfaceVm {
    pub items: Vec<ArtifactLibraryItemVm>,
    pub filter: String,
    pub query: String,
    pub total_count: i32,
    pub count_all: i32,
    pub count_reports: i32,
    pub count_plans: i32,
    pub count_decisions: i32,
    pub count_media: i32,
    pub count_files: i32,
    pub loading: bool,
    pub error: String,
}

/// Stateless presenter projecting [`ArtifactLibrarySurfaceVm`] from an [`ArtifactsLibraryDataPort`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ArtifactsLibraryPresenter;

impl<'a, P: ArtifactsLibraryDataPort + ?Sized>
    Presenter<(&'a P, ArtifactFilter, &'a str, Option<&'a str>, DateTime<Utc>), ArtifactLibrarySurfaceVm>
    for ArtifactsLibraryPresenter
{
    fn project(
        &self,
        (port, filter, query, armed_delete, now): (
            &'a P,
            ArtifactFilter,
            &'a str,
            Option<&'a str>,
            DateTime<Utc>,
        ),
    ) -> ArtifactLibrarySurfaceVm {
        project_artifacts_library(port, filter, query, armed_delete, now)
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

fn html_form_is_report(artifact: &Object) -> bool {
    let val = Value::Object(artifact.clone());
    if is_report(&val) {
        return true;
    }
    artifact.get("mode").and_then(Value::as_str) == Some("report")
        || artifact
            .get("payload")
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            == Some("report")
}

fn is_media_file(artifact: &Object) -> bool {
    let mime = text(artifact, "mime_type").to_ascii_lowercase();
    if mime.starts_with("image/") || mime.starts_with("video/") || mime.starts_with("audio/") {
        return true;
    }
    let val = Value::Object(artifact.clone());
    is_image_file_artifact(&val)
}

/// Classifies an artifact into one of the five specific filter buckets
/// (`Reports`, `Plans`, `Decisions`, `Media`, `Files`).
pub fn classify_artifact(artifact: &Object) -> ArtifactFilter {
    let raw_kind = text(artifact, "type");
    match raw_kind.as_str() {
        "decision" | "question" => ArtifactFilter::Decisions,
        "video" | "audio" | "story" | "podcast" | "image" => ArtifactFilter::Media,
        "file" => {
            if is_media_file(artifact) {
                ArtifactFilter::Media
            } else {
                ArtifactFilter::Files
            }
        }
        "directory" => ArtifactFilter::Files,
        "plan" | "render_spec" | "countdown" | "goal" => ArtifactFilter::Plans,
        "html_form" => {
            if html_form_is_report(artifact) {
                ArtifactFilter::Reports
            } else {
                ArtifactFilter::Plans
            }
        }
        "report" | "document" | "research" | "data" | "code_change" | "release" => {
            ArtifactFilter::Reports
        }
        _ => {
            if clarp_core::text::artifact_is_viewable_report(artifact) {
                ArtifactFilter::Reports
            } else {
                ArtifactFilter::Files
            }
        }
    }
}

/// Extracts an artifact's best timestamp in epoch milliseconds (`updated_at`
/// falling back to `created_at`), supporting integer ms, integer seconds, and
/// RFC3339 strings.
pub fn artifact_timestamp_ms(artifact: &Object) -> i64 {
    for key in ["updated_at", "created_at"] {
        let Some(value) = artifact.get(key) else {
            continue;
        };
        if let Some(n) = value
            .as_i64()
            .or_else(|| value.as_f64().map(|f| f as i64))
            .filter(|&n| n > 0)
        {
            return if n < 10_000_000_000 { n * 1000 } else { n };
        }
        if let Some(s) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return dt.timestamp_millis();
            }
            if let Ok(n) = s.parse::<i64>()
                && n > 0
            {
                return if n < 10_000_000_000 { n * 1000 } else { n };
            }
        }
    }
    0
}

fn kind_display(artifact: &Object, raw_kind: &str) -> String {
    let val = Value::Object(artifact.clone());
    if is_pdf_artifact(&val) {
        return "PDF".to_owned();
    }
    if is_image_file_artifact(&val) {
        // i18n: Artifacts Library, card kind pill for an image file (small capitals)
        return tr!("IMAGE");
    }
    if raw_kind == "html_form" && html_form_is_report(artifact) {
        return card_label("report");
    }
    card_label(raw_kind)
}

fn category_tone(category: ArtifactFilter, failed: bool) -> &'static str {
    if failed {
        return "danger";
    }
    match category {
        ArtifactFilter::Reports => "accent",
        ArtifactFilter::Plans => "success",
        ArtifactFilter::Decisions => "warning",
        ArtifactFilter::Media => "accent",
        ArtifactFilter::Files | ArtifactFilter::All => "muted",
    }
}

fn resolve_agent_name(port: &(impl ArtifactsLibraryDataPort + ?Sized), artifact: &Object, session: &str) -> String {
    let explicit = text(artifact, "agent_name");
    if !explicit.is_empty() {
        return explicit;
    }
    if !session.is_empty() {
        let name = port.chat_name(session);
        if !name.is_empty() {
            return name;
        }
        return session.to_owned();
    }
    String::new()
}

fn matches_query(item: &ArtifactLibraryItemVm, file_name: &str, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let haystacks = [
        item.title.to_ascii_lowercase(),
        item.summary.to_ascii_lowercase(),
        item.agent_name.to_ascii_lowercase(),
        item.session.to_ascii_lowercase(),
        item.kind.to_ascii_lowercase(),
        item.raw_kind.to_ascii_lowercase(),
        file_name.to_ascii_lowercase(),
    ];
    tokens
        .iter()
        .all(|tok| haystacks.iter().any(|field| field.contains(tok.as_str())))
}

fn project_item(
    port: &(impl ArtifactsLibraryDataPort + ?Sized),
    artifact: &Object,
    category: ArtifactFilter,
    armed_delete: Option<&str>,
    now: DateTime<Utc>,
) -> ArtifactLibraryItemVm {
    let raw_kind = first(artifact, &["type"], "item");
    let outcome_raw = first(artifact, &["conclusion", "status"], "");
    let failed = matches!(
        outcome_raw.as_str(),
        "failed" | "failure" | "timed_out" | "action_required"
    );
    let outcome = match outcome_raw.as_str() {
        "" | "ready" | "completed" | "published" | "unknown" => String::new(),
        // i18n: Artifacts Library, successful artifact outcome label
        "success" => tr!("Successful"),
        // i18n: Artifacts Library, failed artifact outcome label
        "failure" => tr!("Failed"),
        other => status_word(other),
    };
    let plan = json::object(artifact, "plan");
    let count = |obj: &Object, key: &str| json::js_number(obj.get(key)).max(0.0) as i64;
    let (total, completed) = if raw_kind == "plan" {
        (count(&plan, "total_count"), count(&plan, "completed_count"))
    } else {
        (
            count(artifact, "total_steps"),
            count(artifact, "completed_steps"),
        )
    };
    let progress = match raw_kind.as_str() {
        // i18n: Artifacts Library, plan progress text; {0} finished, {1} total
        "plan" if total > 0 => tr!("{0} / {1} completed", completed, total),
        // i18n: Artifacts Library, plan status when steps are underway
        "plan" if outcome_raw == "active" => tr!("In progress"),
        _ => String::new(),
    };
    let id = text(artifact, "artifact_id");
    let session = text(artifact, "session");
    let agent_name = resolve_agent_name(port, artifact, &session);
    let title = if raw_kind == "file" {
        // i18n: Artifacts Library, fallback card title when an artifact has none
        first(artifact, &["file_name", "title"], &tr!("Artifact"))
    } else {
        // i18n: Artifacts Library, fallback card title when an artifact has none
        first(artifact, &["title", "file_name"], &tr!("Artifact"))
    };
    let summary = first(artifact, &["summary", "question"], "");
    let ts = artifact_timestamp_ms(artifact);
    let updated_label = format_relative_stamp(ts, now);
    let can_delete = !id.is_empty() && !matches!(raw_kind.as_str(), "decision" | "question");
    let confirm_delete = armed_delete == Some(id.as_str());
    let deleting = port.update_action_pending("artifact-discard", &id);
    let can_open = !id.is_empty()
        && (port.artifact_is_viewable_report(artifact)
            || matches!(
                raw_kind.as_str(),
                "html_form"
                    | "plan"
                    | "file"
                    | "video"
                    | "audio"
                    | "image"
                    | "story"
                    | "directory"
                    | "code_change"
                    | "data"
                    | "release"
                    | "document"
                    | "research"
                    | "report"
                    | "render_spec"
                    | "decision"
                    | "question"
            ));

    ArtifactLibraryItemVm {
        id,
        kind: kind_display(artifact, &raw_kind),
        raw_kind,
        category: category.as_str().to_owned(),
        tone: category_tone(category, failed).to_owned(),
        title,
        summary,
        agent_name,
        session,
        updated_label,
        outcome,
        failed,
        progress,
        can_open,
        can_delete,
        confirm_delete,
        deleting,
    }
}

/// Projects the full cross-agent Artifacts Library surface: classifies items,
/// sorts newest first (breaking ties by original feed order), computes per-chip
/// counts, and filters by search query and active category chip.
pub fn project_artifacts_library(
    port: &(impl ArtifactsLibraryDataPort + ?Sized),
    filter: ArtifactFilter,
    query: &str,
    armed_delete: Option<&str>,
    now: DateTime<Utc>,
) -> ArtifactLibrarySurfaceVm {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|t| !t.is_empty())
        .collect();

    let mut ordered: Vec<(i64, usize, &Object)> = updates_listed(port.update_artifacts())
        .enumerate()
        .map(|(idx, artifact)| (artifact_timestamp_ms(artifact), idx, artifact))
        .collect();
    ordered.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let total_count = ordered.len() as i32;
    let mut count_all = 0;
    let mut count_reports = 0;
    let mut count_plans = 0;
    let mut count_decisions = 0;
    let mut count_media = 0;
    let mut count_files = 0;
    let mut items = Vec::new();

    for (_, _, artifact) in ordered {
        let category = classify_artifact(artifact);
        let vm = project_item(port, artifact, category, armed_delete, now);
        let file_name = text(artifact, "file_name");
        if !matches_query(&vm, &file_name, &tokens) {
            continue;
        }
        count_all += 1;
        match category {
            ArtifactFilter::Reports => count_reports += 1,
            ArtifactFilter::Plans => count_plans += 1,
            ArtifactFilter::Decisions => count_decisions += 1,
            ArtifactFilter::Media => count_media += 1,
            ArtifactFilter::Files => count_files += 1,
            ArtifactFilter::All => {}
        }
        if filter == ArtifactFilter::All || filter == category {
            items.push(vm);
        }
    }

    ArtifactLibrarySurfaceVm {
        items,
        filter: filter.as_str().to_owned(),
        query: query.to_owned(),
        total_count,
        count_all,
        count_reports,
        count_plans,
        count_decisions,
        count_media,
        count_files,
        loading: port.updates_loading(),
        error: port.updates_error().to_owned(),
    }
}
