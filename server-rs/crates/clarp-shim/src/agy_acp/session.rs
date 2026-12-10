//! ACP stream notification handler (`Record`), `Turn` setup/stop, `Agent` teardown, and process reaping.

use super::*;

impl Handler for Record {
    fn notification(&mut self, message: &Value) -> io::Result<()> {
        let update = message["method"] == method::SESSION_UPDATE;
        if self.quiet && update {
            return Ok(());
        }
        if update && self.prompting && self.first_update_ms.is_none() {
            self.first_update_ms = Some(ms(self.launched));
        }
        // Antigravity is at work on the prompt whose message waits to be read: the read comes
        // before what it does with it. Only work counts: agy also says, on its own, which
        // commands it offers, what the conversation is called and how full it is, before it has
        // touched the message (seen in a stopped turn's spool, 23 Nov 2026).
        //
        // A piece that goes on with the message agy was writing when it took the new prompt is
        // the rest of that message, not work on the new one: the read waits for the message's
        // first paragraph break, so that the reply before the message stays whole (seen live on
        // 23 Nov 2026: "5 plus" | the message | " 4 is 9"). agy 1.5 may answer the message
        // inside the text it goes on writing, with no other sign until the answer; the break
        // is where that answer can begin. A blank line inside a code block is no such break: it
        // would cut the block in two. Where none comes, the read waits for what comes
        // after the message, or for the newer prompt's answer.
        let kind = message["params"]["update"]["sessionUpdate"].as_str();
        let chunk = update && kind == Some("agent_message_chunk");
        let goes_on = self.writing && chunk;
        let mut words = message["params"]["update"]["content"]["text"]
            .as_str()
            .filter(|_| chunk);
        // A cut ends the reply at a line end: what agy writes after it is left out, as agy
        // itself forgets it when the prompt is cancelled. Should agy stop writing before a line
        // end comes, the held message goes as a prompt of its own.
        let mut cut_at = None;
        match self.cut {
            Cut::Due | Cut::Cutting
                if update
                    && matches!(kind, Some("agent_message_chunk" | "agent_thought_chunk")) =>
            {
                let left = &message["params"]["update"]["content"]["text"];
                self.dropped += left.as_str().map_or(0, str::len);
                if self.keep_late {
                    self.late.push(message.clone());
                }
                return Ok(());
            }
            Cut::Line if goes_on => {
                if let Some(whole) = words
                    && let Some(end) = self.written.clone().line_end(whole)
                {
                    cut_at = Some(end);
                    words = Some(&whole[..end]);
                    self.dropped += whole.len() - end;
                    self.cut = Cut::Due;
                    self.wake = true;
                }
            }
            Cut::Line if update && works(message, &self.seen_tools) => {
                self.cut = Cut::Missed;
                self.wake = true;
            }
            _ => {}
        }
        let shortened;
        let message = match (cut_at, words) {
            (Some(_), Some(head)) => {
                shortened = with_words(message, head);
                &shortened
            }
            _ => message,
        };
        if chunk && !goes_on {
            self.written = Written::default();
        }
        let found = words.and_then(|words| self.written.take(words));
        // Where in this update the read goes: before it (0), or after the paragraph break.
        let read_at = if update && self.read_next.is_some() && works(message, &self.seen_tools) {
            if goes_on { found } else { Some(0) }
        } else {
            None
        };
        // What ends a message being written, as the Host reads it: a thought or a tool call.
        match kind {
            Some("agent_message_chunk") if update => {
                self.writing = true;
                self.thinking = false;
            }
            Some("agent_thought_chunk") if update => {
                self.writing = false;
                self.thinking = true;
            }
            Some("tool_call" | "tool_call_update") if update => {
                self.writing = false;
                self.thinking = false;
            }
            _ => {}
        }
        if let Some(id) = message["params"]["update"]["toolCallId"]
            .as_str()
            .filter(|id| !id.is_empty())
        {
            self.seen_tools.insert(id.to_string());
        }
        match schema::SessionUpdate::of_notification(message) {
            Some(schema::SessionUpdate::AgentMessageChunk { content }) => {
                self.answer_text
                    .push_str(words.unwrap_or_else(|| content.text()));
            }
            Some(
                schema::SessionUpdate::ToolCall(call) | schema::SessionUpdate::ToolCallUpdate(call),
            ) if !call.tool_call_id.is_empty() => {
                if may_outlive_prompt(&call) {
                    self.outliving_tool = true;
                }
                if call.ended() {
                    self.open_tools.remove(&call.tool_call_id);
                } else {
                    self.open_tools.insert(call.tool_call_id);
                }
            }
            _ => {}
        }
        // One line of the record each, short enough that the shim never splits it. A piece
        // with a paragraph break where the read goes is printed in two, the read between.
        let Some(at) = read_at else {
            return emit(&schema::bounded(message));
        };
        let words = words.unwrap_or_default();
        if at > 0 {
            emit(&schema::bounded(&with_words(message, &words[..at])))?;
        }
        if let Some(uuid) = self.read_next.take() {
            read_out(&uuid)?;
            self.took = Some(uuid);
        }
        if at == 0 {
            emit(&schema::bounded(message))
        } else if at < words.len() {
            emit(&schema::bounded(&with_words(message, &words[at..])))
        } else {
            Ok(())
        }
    }

