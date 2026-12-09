//! The mailbox of an agent's thread: what is asked of it, in order, a burst at a time.

use super::*;

// A burst of 32 messages amortizes a forced timer turn while bounding the
// number of mailbox handlers that can run ahead of an already-due deadline.
pub(super) const MAILBOX_BURST: usize = 32;

pub(super) struct Mailbox<T> {
    pub(super) handled: usize,
    pub(super) buffered: VecDeque<T>,
}

impl<T> Default for Mailbox<T> {
    fn default() -> Self {
        Self {
            handled: 0,
            buffered: VecDeque::new(),
        }
    }
}

impl<T> Mailbox<T> {
    pub(super) fn is_empty(&self) -> bool {
        self.buffered.is_empty()
    }

    pub(super) fn next(
        &mut self,
        rx: &mpsc::Receiver<T>,
        due: Option<Instant>,
        now: Instant,
    ) -> Result<T, RecvTimeoutError> {
        if self.handled >= MAILBOX_BURST && due.is_some_and(|at| at <= now) {
            self.handled = 0;
            return Err(RecvTimeoutError::Timeout);
        }
        if let Some(item) = self.buffered.pop_front() {
            self.handled = (self.handled + 1).min(MAILBOX_BURST);
            return Ok(item);
        }
        let result = match due {
            Some(at) => rx.recv_timeout(at.saturating_duration_since(now)),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match result {
            Ok(_) => self.handled = (self.handled + 1).min(MAILBOX_BURST),
            Err(_) => self.handled = 0,
        }
        result
    }

    /// Coalesces already-queued duplicate notifications matching `pred` from `rx` while
    /// preserving the exact FIFO order of all other pending requests.
    pub(super) fn drain_matching(
        &mut self,
        rx: &mpsc::Receiver<T>,
        mut pred: impl FnMut(&T) -> bool,
    ) {
        while let Ok(item) = rx.try_recv() {
            if !pred(&item) {
                self.buffered.push_back(item);
            }
        }
    }
}
