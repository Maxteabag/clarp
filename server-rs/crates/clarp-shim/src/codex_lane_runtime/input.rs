use std::io;
use std::os::unix::net::UnixStream;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use clarp_shim::codex_app::Frame;
use clarp_shim::codex_lane::Request;
use serde_json::{Value, json};

use crate::lane_socket::TurnAsk;

pub(crate) enum Input {
    Provider(io::Result<Frame>),
    ProviderGone,
    Control(Request, UnixStream),
    Follow((u64, u32), UnixStream),
    /// A Stop on the attempt's socket, with how long Codex has to end the turn itself.
    Stop((u64, u32), u64, UnixStream),
    /// Steered words for the attempt, under the id their reading is told by.
    Steer((u64, u32), String, String, UnixStream),
    /// A request the Codex lane does not take: a line for the tool's input.
    Refused(UnixStream),
}

/// What the words begin with of a turn the lane ended for running on another provider: the
/// Host reads them as that kind of failure (`clarp_kernel::failures::provider_mismatch`).
pub(super) const PROVIDER_MISMATCH: &str = "provider_mismatch:";

/// The account a Codex login file names: a refreshed token of the same account keeps the lane.
pub(crate) fn account(auth: &Value) -> Option<String> {
    let tokens = &auth["tokens"];
    let workspace = tokens["account_id"].as_str()?;
    // An access token may carry the identity when the login has no usable ID
    // token. Opaque credentials fall back to Login's file comparison.
    let user = ["id_token", "access_token"]
        .iter()
        .find_map(|key| user_identity(tokens[*key].as_str()?))?;
    Some(json!([workspace, user]).to_string())
}

fn user_identity(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    claims["https://api.openai.com/auth"]["chatgpt_user_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .or_else(|| claims["sub"].as_str().filter(|id| !id.is_empty()))
        .map(str::to_owned)
}

impl Input {
    pub(super) fn control(request: Request, stream: UnixStream) -> Self {
        Self::Control(request, stream)
    }

    pub(super) fn turn(attempt: (u64, u32), ask: TurnAsk, stream: UnixStream) -> Self {
        match ask {
            TurnAsk::Follow => Self::Follow(attempt, stream),
            TurnAsk::Stop(grace_ms) => Self::Stop(attempt, grace_ms, stream),
            TurnAsk::Steer(id, text) => Self::Steer(attempt, id, text, stream),
            // The Codex lane's socket is made refusing a line for the input; one that came all
            // the same is refused here, never taken for another request.
            TurnAsk::Stdin(_) => Self::Refused(stream),
        }
    }
}
