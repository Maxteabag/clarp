use std::io;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::steer::{Settle, answered_itself, any_taken_in, proven, taken_in};
use super::*;

impl Lane {
    fn session_runs(&self) -> Option<bool> {
        let list = self.serve.client.get("/session/status", 10).ok()?;
        Some(matches!(
            list[&self.thread]["type"].as_str(),
            Some("busy" | "retry")
        ))
    }

    /// Whether OpenCode answered any of these messages already, by the session's last messages:
    /// an answer names the last message it took in (`parentID`), which is this one or one
    /// stored after it ([`taken_in`]). Unknown is no.
    fn answered(&self, messages: &[(String, String)]) -> bool {
        self.stored()
            .is_some_and(|list| any_taken_in(&list, messages))
    }

    /// The session's last messages, as OpenCode stored them and in the order it lists them.
    fn stored(&self) -> Option<Value> {
        let path = format!(
            "/session/{}/message?limit=50",
            crate::opencode_http::component(&self.thread)
        );
        self.serve
            .client
            .get(&path, 10)
            .ok()
            .filter(Value::is_array)
    }

    /// At the idle that ends the turn: the steered words OpenCode stored and has not read are
    /// taken out of the session, so the Host runs them as a turn of their own and OpenCode never
    /// meets them twice. Unless [`Settle::Done`], the turn stays open until a later idle.
    ///
    /// OpenCode 1.18 starts no run by itself for words stored while its run went on: such a
    /// prompt only waits for that run (`effect/runner.ts`, `ensureRunning`). But words that
    /// reach it after that run ended start a run of their own, which can come after the idle
    /// the lane is reading now: then the session is busy again, or has even answered them
    /// already with that answer still on its way to the lane, and the words are this turn's.
    /// A delete the session refuses as busy (409) says the same. A Stop's idle comes after an
    /// abort: words the stored messages prove answered are read, and the rest are taken back as
    /// they are. Words not taken back otherwise count as read, so that the Host never runs them
    /// a second time; after a Stop the Host does not count that and gives them back.
    ///
    /// `by_order`: an answer that took the words in by message order holds the turn open
    /// ([`Settle::ByOrder`]); a recheck that found no run since passes false.
    fn take_back_unread(&mut self, stopping: bool, by_order: bool) -> io::Result<Settle> {
        let unread = match self.turn.as_ref() {
            Some(turn) => turn.unread(),
            None => return Ok(Settle::Done),
        };
        // A Stop's idle: words OpenCode answered themselves, whose answer's start the lane never
        // heard, were read; deleting them would delete what OpenCode answered, and the Host would
        // run them again (issue 933: OpenCode 1.18.33 ran a steered message's tool twice). So
        // were words only assumed read, which the Host does not count after a Stop. The
        // session's stored messages decide ([`answered_itself`]); what they do not show, or a
        // list that cannot be read, is taken back as before, and an assumption stays one.
        let unread = if stopping {
            self.read_by_stored(unread)?
        } else {
            unread
        };
        if unread.is_empty() {
            return Ok(Settle::Done);
        }
        if !stopping && self.session_runs() == Some(true) {
            return Ok(Settle::Runs);
        }
        if !stopping && by_order && self.answered(&unread) {
            return Ok(Settle::ByOrder);
        }
        for (message, id) in unread {
            let path = format!(
                "/session/{}/message/{}",
                crate::opencode_http::component(&self.thread),
                crate::opencode_http::component(&message)
            );
            match self.serve.client.delete(&path, 10) {
                Ok(200..=299) => {}
                Ok(409) if !stopping => return Ok(Settle::Runs),
                // Not OpenCode's record that it read them: the Host counts this only for a turn
                // that was not stopped, and gives the words of a stopped one back.
                answer => {
                    eprintln!(
                        "clarp-shim: OpenCode lane: steered words were not taken back ({answer:?}), and count as read"
                    );
                    if let Some(turn) = self.turn.as_mut() {
                        turn.spool.steer_assumed(&id, crate::now_ms())?;
                    }
                }
            }
        }
        Ok(Settle::Done)
    }

