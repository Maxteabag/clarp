//! RPC framing, notifications, interrupt/steer handling, and terminal cleanup for the Codex lane.

use super::*;
use crate::now_ms;

impl Lane {
    pub(super) fn stop(&mut self, attempt: (u64, u32), grace: Duration) -> io::Result<()> {
        if !self.holds(attempt) {
            return Ok(());
        }
        self.fenced = true;
        self.deferred_goal = false;
        self.fence_pause = None;
        let native = self.slot.native_turn().map(str::to_owned);
        // Pause before interrupting. Even on a refusal, attempt the interrupt
        // and keep the fence against the next unsolicited notification.
        let paused = if self.uncertain_goal
            || self
                .goal
                .as_ref()
                .is_some_and(|goal| goal["status"] == "active")
        {
            let result = self.rpc(
                "thread/goal/set",
                json!({"threadId": self.thread, "status": "paused"}),
            );
            if let Ok(result) = &result {
                self.apply_goal(&result["goal"]);
            }
            result.map(|_| ())
        } else {
            Ok(())
        };
        if let Some(native) = native {
            let interrupted = self.rpc(
                "turn/interrupt",
                json!({"threadId": self.thread, "turnId": native}),
            );
            // The turn's commands end with the turn's end (`end_terminals`).
            // Codex has the Stop's time to end the turn: at once when it did not answer.
            if self.holds(attempt) {
                let grace = if interrupted.is_ok() {
                    grace
                } else {
                    Duration::ZERO
                };
                self.stop_deadline = Some((Instant::now() + grace, attempt));
            }
            interrupted?;
        } else {
            self.clear_slot()?;
        }
        paused
    }

    /// More of the user's words for the running turn. Codex refuses them when that turn is
    /// no longer the active one (`expectedTurnId`), and then they wait for a turn of their
    /// own. Accepted, they are read once their receipt is in the spool.
    pub(super) fn steer(&mut self, attempt: (u64, u32), id: &str, text: &str) -> io::Result<()> {
        if !self.holds(attempt) {
            return Err(io::Error::other(
                "the Codex lane does not hold this attempt",
            ));
        }
        if self.stop_deadline.is_some() {
            return Err(io::Error::other("the turn is being stopped"));
        }
        let Some(native) = self.slot.native_turn().map(str::to_owned) else {
            return Err(io::Error::other("the Codex turn has not started"));
        };
        if id.is_empty() || text.trim().is_empty() {
            return Err(io::Error::other("steered words need an id and a text"));
        }
        self.rpc(
            "turn/steer",
            json!({
                "threadId": self.thread,
                "expectedTurnId": native,
                "clientUserMessageId": id,
                "input": [{"type": "text", "text": text}],
            }),
        )?;
        self.slot.steered(id);
        Ok(())
    }

    /// Before a turn's end is written: whether Codex took in steered words it did not say it
    /// read. Codex 0.167.1 says each at once, and drops what an interrupt caught before it
    /// was read (23 Nov 2026); asking keeps a message from being lost or run twice should a
    /// later Codex differ. Returns what Codex said meanwhile, to be handled after the end.
    pub(super) fn check_reads(&mut self) -> Vec<(String, Value)> {
        let unread = self.slot.unread();
        let Some(native) = self.slot.native_turn().map(str::to_owned) else {
            return Vec::new();
        };
        if unread.is_empty() {
            return Vec::new();
        }
        let Ok(id) = self
            .server
            .request(
                "thread/turns/list",
                json!({"threadId": self.thread, "limit": 3, "sortDirection": "desc", "itemsView": "full"}),
            )
        else {
            return Vec::new();
        };
        let outer = std::mem::take(&mut self.early);
        let result = self.response(id, Some(id));
        let later = std::mem::replace(&mut self.early, outer);
        let Ok(result) = result else {
            return later;
        };
        let turns = result["data"].as_array().cloned().unwrap_or_default();
        let read: Vec<String> = turns
            .iter()
            .filter(|turn| turn["id"] == native.as_str())
            .flat_map(|turn| turn["items"].as_array().cloned().unwrap_or_default())
            .filter(|item| item["type"] == "userMessage")
            .filter_map(|item| item["clientId"].as_str().map(str::to_owned))
            .filter(|id| unread.contains(id))
            .collect();
        let now = now_ms();
        for id in read {
            if let Err(error) = self.slot.receipt(&id, now) {
                eprintln!("clarp-shim: Codex lane: a reading was not kept: {error}");
            }
        }
        later
    }

