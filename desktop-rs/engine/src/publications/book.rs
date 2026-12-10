use clarp_core::json::{self, Object};
use clarp_core::update_feeds;
use serde_json::Value;

use super::{ARTIFACT_PAGE, Book, Feed, MEDIA_PAGE, State, merge, number, text};

pub(super) struct Ask {
    pub(super) media: bool,
    pub(super) query: Vec<(String, String)>,
}

/// How a failed page is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failed {
    /// The Host does not know flat-v1: the page is asked again in full.
    Retry,
    /// This Host keeps no such list: it has nothing (more) of it.
    Absent,
    /// It stops there, with its error, until the user asks again.
    Stopped,
}

impl Book {
    /// Rows older than this wait for the other list (None: all show). A
    /// list that failed still holds it: what it has not read could be newer
    /// than what the other list read.
    pub(super) fn horizon(&self) -> Option<i64> {
        [self.media.frontier(), self.artifacts.frontier()].into_iter().flatten().max()
    }

    pub(super) fn rebuild(&mut self) {
        self.items = merge(&self.media.rows, &self.artifacts.rows, self.horizon());
    }

    pub(super) fn of_kind(&self) -> usize {
        self.items.iter().filter(|item| self.kind.is_none_or(|kind| item.kind == kind)).count()
    }

    pub(super) fn loading(&self) -> bool {
        self.media.pending.is_some() || self.artifacts.pending.is_some()
    }

    /// Both lists said they ended. Until then (a list failed, or a filter
    /// found nothing yet) older items may still come.
    pub(super) fn exhausted(&self) -> bool {
        self.media.done && self.artifacts.done
    }

    /// The pages to ask for now: of each list that holds the horizon back
    /// and has not failed, while fewer than `want` items of the kind show.
    pub(super) fn asks(&self, session: &str) -> Vec<Ask> {
        if self.loading() || self.exhausted() || self.of_kind() >= self.want {
            return Vec::new();
        }
        let horizon = self.horizon();
        let mut asks = Vec::new();
        let holds = |feed: &Feed| feed.error.is_empty() && feed.frontier().is_some() && feed.frontier() == horizon;
        if holds(&self.media) {
            let mut query = vec![("session".to_owned(), session.to_owned()), ("limit".to_owned(), MEDIA_PAGE.to_string())];
            if !self.media.cursor.is_empty() {
                query.push(("before".into(), self.media.cursor.clone()));
            }
            asks.push(Ask { media: true, query });
        }
        if holds(&self.artifacts) {
            let mut query = vec![("order".to_owned(), "created".to_owned()), ("limit".to_owned(), ARTIFACT_PAGE.to_string())];
            if self.agent_id.is_empty() {
                query.push(("session".into(), session.to_owned()));
            } else {
                query.push(("agent_id".into(), self.agent_id.clone()));
            }
            // Below the oldest read: rows at that very time already read
            // are skipped by count (the Host orders ties by id).
            if let Some(oldest) = self.artifacts.oldest {
                query.push(("created_to".into(), (oldest + 1).to_string()));
                query.push(("offset".into(), self.artifacts.at_oldest.to_string()));
            }
            if !self.plain {
                query.push(("representation".into(), update_feeds::FLAT_REPRESENTATION.into()));
            }
            asks.push(Ask { media: false, query });
        }
        asks
    }

    /// A page arrived for one list.
    pub(super) fn apply(&mut self, media: bool, object: &Object) {
        let feed = if media { &mut self.media } else { &mut self.artifacts };
        feed.pending = None;
        feed.error.clear();
        let rows = object.get(if media { "assets" } else { "artifacts" }).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let asked = if media { MEDIA_PAGE } else { ARTIFACT_PAGE };
        let id_key = if media { "asset_id" } else { "artifact_id" };
        let count = rows.len();
        let mut fresh = 0;
        for row in rows {
            let id = text(row, id_key);
            if id.is_empty() || feed.seen.contains(id) {
                continue;
            }
            feed.seen.insert(id.to_owned());
            let at = number(row, "created_at");
            match feed.oldest {
                Some(oldest) if at > oldest => {}
                Some(oldest) if at == oldest => feed.at_oldest += 1,
                _ => {
                    feed.oldest = Some(at);
                    feed.at_oldest = 1;
                }
            }
            fresh += 1;
            feed.rows.push(row.clone());
        }
        if media {
            feed.cursor = json::string(object, "next_before");
            // Without a cursor there is no older page (an older Host may
            // not page at all: one page is all it has).
            feed.done = feed.cursor.is_empty() || count == 0;
        } else {
            // A short page is the last; a full one that brought nothing
            // new could only repeat itself.
            feed.done = count < asked || fresh == 0;
        }
        self.rebuild();
    }

    /// A page of one list failed.
    pub(super) fn fail(&mut self, media: bool, message: &str, status: u16, detail: &str) -> Failed {
        let unsupported = !media && !self.plain && update_feeds::is_unsupported_representation(status, message);
        let feed = if media { &mut self.media } else { &mut self.artifacts };
        feed.pending = None;
        let failed = if unsupported {
            Failed::Retry
        } else if status == 404 {
            feed.done = true;
            Failed::Absent
        } else {
            feed.error = detail.to_owned();
            Failed::Stopped
        };
        if failed == Failed::Retry {
            self.plain = true;
        }
        self.rebuild();
        failed
    }

    /// The user asks for more: failed lists are asked again.
    pub(super) fn retry(&mut self) {
        self.media.error.clear();
        self.artifacts.error.clear();
    }

    pub(super) fn state(&self) -> State {
        State {
            known: true,
            loading: self.loading(),
            has_more: !self.exhausted(),
            media_error: self.media.error.clone(),
            artifacts_error: self.artifacts.error.clone(),
            kind: self.kind,
            agent_id: self.agent_id.clone(),
        }
    }
}

