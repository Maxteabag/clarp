use super::*;

impl Actor {
    pub(super) fn authorized(
        &mut self,
        begun: Begun,
        outcome: Result<(Serve, Value), String>,
        reply: oneshot::Sender<Answer>,
    ) {
        let Begun {
            provider,
            attempt,
            started_at,
            label,
            method,
            shelf,
        } = begun;
        let failed = |error: &str| {
            rules::task(&rules::Task {
                provider: &provider,
                status: "failed",
                started_at,
                method_label: &label,
                authorization: &Value::Null,
                error,
                code_submitted: false,
            })
        };
        let (serve, authorization) = match outcome {
            Err(why) => {
                let task = failed(&rules::bounded_error(&why));
                self.tasks.insert(provider.clone(), task.clone());
                let _ = reply.send((202, task));
                return;
            }
            Ok((serve, answer)) => match rules::authorization(&answer) {
                Some(authorization) => (serve, authorization),
                None => {
                    // An answer of another shape fails the sign-in and ends its server (R156).
                    drop(serve);
                    let task = failed(rules::NOT_ANSWERED);
                    self.tasks.insert(provider.clone(), task.clone());
                    let _ = reply.send((202, task));
                    return;
                }
            },
        };
        let mode = match &authorization["method"] {
            Value::String(mode) => mode.clone(),
            _ => String::new(),
        };
        if let Some(mut earlier) = self.sessions.remove(&provider) {
            let serve = earlier.serve.take();
            std::thread::spawn(move || drop(serve));
        }
        let task = rules::task(&rules::Task {
            provider: &provider,
            status: "running",
            started_at,
            method_label: &label,
            authorization: &authorization,
            error: "",
            code_submitted: false,
        });
        self.tasks.insert(provider.clone(), task.clone());
        let client = serve.client.clone();
        if mode == "auto" {
            let tell = self.asks.clone();
            let waiting = client.clone();
            let named = provider.clone();
            std::thread::spawn(move || {
                let path = format!("/provider/{named}/oauth/callback");
                let body = json!({ "method": method });
                let seconds = u64::try_from(rules::LOGIN_TIMEOUT_SECONDS).unwrap_or(600);
                let outcome = waiting.request("POST", &path, Some(&body), seconds);
                let _ = tell.send(Ask::Called {
                    provider: named,
                    attempt,
                    outcome,
                    code: false,
                    reply: None,
                });
            });
        }
        let session = Session {
            attempt,
            method,
            deadline: (mode != "auto").then(|| Instant::now() + self.timeout),
            mode,
            started_at,
            label,
            authorization,
            client,
            serve: Some(serve),
            finishing: false,
            shelf,
        };
        self.sessions.insert(provider, session);
        let _ = reply.send((202, task));
    }

    pub(super) fn code(&mut self, provider: &str, code: String, reply: oneshot::Sender<Answer>) {
        let running = self
            .tasks
            .get(provider)
            .is_some_and(|t| t["status"] == "running");
        let Some(session) = self.sessions.get(provider).filter(|_| running) else {
            let _ = reply.send(refusal(&Refused::Conflict(rules::NO_CODE_WAITING.into())));
            return;
        };
        if session.mode != "code" {
            let _ = reply.send(refusal(&Refused::Conflict(rules::NOT_ASKING_CODE.into())));
            return;
        }
        if let Some(Value::Object(task)) = self.tasks.get_mut(provider) {
            task.insert("awaiting_code".into(), json!(false));
            task.insert("code_submitted".into(), json!(true));
        }
        let (client, attempt, method) = (session.client.clone(), session.attempt, session.method);
        let tell = self.asks.clone();
        let provider = provider.to_string();
        std::thread::spawn(move || {
            let path = format!("/provider/{provider}/oauth/callback");
            let body = json!({ "method": method, "code": code });
            let outcome = client.request("POST", &path, Some(&body), 60);
            let _ = tell.send(Ask::Called {
                provider,
                attempt,
                outcome,
                code: true,
                reply: Some(reply),
            });
        });
    }

    /// Ends a sign-in once: its server is ended first, and only then is it told how it went,
    /// so whoever sees it complete reads a catalogue that has the provider's models.
    pub(super) fn finish(
        &mut self,
        provider: &str,
        attempt: u64,
        state: &'static str,
        error: String,
        reply: Option<oneshot::Sender<Answer>>,
    ) {
        let session = self
            .sessions
            .get_mut(provider)
            .filter(|s| s.attempt == attempt && !s.finishing);
        let Some(session) = session else {
            if let Some(reply) = reply {
                let _ = reply.send((200, self.task(provider)));
            }
            return;
        };
        session.finishing = true;
        session.deadline = None;
        let serve = session.serve.take();
        let shelf = session.shelf.clone();
        let tell = self.asks.clone();
        let provider = provider.to_string();
        std::thread::spawn(move || {
            drop(serve);
            let _ = tell.send(Ask::Closed {
                provider,
                attempt,
                state,
                error,
                shelf,
                reply,
            });
        });
    }

    pub(super) fn closed(
        &mut self,
        provider: &str,
        attempt: u64,
        state: &'static str,
        error: &str,
        shelf: &Shelf,
        reply: Option<oneshot::Sender<Answer>>,
    ) {
        if state == "complete" {
            shelf.forget();
        }
        let owned = self
            .sessions
            .get(provider)
            .is_some_and(|s| s.attempt == attempt);
        if owned && let Some(session) = self.sessions.remove(provider) {
            // Only this attempt's own task: a key saved or a sign-out meanwhile cleared it.
            let mine = self
                .tasks
                .get(provider)
                .is_some_and(|t| t["started_at"] == session.started_at);
            if mine {
                let task = rules::task(&rules::Task {
                    provider,
                    status: state,
                    started_at: session.started_at,
                    method_label: &session.label,
                    authorization: &session.authorization,
                    error,
                    code_submitted: false,
                });
                self.tasks.insert(provider.to_string(), task);
            }
        }
        if let Some(reply) = reply {
            let _ = reply.send((200, self.task(provider)));
        }
    }
}
