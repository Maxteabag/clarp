//! SOLID port trait and concrete `App` adapter for the Calls & Rings HTTP router.

use axum::http::HeaderMap;
use clarp_calls::policy::{ChangeCallRequest, StartCallRequest};
use clarp_kernel::calls::{Asker, Refused};
use clarp_kernel::rings;
use futures_util::future::BoxFuture;
use serde_json::Value;

use super::live;
use crate::agent::Unavailable;
use crate::edge::App;

/// Result of a call or ring port operation: wire JSON, kernel refusal (409/4xx), or 503.
pub type CallResult = Result<Result<Value, Refused>, Unavailable>;

/// Narrow port backing `/calls`, `/calls/{action}`, and `/calls/ring*`.
pub trait CallsPort: Clone + Send + Sync + 'static {
    fn snapshot(&self, caller: String, principal: String) -> BoxFuture<'_, CallResult>;
    fn start(&self, caller: String, req: StartCallRequest) -> BoxFuture<'_, CallResult>;
    fn end(&self, caller: String, req: ChangeCallRequest) -> BoxFuture<'_, CallResult>;
    fn change(
        &self,
        caller: String,
        action: String,
        req: ChangeCallRequest,
    ) -> BoxFuture<'_, CallResult>;
    fn ring(&self, said: Value) -> BoxFuture<'_, CallResult>;
    fn ring_look(&self, caller: String, ring_id: String) -> BoxFuture<'_, CallResult>;
    fn ring_answer(
        &self,
        caller: String,
        ring_id: String,
        said: Value,
        headers: HeaderMap,
    ) -> BoxFuture<'_, CallResult>;
    fn ring_decline(&self, caller: String, ring_id: String) -> BoxFuture<'_, CallResult>;
    fn ring_cancel(&self, ring_id: String) -> BoxFuture<'_, CallResult>;
    fn ring_settings(&self) -> BoxFuture<'_, CallResult>;
    fn ring_settings_change(&self, said: Value) -> BoxFuture<'_, CallResult>;
    fn ring_voip_token(
        &self,
        caller: String,
        token: String,
        environment: String,
        modes: Value,
    ) -> BoxFuture<'_, CallResult>;
}

fn by_named(app: &App, named: &str) -> String {
    let directory = app.fleet.directory();
    let member = directory.named(named.trim());
    member.map_or_else(String::new, |member| member.record.session.clone())
}

impl CallsPort for App {
    fn snapshot(&self, caller: String, principal: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let asker = Asker {
                caller: &caller,
                principal: &principal,
                ..Asker::default()
            };
            let desk = self.calls.clone();
            desk.ask_public_light(self, |calls, at, _, out| calls.snapshot(asker, at, out))
                .await
        })
    }

    fn start(&self, caller: String, parsed: StartCallRequest) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let by = by_named(self, &parsed.by_raw);
            let asker = Asker {
                caller: &caller,
                principal: &parsed.principal,
                by: &by,
                ..Asker::default()
            };
            let desk = self.calls.clone();
            desk.ask_public(self, |calls, at, with, out| {
                calls.start(
                    asker,
                    (&parsed.agents, &parsed.request_id, None),
                    with,
                    at,
                    out,
                )
            })
            .await
        })
    }

    fn end(&self, caller: String, parsed: ChangeCallRequest) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let by = by_named(self, &parsed.by_raw);
            let asker = Asker {
                caller: &caller,
                call_id: &parsed.call_id,
                principal: &parsed.principal,
                by: &by,
            };
            let desk = self.calls.clone();
            desk.ask_public_light(self, |calls, at, _, out| calls.end(asker, at, out))
                .await
        })
    }

    fn change(
        &self,
        caller: String,
        action: String,
        parsed: ChangeCallRequest,
    ) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let by = by_named(self, &parsed.by_raw);
            let asker = Asker {
                caller: &caller,
                call_id: &parsed.call_id,
                principal: &parsed.principal,
                by: &by,
            };
            let desk = self.calls.clone();
            desk.ask_public(self, |calls, at, (roster, _), out| {
                calls.change(asker, (action.as_str(), &parsed.agent), roster, at, out)
            })
            .await
        })
    }

    fn ring(&self, said: Value) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let desk = self.calls.clone();
            desk.ring(self, "", &said).await
        })
    }

    fn ring_look(&self, caller: String, ring_id: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let desk = self.calls.clone();
            desk.recover_openings(self).await?;
            desk.rings_light(self, |rings, _, with, (out, _)| {
                rings.look_as((&ring_id, &caller), &with.world, with.at.now_ms, out)
            })
            .await
        })
    }

    fn ring_answer(
        &self,
        caller: String,
        ring_id: String,
        said: Value,
        headers: HeaderMap,
    ) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let desk = self.calls.clone();
            let asked = rings::Answer {
                principal: &caller,
                ring_id: &ring_id,
                conversation_mode: &said["conversation_mode"],
                opening_mode: said.get("opening_mode"),
                request_id: &said["request_id"],
                client_nonce: &said["client_nonce"],
                client: crate::render_spec::client(&headers),
            };
            let names = live::Names::new();
            desk.rings(self, |rings, calls, with, effects| {
                let given = rings::Given {
                    roster: with.roster,
                    new_id: with.new_id,
                    minted: names.minted(),
                };
                rings.answer_projected(
                    calls,
                    &asked,
                    (given, |calls, answer| {
                        crate::heard::call::project(self, calls, answer)
                    }),
                    &with.world,
                    with.at,
                    effects,
                )
            })
            .await
        })
    }

    fn ring_decline(&self, caller: String, ring_id: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let desk = self.calls.clone();
            desk.rings_light(self, |rings, _, with, (out, _)| {
                rings.decline((&caller, &ring_id), with.at.now_ms, out)
            })
            .await
        })
    }

    fn ring_cancel(&self, ring_id: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let desk = self.calls.clone();
            desk.rings_light(self, |rings, _, with, (out, _)| {
                rings.cancel(("", &ring_id), with.at.now_ms, out)
            })
            .await
        })
    }

    fn ring_settings(&self) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let desk = self.calls.clone();
            desk.read_rings(self, |rings| Ok(rings.shown())).await
        })
    }

    fn ring_settings_change(&self, said: Value) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let switched = said.get("enabled").is_some();
            let _writing = if switched {
                Some(self.notification_writer.lock().await)
            } else {
                None
            };
            if switched && let Err(unkept) = crate::notify_settings::next_version(self).await {
                return Err(unkept);
            }
            let desk = self.calls.clone();
            let changed = desk
                .rings_light(self, |rings, _, with, (out, _)| {
                    rings.change(&said, with.at.now_ms, out)
                })
                .await;
            if switched && matches!(changed, Ok(Ok(_))) {
                crate::notify_settings::tell_changed(self).await;
            }
            changed
        })
    }

    fn ring_voip_token(
        &self,
        caller: String,
        token: String,
        environment: String,
        modes: Value,
    ) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let desk = self.calls.clone();
            desk.rings_light(self, |rings, _, with, (out, _)| {
                rings.voip_token(&caller, (&token, &environment, &modes), with.at.now_ms, out)
            })
            .await
        })
    }
}
