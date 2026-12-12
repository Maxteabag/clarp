use std::cell::RefCell;

use super::{Action, FOCUSED, perform};
#[cfg(target_os = "linux")]
use super::{SERVICES, later, runtime};
#[cfg(windows)]
mod toast;

/// A desktop popup: who, what, the chat it is about, and what its buttons
/// do. On Linux only with a tray, as in the Qt and C++ clients.
#[derive(Debug, Clone, Default)]
pub struct Note {
    pub title: String,
    /// The contact's name, for "Mute <name>".
    pub name: String,
    pub body: String,
    /// The chat: a newer popup of the same chat replaces the older one.
    pub session: String,
    /// The message a click opens the chat at.
    pub message_id: String,
    pub host: String,
    pub order: Option<clarp_core::notify_events::AlertOrder>,
    /// Ask the desktop for its message sound.
    pub sound: bool,
    /// The agent's cached portrait (`file://`).
    pub image: Option<String>,
    /// A question's id and kind, when its answers are buttons.
    pub decision_id: String,
    pub response_type: String,
    /// The buttons after Open and Mark read: (action key, label).
    pub choices: Vec<(String, String)>,
}

/// The settings row a popup's Settings opens at: the Host's first switch,
/// else this computer's.
const NOTIFICATION_SETTINGS: &[&str] = &["notify-reply", "desktop-notifications"];

/// The action key of an answer button (`choice:<option id>`).
pub const CHOICE: &str = "choice:";
/// The action key of a failed turn's button (`failure:<action id>`).
pub const FAILURE: &str = "failure:";

/// What a popup was for, kept to act on its buttons.
#[derive(Debug, Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Shown {
    id: u32,
    action_generation: u128,
    session: String,
    message_id: String,
    host: String,
    order: Option<clarp_core::notify_events::AlertOrder>,
    decision_id: String,
    response_type: String,
}

thread_local! {
    /// The open popups, newest last (one per chat).
    static SHOWN: RefCell<Vec<Shown>> = const { RefCell::new(Vec::new()) };
}

/// The window has the keyboard: a popup about the chat on screen is not
/// needed (`CLARP_TEST_FOREGROUND` counts as focused).
pub fn window_focused() -> bool {
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if std::env::var_os("CLARP_TEST_FOREGROUND").is_some() {
        return true;
    }
    FOCUSED.with(std::cell::Cell::get)
}

/// A check's own notification daemon on its private bus
/// (`CLARP_TEST_NOTIFY_DAEMON`): popups go over D-Bus as on a desktop, tray
/// or not, instead of into `CLARP_TEST_NOTIFY_LOG`.
pub fn test_daemon() -> bool {
    #[cfg(any(debug_assertions, feature = "e2e"))]
    {
        std::env::var_os("CLARP_TEST_NOTIFY_DAEMON").is_some()
    }
    #[cfg(not(any(debug_assertions, feature = "e2e")))]
    {
        false
    }
}

/// Records what a check asked of the desktop instead of showing it.
fn test_log(line: serde_json::Value) -> bool {
    #[cfg(any(debug_assertions, feature = "e2e"))]
    {
        if test_daemon() {
            return false;
        }
        let Some(path) = std::env::var_os("CLARP_TEST_NOTIFY_LOG") else { return false };
        use std::io::Write;
        let written = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| writeln!(f, "{line}"));
        if let Err(error) = written {
            eprintln!("clarp-slint: could not record a notification: {error}");
        }
        true
    }
    #[cfg(not(any(debug_assertions, feature = "e2e")))]
    {
        let _ = line;
        false
    }
}

/// Shows a popup. `sound` asks the desktop for its message sound.
pub fn notify(note: Note) {
    let logged = test_log(serde_json::json!({
        "title": note.title, "body": note.body, "sound": note.sound, "session": note.session,
        "message_id": note.message_id, "image": note.image, "category": "im.received",
        "actions": actions(&note).chunks(2).map(|pair| pair[0].clone()).collect::<Vec<_>>(),
        "replaces": SHOWN.with(|shown| shown.borrow().iter().any(|s| s.host == note.host && s.session == note.session)),
    }));
    if logged {
        // A check's popup is kept as shown, so the next of its chat replaces it.
        remember(shown_of(&note, 0));
        return;
    }
    #[cfg(not(target_os = "linux"))]
    {
        remember(shown_of(&note, 0));
        native_popup(&note.host, &note.session, Some(note.clone()));
    }
    #[cfg(target_os = "linux")]
    notify_freedesktop(note);
}

