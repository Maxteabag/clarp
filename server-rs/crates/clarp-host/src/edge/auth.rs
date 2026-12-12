//! Who may ask: the bearer token, the cookie, the paired devices and the tools of a turn, and
//! the guard every route passes (`authorize`).

use super::*;

/// The token in an `Authorization` header: what follows the word `Bearer`, in any case.
pub(super) fn bearer(given: &str) -> Option<&str> {
    let given = python::strip(given);
    let word = given.get(..7)?;
    word.eq_ignore_ascii_case("bearer ")
        .then(|| python::strip(&given[7..]))
}

/// The token in the cookie a page of this Host keeps it in.
pub(super) fn cookie(cookies: &str) -> Option<&str> {
    let mut cookies = cookies.split(';');
    let token = cookies.find_map(|cookie| cookie.trim().strip_prefix("claude_pwa_token="));
    token.map(str::trim)
}

/// Whether two tokens are the same, in a time that does not depend on where they differ.
pub(super) fn same_token(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    let mut different = a.len() ^ b.len();
    for (index, byte) in b.iter().enumerate() {
        different |= usize::from(byte ^ a.get(index).copied().unwrap_or(0));
    }
    different == 0
}

/// Who is asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// The Host's own token, presented from this machine; or anyone, on a Host that has none.
    Administrator,
    Device {
        device_id: String,
        scope: Scope,
    },
    /// One of an agent's own tools, with the token its turn was given, from this machine.
    Tools,
}

impl Principal {
    pub(crate) fn connector_owner(&self, app: &App) -> bool {
        match self {
            Self::Administrator => true,
            Self::Device {
                device_id,
                scope: Scope::Full,
            } => app
                .fleet
                .directory()
                .devices
                .values()
                .any(|d| d.device_id == *device_id && !d.agent_issued),
            _ => false,
        }
    }

    /// An agent's token is never a user's request, even when no turn was named.
    pub(crate) fn is_agent_request(&self, headers: &HeaderMap) -> bool {
        *self == Self::Tools || crate::coordination::from_an_agent(headers)
    }
}

/// The signed turn a request using the tools token presents, when it names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCaller {
    pub agent_id: String,
    pub turn: u64,
}

/// Safe, non-secret audit description of a verified agent caller for stderr logging.
/// Never prints the raw signed `X-Clarp-Turn` bearer header.
pub fn format_agent_caller(caller: Option<&ToolCaller>) -> String {
    match caller {
        Some(caller) => format!("agent={} turn={}", caller.agent_id, caller.turn),
        None => "unattributed".to_string(),
    }
}

/// Where the token a request was let in by was found (the Python Host's
/// `_request_auth_source`): nowhere on a Host that has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presented {
    Nowhere,
    Header,
    Cookie,
    Address,
}

/// Who a request comes from, as the chat a client last opened is kept under: a device by
/// its id, the administrator by that word on a Host that has a token; nobody else (the
/// Python Host's `_request_principal`).
pub(crate) fn principal_name(app: &App, principal: &Principal) -> String {
    match principal {
        Principal::Administrator if !app.config.auth_token.is_empty() => "administrator".into(),
        Principal::Device { device_id, .. } => device_id.clone(),
        _ => String::new(),
    }
}

/// The kind of record the chat each client last opened is kept as: the Host's own note
/// about one client, read by that client's next recording and by nothing else. No setting:
/// it is published to nobody.
pub(crate) const OPENED: &str = "client-chat";

/// Keeps the chat a client opened, for the recordings it makes (`clarp_kernel::heard`
/// `client_chat`), under the digest of who it is. What cannot be kept loses nothing but
/// this, and is said.
pub(crate) async fn opened_by(app: &App, principal: &Principal, session: &str) {
    let who = principal_name(app, principal);
    if who.is_empty() || session.is_empty() {
        return;
    }
    let kept = clarp_kernel::heard::client_chat_kept(session, app.clock.now_ms());
    let key = clarp_kernel::heard::client_chat_key(&who);
    if let Err(why) = app.fleet.keep(OPENED, key, Some(kept.into_bytes())).await {
        eprintln!(
            "clarp-host: the chat a client opened could not be kept: {}",
            why.0
        );
    }
}