    /// Writes as read, confirmed, the turn's steered words the session's stored messages show
    /// OpenCode answered themselves ([`answered_itself`]), of the `unread` ones and of those only
    /// assumed read, in the order they were posted, and returns the `unread` rest. An answer to
    /// later words is no proof here: those earlier words may never have been stored. A list that
    /// cannot be read proves nothing.
    fn read_by_stored(
        &mut self,
        unread: Vec<(String, String)>,
    ) -> io::Result<Vec<(String, String)>> {
        let open: Vec<(String, String)> = match self.turn.as_ref() {
            Some(turn) => turn
                .steered
                .iter()
                .filter(|(_, id)| !turn.spool.was_confirmed(id))
                .cloned()
                .collect(),
            None => return Ok(unread),
        };
        if open.is_empty() {
            return Ok(unread);
        }
        let Some(list) = self.stored() else {
            return Ok(unread);
        };
        let Some(turn) = self.turn.as_mut() else {
            return Ok(unread);
        };
        let now = crate::now_ms();
        for (message, id) in &open {
            if answered_itself(&list, message) {
                turn.spool.steer_read(id, now)?;
            }
        }
        Ok(unread
            .into_iter()
            .filter(|(_, id)| !turn.spool.was_confirmed(id))
            .collect())
    }

    /// The recheck of a turn held open by message order alone (issue 864): no run came, or its
    /// events were lost. The session's stored messages decide, with no clock and no id order:
    /// words OpenCode answered by one of this turn's own steers posted with or after them
    /// ([`proven`]) were read, and are written so; the rest are taken back and run as a turn of
    /// their own, and the turn ends as its idle would have. A list that cannot be read holds the
    /// turn for one more recheck (`failed` says this is it); after that it ends without it.
    pub(super) fn look_again(&mut self, failed: bool) {
        let Some((stopping, unread, posted, order)) = self.turn.as_ref().map(|turn| {
            (
                turn.stopping,
                turn.unread(),
                turn.steered.clone(),
                turn.order.clone(),
            )
        }) else {
            return;
        };
        match self.stored() {
            Some(list) => {
                let now = crate::now_ms();
                // Inferred from another message, a reading is only assumed (issue 933).
                let read = unread
                    .iter()
                    .filter(|(message, _)| proven(&list, &posted, &order, message))
                    .try_for_each(|(message, id)| match self.turn.as_mut() {
                        Some(turn) if answered_itself(&list, message) => {
                            turn.spool.steer_read(id, now)
                        }
                        Some(turn) => turn.spool.steer_assumed(id, now),
                        None => Ok(()),
                    });
                if let Err(error) = read {
                    return self.end(Some(1), None, Some(&error.to_string()));
                }
            }
            None if !failed && !unread.is_empty() => {
                self.recheck = Some((Instant::now() + RECHECK, true));
                return self.hint();
            }
            None => {}
        }
        match self.take_back_unread(stopping, false) {
            Ok(Settle::Runs) => self.hint(),
            Ok(_) if stopping => self.end(None, Some(nix::libc::SIGINT), None),
            Ok(_) => self.end(Some(0), None, None),
            Err(error) => self.end(Some(1), None, Some(&error.to_string())),
        }
    }