/// The chat was opened or read on some device: its popup goes.
pub fn close_read(session: &str, host: &str, target: &clarp_core::notify_events::ReadTarget) {
    let logged = match target {
        clarp_core::notify_events::ReadTarget::Decision(id) => serde_json::json!({"closed_decision": id}),
        _ => serde_json::json!({"closed": session}),
    };
    close_where(|s| s.session == session && s.host == host && target.covers(s.order.as_ref(), &s.decision_id), logged);
}

/// Closes the popups `which` picks (`logged` is what a check records). A
/// shown popup's buttons stop at once (its entry goes); its id is closed
/// unless another popup's Notify is replacing it, which then owns the id. A
/// popup still on its way is closed as soon as the desktop names it, unless
/// a newer popup of the chat waits to replace it; a popup waiting that
/// `which` picks is not sent.
fn close_where(which: impl Fn(&Shown) -> bool, logged: serde_json::Value) {
    let gone: Vec<Shown> = SHOWN.with(|shown| {
        let mut shown = shown.borrow_mut();
        let (gone, kept) = std::mem::take(&mut *shown).into_iter().partition(|s| which(s));
        *shown = kept;
        gone
    });
    #[cfg(target_os = "linux")]
    let in_flight = IN_FLIGHT.with(|flights| {
        let mut any = false;
        for flight in flights.borrow_mut().iter_mut() {
            if which(&flight.popup) {
                flight.close = true;
                any = true;
            }
            if flight.next.as_ref().is_some_and(|next| which(&shown_of(next, 0))) {
                flight.next = None;
            }
        }
        any
    });
    #[cfg(not(target_os = "linux"))]
    let in_flight = false;
    if gone.is_empty() && !in_flight {
        return;
    }
    if test_log(logged) {
        return;
    }
    #[cfg(not(target_os = "linux"))]
    for popup in &gone {
        native_popup(&popup.host, &popup.session, None);
    }
    #[cfg(target_os = "linux")]
    for popup in gone {
        if !defer_close_to_replacement(popup.id) {
            close_notification(popup.id);
        }
    }
}

/// Another popup's Notify is replacing `id` and keeps it (not one that is
/// itself closed and goes with it).
#[cfg(target_os = "linux")]
fn defer_close_to_replacement(id: u32) -> bool {
    IN_FLIGHT.with(|flights| {
        let mut flights = flights.borrow_mut();
        let Some(flight) = flights.iter_mut().find(|flight| flight.replacing == Some(id)) else { return false };
        if flight.close && flight.next.is_none() {
            return false;
        }
        flight.replaces_closed = Some(id);
        true
    })
}

