//! Pure story grouping, filtering, and recap policies.

use std::collections::{BTreeMap, BTreeSet};

use crate::media::MediaKind;
use crate::model::{StoryGroup, StoryItem, StoryRecap};

/// Pure filter criteria for selecting stories.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StoryFilter<'a> {
    pub session: Option<&'a str>,
    pub media_kind: Option<MediaKind>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

/// Filters story items according to session, media kind, and inclusive time window.
pub fn filter_stories(items: &[StoryItem], filter: &StoryFilter<'_>) -> Vec<StoryItem> {
    items
        .iter()
        .filter(|item| {
            if let Some(session) = filter.session
                && item.session != session
            {
                return false;
            }
            if let Some(kind) = filter.media_kind
                && item.media_kind != kind
            {
                return false;
            }
            if let Some(since) = filter.since_ms
                && item.created_at_ms < since
            {
                return false;
            }
            if let Some(until) = filter.until_ms
                && item.created_at_ms > until
            {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

/// Groups slides sharing a `story_group` ID into ordered [`StoryGroup`] decks, while standalone
/// stories become single-slide groups keyed by `artifact_id`.
///
/// Slides within each group are ordered by `(slide_index, part_index, created_at_ms, artifact_id)`.
/// Groups are returned newest-first by `latest_at_ms`, breaking ties by `group_id`.
pub fn group_stories(items: &[StoryItem]) -> Vec<StoryGroup> {
    let mut by_key: BTreeMap<String, Vec<StoryItem>> = BTreeMap::new();
    for item in items {
        let key = item
            .story_group
            .clone()
            .unwrap_or_else(|| item.artifact_id.clone());
        by_key.entry(key).or_default().push(item.clone());
    }

    let mut groups: Vec<StoryGroup> = by_key
        .into_iter()
        .map(|(group_id, mut slides)| {
            slides.sort_by(|a, b| {
                a.slide_index
                    .unwrap_or(usize::MAX)
                    .cmp(&b.slide_index.unwrap_or(usize::MAX))
                    .then_with(|| {
                        a.part_index
                            .unwrap_or(usize::MAX)
                            .cmp(&b.part_index.unwrap_or(usize::MAX))
                    })
                    .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
                    .then_with(|| a.artifact_id.cmp(&b.artifact_id))
            });
            let latest_at_ms = slides
                .iter()
                .map(|s| s.updated_at_ms.max(s.created_at_ms))
                .max()
                .unwrap_or(0);
            let session = slides
                .first()
                .map(|s| s.session.clone())
                .unwrap_or_default();
            StoryGroup {
                group_id,
                session,
                latest_at_ms,
                slides,
            }
        })
        .collect();

    groups.sort_by(|a, b| {
        b.latest_at_ms
            .cmp(&a.latest_at_ms)
            .then_with(|| a.group_id.cmp(&b.group_id))
    });
    groups
}

/// Builds a deterministic recap over a set of stories, collecting media-kind counts, total video
/// duration, distinct session count, and up to `max_headlines` non-empty group headlines.
pub fn build_recap(items: &[StoryItem], max_headlines: usize) -> StoryRecap {
    let groups = group_stories(items);
    let mut sessions = BTreeSet::new();
    let mut image_count = 0usize;
    let mut gif_count = 0usize;
    let mut video_count = 0usize;
    let mut text_count = 0usize;
    let mut total_video_duration_ms = 0i64;
    let mut latest_at_ms: Option<i64> = None;

    for item in items {
        if !item.session.is_empty() {
            sessions.insert(item.session.as_str());
        }
        match item.media_kind {
            MediaKind::Image => image_count += 1,
            MediaKind::Gif => gif_count += 1,
            MediaKind::Video => {
                video_count += 1;
                if let Some(ms) = item.duration_ms.filter(|ms| *ms > 0) {
                    total_video_duration_ms = total_video_duration_ms.saturating_add(ms);
                }
            }
            MediaKind::Text => text_count += 1,
        }
        let ts = item.updated_at_ms.max(item.created_at_ms);
        latest_at_ms = Some(latest_at_ms.map_or(ts, |prev| prev.max(ts)));
    }

    let headlines = groups
        .iter()
        .filter_map(|group| {
            group
                .slides
                .first()
                .map(|slide| slide.title.trim())
                .filter(|title| !title.is_empty())
                .map(str::to_string)
        })
        .take(max_headlines)
        .collect();

    StoryRecap {
        total_slides: items.len(),
        group_count: groups.len(),
        session_count: sessions.len(),
        image_count,
        gif_count,
        video_count,
        text_count,
        total_video_duration_ms,
        latest_at_ms,
        headlines,
    }
}