/// The chat a client last opened, as it was kept: nothing where it opened none, or where
/// what was kept cannot be read (and that is said).
pub(crate) async fn last_opened(app: &App, who: &str) -> String {
    if who.is_empty() {
        return String::new();
    }
    let key = clarp_kernel::heard::client_chat_key(who);
    match app.fleet.kept_book(OPENED, key).await {
        Ok(kept) => {
            let text = kept.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            clarp_kernel::heard::client_chat(text.as_deref(), app.clock.now_ms())
        }
        Err(why) => {
            eprintln!(
                "clarp-host: the chat a client opened could not be read: {}",
                why.0
            );
            String::new()
        }
    }
}

/// A device can check the Host's identity and exchange a code before it has a token.
pub(super) const EXCHANGE: &str = "/pairing/exchange";
pub(super) const PAIRING_IDENTITY: &str = "/pairing/identity";
/// And the pictures this Host ships, which anybody may fetch: an address of one is put
/// where no token goes (a notification, a page), as on the Python Host.
pub(super) const PICTURES: &str = "/static/";
/// And the picture an agent has of its own, by an address this Host signed for a day: what
/// a push carries, for a phone that shows the notification without the app's token.
pub(super) const SIGNED_PICTURES: &str = "/notification-avatars/";

/// Whether a request is one of the Oracle's: `/oracle` and what is under it, read or done.
pub(super) fn of_the_oracle(request: &Request, path: &str) -> bool {
    let method = request.method();
    let read_or_done = method == Method::GET || method == Method::POST;
    read_or_done && (path == "/oracle" || path.starts_with("/oracle/"))
}

/// Whether this caller is kept from this request by its device scope.
pub(super) fn out_of_scope(principal: &Principal, method: &Method, path: &str) -> bool {
    if path == "/connectors" || path.starts_with("/connectors/") {
        return matches!(
            principal,
            Principal::Device {
                scope: Scope::Limited,
                ..
            }
        );
    }
    // An agent's own tools are asked for from this machine, with the token a turn was given
    // or the administrator's. No device asks for them.
    if path.starts_with("/tools/") {
        return !matches!(principal, Principal::Administrator | Principal::Tools);
    }
    let Principal::Device {
        scope: Scope::Limited,
        ..
    } = principal
    else {
        return false;
    };
    // A request for a head is answered as a read.
    let method = if method == Method::HEAD {
        "GET"
    } else {
        method.as_str()
    };
    clarp_kernel::devices::limited_refused(method, path)
}

/// A request's headers as the rules of trust read them: each as it was sent, a value byte
/// for byte.
pub(crate) fn headers_of(headers: &HeaderMap) -> Vec<(String, String)> {
    let headers = headers.iter().map(|(name, value)| {
        let value = value.as_bytes().iter().map(|byte| char::from(*byte));
        (name.as_str().to_string(), value.collect())
    });
    headers.collect()
}

/// Whether a request is local without allocating header vectors on the hot path.
pub(super) fn is_local_request(request: &Request) -> bool {
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return false;
    };
    trust::local_request_ip(
        peer.ip(),
        request
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes())),
    )
}

/// Whose failure a failed authentication (or rate-limited public read) belongs to; computed
/// lazily only when needed instead of on every authenticated request.
pub(super) fn failure_source_of(request: &Request) -> String {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip());
    let xff = request
        .headers()
        .get("x-forwarded-for")
        .map(HeaderValue::as_bytes);
    trust::failure_source_ip(peer, xff)
}