/// Closes the popup a button was pressed on, and only it.
fn close_id(id: u32) {
    let gone = SHOWN.with(|shown| {
        let mut shown = shown.borrow_mut();
        let before = shown.len();
        shown.retain(|s| s.id != id);
        before != shown.len()
    });
    #[cfg(target_os = "linux")]
    if gone && !defer_close_to_replacement(id) {
        close_notification(id);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = gone;
}

/// What a popup is for, as kept once the desktop has named it `id`.
fn shown_of(note: &Note, id: u32) -> Shown {
    Shown {
        id,
        action_generation: 0,
        session: note.session.clone(),
        message_id: note.message_id.clone(),
        host: note.host.clone(),
        order: note.order.clone(),
        decision_id: note.decision_id.clone(),
        response_type: note.response_type.clone(),
    }
}

#[cfg(target_os = "linux")]
fn close_notification(id: u32) {
    runtime::handle().spawn(async move {
        let closed = async {
            let connection = zbus::Connection::session().await?;
            connection.call_method(Some(NOTIFICATIONS), NOTIFICATIONS_PATH, Some(NOTIFICATIONS), "CloseNotification", &(id,)).await
        };
        if let Err(error) = closed.await {
            eprintln!("clarp-slint: could not close a notification: {error}");
        }
    });
}

/// The popup's buttons as the desktop takes them: key, label, key, label.
/// A click is Open; a question's answers come first, as a desktop shows
/// only its first few; then Mark read, Mute <name> and the settings.
fn actions(note: &Note) -> Vec<String> {
    use clarp_core::notify_events::{mute_label, text};
    let mut out = vec!["default".to_owned(), text("notify.action.open")];
    for (key, label) in &note.choices {
        out.extend([key.clone(), label.clone()]);
    }
    out.extend(["mark-read".to_owned(), text("notify.action.mark_read")]);
    if !note.name.is_empty() {
        out.extend(["mute".to_owned(), mute_label(&note.name)]);
    }
    out.extend(["settings".to_owned(), text("notify.action.settings")]);
    out
}

fn remember(popup: Shown) {
    SHOWN.with(|shown| {
        let mut shown = shown.borrow_mut();
        shown.retain(|s| (s.host != popup.host || s.session != popup.session) && (popup.id == 0 || s.id != popup.id));
        shown.push(popup);
    });
}

/// A button of a popup was pressed (`default` is a click on it).
/// Ignore a click during replacement: the daemon may already show the new
/// popup, while it still uses the old popup's ID in ActionInvoked.
pub fn action_invoked(id: u32, key: &str) {
    #[cfg(target_os = "linux")]
    if IN_FLIGHT.with(|flights| flights.borrow().iter().any(|flight| flight.replacing == Some(id))) {
        return;
    }
    let Some(popup) = SHOWN.with(|shown| shown.borrow().iter().find(|s| s.id == id).cloned()) else { return };
    let key = if key == "default" {
        key
    } else {
        let Some((generation, action)) = key.split_once(':') else { return };
        if generation.parse::<u128>().ok() != Some(popup.action_generation) {
            return;
        }
        action
    };
    if key != "mark-read" {
        close_id(id);
    }
    act(&popup.session, &popup.message_id, &popup.decision_id, &popup.response_type, key, Some(&popup));
}

/// What a popup's button does: open the chat at the message, mark it
/// read, mute the contact, open the notification settings, answer the
/// question, or send a failed turn's message again (opening the chat when
/// the answer or the retry cannot go, and for Switch model and Sign in).
pub fn act_on(session: &str, message_id: &str, decision_id: &str, response_type: &str, key: &str) {
    let shown = SHOWN.with(|shown| shown.borrow().iter().find(|s| s.session == session && s.message_id == message_id && s.decision_id == decision_id).cloned());
    if key != "mark-read" {
        close_where(|s| s.session == session && s.message_id == message_id && s.decision_id == decision_id, serde_json::json!({"closed": session}));
    }
    act(session, message_id, decision_id, response_type, key, shown.as_ref());
}

fn act(session: &str, message_id: &str, decision_id: &str, response_type: &str, key: &str, shown: Option<&Shown>) {
    let Some(app) = crate::app() else { return };
    match key {
        "mark-read" => {
            app.engine.borrow_mut().mark_popup_read(session, shown.map_or("", |s| s.host.as_str()));
            crate::pump_now(&app);
            return;
        }
        "mute" => {
            app.engine.borrow_mut().set_agent_push_muted(session, true);
            crate::pump_now(&app);
            return;
        }
        "settings" => {
            perform(Action::Show);
            if let Some(window) = crate::window() {
                crate::settings_view::open_searched(&app, &window, "notifications", NOTIFICATION_SETTINGS);
            }
            return;
        }
        _ => {}
    }
    if key.starts_with(FAILURE) {
        let retried = app.engine.borrow_mut().retry_from_notification(session, message_id);
        if retried {
            crate::pump_now(&app);
            return;
        }
    }
    if let Some(option) = key.strip_prefix(CHOICE) {
        let answered = app.engine.borrow_mut().answer_from_notification(decision_id, response_type, option);
        if answered {
            crate::pump_now(&app);
            return;
        }
    }
    perform(Action::Show);
    crate::search_view::open_message(&app, session, message_id);
}

#[cfg(target_os = "linux")]
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
#[cfg(target_os = "linux")]
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

#[cfg(target_os = "linux")]
thread_local! {
    /// The buttons are listened to once the first popup is shown.
    static LISTENING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The chats whose Notify is on its way: one at a time per chat, as only
    /// its answer names the popup a newer one replaces or a close takes down.
    static IN_FLIGHT: RefCell<Vec<InFlight>> = const { RefCell::new(Vec::new()) };
}

/// A chat's Notify on its way, and what came for the chat meanwhile: the
/// newest popup, sent once the id is known (replacing it), and whether the
/// popup on its way was closed meanwhile.
#[cfg(target_os = "linux")]
struct InFlight {
    popup: Shown,
    next: Option<Note>,
    close: bool,
    /// The id this Notify replaces: it becomes this popup's (and its
    /// buttons this popup's) only once the Notify returns.
    replacing: Option<u32>,
    /// The id of a closed popup this one replaces: closed if this Notify
    /// fails, so the closed popup does not stay.
    replaces_closed: Option<u32>,
}

/// Notification Center needs an identifier for selective removal. Serialize its
/// commands so a slow delivery cannot finish after its matching removal.
#[cfg(windows)]
use toast::native_popup;

#[cfg(target_os = "macos")]
fn native_popup(host: &str, session: &str, note: Option<Note>) {
    use std::sync::{OnceLock, mpsc};
    type Command = (String, Option<Note>);
    static WORKER: OnceLock<mpsc::Sender<Command>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Command>();
        std::thread::spawn(move || {
            for (id, note) in rx {
                let mut command = std::process::Command::new("/usr/bin/osascript");
                command.args(["-l", "JavaScript", "-e", include_str!("../notification_macos.js"), "--", &id]);
                if let Some(note) = note {
                    command.args([note.title, note.body, if note.sound { "Glass".into() } else { String::new() }]);
                }
                match command.output() {
                    Ok(output) if output.status.success() => {}
                    Ok(output) => eprintln!("clarp-slint: notification failed: {}", String::from_utf8_lossy(&output.stderr)),
                    Err(error) => eprintln!("clarp-slint: notification failed: {error}"),
                }
            }
        });
        tx
    });
    let id = serde_json::json!(["clarp", std::process::id(), host, session]).to_string();
    if worker.send((id, note)).is_err() {
        eprintln!("clarp-slint: notification worker stopped");
    }
}

