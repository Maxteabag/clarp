use super::*;

/// Deduplicates retried `/tools/run` write invocations by `call_id` (issue 884):
/// concurrent retries await the in-flight invocation, and later retries replay its final
/// [`ToolAnswer`] without running the tool a second time. Polling replies (`again_ms`) are
/// never cached.
#[derive(Default)]
pub struct CallLedger {
    inner: Mutex<CallLedgerState>,
}

#[derive(Default)]
struct CallLedgerState {
    entries: HashMap<String, CallLedgerEntry>,
    order: VecDeque<(String, Instant)>,
}

enum CallLedgerEntry {
    InFlight(tokio::sync::watch::Receiver<Option<ToolAnswer>>),
    Done { answer: ToolAnswer, at: Instant },
}

const CALL_LEDGER_MAX: usize = 4096;
const CALL_LEDGER_TTL: Duration = Duration::from_secs(15 * 60);

fn valid_call_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

struct InFlightGuard<'a> {
    ledger: &'a CallLedger,
    key: Option<String>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut state = self
                .ledger
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(state.entries.get(&key), Some(CallLedgerEntry::InFlight(_))) {
                state.entries.remove(&key);
            }
        }
    }
}

impl CallLedgerState {
    fn prune(&mut self, now: Instant) {
        while let Some((_, at)) = self.order.front() {
            let expired = now.saturating_duration_since(*at) >= CALL_LEDGER_TTL;
            let over_cap = self.entries.len() > CALL_LEDGER_MAX;
            if !expired && !over_cap {
                break;
            }
            let Some((old_key, old_at)) = self.order.pop_front() else {
                break;
            };
            let remove = matches!(
                self.entries.get(&old_key),
                Some(CallLedgerEntry::Done { at, .. }) if *at == old_at
            );
            if remove {
                self.entries.remove(&old_key);
            }
        }
    }
}

impl CallLedger {
    /// Runs `run` at most once per `(scope, call_id)` while the entry is in-flight or within
    /// [`CALL_LEDGER_TTL`]. Calls without a valid `call_id` always execute directly.
    pub async fn run_idempotent<F, Fut>(
        &self,
        scope: &str,
        call_id: Option<&str>,
        run: F,
    ) -> ToolAnswer
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ToolAnswer>,
    {
        let Some(call_id) = call_id.filter(|id| valid_call_id(id)) else {
            return run().await;
        };
        let key = format!("{scope}:{call_id}");
        loop {
            enum Action {
                Replay(ToolAnswer),
                Wait(tokio::sync::watch::Receiver<Option<ToolAnswer>>),
                Run(tokio::sync::watch::Sender<Option<ToolAnswer>>),
            }
            let action = {
                let mut state = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.prune(Instant::now());
                match state.entries.get(&key) {
                    Some(CallLedgerEntry::Done { answer, .. }) => Action::Replay(answer.clone()),
                    Some(CallLedgerEntry::InFlight(rx)) => Action::Wait(rx.clone()),
                    None => {
                        let (tx, rx) = tokio::sync::watch::channel(None);
                        state
                            .entries
                            .insert(key.clone(), CallLedgerEntry::InFlight(rx));
                        Action::Run(tx)
                    }
                }
            };
            match action {
                Action::Replay(answer) => return answer,
                Action::Wait(mut rx) => {
                    if rx.wait_for(Option::is_some).await.is_ok()
                        && let Some(answer) = rx.borrow().clone()
                    {
                        return answer;
                    }
                    // Original invocation dropped before completing; retry claiming the key.
                }
                Action::Run(tx) => {
                    let mut guard = InFlightGuard {
                        ledger: self,
                        key: Some(key.clone()),
                    };
                    let answer = run().await;
                    let _ = guard.key.take();
                    {
                        let mut state = self
                            .inner
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if answer.again_ms.is_none() {
                            let now = Instant::now();
                            state.entries.insert(
                                key.clone(),
                                CallLedgerEntry::Done {
                                    answer: answer.clone(),
                                    at: now,
                                },
                            );
                            state.order.push_back((key, now));
                            state.prune(now);
                        } else {
                            state.entries.remove(&key);
                        }
                    }
                    let _ = tx.send(Some(answer.clone()));
                    return answer;
                }
            }
        }
    }
}