    pub(super) fn event(&mut self, event: &Value) {
        let props = &event["properties"];
        if props["sessionID"].as_str() == Some(&self.thread) {
            match event["type"].as_str() {
                Some("session.status") => {
                    self.session_busy = props["status"]["type"] != "idle";
                    // The run that message order said was coming: the turn goes on with it.
                    if self.session_busy {
                        self.recheck = None;
                    }
                }
                Some("session.idle") => self.session_busy = false,
                _ => {}
            }
        }
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        if event["type"] == "message.updated"
            && props["info"]["sessionID"].as_str() == Some(&self.thread)
        {
            turn.order.told(&props["info"], &turn.steered);
        }
        // Steered words are read when an answer that took them in starts: its parent, the last
        // message it took in, is theirs or stored after theirs. Each is written in the order they
        // were posted, and durable, before anything of that answer.
        let info = &props["info"];
        if event["type"] == "message.updated"
            && info["sessionID"].as_str() == Some(&self.thread)
            && info["role"] == "assistant"
            // OpenCode's summary for itself as it compacts its context answers no one (issue
            // 874): the answer after it reads what it took in.
            && !compaction(info)
            && let Some(parent) = info["parentID"].as_str()
        {
            let now = crate::now_ms();
            // Only the answer's own parent is OpenCode's record of a reading; the words before it
            // are taken in by id order, an inference (issue 933).
            let read = turn
                .steered
                .iter()
                .filter(|(message, _)| taken_in(message, parent))
                .try_for_each(|(message, id)| {
                    if message == parent {
                        turn.spool.steer_read(id, now)
                    } else {
                        turn.spool.steer_assumed(id, now)
                    }
                });
            if let Err(error) = read {
                self.end(Some(1), None, Some(&error.to_string()));
                return;
            }
        }
        let mut lines = Vec::new();
        let seen = turn.follow.see(&self.serve.client, event, &mut |line| {
            lines.push(line.to_string());
            Ok(())
        });
        let now = crate::now_ms();
        let written = lines
            .into_iter()
            .try_for_each(|line| turn.spool.out(&line, now));
        let stopping = turn.stopping;
        if let Err(error) = written {
            self.end(Some(1), None, Some(&error.to_string()));
            return;
        }
        // A turn held open for its recheck: another idle of the same run (OpenCode tells each
        // idle twice, as a status and as `session.idle`) decides nothing; the recheck does. A
        // run that came since cleared the recheck with its busy event; a Stop's idle ends it.
        if matches!(seen, Ok(true)) && self.recheck.is_some() && !stopping {
            return self.hint();
        }
        if matches!(seen, Ok(true)) {
            match self.take_back_unread(stopping, true) {
                Ok(Settle::Done) => {}
                // The session runs the steered words: the turn goes on to its next idle.
                Ok(Settle::Runs) => return self.hint(),
                // Only message order says a run took them in: it must show within RECHECK.
                Ok(Settle::ByOrder) => {
                    self.recheck = Some((Instant::now() + RECHECK, false));
                    return self.hint();
                }
                Err(error) => return self.end(Some(1), None, Some(&error.to_string())),
            }
        }
        match seen {
            Ok(true) if stopping => self.end(None, Some(nix::libc::SIGINT), None),
            Ok(true) => self.end(Some(0), None, None),
            Ok(false) => self.hint(),
            Err(error) => self.end(Some(1), None, Some(&error.to_string())),
        }
    }

    /// A Stop: OpenCode is told to abort the turn, and the idle that follows ends it as
    /// stopped. The server is kept; one that does not end the turn within `grace` is ended.
    pub(super) fn stop(&mut self, attempt: (u64, u32), grace: Duration) {
        if !self.holds(attempt) {
            return;
        }
        if let Some(turn) = self.turn.as_mut() {
            turn.stopping = true;
        }
        let aborted = self.serve.client.abort(&self.thread, 3);
        let grace = if aborted.is_ok() {
            grace
        } else {
            Duration::ZERO
        };
        self.stop_deadline = Some((Instant::now() + grace, attempt));
    }

    /// Ends the claim's turn in its spool, once: `error` goes to its error lines first.
    pub(super) fn end(&mut self, code: Option<i32>, signal: Option<i32>, error: Option<&str>) {
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        let now = crate::now_ms();
        let mut ended = || -> io::Result<()> {
            if let Some(error) = error {
                turn.spool.err(error, now)?;
            }
            // How the turn ended is how the steered words read into it ended; a stopped turn
            // says nothing, and they ended with it.
            match (code, signal) {
                (_, Some(_)) => {}
                (Some(0), None) => turn.spool.turn_completed(now)?,
                _ => turn
                    .spool
                    .turn_failed(error.unwrap_or("the OpenCode turn failed"), now)?,
            }
            turn.spool.exit(code, signal, now)
        };
        if let Err(error) = ended() {
            eprintln!("clarp-shim: OpenCode lane: a turn's end was not kept: {error}");
        }
        self.stop_deadline = None;
        self.recheck = None;
        self.hint();
        self.followers.clear();
        self.turn_socket = None;
        self.login.release();
        self.idle.reset();
        self.weigh();
    }
}
