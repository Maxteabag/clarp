use super::*;

impl ClaudeInterpreter {
    /// A whole message, or a whole block of one: where the tool calls are complete.
    pub(super) fn on_assistant(&mut self, event: &Value, t: i64, out: &mut Vec<Signal>) {
        let message = &event["message"];
        let id = text_of(&message["id"]).to_string();
        let Some(content) = message["content"].as_array() else {
            return;
        };
        // A message, the agent's or the tool's own about the provider: the retries are over,
        // answered or given up.
        if matches!(self.activity, Some(Activity::Retrying(_))) {
            self.moved(Activity::Thinking, out);
        }
        // When the provider cannot be reached or refuses, Claude Code writes the error where a
        // message of the agent would be. The agent did not say it: it is why the turn failed.
        let marked = |value: &Value| value["isApiErrorMessage"].as_bool() == Some(true);
        if marked(event) || marked(message) || text_of(&message["model"]) == "<synthetic>" {
            let said = content_text(&Value::Array(content.clone()));
            if !said.trim().is_empty() {
                self.api_error = Some(said);
            }
            return;
        }
        // How full the conversation is: what this answer was made from, sent anew, read from
        // the cache and written to it. The sum a turn's result says counts every step of the
        // turn anew, and says nothing of that (the Python Host reads the same off the
        // transcript's last answer, `claude_transcript.context_tokens_from_jsonl`).
        let said = message["usage"].as_object();
        if let Some(usage) = said.filter(|usage| !usage.is_empty()) {
            let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
            out.push(Signal::Context {
                tokens: count("input_tokens")
                    + count("cache_read_input_tokens")
                    + count("cache_creation_input_tokens"),
            });
        }
        let streamed = if id.is_empty() {
            self.draft
                .as_ref()
                .is_some_and(|draft| draft.id.is_empty() && draft.streamed_text)
        } else {
            self.streamed.contains(&id)
        };
        for block in content {
            match text_of(&block["type"]) {
                "tool_use" | "server_tool_use" => {
                    let call_id = text_of(&block["id"]);
                    if call_id.is_empty() {
                        continue;
                    }
                    let name = match text_of(&block["name"]) {
                        "" => "tool",
                        name => name,
                    };
                    self.announce(call_id, name, out);
                    if !self.tools.contains_key(call_id) {
                        // The call belongs to its message, and is told when that message
                        // is whole: after the reply it is shown on.
                        self.draft_for(&id, out).tools.push(call_id.to_string());
                        let cell = if clarp_kernel::helper_cells::is_helper(name)
                            && block["type"] == "tool_use"
                        {
                            let state =
                                clarp_kernel::helper_cells::started(call_id, &block["input"]);
                            let cell =
                                clarp_kernel::helper_cells::shown(&state, &Default::default());
                            self.helpers.insert(call_id.to_owned(), state);
                            Some(cell)
                        } else {
                            None
                        };
                        let call = ToolCall {
                            cell,
                            origin: clarp_kernel::turn::Origin::User,
                            id: call_id.to_string(),
                            turn: self.turn,
                            name: name.to_string(),
                            input: block["input"].clone(),
                            status: ToolStatus::Running,
                            output: None,
                            started_at_ms: t,
                            ended_at_ms: None,
                            ..ToolCall::default()
                        };
                        self.tools.insert(call_id.to_string(), call);
                    }
                }
                "text" if !streamed => {
                    let text = text_of(&block["text"]);
                    if text.is_empty() {
                        continue;
                    }
                    // A message that arrives whole was not seen being written: the agent is
                    // said to be answering only while its answer streams, as the Python Host
                    // says it.
                    let draft = self.draft_for(&id, out);
                    let index = draft.blocks.len() as u64;
                    draft.blocks.push((index, text.to_string()));
                    self.live(out);
                }
                _ => {}
            }
        }
        // A complete Agent/Task block can run for minutes before another
        // parent message arrives. Publish its row as soon as the call is known.
        if self
            .draft
            .as_ref()
            .is_some_and(|d| d.tools.iter().any(|id| self.helpers.contains_key(id)))
        {
            self.settle(out);
        }
    }

