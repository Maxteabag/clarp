use super::*;
use crate::mcp::Session;

struct Invocation<'a> {
    id: &'a str,
    user: String,
    origin: String,
    login: String,
    revision: String,
    session: String,
    config: Config,
    policy: Policy,
}

impl Invocation<'_> {
    fn check(&self, db: &Connection, p: &Identity, actor: &impl Access) -> Result<()> {
        if p.user != self.user
            || self.policy != actor.policy(db, self.id, &self.config.url)?
            || load(db, self.id)?.1 != self.revision
            || !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM connector_grants WHERE who=? AND id=? AND login=?)",
                (&self.user, self.id, &self.login),
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
    fn binding(&self, name: &str, args: &Value) -> Result<String> {
        Ok(digest(&serde_json::to_vec(&(
            &self.user,
            &self.origin,
            self.id,
            &self.revision,
            &self.policy,
            &self.login,
            &self.session,
            name,
            args,
        ))?))
    }
}

impl Broker {
    // Only return actual pending connector calls. An unrelated decision
    // with a similar title or a hand-written payload is never eligible.
    pub(crate) fn approvals(&self, actor: &impl Access, id: &str) -> Result<Value> {
        self.authorized(actor, |db, p| {
            if !p.manage || p.agent.is_some() {
                return Err(Error::Forbidden);
            }
            let mut query = db.prepare(
                "SELECT id,agent_id,tool_name,arguments_json,requested_by_user_id,expires_at
                FROM connector_approvals WHERE server_id=? AND status='pending' AND expires_at>?
                ORDER BY created_at",
            )?;
            let mut rows = query.query((id, now() * 1000))?;
            let mut cards = Vec::new();
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let session: String = row.get(1)?;
                let user: String = row.get(4)?;
                let (args, revision) = if p.org {
                    (serde_json::from_str::<Value>(&row.get::<_, String>(3)?)?, 1)
                } else if p.user == user {
                    let Some(card) = actor.pending(&session, &key) else {
                        continue;
                    };
                    card
                } else {
                    continue;
                };
                cards.push(json!({
                    "approval_id":key,"session":session,"tool":row.get::<_,String>(2)?,
                    "arguments":args,"requested_by_user_id":user,"revision":revision,
                    "expires_at_ms":row.get::<_,i64>(5)?,
                }));
            }
            Ok(json!({"approvals":cards}))
        })
    }

    fn lock(&self, who: &str, id: &str) -> Result<Arc<AsyncMutex<()>>> {
        let mut locks = self.locks.lock().map_err(|_| Error::Store)?;
        locks.retain(|_, v| v.strong_count() > 0);
        let entry = locks.entry((who.into(), id.into())).or_default();
        let lock = entry.upgrade().unwrap_or_default();
        *entry = Arc::downgrade(&lock);
        Ok(lock)
    }
    async fn token(
        &self,
        actor: &impl Access,
        call: &Invocation<'_>,
        failed: Option<&str>,
    ) -> Result<Grant> {
        let lock = self.lock(&call.user, call.id)?;
        let _guard = lock.lock().await;
        let (mut grant, _, old) = self.authorized(actor, |db, p| {
            call.check(db, p, actor)?;
            self.grant(db, &p.user, call.id)
        })?;
        if !grant.needs_refresh() && failed != Some(&grant.access) {
            return Ok(grant);
        }
        if let Err(e) = grant.refresh(self.net, &call.policy).await {
            if matches!(e, Error::Reconnect) {
                self.retire_login(call, &old)?;
            }
            return Err(e);
        }
        let blob = self.key.seal(&call.user, call.id, "grant", &grant)?;
        // Rotation belongs to the login, independently of an intervening
        // policy edit or caller token expiry. The old secret is single-use.
        let saved = self.write(|db| {
            if db.execute(
                "UPDATE connector_grants SET secret=? WHERE who=? AND id=? AND secret=?",
                (&blob, &call.user, call.id, old),
            )? != 1
            {
                return Err(Error::Conflict);
            }
            audit(db, &call.user, call.id, "refreshed")
        });
        if let Err(e) = saved {
            self.discard(&call.user, call.id, &blob)?;
            self.flush_for(&call.user).await;
            return Err(e);
        }
        self.authorized(actor, |db, p| call.check(db, p, actor))?;
        Ok(grant)
    }
    fn retire_login(&self, call: &Invocation<'_>, old: &[u8]) -> Result<()> {
        self.write(|db| {
            if db.execute(
                "DELETE FROM connector_grants WHERE who=? AND id=? AND secret=?",
                (&call.user, call.id, old),
            )? != 0
            {
                audit(db, &call.user, call.id, "login_required")?;
            }
            Ok(())
        })
    }
    pub(crate) async fn invoke(
        &self,
        actor: &impl Access,
        id: &str,
        action: &str,
        body: &Value,
    ) -> Result<Value> {
        let (call, org) = self.authorized(actor, |db, p| {
            let (config, revision) = load(db, id)?;
            let (_, login, _) = self.grant(db, &p.user, id)?;
            let supplied = body["session"].as_str().unwrap_or_default();
            let session = p.agent.clone().unwrap_or_else(|| supplied.to_owned());
            let policy = actor.policy(db, id, &config.url)?;
            policy.allow_url(&config.url)?;
            if action == "call" && !policy.permits(body["name"].as_str().ok_or(Error::Invalid)?) {
                return Err(Error::Forbidden);
            }
            Ok((
                Invocation {
                    id,
                    user: p.user.clone(),
                    origin: p.origin.clone(),
                    login,
                    revision,
                    config,
                    policy,
                    session,
                },
                p.org,
            ))
        })?;
        let grant = self.token(actor, &call, None).await?;
        // Only discovery is retried after a 401. Never repeat tools/call.
        let rotated;
        let (mut rpc, mut tools) = match Session::discover(self.net, &grant).await {
            Err(Error::Reconnect) => {
                rotated = self.token(actor, &call, Some(&grant.access)).await?;
                match Session::discover(self.net, &rotated).await {
                    Err(Error::Reconnect) => {
                        self.authorized(actor, |db, p| {
                            call.check(db, p, actor)?;
                            let (g, _, _) = self.grant(db, &p.user, id)?;
                            if g.access == rotated.access {
                                db.execute(
                                    "DELETE FROM connector_grants WHERE who=? AND id=?",
                                    (&p.user, id),
                                )?;
                                audit(db, &p.user, id, "login_required")?;
                            }
                            Ok(())
                        })?;
                        return Err(Error::Reconnect);
                    }
                    other => other?,
                }
            }
            other => other?,
        };
        tools.retain(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(|name| call.policy.permits(name))
        });
        let names = tools.iter().map(|t| &t["name"]).collect::<Vec<_>>();
        self.authorized(actor, |db, p| {
            call.check(db, p, actor)?;
            db.execute(
                "UPDATE connector_grants SET tools=? WHERE who=? AND id=?",
                (serde_json::to_string(&names)?, &p.user, id),
            )?;
            audit(db, &p.user, id, "tools_listed")
        })?;
        if action == "tools" {
            return Ok(json!({"tools":tools}));
        }
        let name = body["name"].as_str().ok_or(Error::Invalid)?;
        let args = &body["arguments"];
        if !args.is_object() {
            return Err(Error::Invalid);
        }
        let tool = tools
            .iter()
            .find(|t| t["name"] == name)
            .ok_or(Error::Forbidden)?;
        // Remote annotations are untrusted. Only explicitly catalogued reads
        // may skip a card, and a contradictory server hint always requires one.
        let read = call.config.read_only_tools.iter().any(|r| r == name)
            && tool["annotations"]["readOnlyHint"] != false
            && tool["annotations"]["destructiveHint"] != true;
        let guarded = call.policy.requires_approval(name)
            || (call.config.require_approval_for_writes && !read);
        let binding = call.binding(name, args)?;
        let approval = body["approval_id"].as_str();
        if body.get("approval_id").is_some() && (!guarded || approval.is_none()) {
            return Err(Error::Forbidden);
        }
        if guarded && approval.is_none() {
            let approval_id = if org {
                format!("oauth_{}", random()?)
            } else {
                if call.session.is_empty() {
                    return Err(Error::Invalid);
                }
                actor.request(&call.session, id, name, args).await?
            };
            let arguments = if org {
                serde_json::to_string(args)?
            } else {
                "{}".into()
            };
            self.authorized(actor, |db, p| {
                call.check(db, p, actor)?;
                db.execute(
                    "INSERT INTO connector_approvals(
                        id,server_id,tool_name,arguments_json,requested_by_user_id,
                        agent_id,status,expires_at,created_at,binding)
                     VALUES(?,?,?,?,?,?,'pending',?,?,?)",
                    rusqlite::params![
                        approval_id,
                        id,
                        name,
                        arguments,
                        p.user,
                        call.session,
                        (now() + 900) * 1000,
                        now() * 1000,
                        binding
                    ],
                )?;
                audit(db, &p.user, id, "approval_requested")
            })?;
            return Ok(json!({"status":"approval_required","approval_id":approval_id}));
        }
        if guarded && !org && !actor.accepted(&call.session, approval.ok_or(Error::Forbidden)?) {
            return Err(Error::Forbidden);
        }
        self.authorized(actor, |db, p| {
            call.check(db, p, actor)?;
            if guarded {
                let status = if org { "approved" } else { "pending" };
                if db.execute(
                    "UPDATE connector_approvals SET status='consumed'
                    WHERE id=? AND binding=? AND status=? AND expires_at>?",
                    (approval, binding, status, now() * 1000),
                )? != 1
                {
                    return Err(Error::Forbidden);
                }
            }
            audit(
                db,
                &p.user,
                id,
                if guarded {
                    "approved_call"
                } else {
                    "tool_call"
                },
            )
        })?;
        let result = rpc.call(name, args).await;
        self.authorized(actor, |db, p| {
            call.check(db, p, actor)?;
            audit(
                db,
                &p.user,
                id,
                if result.as_ref().is_ok_and(|v| v["isError"] != true) {
                    "call_succeeded"
                } else {
                    "call_failed"
                },
            )
        })?;
        result
    }
}