/// Who is asking, by the token the request carries: in its header, in its cookie, or, from
/// this machine, in its address.
pub(super) fn who(
    app: &App,
    request: &Request,
    local: bool,
    header_only: bool,
) -> Option<(Principal, Presented)> {
    let expected = &app.config.auth_token;
    if expected.is_empty() {
        // A Host without a token is open to this machine, and to nobody else.
        return local.then_some((Principal::Administrator, Presented::Nowhere));
    }
    let known = |token: &str| -> Option<Principal> {
        // The primary and tool tokens are local. An administrator alias can also
        // authenticate a proxied request. Address tokens still require locality below.
        if same_token(token, expected) {
            return local.then_some(Principal::Administrator);
        }
        if app
            .config
            .administrator_aliases()
            .iter()
            .any(|alias| same_token(token, alias))
        {
            return Some(Principal::Administrator);
        }
        if local && same_token(token, &crate::tool_token(expected)) {
            return Some(Principal::Tools);
        }
        let directory = app.fleet.directory();
        let device = directory.device(token)?;
        Some(Principal::Device {
            device_id: device.device_id.clone(),
            scope: device.scope,
        })
    };
    let headers = request.headers();
    let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
    if let Some(principal) = text(header::AUTHORIZATION).and_then(bearer).and_then(known) {
        return Some((principal, Presented::Header));
    }
    if header_only {
        return None;
    }
    if let Some(principal) = text(header::COOKIE).and_then(cookie).and_then(known) {
        return Some((principal, Presented::Cookie));
    }
    // A token in an address is written into logs and histories on its way: it is taken
    // only where there is no way.
    if !local {
        return None;
    }
    let mut pairs = request.uri().query()?.split('&');
    let principal = pairs.find_map(|pair| known(pair.strip_prefix("token=")?.trim()))?;
    Some((principal, Presented::Address))
}

/// How a request the administrator's token let in stands for the lines that name who still
/// uses it (`owner_token_log`): the Host's own token (not an alias), in the header.
pub(super) fn owner_token_seen(
    app: &App,
    request: &Request,
    presented: Presented,
) -> crate::owner_token_log::Seen {
    let headers = request.headers();
    let in_header = presented == Presented::Header
        && headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer)
            .is_some_and(|token| same_token(token, &app.config.auth_token));
    crate::owner_token_log::seen(headers, in_header)
}

