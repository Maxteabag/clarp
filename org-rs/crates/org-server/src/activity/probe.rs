//! One authorized GET. Keep credentials out of response and transport errors.
use super::{Activity, Target};
use org_core::{resolve_and_pin_outbound_url, sha256_hex, ApiError, AppState};
use rusqlite::Connection;
use std::time::Duration;

pub(super) enum Failure {
    Stop,
    Retry,
}

pub(super) async fn read(
    state: &AppState,
    host: &Target,
    still_allowed: impl FnOnce(&Connection) -> Result<bool, ApiError>,
) -> Result<Activity, Failure> {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut pinned = resolve_and_pin_outbound_url(&host.origin, state.allow_loopback_outbound)
            .await
            .map_err(|err| {
                if err.status.is_server_error() {
                    Failure::Retry
                } else {
                    Failure::Stop
                }
            })?;
        pinned.url.set_path("/host/activity");
        let token = state
            .signing_key
            .open_secret(&host.encrypted)
            .map_err(|_| Failure::Stop)?;
        // Never forward an Org credential (including a device token) as a
        // Host owner bearer, even on a misconfigured assignment.
        if token.trim().is_empty()
            || !state
                .db
                .with_conn(|conn| {
                    let org_token: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM tokens WHERE token_hash=?1)",
                        [sha256_hex(token.trim().as_bytes())],
                        |row| row.get(0),
                    )?;
                    Ok(!org_token && still_allowed(conn)?)
                })
                .map_err(|_| Failure::Stop)?
        {
            return Err(Failure::Stop);
        }
        let mut response = pinned
            .client
            .get(pinned.url)
            .bearer_auth(token)
            .header("Cache-Control", "no-cache")
            .send()
            .await
            .map_err(|_| Failure::Retry)?;
        if response.status().is_server_error() || response.status().as_u16() == 429 {
            return Err(Failure::Retry);
        }
        if response.status().as_u16() != 200 {
            return Err(Failure::Stop);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Retry)? {
            if bytes.len() + chunk.len() > 4096 {
                return Err(Failure::Stop);
            }
            bytes.extend_from_slice(&chunk);
        }
        let activity: Activity = serde_json::from_slice(&bytes).map_err(|_| Failure::Stop)?;
        activity
            .consistent()
            .then_some(activity)
            .ok_or(Failure::Stop)
    })
    .await
    .unwrap_or(Err(Failure::Retry))
}