/// A freedesktop notification: the agent's portrait, the `im.received`
/// category, the chat's earlier popup replaced, and buttons.
#[cfg(target_os = "linux")]
fn notify_freedesktop(note: Note) {
    send(note, None);
}

/// Sends a popup, or queues it behind the chat's Notify on its way.
/// `closed`: the id of a closed popup of the chat it replaces.
#[cfg(target_os = "linux")]
fn send(note: Note, closed: Option<u32>) {
    let has_tray = SERVICES.with(|slot| slot.borrow().as_ref().is_some_and(|s| s.tray.is_some()));
    if !has_tray && !test_daemon() {
        return;
    }
    if !LISTENING.with(|l| l.replace(true)) {
        runtime::handle().spawn(listen_to_popups());
    }
    // The chat's last Notify has not answered: this one goes once it has,
    // replacing the popup it names.
    let note = IN_FLIGHT.with(|flights| {
        let mut flights = flights.borrow_mut();
        match flights.iter_mut().find(|f| f.popup.host == note.host && f.popup.session == note.session) {
            Some(flight) => {
                flight.next = Some(note);
                None
            }
            None => {
                let replaces = closed.or_else(|| SHOWN.with(|shown| shown.borrow().iter().find(|s| s.host == note.host && s.session == note.session).map(|s| s.id)));
                flights.push(InFlight { popup: shown_of(&note, 0), next: None, close: false, replacing: replaces, replaces_closed: closed });
                Some(note)
            }
        }
    });
    let Some(note) = note else { return };
    // The shown popup's buttons stay its own until this Notify returns.
    let replaces = IN_FLIGHT.with(|flights| flights.borrow().iter().find(|f| f.popup.host == note.host && f.popup.session == note.session).and_then(|f| f.replacing)).unwrap_or(0);
    // The daemon may reuse a popup ID. Give each explicit button an identity
    // that stays with the popup that supplied it, even if its signal arrives late.
    let action_generation = uuid::Uuid::new_v4().as_u128();
    let mut actions = actions(&note);
    for pair in actions.as_chunks_mut::<2>().0.iter_mut().skip(1) {
        pair[0] = format!("{action_generation}:{}", pair[0]);
    }
    runtime::handle().spawn(async move {
        let sent = async {
            let connection = zbus::Connection::session().await?;
            let mut hints: std::collections::HashMap<&str, zbus::zvariant::Value> = std::collections::HashMap::new();
            hints.insert("category", zbus::zvariant::Value::from("im.received"));
            hints.insert("desktop-entry", zbus::zvariant::Value::from("clarp"));
            if let Some(image) = note.image.as_deref() {
                hints.insert("image-path", zbus::zvariant::Value::from(image));
            }
            if note.sound {
                hints.insert("sound-name", zbus::zvariant::Value::from("message-new-instant"));
            }
            let actions: Vec<&str> = actions.iter().map(String::as_str).collect();
            let reply = connection
                .call_method(
                    Some(NOTIFICATIONS),
                    NOTIFICATIONS_PATH,
                    Some(NOTIFICATIONS),
                    "Notify",
                    &("Pod", replaces, "clarp", note.title.as_str(), note.body.as_str(), actions, hints, 8_000i32),
                )
                .await?;
            reply.body().deserialize::<u32>()
        };
        let answered = sent.await;
        if let Err(error) = &answered {
            eprintln!("clarp-slint: notification failed: {error}");
        }
        let id = answered.ok();
        let mut popup = shown_of(&note, id.unwrap_or(0));
        popup.action_generation = action_generation;
        later(move || delivered(popup, id));
    });
}

