//! Pure headless presenter for the Clarp Stories viewer overlay.
//!
//! Projects active Story groups/slides into display view-models, computes
//! segment progress fills, classifies keyboard chords, validates media paths,
//! and sanitizes cached video filenames without any Slint dependency.

use clarp_core::stories::{AgentStoryGroup, StorySlide, StoryViewerNavigator};

use crate::artifacts::card_label;
use crate::ports::StoriesDataPort;

/// Keyboard action produced for a chord in the Story viewer overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoryKeyAction {
    Prev,
    Next,
    TogglePause,
    Close,
    UnfocusReply,
    Ignored,
}

/// View-model for the currently visible Story slide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorySlideVm {
    pub session: String,
    pub agent_name: String,
    pub host_label: String,
    pub slide_index: i32,
    pub slide_count: i32,
    pub group_index: i32,
    pub group_count: i32,
    pub title: String,
    pub caption: String,
    pub media_kind: String,
    pub artifact_label: String,
    pub part_label: String,
    pub duration_label: String,
    pub source_url: String,
    pub paused: bool,
}

/// Opens a [`StoryViewerNavigator`] for `session` when the port has active groups for it.
pub fn open_navigator(port: &dyn StoriesDataPort, session: &str) -> Option<StoryViewerNavigator> {
    let groups = port.story_groups();
    if groups.is_empty() || !groups.iter().any(|g| g.session == session) {
        return None;
    }
    Some(StoryViewerNavigator::new(groups, session))
}

/// Classifies a keyboard chord while the Story viewer overlay is open.
pub fn classify_key(chord: &str, reply_focused: bool) -> StoryKeyAction {
    if reply_focused {
        return if chord == "Esc" {
            StoryKeyAction::UnfocusReply
        } else {
            StoryKeyAction::Ignored
        };
    }
    match chord {
        "Left" | "H" => StoryKeyAction::Prev,
        "Right" | "L" => StoryKeyAction::Next,
        "Space" | "P" => StoryKeyAction::TogglePause,
        "Esc" => StoryKeyAction::Close,
        _ => StoryKeyAction::Ignored,
    }
}

/// Computes normalized `0.0..=1.0` fill values for each segment bar in a group.
pub fn segment_fills(slide_count: usize, active_idx: usize, progress: f64) -> Vec<f32> {
    let clamped = progress.clamp(0.0, 1.0) as f32;
    (0..slide_count)
        .map(|idx| {
            if idx < active_idx {
                1.0
            } else if idx > active_idx {
                0.0
            } else {
                clamped
            }
        })
        .collect()
}

/// Advances a segment's progress by `tick_ms` against `duration_secs` (clamped >= 1s).
/// Returns `(next_progress, reached_end)`.
pub fn advance_progress(current: f64, tick_ms: u64, duration_secs: f64) -> (f64, bool) {
    let duration = duration_secs.max(1.0);
    let next = current + (tick_ms as f64 / 1000.0) / duration;
    if next >= 1.0 {
        (1.0, true)
    } else {
        (next, false)
    }
}

/// Builds the stable cache key for a Story slide's media asset.
pub fn media_cache_key(session: &str, path: &str) -> String {
    format!("{session}\0{path}")
}

/// Formats a video clip duration in milliseconds as `m:ss`, or empty when <= 0s.
pub fn format_duration(duration_ms: Option<i64>) -> String {
    let secs = duration_ms.unwrap_or(0) / 1000;
    if secs <= 0 {
        return String::new();
    }
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Formats multi-part slide indicator (`Part p/total`) when `total > 1`.
pub fn part_label(part_index: Option<i64>, part_count: Option<i64>) -> String {
    match (part_index, part_count) {
        (Some(p), Some(total)) if total > 1 => format!("Part {p}/{total}"),
        _ => String::new(),
    }
}

/// Extracts a Host-relative path (`/foo/...`, never protocol-relative `//...`).
pub fn host_relative_path(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        Some(trimmed)
    } else {
        None
    }
}

/// Returns `true` for external `http://` or `https://` links.
pub fn is_external_http_url(raw: &str) -> bool {
    raw.starts_with("https://") || raw.starts_with("http://")
}

