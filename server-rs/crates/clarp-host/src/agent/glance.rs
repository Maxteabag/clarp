use super::*;

/// Where an agent's glance is kept between its reading and its opening: what is asked of an
/// agent that is still being opened is answered from it, and nothing else is.
pub(super) struct GlanceSlot(pub(super) watch::Sender<Glanced>);

/// How far an agent's glance has come.
#[derive(Clone)]
pub(super) enum Glanced {
    /// Not read yet: a read asked of the agent waits for it.
    Pending,
    /// Read: what is asked of the agent while it opens is answered from it.
    Ready(Arc<Glance>),
    /// Not had (no log yet, an engine that reads only through its writer, a log that could not be
    /// read) or done with: the agent's own thread answers, once it is open.
    Gone,
}

impl Default for GlanceSlot {
    fn default() -> Self {
        Self(watch::Sender::new(Glanced::Pending))
    }
}

impl GlanceSlot {
    pub(super) fn set(&self, glance: Option<Arc<Glance>>) -> bool {
        let previous = self
            .0
            .send_replace(glance.map_or(Glanced::Gone, Glanced::Ready));
        let had_ready = matches!(previous, Glanced::Ready(_));
        drop(previous);
        had_ready
    }

    /// The glance once it is decided: `None` where there is none to read.
    pub(super) async fn decided(&self) -> Option<Arc<Glance>> {
        let mut seen = self.0.subscribe();
        let decided = seen
            .wait_for(|glanced| !matches!(glanced, Glanced::Pending))
            .await;
        match decided.as_deref() {
            Ok(Glanced::Ready(glance)) => Some(glance.clone()),
            _ => None,
        }
    }
}

/// The side of an agent's glance slot that decides it: its worker's. However the worker goes (its
/// thread could not be started, it ended, it panicked), its glance goes with it, pending or read:
/// a read that waits for it, or comes after, goes to the mailbox, which says the agent is closed.
pub(super) struct GlanceProducer(pub(super) Arc<GlanceSlot>);

impl GlanceProducer {
    pub(super) fn set(&self, glance: Option<Arc<Glance>>) -> bool {
        self.0.set(glance)
    }
}

impl Drop for GlanceProducer {
    fn drop(&mut self) {
        (self.0).0.send_if_modified(|glanced| {
            let had = !matches!(glanced, Glanced::Gone);
            *glanced = Glanced::Gone;
            had
        });
    }
}

/// What became of a plain send of the owner's to an agent that is still being opened.
#[derive(Debug)]
pub enum Early {
    /// Kept on disk for the agent, placed against the glance it was checked against.
    Kept(Box<KeptEarly>),
    /// The agent's log has it already: the same message, sent again.
    Had,
    /// Its caller named a trace another message has: refused, as the agent's send refuses it.
    TraceTaken,
    /// The store did not keep it: it goes to the agent's mailbox, as every send did before.
    Unkept(String),
}

/// A send kept for an agent while it is opened, with what its answer and its word to those who
/// watch say of it, all from the one glance it was checked against.
#[derive(Debug)]
pub struct KeptEarly {
    pub kept: crate::accepted::Kept,
    /// The agent as its glance has it: what places the send and what its word is told with.
    pub status: Status,
    /// It waits when the agent takes it: a turn runs, something waits, the mailbox is held, or
    /// another kept send is ahead of it. Else its turn starts with it.
    pub queued: bool,
    /// The agent's route, held until what is told of the send is told: the agent takes nothing
    /// kept before that, so its own events of the send come after it (drop it then).
    pub route: tokio::sync::OwnedMutexGuard<bool>,
}

/// An agent read from what its log committed ([`Actor::glance`]): one reading at a time, as
/// on its own thread, and with its own clock.
pub(super) struct Glance {
    pub(super) actor: Mutex<Actor>,
    pub(super) clock: Arc<dyn Clock + Send + Sync>,
}

#[derive(Default)]
pub(super) struct CloseState {
    pub(super) state: Mutex<Closing>,
    pub(super) changed: Condvar,
}

impl CloseState {
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, Closing> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Closing {
    #[default]
    Open,
    Preparing,
    Requested,
    Closed,
}

/// Dropping the reply also covers a thread that exits without receiving the request.
pub(super) struct CloseReply(pub(super) Arc<CloseState>);

impl Drop for CloseReply {
    fn drop(&mut self) {
        *self.0.lock() = Closing::Closed;
        self.0.changed.notify_all();
    }
}

/// How long a caller waits for an agent's thread to close. The fleet is one worker, and a close
/// is answered after the asks put before it: the same three seconds a delegation is given.
pub const CLOSE_WITHIN: Duration = Duration::from_secs(3);
pub(crate) const REMOVING: &str =
    "This agent is being removed. Ask to remove it again to finish removal.";
pub(crate) const REMOVING_CODE: &str = "agent_removing";