/// The desktop answered a chat's Notify (`id`, or None when it failed):
/// the popup is kept, or closed when a close came meanwhile, and the
/// chat's newer popup goes next, replacing it.
#[cfg(target_os = "linux")]
fn delivered(popup: Shown, id: Option<u32>) {
    let session = popup.session.clone();
    let flight = IN_FLIGHT.with(|flights| {
        let mut flights = flights.borrow_mut();
        let at = flights.iter().position(|f| f.popup.host == popup.host && f.popup.session == session)?;
        Some(flights.remove(at))
    });
    let (close, next, replaces_closed) = flight.map_or((false, None, None), |f| (f.close, f.next, f.replaces_closed));
    match (id, close, next) {
        // Shown; a newer popup of the chat replaces it next.
        (Some(_), false, next) => {
            remember(popup);
            if let Some(next) = next {
                notify_freedesktop(next);
            }
        }
        // Closed meanwhile, and a newer popup waits: it takes the id, so the
        // closed one goes and the newer stays. The closed one's buttons are
        // never committed.
        (Some(id), true, Some(next)) => {
            SHOWN.with(|shown| shown.borrow_mut().retain(|s| s.id != id));
            send(next, Some(id));
        }
        (Some(id), true, None) => {
            SHOWN.with(|shown| shown.borrow_mut().retain(|s| s.id != id));
            close_notification(id);
        }
        // Not shown: a closed popup it was to replace still goes.
        (None, _, next) => {
            if let Some(closed) = replaces_closed {
                SHOWN.with(|shown| shown.borrow_mut().retain(|s| s.id != closed));
                close_notification(closed);
            }
            if let Some(next) = next {
                notify_freedesktop(next);
            }
        }
    }
}

/// Follows the popups' buttons and their closing on the session bus.
#[cfg(target_os = "linux")]
async fn listen_to_popups() {
    use futures_util::StreamExt;
    let connection = match zbus::Connection::session().await {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("clarp-slint: notification buttons are not followed: {error}");
            return;
        }
    };
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(NOTIFICATIONS)
        .and_then(|rule| rule.path(NOTIFICATIONS_PATH))
        .map(|rule| rule.build());
    let mut stream = match rule {
        Ok(rule) => match zbus::MessageStream::for_match_rule(rule, &connection, None).await {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("clarp-slint: notification buttons are not followed: {error}");
                return;
            }
        },
        Err(error) => {
            eprintln!("clarp-slint: notification buttons are not followed: {error}");
            return;
        }
    };
    while let Some(Ok(message)) = stream.next().await {
        let header = message.header();
        match header.member().map(|m| m.as_str()) {
            Some("ActionInvoked") => {
                let Ok((id, key)) = message.body().deserialize::<(u32, String)>() else { continue };
                later(move || action_invoked(id, &key));
            }
            Some("NotificationClosed") => {
                let Ok((id, _reason)) = message.body().deserialize::<(u32, u32)>() else { continue };
                later(move || SHOWN.with(|shown| shown.borrow_mut().retain(|s| s.id != id)));
            }
            _ => {}
        }
    }
}