/// Sanitizes an artifact ID and filename into safe cache subdirectory and file names.
/// Rejects path traversal (`..`, `.`, separators, control chars) by hashing unsafe IDs.
pub fn safe_video_components(artifact_id: &str, name: &str) -> (String, String) {
    let folder = match clarp_core::links::safe_cache_subdir(artifact_id) {
        Ok(hashed) => hashed,
        Err(_) => clarp_core::org_client::sha256_hex(artifact_id.as_bytes()),
    };
    let file = clarp_core::links::safe_cache_filename(name, "story.mp4");
    (folder, file)
}

/// Resolves the default video filename for a slide when `slide.file_name` is empty.
pub fn video_filename(slide: &StorySlide) -> String {
    if !slide.file_name.is_empty() {
        slide.file_name.clone()
    } else {
        format!("{}.mp4", slide.artifact_id)
    }
}

/// Projects the active group and slide into a toolkit-free [`StorySlideVm`].
pub fn project_slide(
    group: &AgentStoryGroup,
    slide: &StorySlide,
    group_idx: usize,
    group_count: usize,
    slide_idx: usize,
    paused: bool,
) -> StorySlideVm {
    StorySlideVm {
        session: group.session.clone(),
        agent_name: group.agent_name.clone(),
        host_label: group.host.clone(),
        slide_index: slide_idx as i32,
        slide_count: group.slides.len() as i32,
        group_index: group_idx as i32,
        group_count: group_count as i32,
        title: slide.title.clone(),
        caption: slide.summary.clone(),
        media_kind: slide.media_kind.as_str().to_owned(),
        artifact_label: card_label(&slide.artifact_type),
        part_label: part_label(slide.part_index, slide.part_count),
        duration_label: format_duration(slide.duration_ms),
        source_url: slide.source_url.clone().unwrap_or_default(),
        paused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeStoriesPort {
        groups: Vec<AgentStoryGroup>,
    }

    impl StoriesDataPort for FakeStoriesPort {
        fn story_groups(&self) -> Vec<AgentStoryGroup> {
            self.groups.clone()
        }
    }

    fn sample_slide(id: &str) -> StorySlide {
        use clarp_core::stories::{StoryMediaKind, StorySlideKind};
        StorySlide {
            id: id.into(),
            artifact_id: "art-1".into(),
            session: "agent-a".into(),
            agent_id: "agent-a".into(),
            agent_name: "Rachel".into(),
            host: "Primary".into(),
            kind: StorySlideKind::Story,
            media_kind: StoryMediaKind::Image,
            artifact_type: "image".into(),
            title: "Build chart".into(),
            summary: "Latency dropped 35%".into(),
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
            expires_at_ms: None,
            image_path: Some("/artifacts/art-1/preview.png".into()),
            video_path: None,
            source_url: Some("https://example.com/report".into()),
            file_name: String::new(),
            duration_ms: Some(95_000),
            duration_secs: 6.0,
            story_group: None,
            slide_index: None,
            part_index: Some(2),
            part_count: Some(4),
            server_viewed: false,
        }
    }

    fn sample_group() -> AgentStoryGroup {
        AgentStoryGroup {
            session: "agent-a".into(),
            agent_id: "agent-a".into(),
            agent_name: "Rachel".into(),
            host: "Primary".into(),
            slides: vec![sample_slide("s1"), sample_slide("s2")],
            unseen_count: 2,
            latest_timestamp_ms: 1_700_000_000_000,
            seen_indices: std::collections::BTreeSet::new(),
        }
    }

    #[test]
    fn open_navigator_validates_session_membership() {
        let port = FakeStoriesPort {
            groups: vec![sample_group()],
        };
        assert!(open_navigator(&port, "agent-a").is_some());
        assert!(open_navigator(&port, "missing").is_none());
        let empty = FakeStoriesPort { groups: Vec::new() };
        assert!(open_navigator(&empty, "agent-a").is_none());
    }

    #[test]
    fn classify_key_respects_reply_focus_and_navigation_keys() {
        assert_eq!(classify_key("Left", false), StoryKeyAction::Prev);
        assert_eq!(classify_key("H", false), StoryKeyAction::Prev);
        assert_eq!(classify_key("Right", false), StoryKeyAction::Next);
        assert_eq!(classify_key("L", false), StoryKeyAction::Next);
        assert_eq!(classify_key("Space", false), StoryKeyAction::TogglePause);
        assert_eq!(classify_key("P", false), StoryKeyAction::TogglePause);
        assert_eq!(classify_key("Esc", false), StoryKeyAction::Close);
        assert_eq!(classify_key("X", false), StoryKeyAction::Ignored);
        assert_eq!(classify_key("Esc", true), StoryKeyAction::UnfocusReply);
        assert_eq!(classify_key("Left", true), StoryKeyAction::Ignored);
        assert_eq!(classify_key("Space", true), StoryKeyAction::Ignored);
    }

    #[test]
    fn segment_fills_clamps_progress_and_marks_past_and_future_bars() {
        assert_eq!(segment_fills(4, 1, 0.4), vec![1.0, 0.4, 0.0, 0.0]);
        assert_eq!(segment_fills(2, 0, -0.5), vec![0.0, 0.0]);
        assert_eq!(segment_fills(2, 1, 1.5), vec![1.0, 1.0]);
        assert!(segment_fills(0, 0, 0.5).is_empty());
    }

    #[test]
    fn advance_progress_respects_minimum_duration_and_completion() {
        let (p1, done1) = advance_progress(0.0, 50, 5.0);
        assert!(!done1 && (p1 - 0.01).abs() < 1e-6);
        let (p2, done2) = advance_progress(0.99, 50, 2.0);
        assert!(done2 && (p2 - 1.0).abs() < 1e-6);
        let (p3, done3) = advance_progress(0.0, 500, 0.0);
        assert!(!done3 && (p3 - 0.5).abs() < 1e-6, "duration clamps to >= 1.0s");
    }

    #[test]
    fn format_duration_and_part_label_handle_edge_cases() {
        assert_eq!(format_duration(None), "");
        assert_eq!(format_duration(Some(900)), "");
        assert_eq!(format_duration(Some(5_000)), "0:05");
        assert_eq!(format_duration(Some(125_000)), "2:05");
        assert_eq!(part_label(Some(2), Some(4)), "Part 2/4");
        assert_eq!(part_label(Some(1), Some(1)), "");
        assert_eq!(part_label(None, Some(3)), "");
    }

    #[test]
    fn host_relative_path_rejects_protocol_relative_and_external_urls() {
        assert_eq!(host_relative_path(" /api/media/1 "), Some("/api/media/1"));
        assert_eq!(host_relative_path("//evil.example/a"), None);
        assert_eq!(host_relative_path("https://example.com/a"), None);
        assert!(is_external_http_url("https://example.com/clip.mp4"));
        assert!(is_external_http_url("http://localhost/clip.mp4"));
        assert!(!is_external_http_url("/api/media/1"));
    }

    #[test]
    fn safe_video_components_sanitizes_traversal_and_special_chars() {
        let (dir1, file1) = safe_video_components("art/1:2", "../../clip?v=1.mp4");
        assert!(!dir1.contains('/') && !dir1.contains("..") && dir1.len() == 64);
        assert_eq!(file1, "clip_v_1.mp4");

        let (dir2, file2) = safe_video_components("..", "..");
        assert_ne!(dir2, "..");
        assert_ne!(dir2, ".");
        assert_eq!(dir2.len(), 64);
        assert_eq!(file2, "story.mp4");

        let (dir3, file3) = safe_video_components("ok-id", "-flag.mp4");
        assert_eq!(dir3.len(), 64);
        assert_eq!(file3, "flag.mp4");
    }

    #[test]
    fn project_slide_populates_all_fields() {
        let group = sample_group();
        let vm = project_slide(&group, &group.slides[1], 0, 1, 1, true);
        assert_eq!(vm.session, "agent-a");
        assert_eq!(vm.slide_index, 1);
        assert_eq!(vm.slide_count, 2);
        assert_eq!(vm.part_label, "Part 2/4");
        assert_eq!(vm.duration_label, "1:35");
        assert_eq!(vm.source_url, "https://example.com/report");
        assert!(vm.paused);
        assert_eq!(video_filename(&group.slides[0]), "art-1.mp4");
    }
}
