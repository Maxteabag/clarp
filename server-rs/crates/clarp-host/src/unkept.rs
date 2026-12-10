//! A write that failed and that nothing waits on is said once in the Host's own log: the
//! kind of record and why, never what was to be written. A write a caller depends on returns
//! its failure instead; an answer to a caller who has gone is all that is left unsaid.
//!
//! The fleet says it ([`crate::fleet::FleetHandle::unkept`]), through the log it was started
//! with: the standard error, or what a test reads.
//!
//! Said once also where the store stays down: the same kind in the same words is said again
//! only a minute after it was last said, with how often it happened since. A full disk does
//! not fill the journal on it with a line for every write.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use clarp_ports::clock::Clock;

/// How long the same failure is held back once it has been said.
pub const AGAIN_AFTER_MS: i64 = 60_000;
/// A failure not seen again for this long is forgotten: the next is new.
const FORGOTTEN_AFTER_MS: i64 = 10 * AGAIN_AFTER_MS;

/// A failure said, and how often it happened since.
struct Held {
    said_at: i64,
    since: u64,
}

/// Where the Host says what it could not keep.
#[derive(Clone)]
pub struct Log {
    say: Arc<dyn Fn(&str) + Send + Sync>,
    clock: Arc<dyn Clock + Send + Sync>,
    writes: Failures,
    reads: Failures,
}

type Failures = Arc<Mutex<HashMap<(String, String), Held>>>;

impl Log {
    /// The Host's own log: its standard error, beside its other lines.
    pub fn stderr(clock: Arc<dyn Clock + Send + Sync>) -> Self {
        Self::to(|line| eprintln!("{line}"), clock)
    }

    /// A log that hands each line to `said`, by the time `clock` tells.
    pub fn to(
        said: impl Fn(&str) + Send + Sync + 'static,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Self {
        Self {
            say: Arc::new(said),
            clock,
            writes: Arc::default(),
            reads: Arc::default(),
        }
    }

    pub(crate) fn line(&self, line: &str) {
        (self.say)(line);
    }

    /// The one way a failed write is said: the kind and the store's words. The first is said
    /// at once; the same again only a minute after, with how often it happened since.
    pub fn unkept(&self, kind: &str, why: &str) {
        let line = format!("clarp-host: a record of the kind {kind} was not kept: {why}");
        self.report(&self.writes, kind, why, line);
    }

    pub fn unread(&self, kind: &str, why: &str) {
        let line = format!("clarp-host: the records of the kind {kind} could not be read: {why}");
        self.report(&self.reads, kind, why, line);
    }

    fn report(&self, failures: &Failures, kind: &str, why: &str, line: String) {
        let now = self.clock.now_ms();
        let said = {
            let mut held = failures.lock().unwrap_or_else(PoisonError::into_inner);
            held.retain(|_, failure| now - failure.said_at < FORGOTTEN_AFTER_MS);
            match held.get_mut(&(kind.to_string(), why.to_string())) {
                None => {
                    let first = Held {
                        said_at: now,
                        since: 0,
                    };
                    held.insert((kind.to_string(), why.to_string()), first);
                    Some(line)
                }
                Some(failure) if now - failure.said_at < AGAIN_AFTER_MS => {
                    failure.since += 1;
                    None
                }
                Some(failure) => {
                    let times = failure.since + 1;
                    failure.said_at = now;
                    failure.since = 0;
                    Some(if times > 1 {
                        format!("{line} ({times} times since it was last said)")
                    } else {
                        line
                    })
                }
            }
        };
        if let Some(line) = said {
            (self.say)(&line);
        }
    }
}

impl std::fmt::Debug for Log {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Log")
    }
}

/// Keep the operation with its failure when one pass both reads and writes records.
pub(crate) enum RecordFailure {
    Read(crate::agent::Unavailable),
    Write(crate::agent::Unavailable),
}

impl RecordFailure {
    pub(crate) fn report(self, fleet: &crate::fleet::FleetHandle, kind: &str) {
        match self {
            Self::Read(why) => fleet.unread(kind, &why.0),
            Self::Write(why) => fleet.unkept(kind, &why.0),
        }
    }
}

impl From<RecordFailure> for crate::agent::Unavailable {
    fn from(failure: RecordFailure) -> Self {
        match failure {
            RecordFailure::Read(why) | RecordFailure::Write(why) => why,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "unkept_tests.rs"]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "unkept_port_tests.rs"]
pub(crate) mod at_the_port;