    fn wakes(&mut self) -> bool {
        std::mem::take(&mut self.wake)
    }

    fn request(
        &mut self,
        asked: &str,
        params: &Value,
    ) -> io::Result<std::result::Result<Value, (i64, String)>> {
        if asked != method::REQUEST_PERMISSION {
            // No files and no terminal are offered: agy uses its own tools.
            return Ok(Err((
                code::METHOD_NOT_FOUND,
                "Method not found".to_string(),
            )));
        }
        let options = schema::permission_options(params);
        // After a Stop, nothing more is allowed: the request is answered as cancelled.
        let chosen = if self.stopping || self.read_only {
            None
        } else {
            schema::chosen(&options)
        };
        emit(&said(
            "permission",
            json!({
                "title": params["toolCall"]["title"],
                "toolCallId": params["toolCall"]["toolCallId"],
                "options": options.iter().map(|option| option.name.clone()).collect::<Vec<_>>(),
                "kind": chosen.map(|option| option.kind.clone()),
                "answer": chosen.map(|option| option.name.clone()),
                "stopped": self.stopping,
            }),
        ))?;
        Ok(Ok(schema::permission_outcome(chosen)))
    }
}


impl Turn {
    /// A request answered within the setup bound. A Stop before the prompt ends the turn; a
    /// message the Host sends meanwhile waits for the prompt.
    pub(super) fn setup(&mut self, asked: &str, params: Value) -> Result<std::result::Result<Answer, Ended>> {
        let id = self.client.send_request(asked, params)?;
        loop {
            match self.client.wait(id, SETUP_WAIT, None, &mut self.record)? {
                Err(Ended::Owner(Some(line))) => self.waiting.push(line),
                Err(Ended::Owner(None)) => self.owner_done = true,
                other => return Ok(other),
            }
        }
    }

    /// A Stop: the prompt that runs is cancelled, and the wait for its answer bounded. After
    /// it, what Antigravity asks is declined and no message is read.
    pub(super) fn stop(&mut self, session: &str) -> Result<()> {
        self.record.stopping = true;
        self.record.read_next = None;
        self.record.cut = Cut::None;
        if self.stopping.is_none() {
            self.stopping = Some(Instant::now() + Duration::from_millis(shared::CANCEL_WAIT_MS));
            let _ = self
                .client
                .notify(method::SESSION_CANCEL, json!({"sessionId": session}));
            emit(&said("cancel", json!({"session": session})))?;
        }
        Ok(())
    }
}

impl Agent {
    pub(super) fn end(&mut self, client: &mut Client<ChildStdin>) {
        client.close();
        if self.leaves_within(LEAVE_WAIT) {
            return;
        }
        let pid = Pid::from_raw(self.child.id() as i32);
        let _ = kill(pid, Signal::SIGTERM);
        if self.leaves_within(TERM_WAIT) {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Whether agy is gone within `wait`. A thread waits for it, so that no clock is polled.
    fn leaves_within(&mut self, wait: Duration) -> bool {
        let pid = self.child.id();
        let (gone, told) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = crate::observe_exit(pid);
            let _ = gone.send(());
        });
        if told.recv_timeout(wait).is_ok() {
            let _ = self.child.wait();
            return true;
        }
        false
    }
}

/// Ends what agy left behind that would keep the turn from ending: a process that still holds
/// the driver's standard output or error (the shim's pipes), which the shim waits for to close.
/// Only those: a process an agent started on purpose to outlive the turn (`nohup … > log &`, a
/// dev server, a watcher) writes elsewhere and is left running, as with the `agy` card. TERM
/// first, then KILL to whatever still holds them after a grace.
pub(super) fn reap() {
    let ours = own_pipes();
    if ours.is_empty() || holders(&ours).is_empty() {
        return;
    }
    for pid in holders(&ours) {
        let _ = kill(pid, Signal::SIGTERM);
    }
    std::thread::sleep(REAP_GRACE);
    for pid in holders(&ours) {
        let _ = kill(pid, Signal::SIGKILL);
    }
}

/// What the driver's standard output and error are, as `/proc` names them (`pipe:[…]`): only
/// pipes, which are the shim's, never a terminal or a file somebody else may share.
fn own_pipes() -> Vec<std::path::PathBuf> {
    [1, 2]
        .into_iter()
        .filter_map(|fd| std::fs::read_link(format!("/proc/self/fd/{fd}")).ok())
        .filter(|link| link.to_str().is_some_and(|link| link.starts_with("pipe:")))
        .collect()
}

/// The processes but the driver whose standard output or error is one of `ours`.
fn holders(ours: &[std::path::PathBuf]) -> Vec<Pid> {
    let me = getpid();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .map(Pid::from_raw)
        .filter(|pid| *pid != me)
        .filter(|pid| {
            [1, 2].into_iter().any(|fd| {
                std::fs::read_link(format!("/proc/{pid}/fd/{fd}"))
                    .is_ok_and(|link| ours.contains(&link))
            })
        })
        .collect()
}

