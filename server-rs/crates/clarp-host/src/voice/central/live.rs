//! A Live call borrows exactly one claim. It must never pick up a replacement
//! computer credential or hold the speech fence for the life of the socket.

use super::{Central, Ordering};
use http::HeaderValue;
use std::sync::Arc;

#[derive(PartialEq, Eq)]
pub(crate) struct LiveLease {
    revision: u64,
    origin: String,
    claim_hash: String,
}

impl Central {
    pub(crate) fn live_lease(&self) -> Option<LiveLease> {
        if !self.available() {
            return None;
        }
        let revision = self.revision.load(Ordering::Acquire);
        let link = self.link().ok()??;
        let lease = LiveLease {
            revision,
            origin: link.origin,
            claim_hash: link.claim_hash,
        };
        (!link.disconnecting && lease.current(self)).then_some(lease)
    }

    pub(crate) fn live_reserved(&self) -> bool {
        self.available()
            || self.revision.load(Ordering::Acquire) != 0
            || (self.settings.is_ok() && !matches!(self.link(), Ok(None)))
    }
}

impl LiveLease {
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn current(&self, central: &Central) -> bool {
        central.available() && central.revision.load(Ordering::Acquire) == self.revision
    }

    pub(crate) fn authorization(&self, central: &Central) -> Option<HeaderValue> {
        let _guard = central.fence.try_read().ok()?;
        let link = central.link().ok()??;
        if !self.current(central) || link.disconnecting || link.claim_hash != self.claim_hash {
            return None;
        }
        let mut header = HeaderValue::from_str(&format!("Bearer {}", link.credential)).ok()?;
        header.set_sensitive(true);
        Some(header)
    }

    // A late 401 from the previous socket cannot clear a newly installed claim.
    pub(crate) async fn rejected(&self, central: Arc<Central>) -> bool {
        let revision = self.revision;
        let hash = self.claim_hash.clone();
        tokio::task::spawn_blocking(move || {
            let Ok(_guard) = central.fence.write() else {
                return false;
            };
            if central.revision.load(Ordering::Acquire) == revision
                && central
                    .link()
                    .is_ok_and(|l| l.is_some_and(|l| !l.disconnecting && l.claim_hash == hash))
            {
                let _ = central.persist(None);
                return true;
            }
            false
        })
        .await
        .unwrap_or(false)
    }
}