    /// What came back to the agent: the results of its tool calls.
    pub(super) fn on_user(&mut self, message: &Value, meta: &Value, t: i64, out: &mut Vec<Signal>) {
        let Some(content) = message["content"].as_array() else {
            return;
        };
        // A result of a call the message being written makes: that message is whole enough.
        let answered = |draft: &Draft| {
            content.iter().any(|block| {
                text_of(&block["type"]) == "tool_result"
                    && draft
                        .tools
                        .iter()
                        .any(|call| call == text_of(&block["tool_use_id"]))
            })
        };
        if self.draft.as_ref().is_some_and(answered) {
            self.settle(out);
        }
        let mut finished = false;
        for block in content {
            if text_of(&block["type"]) != "tool_result" {
                continue;
            }
            let Some(call) = self.tools.get_mut(text_of(&block["tool_use_id"])) else {
                continue;
            };
            // A call that started work in the background returns at once, with the task's id.
            if let Some(task) = meta["backgroundTaskId"]
                .as_str()
                .filter(|id| !id.is_empty())
            {
                self.background.insert(call.id.clone(), task.to_string());
            }
            if let Some(state) = self.helpers.get_mut(&call.id) {
                clarp_kernel::helper_cells::returned(state, block, meta);
                update_helper(call, state, t, out);
                finished |= call.status != ToolStatus::Running;
                continue;
            }
            if call.status != ToolStatus::Running {
                continue;
            }
            call.status = if block["is_error"].as_bool().unwrap_or(false) {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            };
            call.output = Some(shorten(&result_text(&block["content"]), MAX_TOOL_OUTPUT));
            call.ended_at_ms = Some(t);
            out.push(Signal::Tool(call.clone()));
            finished = true;
        }
        if finished {
            self.moved(Activity::Thinking, out);
        }
    }

    pub(super) fn helper_notifications(&mut self, text: &str, t: i64, out: &mut Vec<Signal>) {
        if !text.contains("<task-notification>") {
            return;
        }
        clarp_kernel::helper_cells::notifications(text, |id, status, agent, result| {
            // Background work whose end is told is over, named by its call or its task.
            self.background
                .retain(|call, task| call != id && (agent.is_empty() || task != agent));
            if let Some(state) = self.helpers.get_mut(id)
                && let Some(call) = self.tools.get_mut(id)
            {
                clarp_kernel::helper_cells::notified(state, status, agent, result);
                update_helper(call, state, t, out);
            }
        });
    }

    pub(super) fn on_exit(&mut self, code: Option<i32>, signal: Option<i32>, out: &mut Vec<Signal>) {
        if self.ended {
            return;
        }
        self.ended = true;
        // A tool that still runs when the process goes is left as it is: what becomes of
        // it follows from how the turn ended, which is the Host's to say.
        self.settle(out);
        // What Claude Code said went wrong comes first; what else is known comes after it.
        let api_error = self.api_error.take();
        let failed = |detail: String| RunOutcome::Failed {
            reason: match &api_error {
                Some(said) if !detail.contains(said.as_str()) => {
                    shorten(&format!("{said}\n{detail}"), 900)
                }
                _ => detail,
            },
        };
        let completed = signal.is_none()
            && code == Some(0)
            && self.result.as_ref().is_some_and(|result| !result.is_error);
        // A turn that completed did so, whatever was said of the account on the way.
        let outcome = if self.usage_limit && !completed {
            // In the tool's own words, which say which window and when; read as a usage
            // limit, as the refusal said it is. A result that is no error is the agent's
            // answer, not the tool's words on the refusal.
            let said = api_error
                .clone()
                .or_else(|| {
                    let failed = self.result.as_ref().filter(|result| result.is_error);
                    failed.map(|result| result.text.clone())
                })
                .map(|said| shorten(said.trim(), 600))
                .unwrap_or_default();
            let limit = |reason: &str| failures::classify_error(reason) == failures::USAGE_LIMIT;
            let prefixed = format!("{USAGE_LIMIT}: {said}");
            let reason = if said.is_empty() {
                USAGE_LIMIT.to_string()
            } else if limit(&said) {
                said
            } else if limit(&prefixed) {
                prefixed
            } else {
                // Words that read as another failure before they read as a limit would make
                // the turn that: the refusal alone is said.
                USAGE_LIMIT.to_string()
            };
            if let Some(at_ms) = self.resets_at_ms {
                out.push(Signal::OutUntil { at_ms });
            }
            RunOutcome::Failed { reason }
        } else if let Some(signal) = signal {
            RunOutcome::Interrupted {
                reason: format!("claude was ended by signal {signal}"),
            }
        } else if let Some(result) = self
            .result
            .as_ref()
            .filter(|result| result.terminal_reason == "prompt_too_long")
        {
            // The conversation no longer fits the model. The tool exits badly on it, which
            // says nothing more: its own words say how much too long it is.
            let said = match result.text.trim() {
                "" => api_error.as_deref().unwrap_or_default(),
                said => said,
            };
            RunOutcome::Failed {
                reason: failures::prompt_too_long(&shorten(said, 600)),
            }
        } else if code != Some(0) {
            failed(
                self.stderr
                    .text()
                    .unwrap_or_else(|| format!("claude exited with code {}", code.unwrap_or(-1))),
            )
        } else {
            match &self.result {
                None => failed(
                    self.stderr
                        .text()
                        .unwrap_or_else(|| "claude ended without a result".to_string()),
                ),
                Some(result) if result.is_error => failed(if result.text.trim().is_empty() {
                    "claude reported an error".to_string()
                } else {
                    shorten(&result.text, 600)
                }),
                Some(_) => RunOutcome::Completed,
            }
        };
        out.push(Signal::Ended(outcome));
    }
}
