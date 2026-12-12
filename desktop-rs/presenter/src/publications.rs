//! Pure headless presenter for an agent's Publications gallery: badges,
//! filter chips, row detail formatting, footer status, errors, and shortcut hints.

// i18n-screen: artifacts

use chrono::{Datelike, Local, TimeZone};
use clarp_core::i18n::{self, format};
use clarp_core::tr;
use clarp_engine::publications::{Kind, Publication, State};

use crate::ports::PublicationsDataPort;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationFilterVm {
    pub label: String,
    pub key: String,
    pub chosen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationRowMetaVm {
    pub key: String,
    pub kind: String,
    pub badge: String,
    pub title: String,
    pub detail: String,
    pub status: String,
    pub image_source: String,
    pub is_image: bool,
    pub deletable: bool,
    pub confirm_delete: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PublicationsProjection {
    pub agent: String,
    pub filters: Vec<PublicationFilterVm>,
    pub rows: Vec<PublicationRowMetaVm>,
    pub shown: Vec<Publication>,
    pub footer: String,
    pub error: String,
    pub loading: bool,
    pub has_more: bool,
}

/// Tiny kind badge in the artifacts gallery, at most 4 letters, capitals.
pub fn badge(kind: Kind) -> String {
    match kind {
        // i18n: artifacts gallery, tiny badge on a picture tile (abbreviation of image, max 4 letters)
        Kind::Image => tr!("IMG"),
        // i18n: artifacts gallery, tiny badge on a video tile (abbreviation, max 4 letters)
        Kind::Video => tr!("VID"),
        // i18n: artifacts gallery, tiny badge on an audio tile (abbreviation, max 4 letters)
        Kind::Audio => tr!("AUD"),
        // i18n: artifacts gallery, tiny badge on a document tile (abbreviation, max 4 letters)
        Kind::Document => tr!("DOC"),
        // i18n: artifacts gallery, tiny badge on a table or chart tile (max 4 letters)
        Kind::Data => tr!("badge" => "DATA"),
        // i18n: artifacts gallery, tiny badge on a decision or question tile (a question to the user, max 4 letters)
        Kind::Decision => tr!("ASK"),
        Kind::Other => "•••".to_owned(),
    }
}

/// The empty gallery under a kind filter: "No images from this agent".
pub fn empty_of(kind: Kind) -> String {
    match kind {
        // i18n: artifacts gallery, empty state under the Images filter
        Kind::Image => tr!("No images from this agent"),
        // i18n: artifacts gallery, empty state under the Videos filter
        Kind::Video => tr!("No videos from this agent"),
        // i18n: artifacts gallery, empty state under the Audio filter
        Kind::Audio => tr!("No audio from this agent"),
        // i18n: artifacts gallery, empty state under the Documents filter
        Kind::Document => tr!("No documents from this agent"),
        // i18n: artifacts gallery, empty state under the Data filter (tables and charts)
        Kind::Data => tr!("No data from this agent"),
        // i18n: artifacts gallery, empty state under the Decisions filter
        Kind::Decision => tr!("No decisions from this agent"),
        // i18n: artifacts gallery, empty state under the Other filter
        Kind::Other => tr!("No other artifacts from this agent"),
    }
}

pub fn kind_word(item: &Publication) -> String {
    match item.kind {
        // i18n: artifacts gallery, a tile's kind (noun)
        Kind::Image => tr!("Image"),
        // i18n: artifacts gallery, a tile's kind (noun)
        Kind::Video => tr!("Video"),
        // i18n: artifacts gallery, filter chip: audio files (noun)
        Kind::Audio => tr!("Audio"),
        // i18n: artifacts gallery, filter chip: tables and charts (noun)
        Kind::Data => tr!("Data"),
        // i18n: artifacts gallery, a tile's kind: a question to the user (noun)
        Kind::Decision if item.artifact_type == "question" => tr!("Question"),
        // i18n: artifacts gallery, a tile's kind: a decision to make (noun)
        Kind::Decision => tr!("Decision"),
        _ if !item.artifact_type.is_empty() => {
            let words = item.artifact_type.replace('_', " ");
            let mut chars = words.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        }
        // i18n: file card, the file's kind when neither its name nor its type says one (noun)
        _ => tr!("File"),
    }
}

/// When, in the reader's time and language: "14:05" today, "Nov 26 14:05" this
/// year, "Nov 26, 2025" before.
pub fn when(ms: i64) -> String {
    let Some(at) = Local.timestamp_millis_opt(ms).single().filter(|_| ms > 0) else {
        return String::new();
    };
    let now = Local::now();
    let tag = i18n::current();
    let time = || format::time(tag, at.time(), format::Clock::H24);
    if at.date_naive() == now.date_naive() {
        time()
    } else if at.year() == now.year() {
        format!("{} {}", format::day_month(tag, at.date_naive()), time())
    } else {
        format::date(tag, at.date_naive())
    }
}

/// The filters: everything (0), then each kind (1-7).
pub fn filters(chosen: Option<Kind>) -> Vec<PublicationFilterVm> {
    // i18n: artifacts gallery, filter chip: every kind (adjective used as a noun)
    let mut all = vec![PublicationFilterVm {
        // i18n: Publications, filter showing publications of every kind
        label: tr!("filter" => "All"),
        key: "0".to_owned(),
        chosen: chosen.is_none(),
    }];
    all.extend(
        Kind::ALL
            .iter()
            .enumerate()
            .map(|(index, kind)| PublicationFilterVm {
                label: kind.label().to_owned(),
                key: (index + 1).to_string(),
                chosen: chosen == Some(*kind),
            }),
    );
    all
}

pub fn format_footer(state: &State, shown_count: usize) -> String {
    if !state.known {
        // i18n: artifacts gallery footer: the agent's Host is not connected, so nothing is shown
        tr!("Not loaded: this agent's Host is not connected")
    } else if state.loading && shown_count == 0 {
        // i18n: artifacts gallery footer while it loads
        tr!("Loading…")
    } else if shown_count == 0 && !state.has_more {
        match state.kind {
            Some(kind) => empty_of(kind),
            // i18n: artifacts gallery, empty state: the agent has published nothing
            None => tr!("Nothing published by this agent yet"),
        }
    } else if state.loading {
        // i18n: artifacts gallery footer: how many are shown while older ones load; {n} is the count
        tr!("{n} shown · loading older…" | "{n} shown · loading older…" % shown_count)
    } else if state.has_more {
        // i18n: artifacts gallery footer: how many are shown, more exist (End loads them); {n} is the count
        tr!("{n} shown · older ones not loaded yet" | "{n} shown · older ones not loaded yet" % shown_count)
    } else {
        // i18n: artifacts gallery footer: every item is shown; {n} is the count
        tr!("All {n} shown" | "All {n} shown" % shown_count)
    }
}

pub fn format_errors(state: &State) -> String {
    [
        // i18n: artifacts gallery error: the pictures list stopped loading; {} is the reason (End is the keyboard key)
        (tr!("Images could not be read further: {}. End tries again.", state.media_error), &state.media_error),
        // i18n: artifacts gallery error: the artifacts list stopped loading; {} is the reason (End is the keyboard key)
        (tr!("Artifacts could not be read further: {}. End tries again.", state.artifacts_error), &state.artifacts_error),
    ]
    .into_iter()
    .filter(|(_, why)| !why.is_empty())
    .map(|(line, _)| line)
    .collect::<Vec<_>>()
    .join("\n")
}

pub fn project_publications(
    port: &dyn PublicationsDataPort,
    session: &str,
    armed_delete: Option<&str>,
) -> PublicationsProjection {
    let state = port.publications_state(session);
    let shown: Vec<Publication> = port
        .publications(session)
        .iter()
        .filter(|item| state.kind.is_none_or(|kind| item.kind == kind))
        .cloned()
        .collect();
    let rows = shown
        .iter()
        .map(|item| {
            let image_source = if item.kind == Kind::Image {
                port.publication_image(session, &item.asset_id)
                    .unwrap_or_default()
                    .to_owned()
            } else {
                String::new()
            };
            let status = if item.artifact_id.is_empty() {
                String::new()
            } else {
                port.artifact_status(&item.artifact_id).to_owned()
            };
            let detail = [kind_word(item), when(item.created_at), item.summary.clone()]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let deletable = !item.artifact_id.is_empty() && item.kind != Kind::Decision;
            let confirm_delete = deletable && armed_delete == Some(item.artifact_id.as_str());
            PublicationRowMetaVm {
                key: item.key.clone(),
                kind: item.kind.name().to_owned(),
                badge: badge(item.kind),
                title: item.title.clone(),
                detail,
                status,
                image_source,
                is_image: item.kind == Kind::Image,
                deletable,
                confirm_delete,
            }
        })
        .collect();
    let footer = format_footer(&state, shown.len());
    let error = format_errors(&state);
    PublicationsProjection {
        agent: port.chat_name(session),
        filters: filters(state.kind),
        rows,
        shown,
        footer,
        error,
        loading: state.loading,
        has_more: state.has_more,
    }
}

/// Shortcut bar hints for the Publications panel (list, image viewer, or media player).
pub fn shortcut_hints(playing: bool, viewing_image: bool) -> Vec<(&'static str, String)> {
    if playing {
        vec![
            // i18n: artifacts gallery video player, shortcut bar label: Space plays or pauses (imperative)
            ("Space", tr!("Play/pause")),
            // i18n: artifacts gallery video player, shortcut bar label: arrows jump 5 seconds
            ("←/→", tr!("{} s", 5)),
            // i18n: artifacts gallery video player, shortcut bar label: J/L jump 10 seconds
            ("J/L", tr!("{} s", 10)),
            // i18n: artifacts gallery video player, shortcut bar label: M mutes the sound (imperative verb)
            ("M", tr!("verb" => "Mute")),
            // i18n: artifacts gallery video player, shortcut bar label: F toggles full screen (noun)
            ("F", tr!("Fullscreen")),
            // i18n: shortcut bar label: Esc closes the panel (imperative verb)
            ("Esc", tr!("verb" => "Close")),
        ]
    } else if viewing_image {
        vec![
            // i18n: artifacts gallery picture viewer, shortcut bar label: arrows show the previous or next picture
            ("←/→", tr!("Previous / next")),
            // i18n: shortcut bar label: Esc goes back (imperative)
            ("Esc", tr!("verb" => "Back")),
        ]
    } else {
        vec![
            // i18n: artifacts gallery, shortcut bar label: J/K move the selection (imperative verb)
            ("J/K", tr!("verb" => "Move")),
            // i18n: artifacts gallery, shortcut bar label: Enter opens the selected item (imperative verb)
            ("Enter", tr!("verb" => "Open")),
            // i18n: artifacts gallery, shortcut bar label: 0-7 pick the kind filter (noun)
            ("0-7", tr!("filter" => "Kind")),
            // i18n: artifacts gallery, shortcut bar label: End loads older items (adjective as a short hint)
            ("End", tr!("Older")),
            // i18n: artifacts gallery, shortcut bar label: R reads the list again (imperative verb)
            ("R", tr!("verb" => "Reload")),
            // i18n: shortcut bar label: Esc closes the panel (imperative verb)
            ("Esc", tr!("verb" => "Close")),
        ]
    }
}

pub fn cycle_kind_index(chosen: Option<Kind>, forward: bool) -> i32 {
    let now = chosen
        .and_then(|kind| Kind::ALL.iter().position(|k| *k == kind))
        .map_or(0, |i| i as i32 + 1);
    let total = Kind::ALL.len() as i32 + 1;
    if forward {
        (now + 1) % total
    } else {
        (now + total - 1) % total
    }
}

pub fn resolve_selected_index(shown: &[Publication], selected_key: &str, fallback: i32) -> i32 {
    if shown.is_empty() {
        return -1;
    }
    shown
        .iter()
        .position(|item| item.key == selected_key)
        .map_or_else(|| fallback.clamp(0, (shown.len() as i32 - 1).max(0)), |i| i as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePublicationsPort {
        name: String,
        state: State,
        items: Vec<Publication>,
    }

    impl PublicationsDataPort for FakePublicationsPort {
        fn chat_name(&self, _session: &str) -> String { self.name.clone() }
        fn publications_state(&self, _session: &str) -> State { self.state.clone() }
        fn publications(&self, _session: &str) -> &[Publication] { &self.items }
        fn artifact_status(&self, id: &str) -> &str {
            if id == "art-1" { "Published" } else { "" }
        }
        fn publication_image(&self, _session: &str, asset_id: &str) -> Option<&str> {
            (asset_id == "img-1").then_some("file:///tmp/shot.png")
        }
    }

    #[test]
    fn filters_number_every_kind_after_all() {
        let all = filters(Some(Kind::Audio));
        assert_eq!(all.len(), Kind::ALL.len() + 1);
        assert_eq!(all[0].key, "0");
        assert!(!all[0].chosen);
        assert_eq!(all.iter().filter(|f| f.chosen).count(), 1);
        assert_eq!(all[3].label, "Audio");
        assert!(all[3].chosen);
    }

    #[test]
    fn kind_word_handles_fallbacks_and_underscored_types() {
        let doc = Publication { kind: Kind::Document, ..Publication::default() };
        assert_eq!(kind_word(&doc), "File");
        let other = Publication {
            kind: Kind::Other,
            artifact_type: "code_change".into(),
            ..Publication::default()
        };
        assert_eq!(kind_word(&other), "Code change");
        let q = Publication {
            kind: Kind::Decision,
            artifact_type: "question".into(),
            ..Publication::default()
        };
        assert_eq!(kind_word(&q), "Question");
    }

    #[test]
    fn project_publications_filters_kind_marks_armed_delete_and_formats_footer() {
        let port = FakePublicationsPort {
            name: "Nova".into(),
            state: State {
                known: true,
                has_more: true,
                ..State::default()
            },
            items: vec![
                Publication {
                    key: "img:1".into(),
                    kind: Kind::Image,
                    asset_id: "img-1".into(),
                    title: "Screenshot".into(),
                    ..Publication::default()
                },
                Publication {
                    key: "art:1".into(),
                    kind: Kind::Document,
                    artifact_id: "art-1".into(),
                    artifact_type: "report".into(),
                    title: "Audit".into(),
                    summary: "Summary".into(),
                    ..Publication::default()
                },
                Publication {
                    key: "dec:1".into(),
                    kind: Kind::Decision,
                    artifact_id: "dec-1".into(),
                    title: "Approve?".into(),
                    ..Publication::default()
                },
            ],
        };
        let proj = project_publications(&port, "s1", Some("art-1"));
        assert_eq!(proj.agent, "Nova");
        assert_eq!(proj.rows.len(), 3);
        assert_eq!(proj.rows[0].image_source, "file:///tmp/shot.png");
        assert!(!proj.rows[0].deletable);
        assert!(proj.rows[1].deletable);
        assert!(proj.rows[1].confirm_delete);
        assert_eq!(proj.rows[1].status, "Published");
        assert!(!proj.rows[2].deletable, "decisions cannot be deleted from gallery");
        assert!(proj.footer.contains("3 shown"));
    }

    #[test]
    fn format_footer_and_errors_cover_disconnected_empty_and_partial_failures() {
        let disconnected = State { known: false, ..State::default() };
        assert!(format_footer(&disconnected, 0).contains("not connected"));

        let empty_images = State { known: true, kind: Some(Kind::Image), ..State::default() };
        assert_eq!(format_footer(&empty_images, 0), "No images from this agent");

        let errored = State {
            known: true,
            media_error: "timeout".into(),
            artifacts_error: "offline".into(),
            ..State::default()
        };
        let err = format_errors(&errored);
        assert!(err.contains("timeout") && err.contains("offline") && err.contains('\n'));
    }

    #[test]
    fn cycle_kind_index_wraps_both_directions_and_resolve_selected_index_tracks_key() {
        assert_eq!(cycle_kind_index(None, true), 1);
        assert_eq!(cycle_kind_index(None, false), Kind::ALL.len() as i32);
        assert_eq!(cycle_kind_index(Some(*Kind::ALL.last().unwrap()), true), 0);

        let items = vec![
            Publication { key: "a".into(), ..Publication::default() },
            Publication { key: "b".into(), ..Publication::default() },
        ];
        assert_eq!(resolve_selected_index(&items, "b", 0), 1);
        assert_eq!(resolve_selected_index(&items, "missing", 9), 1);
        assert_eq!(resolve_selected_index(&[], "a", 0), -1);
    }

    #[test]
    fn shortcut_hints_differ_for_player_image_viewer_and_list() {
        assert_eq!(shortcut_hints(true, false).len(), 6);
        assert_eq!(shortcut_hints(false, true).len(), 2);
        assert_eq!(shortcut_hints(false, false).len(), 6);
    }
}