    pub(super) fn clear_slot(&mut self) -> io::Result<()> {
        self.idle.reset();
        self.stop_deadline = None;
        self.slot.cancel(now_ms())?;
        self.hint();
        self.followers.clear();
        self.turn_socket = None;
        self.login.release();
        self.weigh();
        self.show();
        Ok(())
    }

    pub(super) fn rpc(&mut self, method: &str, params: Value) -> io::Result<Value> {
        let id = self.server.request(method, params)?;
        self.response(id, None)
    }

    pub(super) fn response(&mut self, id: u64, starting: Option<u64>) -> io::Result<Value> {
        self.response_within(id, starting, RPC_LIMIT)
    }

    pub(super) fn response_within(
        &mut self,
        id: u64,
        starting: Option<u64>,
        limit: Duration,
    ) -> io::Result<Value> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(result) = self.stray.remove(&id) {
                return result.map_err(io::Error::other);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Codex request timed out",
                ));
            };
            match self.input.recv_timeout(remaining) {
                Ok(Input::Provider(Ok(Frame::Reply { id: found, result }))) if found == id => {
                    return result.map_err(io::Error::other);
                }
                Ok(Input::Provider(frame)) => {
                    self.frame(frame?, starting)?;
                }
                Ok(Input::ProviderGone) => {
                    return Err(io::Error::other("Codex app-server disconnected"));
                }
                Ok(event) if self.deferred.len() < BUFFER_MOST => self.deferred.push_back(event),
                Ok(_) => return Err(io::Error::other("Codex lane request backlog exceeded")),
                Err(error) => return Err(io::Error::other(error)),
            }
        }
    }

    pub(super) fn frame(&mut self, frame: Frame, starting: Option<u64>) -> io::Result<()> {
        match frame {
            Frame::Notification { method, params } => self.notice(&method, &params, starting),
            Frame::Request { id } => self.server.refuse_server_request(id),
            Frame::Reply { id, result } => {
                if self.fence_pause == Some(id) {
                    self.fence_pause = None;
                    if let Ok(reply) = result
                        && let Some(goal) = reply.get("goal")
                    {
                        self.apply_goal(goal);
                    }
                } else {
                    // Kept for a request still waited on further out. The oldest go first:
                    // what nobody waits for (an interrupt sent and not awaited) cannot pile up.
                    self.stray.insert(id, result);
                    while self.stray.len() > STRAY_MOST {
                        self.stray.pop_first();
                    }
                }
                Ok(())
            }
        }
    }

    pub(super) fn notice(&mut self, method: &str, params: &Value, starting: Option<u64>) -> io::Result<()> {
        // What Codex says of the thread's settings names the provider it runs on: held to the
        // lane's own, where it has one, before anything else of it is taken.
        let named = match method {
            "thread/settings/updated"
                if params["threadId"].as_str() == Some(self.thread.as_str()) =>
            {
                Some(params["threadSettings"]["modelProvider"].as_str())
            }
            "thread/started" if params["thread"]["id"].as_str() == Some(self.thread.as_str()) => {
                Some(params["thread"]["modelProvider"].as_str())
            }
            _ => None,
        };
        if let Some(named) = named {
            self.held_to_provider(named, false)?;
        }
        let thread = params["threadId"]
            .as_str()
            .or(params["turn"]["threadId"].as_str());
        if thread != Some(self.thread.as_str()) {
            return Ok(());
        }
        match method {
            "thread/goal/updated" => {
                if let Some(goal) = params.get("goal") {
                    self.apply_goal(goal);
                }
                return Ok(());
            }
            "thread/goal/cleared" => {
                self.apply_goal(&Value::Null);
                return Ok(());
            }
            _ => {}
        }
        if starting.is_some() {
            if self.early.len() >= BUFFER_MOST {
                return Err(io::Error::other("Codex turn notification backlog exceeded"));
            }
            self.early.push((method.to_owned(), params.clone()));
            return Ok(());
        }
        let now = now_ms();
        if method == "turn/started"
            && let Some(native) = params["turn"]["id"].as_str()
        {
            if self.slot.native_turn() == Some(native) {
                return Ok(());
            }
            let admitted = !self.fenced
                && self
                    .slot
                    .bind(None, &self.thread, native, self.server.pid(), now, false)?;
            if !admitted {
                self.reject_start(native)?;
            } else {
                self.show();
            }
        }
        if method == "turn/completed"
            && self.rejected_turn.as_deref() == params["turn"]["id"].as_str()
            && self.rejected_turn.take().is_some()
        {
            self.end_terminals();
            self.show();
            return Ok(());
        }
        let later = if method == "turn/completed"
            && self.slot.native_turn().is_some()
            && self.slot.native_turn() == params["turn"]["id"].as_str()
        {
            self.check_reads()
        } else {
            Vec::new()
        };
        if self.slot.notification(method, params, now)? {
            self.clear_slot()?;
            self.end_terminals();
        } else {
            self.hint();
        }
        for (method, params) in later {
            self.notice(&method, &params, None)?;
        }
        Ok(())
    }

    /// What Codex keeps for a turn ends with the turn, however it ended, as with exec: Codex
    /// ends a turn but leaves the commands it started running as the thread's background
    /// terminals (seen on 23 Nov 2026: a stopped turn's `sleep 30` lived on in the idle lane;
    /// probed with 0.167.1, `thread/backgroundTerminals/clean` ends them within a second). A
    /// process the agent detached itself is not one of them and is not touched (the lead's rule
    /// of 23 Nov 2026, as for Antigravity). Not waited for: its reply is kept with the other
    /// stray replies.
    pub(super) fn end_terminals(&mut self) {
        if let Err(error) = self.server.request(
            "thread/backgroundTerminals/clean",
            json!({"threadId": self.thread}),
        ) {
            eprintln!("clarp-shim: Codex lane: a turn's commands were not ended: {error}");
        }
    }

    /// Bounded: a lane that leaves never waits long for Codex (the lead's ruling of 23 Nov
    /// 2026: a clean before every normal exit).
    pub(super) fn end_terminals_before_leaving(&mut self) {
        if self.server.is_ended() || !self.loaded {
            return;
        }
        let Ok(id) = self.server.request(
            "thread/backgroundTerminals/clean",
            json!({"threadId": self.thread}),
        ) else {
            return;
        };
        let _ = self.response_within(id, None, EXIT_CLEAN_LIMIT);
    }

    fn reject_start(&mut self, native: &str) -> io::Result<()> {
        if self.rejected_turn.as_deref() == Some(native) {
            return Ok(());
        }
        let active = self
            .goal
            .as_ref()
            .is_some_and(|goal| goal["status"] == "active");
        self.deferred_goal |= active && !self.fenced;
        self.fenced = true;
        self.rejected_turn = Some(native.to_owned());
        if (!self.loaded || active) && self.fence_pause.is_none() {
            self.fence_pause = Some(self.server.request(
                "thread/goal/set",
                json!({"threadId": self.thread, "status": "paused"}),
            )?);
        }
        self.server.request(
            "turn/interrupt",
            json!({"threadId": self.thread, "turnId": native}),
        )?;
        self.show();
        Ok(())
    }
}


pub(super) fn goal_time(value: &Value) -> Option<i64> {
    let n = value.as_i64().or_else(|| value.as_str()?.parse().ok())?;
    match n {
        1..100_000_000_000 => Some(n * 1_000),
        100_000_000_000.. => Some(n),
        _ => None,
    }
}