pub(super) async fn authorize(
    State(app): State<App>,
    mut request: Request,
    next: Next,
) -> Response {
    // Scope is decided on the raw path before route parameters are decoded.
    let path = request.uri().path().to_string();
    let origins = &app.config.web_read_origins;
    if request.method() == Method::OPTIONS {
        return crate::cross_origin::preflight(&path, request.headers(), origins);
    }
    let picture = path.starts_with(PICTURES) || path.starts_with(SIGNED_PICTURES);
    let read = request.method() == Method::GET;
    let open = path == EXCHANGE
        || (read && (path == PAIRING_IDENTITY || picture || crate::web_app::public_root(&path)));
    let local = is_local_request(&request);
    let listed = crate::cross_origin::from_listed_origin(request.headers(), origins);
    let origin = if read && crate::cross_origin::read_path(&path) {
        crate::cross_origin::response_origin(request.headers(), origins)
    } else {
        None
    };
    let mut device = None;
    let mut response = if open {
        let source = failure_source_of(&request);
        request.extensions_mut().insert(Asker { source });
        next.run(request).await
    } else if let Some(wait) = app.door.limited(
        || failure_source_of(&request),
        "too many authentication failures",
    ) {
        wait
    } else {
        match who(&app, &request, local && !listed, listed) {
            None => {
                let source = failure_source_of(&request);
                let too_many = app
                    .door
                    .refused(&source, "too many authentication failures");
                too_many.unwrap_or_else(|| {
                    ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized").into_response()
                })
            }
            // A Host without a token is open to whoever is on its machine, and nobody there
            // has said who they are: the Oracle, which speaks for its user, is not for that.
            Some(_) if app.config.auth_token.is_empty() && of_the_oracle(&request, &path) => {
                let why = "Oracle requires authenticated full-device access";
                ApiError::new(StatusCode::UNAUTHORIZED, why).into_response()
            }
            Some((principal, _)) if out_of_scope(&principal, request.method(), &path) => {
                let why = if path == "/agent-moved" {
                    "full device access required"
                } else {
                    clarp_kernel::devices::LIMITED_REFUSAL
                };
                ApiError::new(StatusCode::FORBIDDEN, why).into_response()
            }
            Some((principal, presented)) => {
                if let Principal::Device { device_id, .. } = &principal {
                    let startup_endpoint = (read && path == "/server-info")
                        || (request.method() == Method::POST && path == "/devices");
                    app.experience.device_request(
                        device_id,
                        request.headers(),
                        startup_endpoint,
                        app.clock.now_ms(),
                    );
                    device = Some(device_id.clone());
                }
                if principal == Principal::Administrator && !app.config.auth_token.is_empty() {
                    let seen = owner_token_seen(&app, &request, presented);
                    request.extensions_mut().insert(seen);
                    // A tool call is written with its tool and verb where it is answered.
                    if path != "/tools/run" && seen != crate::owner_token_log::Seen::Other {
                        let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
                        let peer = peer.map(|peer| peer.0);
                        let method = request.method().to_string();
                        let port = app.config.listen.port();
                        // The router's own route, never the raw path: a path may carry what a
                        // caller put in it, a token too.
                        let written = request.extensions().get::<MatchedPath>().map_or_else(
                            || "/unmatched".to_owned(),
                            |route| route.as_str().to_owned(),
                        );
                        // The program a caller says it is tells pollers of one route apart.
                        let agent = request
                            .headers()
                            .get(header::USER_AGENT)
                            .and_then(|agent| agent.to_str().ok())
                            .unwrap_or_default()
                            .chars()
                            .take(120)
                            .collect::<String>();
                        tokio::task::spawn_blocking(move || {
                            if let Some(line) = crate::owner_token_log::route_line(
                                seen, &method, &written, &agent, peer, port,
                            ) {
                                eprintln!("{line}");
                            }
                        });
                    }
                }
                let caller = if principal == Principal::Tools
                    || turn_of(request.headers()).is_some()
                {
                    let verified = crate::coordination::token_of(&app, turn_of(request.headers()))
                        .await
                        .ok()
                        .flatten()
                        .map(|(agent_id, turn)| ToolCaller { agent_id, turn });
                    if let Some(caller) = &verified {
                        request.extensions_mut().insert(caller.clone());
                    }
                    verified
                } else {
                    None
                };
                let audit = if principal == Principal::Tools {
                    let route = request.extensions().get::<MatchedPath>().map_or_else(
                        || "/unmatched".to_owned(),
                        |route| route.as_str().to_owned(),
                    );
                    Some((request.method().clone(), route, caller))
                } else {
                    None
                };
                request.extensions_mut().insert(principal);
                request.extensions_mut().insert(presented);
                let response = next.run(request).await;
                if let Some((method, route, caller)) = audit {
                    let who = caller.map_or_else(
                        || "unattributed agent".to_owned(),
                        |caller| format!("agent {} turn {}", caller.agent_id, caller.turn),
                    );
                    eprintln!(
                        "clarp-host: agent token ({who}): {method} {route} -> {}",
                        response.status().as_u16()
                    );
                }
                response
            }
        }
    };
    // A stream of events a device listens to ends when the device may no longer listen.
    let streams = response.headers().get(header::CONTENT_TYPE);
    let streams = streams.is_some_and(|kind| kind.as_bytes().starts_with(b"text/event-stream"));
    if let Some(device_id) = device.filter(|_| streams) {
        response = app.door.until_revoked(device_id, response);
    }
    // What the Host answers is true now and may not be a moment later: nothing keeps it.
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    if let Some(origin) = origin {
        crate::cross_origin::allow(response.headers_mut(), origin);
    }
    response
}
