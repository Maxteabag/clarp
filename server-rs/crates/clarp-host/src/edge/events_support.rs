use super::*;

/// Whether a replay or a catch-up gives an event: on a stream that shows previews, not the
/// changes of a chat it previews (feature `events_chat_previews`), of which the snapshot the app
/// reads after it says the newest. A send's receipt is given as every other event is; no
/// preview is made for it, since the snapshot read after the replay says the chat as it is now.
pub(in crate::edge) fn replayed(
    previews: Option<&crate::chat_previews::Previews>,
    followed: Option<&HashSet<String>>,
    published: &Published,
) -> bool {
    previews.is_none_or(|previews| {
        !matches!(
            crate::chat_previews::fate_meta_refs(published.preview.as_ref(), |session, agent_id| {
                previews.full_refs(followed, session, agent_id)
            }),
            crate::chat_previews::FateRef::Preview { .. }
        )
    })
}

/// What a connection is given of a gap: the marker, then the newest of what it missed, each with
/// its own number, in order, then the word to look at everything that ends every replay (feature
/// `compact_resume`): the marker only says where the catch-up starts.
pub(in crate::edge) fn catch_up(
    missed: Vec<Arc<Published>>,
    truncated: bool,
    replayed: &(dyn Fn(&Published) -> bool + Sync),
) -> VecDeque<Frame> {
    let (given, skipped) = crate::catch_up::compacted(missed);
    // On a stream that shows previews, what a preview stands for is not given either.
    let (given, previewed): (Vec<_>, Vec<_>) = given.into_iter().partition(|p| replayed(p));
    let skipped = skipped + previewed.len();
    let mut out = VecDeque::with_capacity(given.len() + 2);
    out.push_back(Frame::Ready(unnumbered(&crate::catch_up::marker(
        truncated, skipped,
    ))));
    for published in &given {
        out.push_back(Frame::of(published));
    }
    out.push_back(Frame::Ready(axum::body::Bytes::from_static(
        AGENT_ROSTER_FRAME,
    )));
    out
}

/// A frame a stream still has to send, in order: one that is ready, or an event that may be a
/// ring, judged for its reader only when its turn comes ([`not_for`], issue 935). A ring that
/// waits for the calls to be recovered then holds only what comes after it, never the stream's
/// answer or what was ready before it.
pub(in crate::edge) enum Frame {
    Ready(axum::body::Bytes),
    Judged(Arc<Published>),
}

/// The next of the frames that wait to be sent, in their order: a frame that may be a ring is
/// judged when its turn comes, and passed over where `hidden` says its reader may not be told of
/// it. `None` once none waits.
pub(in crate::edge) async fn next_frame<F, Judging>(
    first: &mut VecDeque<Frame>,
    mut hidden: F,
) -> Option<axum::body::Bytes>
where
    F: FnMut(Arc<Published>) -> Judging,
    Judging: std::future::Future<Output = bool>,
{
    while let Some(frame) = first.pop_front() {
        match frame {
            Frame::Ready(event) => return Some(event),
            Frame::Judged(published) => {
                if !hidden(published.clone()).await {
                    return Some(numbered(&published));
                }
            }
        }
    }
    None
}

impl Frame {
    pub(in crate::edge) fn of(published: &Arc<Published>) -> Self {
        if published.is_ring {
            Self::Judged(published.clone())
        } else {
            Self::Ready(numbered(published))
        }
    }
}

/// Marks the chats a connection watches live as open, for their agents' lanes, every
/// `lane::VIEW_MARK_EVERY` while the connection lasts. Ends with the connection.
pub(in crate::edge) struct ViewMarks(pub(in crate::edge) Option<tokio::task::JoinHandle<()>>);

impl ViewMarks {
    pub(in crate::edge) fn start(app: &App, sessions: &HashSet<String>) -> Self {
        let agents: Vec<String> = sessions
            .iter()
            .filter_map(|session| app.member(session))
            .map(|member| member.record.agent_id.clone())
            .collect();
        if agents.is_empty() {
            return Self(None);
        }
        let run = app.config.run_dir.clone();
        Self(Some(tokio::spawn(async move {
            loop {
                let (run, agents) = (run.clone(), agents.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    for agent in &agents {
                        crate::lane::mark_owners_view(&run, agent);
                    }
                })
                .await;
                tokio::time::sleep(crate::lane::VIEW_MARK_EVERY).await;
            }
        })))
    }
}

impl Drop for ViewMarks {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// What a connection that listens heard: an event every connection is sent, or something a
/// turn shows.
pub(in crate::edge) enum Heard {
    Event(Result<Arc<Published>, RecvError>),
    Shown(Result<Arc<crate::hub::Shown>, RecvError>),
    /// The Host is stopping: the stream ends (issue 880).
    Closing,
    /// What the stream follows was changed (`true`), or can no longer be (`false`).
    Changed(bool),
    /// A chat preview is due (feature `events_chat_previews`).
    Due,
}
