//! The bearer is authoritative. A slow upload or DNS lookup can span a
//! revocation, policy update or another request's final settlement.
use super::config::{Adapter, Credential};
use super::meter::Units;
use super::{bad_upstream, forbidden, unavailable, Service};
use crate::{routing::resolve_effective_routing_conn, usage};
use org_core::{authenticate_token, now_ms, sha256_hex, ApiError, AppState, Principal};
use rusqlite::{params, Connection};
use std::sync::Arc;
use tokio::task::spawn_blocking;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Member {
    state: AppState,
    token: String,
    user: String,
    service: Service,
}

fn current(conn: &Connection, token: &str) -> Result<Principal, ApiError> {
    let principal = authenticate_token(conn, token)?;
    if principal.is_runner || principal.is_external_guest() {
        return Err(forbidden());
    }
    // An access token must represent this user's device. Host tokens issued
    // by either enrollment path bind the user directly to a Host ID.
    let bound = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM tokens t LEFT JOIN devices d ON d.id=t.device_id
            WHERE t.token_hash=?1 AND t.user_id=?2 AND (
              (t.kind='access' AND t.host_id IS NULL AND d.user_id=t.user_id AND d.revoked=0)
              OR (t.kind='host' AND t.device_id IS NULL AND length(t.host_id)>0)
            ))",
        params![sha256_hex(token.as_bytes()), principal.user_id],
        |row| row.get::<_, bool>(0),
    )?;
    if !bound {
        return Err(forbidden());
    }
    Ok(principal)
}

impl Member {
    pub async fn identify(
        state: AppState,
        token: String,
        service: Service,
    ) -> Result<Self, ApiError> {
        spawn_blocking(move || {
            let user = state.db.with_conn(|conn| {
                let tx = conn.unchecked_transaction()?;
                let member = current(&tx, &token)?;
                usage::check_budget(&tx, &member.user_id, now_ms())?;
                if service != Service::Chat {
                    usage::Remote::Voice.check(&tx, &member.user_id)?;
                }
                tx.commit()?;
                Ok(member.user_id)
            })?;
            Ok(Self {
                state,
                token,
                user,
                service,
            })
        })
        .await
        .map_err(|_| unavailable())?
    }

    pub async fn bind(self, adapter: Adapter, effort: bool) -> Result<Arc<Call>, ApiError> {
        spawn_blocking(move || {
            self.check(&adapter, effort, true)?;
            let credential = adapter.credential().ok_or_else(unavailable)?;
            // A misprovisioned file must never send any organization token
            // (even one belonging to another user) to the adapter.
            let reused = self.state.db.with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tokens WHERE token_hash=?1)",
                    [sha256_hex(credential.secret().as_bytes())],
                    |row| row.get::<_, bool>(0),
                )?)
            })?;
            if reused {
                return Err(unavailable());
            }
            Ok(Arc::new(Call {
                member: self,
                adapter,
                effort,
                credential,
                reservation: std::sync::OnceLock::new(),
                event: format!("http-{}", Uuid::new_v4()),
            }))
        })
        .await
        .map_err(|_| unavailable())?
    }

    fn check(&self, adapter: &Adapter, effort: bool, admission: bool) -> Result<(), ApiError> {
        self.state.db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let principal = current(&tx, &self.token)?;
            if principal.user_id != self.user {
                return Err(forbidden());
            }
            if self.service == Service::Chat {
                let routing = resolve_effective_routing_conn(&tx, &principal)?;
                let profile = routing
                    .profiles
                    .iter()
                    .find(|p| p.id == adapter.profile)
                    .ok_or_else(forbidden)?;
                if profile.local_only != adapter.local_only
                    || profile
                        .upstream_model
                        .as_ref()
                        .is_some_and(|m| m != &adapter.model)
                    || (effort && !profile.supports_effort)
                {
                    return Err(forbidden());
                }
                if !adapter.local_only {
                    usage::Remote::Chat.check(&tx, &self.user)?;
                }
            } else {
                usage::Remote::Voice.check(&tx, &self.user)?;
            }
            if admission {
                usage::check_budget(&tx, &self.user, now_ms())?;
            }
            tx.commit()?;
            Ok(())
        })
    }
}

// The response body may outlive the upstream operation. Keep enough context
// to recheck access, but never keep the provider key or a budget reservation
// alive merely because the client has not consumed the response yet.
pub(super) struct Delivery {
    member: Member,
    adapter: Adapter,
    effort: bool,
}

impl Delivery {
    pub(super) async fn check(self: &Arc<Self>) -> Result<(), ApiError> {
        let permit = self.clone();
        spawn_blocking(move || permit.member.check(&permit.adapter, permit.effort, false))
            .await
            .map_err(|_| unavailable())?
    }
}

pub(super) struct Call {
    member: Member,
    pub adapter: Adapter,
    pub credential: Credential,
    effort: bool,
    event: String,
    reservation: std::sync::OnceLock<usage::Reservation>,
}

impl Call {
    pub(super) fn delivery(&self) -> Arc<Delivery> {
        Arc::new(Delivery {
            member: self.member.clone(),
            adapter: self.adapter.clone(),
            effort: self.effort,
        })
    }

    pub fn service(&self) -> Service {
        self.member.service
    }

    pub fn contains_secret(&self, text: &str) -> bool {
        text.contains(self.credential.secret()) || text.contains(&self.member.token)
    }

    pub fn contains_secret_bytes(&self, bytes: &[u8]) -> bool {
        [self.credential.secret(), self.member.token.as_str()]
            .iter()
            .any(|secret| bytes.windows(secret.len()).any(|w| w == secret.as_bytes()))
    }

    pub async fn check(self: &Arc<Self>, admission: bool) -> Result<(), ApiError> {
        let call = self.clone();
        spawn_blocking(move || {
            if admission {
                let hold = usage::Reservation::acquire(
                    &call.member.state.db,
                    &call.member.user,
                    super::REQUEST_TIMEOUT,
                )?;
                call.reservation.set(hold).map_err(|_| unavailable())?;
            }
            call.member.check(&call.adapter, call.effort, admission)
        })
        .await
        .map_err(|_| unavailable())?
    }

    // The upstream work is now incurred even if the credential has since
    // expired or the client went away. Never reassign it to a new principal.
    pub async fn settle(self: &Arc<Self>, units: Units) -> Result<(), ApiError> {
        let call = self.clone();
        let service = call.service();
        let usd = call
            .adapter
            .usd
            .micros(service, units)
            .ok_or_else(bad_upstream)?;
        let nok = call
            .adapter
            .nok
            .micros(service, units)
            .ok_or_else(bad_upstream)?;
        spawn_blocking(move || {
            usage::record_gateway_usage(
                &call.member.state,
                usage::Event {
                    event_id: &call.event,
                    user_id: &call.member.user,
                    group_slug: None,
                    service: service.name(),
                    input_units: units.input,
                    output_units: units.output,
                    cached_units: units.cached,
                    usd,
                    nok,
                },
            )
        })
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
    }
}
