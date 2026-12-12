#[cfg(target_os = "linux")]
use std::time::Duration;

use super::{later, login_state};
#[cfg(target_os = "linux")]
use super::runtime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoginState {
    Session { available: bool, unlocked: bool },
    Sleeping(bool),
}

/// This user's graphical login session: `XDG_SESSION_ID`, else the user's
/// display session.
#[cfg(target_os = "linux")]
async fn login_session(bus: &zbus::Connection) -> zbus::Result<zbus::zvariant::OwnedObjectPath> {
    const LOGIN: &str = "org.freedesktop.login1";
    if let Ok(id) = std::env::var("XDG_SESSION_ID").map(|id| id.trim().to_owned()).as_ref().map(String::as_str)
        && !id.is_empty()
    {
        let reply = bus.call_method(Some(LOGIN), "/org/freedesktop/login1", Some("org.freedesktop.login1.Manager"), "GetSession", &(id,)).await?;
        return reply.body().deserialize();
    }
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc_getuid() };
    let reply = bus.call_method(Some(LOGIN), "/org/freedesktop/login1", Some("org.freedesktop.login1.Manager"), "GetUser", &(uid,)).await?;
    let user: zbus::zvariant::OwnedObjectPath = reply.body().deserialize()?;
    let reply = bus
        .call_method(Some(LOGIN), user.as_str(), Some("org.freedesktop.DBus.Properties"), "Get", &("org.freedesktop.login1.User", "Display"))
        .await?;
    let display: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
    let (_, session): (String, zbus::zvariant::OwnedObjectPath) = display.try_into()?;
    Ok(session)
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

#[cfg(target_os = "linux")]
async fn session_state(bus: &zbus::Connection, session: &str) -> zbus::Result<LoginState> {
    let reply = bus
        .call_method(Some("org.freedesktop.login1"), session, Some("org.freedesktop.DBus.Properties"), "GetAll", &("org.freedesktop.login1.Session",))
        .await?;
    let values: std::collections::HashMap<String, zbus::zvariant::OwnedValue> = reply.body().deserialize()?;
    let flag = |key: &str| values.get(key).and_then(|v| bool::try_from(v).ok());
    let (active, locked) = (flag("Active"), flag("LockedHint"));
    Ok(LoginState::Session { available: active.is_some() && locked.is_some(), unlocked: active == Some(true) && locked == Some(false) })
}

/// Safety fallback resync interval when waiting on logind D-Bus signals.
#[cfg(target_os = "linux")]
const LOGIN_SESSION_RESYNC: Duration = Duration::from_secs(120);
/// Retry interval when the user's graphical login session path is not yet known.
#[cfg(target_os = "linux")]
const LOGIN_SESSION_RETRY: Duration = Duration::from_secs(30);

/// Follows the login session (read only) via D-Bus `PropertiesChanged` /
/// `Lock` / `Unlock` signals and `PrepareForSleep`, with a slow safety resync
/// fallback instead of polling every 10 s. Deduplicates unchanged states so
/// idle sessions never wake the UI event loop.
pub(super) async fn watch_login_session() {
    let send = |state: LoginState| later(move || login_state(state));
    // A check's login session ("unlocked" or "locked"), never the machine's.
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Ok(test) = std::env::var("CLARP_TEST_LOGIN") {
        send(LoginState::Session { available: true, unlocked: test == "unlocked" });
        return;
    }
    #[cfg(not(target_os = "linux"))]
    send(LoginState::Session { available: true, unlocked: true });
    #[cfg(target_os = "linux")]
    watch_logind(send).await;
}

#[cfg(target_os = "linux")]
async fn watch_logind(send: fn(LoginState)) {
    use futures_util::StreamExt;
    let bus = match zbus::Connection::system().await {
        Ok(bus) => bus,
        Err(error) => {
            eprintln!("clarp-slint: no system bus, presence stays off: {error}");
            send(LoginState::Session { available: false, unlocked: false });
            return;
        }
    };
    let sleeps = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.login1.Manager")
        .and_then(|rule| rule.member("PrepareForSleep"))
        .map(|rule| rule.build());
    if let Ok(rule) = sleeps {
        match zbus::MessageStream::for_match_rule(rule, &bus, None).await {
            Ok(mut stream) => {
                runtime::handle().spawn(async move {
                    while let Some(Ok(message)) = stream.next().await {
                        let Ok(sleeping) = message.body().deserialize::<bool>() else { continue };
                        send(LoginState::Sleeping(sleeping));
                    }
                });
            }
            Err(error) => eprintln!("clarp-slint: cannot follow suspend: {error}"),
        }
    }
    let mut last_sent: Option<LoginState> = None;
    let mut send_if_changed = |state: LoginState| {
        if last_sent != Some(state) {
            last_sent = Some(state);
            send(state);
        }
    };
    loop {
        let session = match login_session(&bus).await {
            Ok(path) if path.as_str() != "/" => path,
            Ok(_) => {
                send_if_changed(LoginState::Session { available: false, unlocked: false });
                tokio::time::sleep(LOGIN_SESSION_RETRY).await;
                continue;
            }
            Err(error) => {
                eprintln!("clarp-slint: no login session: {error}");
                send_if_changed(LoginState::Session { available: false, unlocked: false });
                tokio::time::sleep(LOGIN_SESSION_RETRY).await;
                continue;
            }
        };
        // Subscribe to signals on this session object (PropertiesChanged for
        // Active / LockedHint plus Lock / Unlock) before reading initial state
        // so transitions are never missed.
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(session.as_str())
            .ok()
            .map(|rule| rule.build().to_owned());
        let mut stream = match rule {
            Some(rule) => zbus::MessageStream::for_match_rule(rule, &bus, None).await.ok(),
            None => None,
        };
        loop {
            match session_state(&bus, session.as_str()).await {
                Ok(state) => send_if_changed(state),
                Err(error) => {
                    eprintln!("clarp-slint: login session state failed: {error}");
                    send_if_changed(LoginState::Session { available: false, unlocked: false });
                    tokio::time::sleep(LOGIN_SESSION_RETRY).await;
                    break;
                }
            }
            match stream.as_mut() {
                Some(signals) => match tokio::time::timeout(LOGIN_SESSION_RESYNC, signals.next()).await {
                    Ok(Some(Ok(_))) => continue,
                    Ok(Some(Err(_))) | Ok(None) => {
                        tokio::time::sleep(LOGIN_SESSION_RETRY).await;
                        break;
                    }
                    Err(_) => continue,
                },
                None => tokio::time::sleep(LOGIN_SESSION_RESYNC).await,
            }
        }
    }
}

