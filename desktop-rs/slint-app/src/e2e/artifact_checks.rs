//! `--check artifacts --out DIR`: every artifact type is embedded in the
//! chat under the reply it was made in, shows what the iOS card shows and
//! does what it offers. Each type's stages load a chat of that type's
//! fixtures from the fake Host (`/__control/artifact-chat`) and check the
//! card's model fields and the interaction; each takes a screenshot.

mod browser;
mod content;
mod forms;
mod images;
mod media;
mod project;
mod prompts;

pub(super) use browser::artifact_open_check;
pub(super) use forms::{form_events_check, form_log_check};

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model};

use super::{Stage, app_now, check, control, headless, posts, report, rows, run_stages, shot};
use crate::{ArtifactBridge, ArtifactItem};

/// Every card in the open chat, in transcript order, with its row's id.
fn cards(window: &crate::AppWindow) -> Vec<(String, ArtifactItem)> {
    rows(window).iter().flat_map(|row| row.artifacts.iter().map(|a| (row.id.to_string(), a)).collect::<Vec<_>>()).collect()
}

fn card(window: &crate::AppWindow, id: &str) -> Option<ArtifactItem> {
    cards(window).into_iter().map(|(_, a)| a).find(|a| a.id == id)
}

/// The fixture artifact as the Host listed it.
fn fixture(app: &crate::App, id: &str) -> Value {
    app.engine.borrow().update_artifacts().iter().find(|a| a["artifact_id"] == id).cloned().unwrap_or(Value::Null)
}

/// A stage that gives a new agent, `session`, a chat of `types`' fixtures,
/// and a stage that opens it once the roster lists it.
fn load_chat(session: &'static str, types: &'static [&'static str]) -> Vec<Stage> {
    vec![
        ("load", Box::new(move |app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            let loaded = control("/__control/artifact-chat", &json!({"session": session, "types": types}));
            check(loaded.is_ok(), &format!("the Host takes a chat of {types:?} artifacts {}", loaded.err().unwrap_or_default()));
            true
        })),
        ("open", Box::new(move |app, _, _| {
            if app.engine.borrow().roster().find(session).is_none() {
                return false;
            }
            app.engine.borrow_mut().select(session);
            crate::pump();
            true
        })),
    ]
}

/// Waits until every id shows as a card and the chat has settled.
fn placed(window: &crate::AppWindow, ids: &[&str], elapsed: Duration) -> bool {
    elapsed >= Duration::from_millis(400) && ids.iter().all(|id| card(window, id).is_some())
}

// ---- countdown

fn countdown_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let out2 = out.clone();
    let first: Rc<RefCell<(i32, String)>> = Rc::default();
    let first2 = first.clone();
    let ticks = Rc::new(Cell::new(0));
    let mut stages = load_chat("art-countdown", &["countdown"]);
    stages.extend::<Vec<Stage>>(vec![
        ("countdown cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &["cd-launch", "cd-reached", "cd-past", "cd-cancelled", "cd-broken"], elapsed) {
                return false;
            }
            let bridge = window.global::<ArtifactBridge>();
            let now = bridge.get_now();
            let launch = card(window, "cd-launch").expect("launch");
            let placed_under = cards(window).iter().find(|(_, a)| a.id == "cd-launch").map(|(row, _)| row.clone()).unwrap_or_default();
            check(placed_under == "made-cd-launch", &format!("a countdown sits under the reply it was made in: {placed_under}"));
            check(launch.kind == "countdown" && launch.label == "COUNTDOWN" && launch.badge.is_empty(), &format!("it is labelled a countdown, no badge while active: {:?} {:?}", launch.label, launch.badge));
            check(launch.summary == "Freeze starts an hour before.", "it shows its summary");
            check(launch.note == "Remember to **page** the on-call.", &format!("and its Markdown content under it: {:?}", launch.note));
            // The target's own date and time (it carries its offset), and its zone.
            let target = fixture(app, "cd-launch")["target_at"].as_str().unwrap_or_default().to_owned();
            let expected = chrono::DateTime::parse_from_rfc3339(&target).map(|t| format!("{} · Europe/Oslo", t.format("%b %-d, %Y at %H:%M"))).unwrap_or_default();
            check(launch.countdown_set && launch.countdown_line == expected.as_str(), &format!("the target line: {:?} (want {expected:?})", launch.countdown_line));
            let phase = bridge.invoke_countdown_phase(launch.countdown_at, now);
            let clock = bridge.invoke_countdown_clock(launch.countdown_at, now);
            check(phase == "Remaining" && clock.starts_with("1d 02:03:0"), &format!("a day and two hours ahead: {phase} {clock}"));
            let reached = card(window, "cd-reached").expect("reached");
            let (phase, clock) = (bridge.invoke_countdown_phase(reached.countdown_at, now), bridge.invoke_countdown_clock(reached.countdown_at, now));
            check(reached.countdown_set && phase == "Target reached" && clock == "Now", &format!("within a minute after the target: {phase} {clock}"));
            let past = card(window, "cd-past").expect("past");
            let (phase, clock) = (bridge.invoke_countdown_phase(past.countdown_at, now), bridge.invoke_countdown_clock(past.countdown_at, now));
            check(past.countdown_set && phase == "Since target" && clock.starts_with("02:05:"), &format!("two hours after: {phase} {clock}"));
            let cancelled = card(window, "cd-cancelled").expect("cancelled");
            check(cancelled.badge == "Cancelled" && cancelled.countdown_note == "Cancelled" && !cancelled.countdown_set, &format!("a cancelled one says so and has no clock: {:?} {:?}", cancelled.badge, cancelled.countdown_note));
            let broken = card(window, "cd-broken").expect("broken");
            check(!broken.countdown_set && broken.countdown_note == "Countdown unavailable", &format!("an unreadable target: {:?}", broken.countdown_note));
            *first.borrow_mut() = (now, bridge.invoke_countdown_clock(launch.countdown_at, now).to_string());
            true
        })),
        ("countdown ticks", Box::new(move |_, window, elapsed| {
            let bridge = window.global::<ArtifactBridge>();
            let (then, clock) = first2.borrow().clone();
            let now = bridge.get_now();
            if now <= then {
                ticks.set(ticks.get() + 1);
                // Two seconds and no tick: the check fails below.
                if elapsed < Duration::from_millis(2000) {
                    return false;
                }
            }
            let launch = card(window, "cd-launch").expect("launch");
            let later = bridge.invoke_countdown_clock(launch.countdown_at, now);
            check(now > then && later.as_str() != clock, &format!("the clock ticks: {clock} then {later} (now {then} then {now})"));
            shot(&out, "artifacts-01-countdown");
            app_now().focus_transcript();
            true
        })),
        ("countdown from the top", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("countdown at the top", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            // Again, once the list has measured the rows it estimated.
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("long countdown in view", Box::new(move |_, _, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            // The long title wrapped, the summary and the content.
            shot(&out2, "artifacts-01b-countdown-top");
            true
        })),
    ]);
    stages
}

/// Lines the app recorded instead of opening them (`CLARP_TEST_OPEN_URL`).
fn opened() -> Vec<String> {
    std::env::var_os("CLARP_TEST_OPEN_URL").and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default().lines().map(str::to_owned).collect()
}

/// A plain HTTP/1.1 request to a loopback `url`, as a browser would send
/// it; `host` replaces the Host header. The status and the body.
fn fetch(method: &str, url: &str, body: &str, host: Option<&str>) -> Result<(u16, String), String> {
    use std::io::{Read, Write};
    let rest = url.strip_prefix("http://").ok_or_else(|| format!("not http: {url}"))?;
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, "/".into()));
    if !authority.starts_with("127.0.0.1:") {
        return Err(format!("not loopback: {url}"));
    }
    let mut stream = std::net::TcpStream::connect(authority).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: http://{authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        host.unwrap_or(authority),
        body.len()
    );
    stream.write_all(request.as_bytes()).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).map_err(|e| e.to_string())?;
    let status = reply.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| format!("no status: {reply:?}"))?;
    Ok((status, reply.split_once("\r\n\r\n").map(|(_, b)| b.to_owned()).unwrap_or_default()))
}

/// The one selected card's id ("" for none, "many" for more than one).
fn selected(window: &crate::AppWindow) -> String {
    let chosen: Vec<String> = cards(window).into_iter().filter(|(_, a)| a.selected).map(|(_, a)| a.id.to_string()).collect();
    match chosen.len() {
        0 => String::new(),
        1 => chosen[0].clone(),
        _ => "many".into(),
    }
}

// ---- html_form

fn html_form_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let form_url: Rc<RefCell<String>> = Rc::default();
    let (form_url2, form_url3) = (form_url.clone(), form_url.clone());
    let mut stages = load_chat("art-form", &["html_form"]);
    stages.extend::<Vec<Stage>>(vec![
        ("form cards", Box::new(|app, window, elapsed| {
            if !placed(window, &["form-trip", "form-report", "form-stale"], elapsed) {
                return false;
            }
            let trip = card(window, "form-trip").expect("trip");
            check(trip.label == "FORM" && trip.action == "Open form" && trip.summary == "Pick where we go and for how long.", &format!("an interactive form offers to open: {:?} {:?}", trip.label, trip.action));
            let report_card = card(window, "form-report").expect("report");
            check(report_card.label == "REPORT" && report_card.action == "Open report", &format!("a read-only one is a report: {:?} {:?}", report_card.label, report_card.action));
            check(selected(window).is_empty(), "no card is selected before the keyboard asks");
            app.focus_transcript();
            true
        })),
        ("keyboard on the chat", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            // K from the chat selects the latest card, then the ones above.
            headless::press("k");
            true
        })),
        ("latest card selected", Box::new(|_, window, elapsed| {
            if selected(window) != "form-stale" {
                if elapsed > Duration::from_secs(2) {
                    check(false, &format!("K selects the latest card: {:?}", selected(window)));
                    return true;
                }
                return false;
            }
            check(true, "K selects the latest card");
            headless::press("k");
            headless::press("k");
            true
        })),
        ("first form selected", Box::new(|_, window, elapsed| {
            if selected(window) != "form-trip" {
                if elapsed > Duration::from_secs(2) {
                    check(false, &format!("K again moves up the cards: {:?}", selected(window)));
                    return true;
                }
                return false;
            }
            check(true, "K again moves up the cards, one at a time");
            headless::press("j");
            headless::press("k");
            headless::press("o");
            true
        })),
        ("form opens in the browser", Box::new(move |_, _, elapsed| {
            let Some(url) = opened().into_iter().find(|u| u.contains("/form/")) else {
                if elapsed > Duration::from_secs(3) {
                    check(false, &format!("O opens the form in the browser: {:?}", opened()));
                    return true;
                }
                return false;
            };
            check(url.starts_with("http://127.0.0.1:"), &format!("O opens the form from a loopback page: {url}"));
            let page = fetch("GET", &url, "", None);
            let page_ok = page.as_ref().is_ok_and(|(status, body)| {
                *status == 200 && body.contains("name=\"destination\"") && body.contains("window.clarpForm") && body.contains("Content-Security-Policy")
            });
            check(page_ok, &format!("the page is the form with the answer bridge and a strict policy: {:?}", page.as_ref().map(|(s, b)| (*s, b.len()))));
            let foreign = fetch("GET", &url, "", Some("evil.example:80"));
            check(foreign.as_ref().is_ok_and(|(status, _)| *status == 403), &format!("another Host name is refused: {:?}", foreign.map(|(s, _)| s)));
            let guessed = fetch("GET", &format!("{}/form/not-the-token", url.split("/form/").next().unwrap_or_default()), "", None);
            check(guessed.as_ref().is_ok_and(|(status, _)| *status == 404), &format!("a guessed page is not found: {:?}", guessed.map(|(s, _)| s)));
            let draft = fetch("POST", &format!("{url}/draft"), r#"{"destination":"Troms"}"#, None);
            check(draft.as_ref().is_ok_and(|(status, _)| *status == 200), &format!("the page saves a draft: {:?}", draft.map(|(s, _)| s)));
            let sent = fetch("POST", &format!("{url}/submit"), r#"{"destination":"Tromsø","nights":3,"train":true}"#, None);
            check(sent.as_ref().is_ok_and(|(status, _)| *status == 202), &format!("the page hands its answers over: {:?}", sent));
            *form_url.borrow_mut() = url;
            true
        })),
        ("answers reach the Host", Box::new(|_, window, elapsed| {
            let submitted = posts("/artifacts/form-trip/submit");
            let accepted = card(window, "form-trip").is_some_and(|c| c.status_text == "Answers accepted");
            if (submitted.is_empty() || !accepted) && elapsed < Duration::from_secs(3) {
                return false;
            }
            let body = submitted.last().map(|e| e["body"].clone()).unwrap_or(Value::Null);
            check(body["answers"] == json!({"destination": "Tromsø", "nights": 3, "train": true}) && body["version"] == 3, &format!("the answers reach the Host with the form's version: {body}"));
            check(body["submission_id"].as_str().is_some_and(|id| id.len() >= 32), "with a submission id");
            check(accepted, &format!("the card says the answers were accepted: {:?}", card(window, "form-trip").map(|c| c.status_text)));
            window.global::<ArtifactBridge>().invoke_open("form-report".into());
            true
        })),
        ("plain report previews", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" {
                if elapsed > Duration::from_secs(2) {
                    check(false, &format!("a plain report opens in Clarp's preview: overlay {:?}", window.get_overlay()));
                    return true;
                }
                return false;
            }
            check(window.global::<crate::ReportBridge>().get_title() == "Quarterly cost report" && window.global::<crate::ReportBridge>().get_blocks().row_count() > 0, "a plain report opens in Clarp's preview");
            check(window.global::<crate::ReportBridge>().get_browser(), "which offers its whole page in the browser (B)");
            headless::press("b");
            true
        })),
        ("B opens it in the browser", Box::new(move |_, window, elapsed| {
            let page = opened().last().filter(|u| u.contains("/form/")).map(|u| (u.clone(), fetch("GET", u, "", None)));
            let Some((url, Ok((200, body)))) = page.filter(|(_, p)| p.as_ref().is_ok_and(|(_, b)| b.contains("<h1>Costs</h1>"))) else {
                if elapsed > Duration::from_secs(3) {
                    check(false, &format!("B in the preview opens the report in the browser: {:?}", opened().last()));
                    return true;
                }
                return false;
            };
            check(body.contains(crate::form_server::REPORT_POLICY) && !body.contains("clarpForm"), "on a bridge-free page that may reach the web over HTTPS");
            let posted = fetch("POST", &format!("{url}/submit"), "{}", None);
            check(posted.as_ref().is_ok_and(|(status, _)| *status == 403), &format!("which takes no answers: {:?}", posted.map(|(s, _)| s)));
            check(window.get_overlay() == "report", "and the preview stays open");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("stale form", Box::new(move |_, window, elapsed| {
            if !window.get_overlay().is_empty() || elapsed < Duration::from_millis(200) {
                return false;
            }
            let before = opened().len();
            window.global::<ArtifactBridge>().invoke_open("form-stale".into());
            check(opened().len() == before + 1 && opened().last().is_some_and(|u| u.contains("/form/") && *u != *form_url2.borrow()), "another form gets its own page");
            if let Some(url) = opened().last() {
                let sent = fetch("POST", &format!("{url}/submit"), r#"{"dish":"soup"}"#, None);
                check(sent.as_ref().is_ok_and(|(status, _)| *status == 202), "its answers are handed over");
            }
            true
        })),
        ("stale answers refused", Box::new(move |_, window, elapsed| {
            let status = card(window, "form-stale").map(|c| c.status_text.to_string()).unwrap_or_default();
            if !status.starts_with("Not sent") && elapsed < Duration::from_secs(3) {
                return false;
            }
            check(status.starts_with("Not sent") && status.contains("form version changed"), &format!("a refused answer says why: {status:?}"));
            let _ = &form_url3;
            shot(&out, "artifacts-02-html-form");
            app_now().focus_transcript();
            true
        })),
        ("a click opens a card", Box::new(|_, window, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            // A real pointer click, down the left of the chat from the
            // bottom: the latest row is a card, the rows above are prose.
            let before = opened().len();
            let mut clicked = None;
            for y in (300..=700).rev().step_by(12) {
                super::click_at(window, 560.0, y as f32);
                if opened().len() > before {
                    clicked = Some(y);
                    break;
                }
            }
            let url = opened().last().cloned().unwrap_or_default();
            check(clicked.is_some() && url.contains("/form/"), &format!("clicking the latest card opens its form (at y {clicked:?}): {url}"));
            check(selected(window) == "form-stale", &format!("and puts the keyboard on it: {:?}", selected(window)));
            true
        })),
    ]);
    stages
}

/// Stages that take the chat to its top (twice: the list corrects its
/// estimates after the first jump) and save a shot there.
fn top_shot(out: &str, name: &'static str) -> Vec<Stage> {
    let out = out.to_owned();
    vec![
        ("to the top", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("at the top", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("top shot", Box::new(move |_, _, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            shot(&out, name);
            true
        })),
    ]
}

// ---- a chat full of artifacts

/// Every type so far, the one ending on a clickable card last.
const ALL_TYPES: &[&str] = &["countdown", "decision", "question", "plan", "document", "research", "code_change", "data", "audio", "video", "file", "release", "directory", "workflow_run", "html_form"];

/// How far the chat's content moved down between two saved frames (rows
/// of the chat's left half, the best match of their mean brightness).
fn vertical_shift(before: &str, after: &str) -> Result<i32, String> {
    let rows = |path: &str| -> Result<Vec<f32>, String> {
        let image = image::open(path).map_err(|e| format!("{path}: {e}"))?.to_luma8();
        Ok((0..image.height()).map(|y| (400..1040.min(image.width())).map(|x| f32::from(image.get_pixel(x, y)[0])).sum::<f32>() / 640.0).collect())
    };
    let (a, b) = (rows(before)?, rows(after)?);
    let (top, bottom) = (70i32, 700i32.min(a.len() as i32).min(b.len() as i32));
    let mut best = (f32::MAX, 0);
    // Within a card's height: the chat repeats itself every few cards.
    for shift in -150i32..=150 {
        let pairs: Vec<(f32, f32)> = (top..bottom).filter(|y| (top..bottom).contains(&(y + shift))).map(|y| (a[y as usize], b[(y + shift) as usize])).collect();
        if pairs.len() < 250 {
            continue;
        }
        let difference = pairs.iter().map(|(x, y)| (x - y).abs()).sum::<f32>() / pairs.len() as f32;
        if difference < best.0 {
            best = (difference, shift);
        }
    }
    Ok(best.1)
}

/// A card's height as it last reported it (0 when it is not on screen).
fn height_of(app: &crate::App, id: &str) -> f32 {
    crate::artifacts_view::card_heights(app).into_iter().find(|(card, _)| card == id).map_or(0.0, |(_, h)| h)
}

/// The cards in both lists whose heights differ.
fn changed_heights(before: &[(String, f32)], after: &[(String, f32)]) -> Vec<(String, f32, f32)> {
    before
        .iter()
        .filter_map(|(id, h)| after.iter().find(|(other, _)| other == id).filter(|(_, a)| (a - h).abs() >= 0.5).map(|(_, a)| (id.clone(), *h, *a)))
        .collect()
}

/// The chat full of artifacts opens at its latest message and stays there
/// while the cards settle; a reader scrolled up stays put while the cards
/// around them change state and size (summaries grow, decisions are
/// answered, a form's status comes and goes) and new ones arrive.
fn scroll_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let (out2, out3) = (out.clone(), out.clone());
    let offset = Rc::new(Cell::new(0.0f32));
    let offset2 = offset.clone();
    let held = Rc::new(Cell::new(0.0f32));
    let held2 = held.clone();
    let heights: Rc<RefCell<Vec<(String, f32)>>> = Rc::default();
    let heights2 = heights.clone();
    let at_end: Rc<RefCell<Vec<(String, f32)>>> = Rc::default();
    let at_end2 = at_end.clone();
    let mut stages = vec![
        ("load", Box::new(move |app: &crate::App, _: &crate::AppWindow, _: Duration| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            let loaded = control("/__control/artifact-chat", &json!({"session": "art-all", "types": ALL_TYPES, "suffix": "-all"}));
            check(loaded.is_ok(), &format!("the Host takes a chat of every type {}", loaded.err().unwrap_or_default()));
            true
        }) as Box<dyn FnMut(&crate::App, &crate::AppWindow, Duration) -> bool>),
        ("open", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find("art-all").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("art-all");
            crate::pump();
            true
        })),
    ];
    stages.extend::<Vec<Stage>>(vec![
        ("full chat opens", Box::new(move |app, window, elapsed| {
            let has_more = app.engine.borrow().conversation("art-all").is_some_and(|c| c.has_more());
            if has_more {
                app.engine.borrow_mut().load_older("art-all");
                return false;
            }
            let last = cards(window).last().map(|(_, a)| a.id.to_string()).unwrap_or_default();
            if last != "form-stale-all" || card(window, "cd-launch-all").is_none() || elapsed < Duration::from_millis(800) {
                return false;
            }
            check(report().follows && report().at_end, &format!("a chat full of artifacts opens at its latest message (follows {}, at end {}, offset {})", report().follows, report().at_end, report().offset));
            offset.set(report().offset);
            true
        })),
        ("full chat settles", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(1000) {
                return false;
            }
            let moved = (report().offset - offset2.get()).abs();
            check(report().at_end && moved < 1.0, &format!("and stays there while the cards settle: no card changes height ({moved}px)"));
            shot(&out, "artifacts-90-full-chat-latest");
            // The latest card is the last thing in the chat: a click just
            // above the chat's bottom edge lands on it.
            let before = opened().len();
            let bottom = (300..=760).rev().step_by(4).find(|y| {
                super::click_at(window, 560.0, *y as f32);
                opened().len() > before
            });
            let hit = bottom.is_some_and(|y| y >= 640);
            check(hit && opened().last().is_some_and(|u| u.contains("/form/")), &format!("the latest card is at the bottom of the chat, in reach of a click (first hit at y {bottom:?})"));
            app_now().focus_transcript();
            true
        })),
        ("keyboard on screen", Box::new(|app, window, _| {
            if !report().transcript_focused {
                return false;
            }
            app.artifact_cursor.borrow_mut().clear();
            headless::press("k");
            let shown = crate::artifacts_view::on_screen(app);
            check(!shown.is_empty() && selected(window) == "form-stale-all" && shown.contains(&selected(window)), &format!("K selects the lowest card on screen: {:?} of {shown:?}", selected(window)));
            headless::press("k");
            true
        })),
        ("K at the top of the screen", Box::new(|app, window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            // (K reaching cards off screen is the artifact-keys check's.)
            let shown = crate::artifacts_view::on_screen(app);
            check(shown.contains(&selected(window)) && selected(window) != "form-stale-all", &format!("K again selects the card above, on screen: {:?} of {shown:?}", selected(window)));
            headless::press(slint::platform::Key::PageUp);
            headless::press(slint::platform::Key::PageUp);
            headless::press(slint::platform::Key::PageUp);
            true
        })),
        ("selection off screen", Box::new(|app, window, elapsed| {
            // A card the list dropped lapses once the cards still drawn
            // have reported a few times since.
            let gone = !crate::artifacts_view::on_screen(app).contains(&app.artifact_cursor.borrow());
            if (!gone || elapsed < Duration::from_millis(600)) && elapsed < Duration::from_secs(5) {
                return false;
            }
            let before = (opened().len(), window.get_overlay().to_string());
            headless::press("o");
            let after = (opened().len(), window.get_overlay().to_string());
            check(gone && crate::artifacts_view::selected(app).is_none() && before == after, &format!("a selected card scrolled off screen is not acted on: off {gone}, {before:?} then {after:?}"));
            true
        })),
        // The app lets go of a card that scrolled away on its next clock
        // tick (every 250 ms).
        ("selection let go", Box::new(|app, window, elapsed| {
            if !selected(window).is_empty() && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(selected(window).is_empty(), &format!("and shows no selection: {:?}", selected(window)));
            headless::press("k");
            let shown = crate::artifacts_view::on_screen(app);
            check(shown.last() == Some(&selected(window)), &format!("K then picks the lowest card now on screen: {:?} of {shown:?}", selected(window)));
            app.artifact_cursor.borrow_mut().clear();
            true
        })),
        ("reader scrolls up", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            true
        })),
        ("reader is up", Box::new(move |app, window, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            check(!report().follows && !report().at_end, "Page Up takes the reader into the history");
            held.set(report().offset);
            *heights.borrow_mut() = crate::artifacts_view::card_heights(app);
            shot(&out2, "artifacts-91a-before-update");
            // Around the reader: every summary grows a line, the pending
            // decisions are answered, a form's answers go out (Sending…,
            // then accepted), and a new card arrives below.
            let more = "Updated by the agent a moment ago with a longer explanation of what changed and why it matters now.";
            check(control("/__control/artifact-settle", &json!({"session": "art-all", "more": more})).is_ok(), "the Host moves the cards on");
            let added = json!({"session": "art-all", "add": [{"artifact_id": "cd-new", "type": "countdown", "status": "active", "session": "art-all",
                "title": "A countdown made while the reader was away", "target_at": "2026-12-24T18:00:00+01:00", "time_zone": "Europe/Oslo"}]});
            check(control("/__control/artifact-update", &added).is_ok(), "and adds one");
            window.global::<ArtifactBridge>().invoke_open("form-trip-all".into());
            let url = opened().last().cloned().unwrap_or_default();
            let sent = fetch("POST", &format!("{url}/submit"), r#"{"destination":"Oslo"}"#, None);
            check(sent.is_ok_and(|(status, _)| status == 202), "a form's answers go out while the reader is up");
            true
        })),
        ("reader stays put", Box::new(move |app, window, elapsed| {
            let settled = card(window, "dec-deploy-all").is_some_and(|c| c.resolved == "Approved")
                && card(window, "plan-ship-all").is_some_and(|c| c.current == "Write the release notes")
                && card(window, "plan-last-all").is_some_and(|c| c.progress_count == "2/2" && c.current.is_empty())
                && card(window, "cd-launch-all").is_some_and(|c| c.summary.contains("Updated by the agent"))
                && card(window, "form-trip-all").is_some_and(|c| c.status_text == "Answers accepted")
                && card(window, "cd-new").is_some();
            if !settled || elapsed < Duration::from_millis(1000) {
                if elapsed > Duration::from_secs(6) {
                    check(false, "the cards change: decisions answered, plans moved on, summaries grown, the form accepted, the new card shown");
                    return true;
                }
                return false;
            }
            let moved = (report().offset - held2.get()).abs();
            let after = format!("{out3}/artifacts-91-reader-held.png");
            shot(&out3, "artifacts-91-reader-held");
            let shift = vertical_shift(&format!("{out3}/artifacts-91a-before-update.png"), &after);
            check(!report().follows && moved < 1.0, &format!("a reader scrolled up keeps the offset while cards around change ({moved}px)"));
            check(shift.as_ref().is_ok_and(|s| s.abs() <= 1), &format!("and what they read does not move on screen: {shift:?} px"));
            let changed = changed_heights(&heights2.borrow(), &crate::artifacts_view::card_heights(app));
            check(!heights2.borrow().is_empty() && changed.is_empty(), &format!("no card on screen changed height as it changed state: {changed:?}"));
            headless::press(slint::platform::Key::End);
            true
        })),
        ("back to the latest", Box::new(|_, window, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            let last = cards(window).last().map(|(_, a)| a.id.to_string()).unwrap_or_default();
            check(report().at_end && report().follows && last == "cd-new", &format!("End returns to the latest, the new card last: {last}"));
            true
        })),
        ("scrolling keeps heights", Box::new(move |app, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            *at_end.borrow_mut() = crate::artifacts_view::card_heights(app);
            headless::press(slint::platform::Key::PageUp);
            true
        })),
        ("paged up and back", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            headless::press(slint::platform::Key::PageDown);
            true
        })),
        ("heights after scrolling", Box::new(move |app, _, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            let changed = changed_heights(&at_end2.borrow(), &crate::artifacts_view::card_heights(app));
            check(!at_end2.borrow().is_empty() && changed.is_empty(), &format!("scrolling away and back changes no card's height: {changed:?}"));
            true
        })),
    ]);
    stages
}

// ---- resolved-decision receipts

/// The Host's prompt for a resolved decision, as
/// `artifacts.format_delivery_prompt` writes it.
fn resolved_prompt(decision: &str, artifact: &str, question: &str, outcome: &str) -> String {
    format!("[Clarp decision resolved]\nDecision ID: {decision}\nArtifact ID: {artifact}\nResolved by: user\nQuestion: {question}\nContext: Two reviews are in.\nReference: \nPayload: {{\"ticket\": \"OPS-12\"}}\n{outcome}")
}

/// A resolved decision shows as a receipt in the user's column: the
/// question, the outcome as a chip, the agent; no protocol line. J/K reach
/// it, O goes to the decision card it answers. Light and dark shots.
fn receipt_stages(out: &str) -> Vec<Stage> {
    let (out, out2, out3) = (out.to_owned(), out.to_owned(), out.to_owned());
    const SESSION: &str = "art-receipt";
    // Its cards' ids are its own (`-r`): the question chat before it has a
    // q-click too, and the keyboard's card there must not be one here.
    let receipts = [
        ("dec-approved-r", "Upgrade to Postgres 17?", "The user approved this exact action: Upgrade to Postgres 17? Approved scope/context: Two reviews are in. Proceed with exactly that action and scope after revalidating the target and payload. This does not approve any broader, additional, or repeated action.", "Approved", "success", "DECISION"),
        ("dec-declined-r", "Delete staging data?", "The user, through agent koko-8255 rejected this exact action: Delete staging data? Do not perform it or a broader version of it.", "Declined", "danger", "DECISION"),
        ("q-picked-r", "Which database?", "The user answered this clarification: {\"option_id\": \"lite\", \"label\": \"SQLite\"}. Continue using this answer. This does not grant approval for unrelated protected actions.", "SQLite", "answer", "QUESTION"),
        ("dec-discard-r", "Archive the 40 merged branches?", "The user discarded this request. This is not an answer or approval. Do not guess permission or repeat the unchanged request. Continue independent work only.", "Discarded", "muted", "DECISION"),
        ("dec-expired-r", "Book it before Friday?", "The request expired without an answer or approval. Do not infer a choice or perform the protected action. Continue independent work only.", "Expired", "muted", "DECISION"),
    ];
    let mut turns: Vec<Value> = receipts
        .iter()
        .enumerate()
        .map(|(i, (artifact, question, outcome, ..))| json!({"id": format!("receipt-{i}"), "role": "user", "origin": "automation", "text": resolved_prompt(&format!("d-{artifact}"), artifact, question, outcome)}))
        .collect();
    turns.push(json!({"id": "spoken", "role": "assistant", "text": "<speak>Noted <break time=\"350ms\"/> <vox>um</vox> I will keep the staging data.</speak>"}));
    vec![
        ("receipt load", Box::new(move |app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            let loaded = control("/__control/artifact-chat", &json!({"session": SESSION, "persona": "Rachel", "types": ["decision", "question"], "suffix": "-r", "turns": turns}));
            check(loaded.is_ok(), &format!("the Host takes a chat with resolved decisions {}", loaded.err().unwrap_or_default()));
            true
        })),
        ("receipt open", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find(SESSION).is_none() {
                return false;
            }
            app.engine.borrow_mut().select(SESSION);
            crate::pump();
            true
        })),
        ("receipt rows", Box::new(move |app, window, elapsed| {
            let shown: Vec<crate::MessageRow> = rows(window).into_iter().filter(|r| !r.receipt.key.is_empty()).collect();
            if (shown.len() < receipts.len() || !shown.iter().all(|r| r.receipt.linked) || elapsed < Duration::from_millis(400)) && elapsed < Duration::from_secs(5) {
                return false;
            }
            check(shown.len() == receipts.len(), &format!("each resolved decision is a receipt: {}", shown.len()));
            for ((artifact, question, _, outcome, tone, kind), row) in receipts.iter().zip(&shown) {
                let r = &row.receipt;
                check(row.author == "user" && row.blocks.row_count() == 0, &format!("{artifact}: in the user's column, no prompt text ({} blocks)", row.blocks.row_count()));
                check(r.question == *question && r.outcome == *outcome && r.tone == *tone && !r.mark.is_empty(), &format!("{artifact}: {:?} {:?} {:?} {:?}", r.question, r.outcome, r.tone, r.mark));
                check(r.artifact_id == *artifact && r.linked && r.kind == *kind && r.agent == "Rachel", &format!("{artifact}: answers its card, names the agent: {:?} {} {:?} {:?}", r.artifact_id, r.linked, r.kind, r.agent));
            }
            // What the rows draw: a prompt's text only through a block, a
            // reply's from its written form.
            let drawn: Vec<String> = app.engine.borrow().conversation(SESSION).map(|c| {
                c.rows().iter().filter(|m| rows(window).iter().any(|r| r.id == m.id.as_str() && r.blocks.row_count() > 0)).map(|m| if m.role == "user" { m.text.clone() } else { m.display_text.clone() }).collect()
            }).unwrap_or_default();
            let leaked: Vec<&String> = drawn.iter().filter(|t| ["Clarp decision resolved", "Decision ID", "Artifact ID", "Payload:", "<speak", "<break", "<vox", "um</vox>"].iter().any(|p| t.contains(p))).collect();
            check(leaked.is_empty(), &format!("no protocol line or voice tag reaches the chat: {leaked:?}"));
            check(drawn.iter().any(|t| t == "Noted, I will keep the staging data."), &format!("a spoken reply reads as written: {:?}", drawn.last()));
            check(app.active_messages().is_some(), "the chat is open");
            app.focus_transcript();
            true
        })),
        ("receipt end", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::End);
            true
        })),
        ("receipt dark shot", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if !(elapsed >= Duration::from_millis(700) && shown.iter().any(|id| id == "receipt:receipt-4")) && elapsed < Duration::from_secs(4) {
                return false;
            }
            check(shown.iter().any(|id| id == "receipt:receipt-4"), &format!("the receipts report where they are, as cards do: {shown:?}"));
            shot(&out, "artifacts-20-receipts-dark");
            headless::press("k");
            true
        })),
        ("receipt selected", Box::new(move |app, _, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            let selected = crate::artifacts_view::selected(app).unwrap_or_default();
            check(selected == "receipt:receipt-4", &format!("K from the end is the last receipt: {selected:?}"));
            let hints = crate::artifacts_view::selected_hints(app).unwrap_or_default();
            check(hints == [("O".to_owned(), "Show decision".to_owned())], &format!("its key: {hints:?}"));
            shot(&out2, "artifacts-20b-receipt-selected");
            headless::press("o");
            true
        })),
        ("receipt opens its decision", Box::new(move |app, window, elapsed| {
            let selected = crate::artifacts_view::selected(app).unwrap_or_default();
            if selected != "dec-expired-r" && elapsed < Duration::from_secs(4) {
                return false;
            }
            check(selected == "dec-expired-r", &format!("O goes to the decision card it answers, in view: {selected:?}"));
            crate::view::apply_theme(window, "paper", None);
            headless::press(slint::platform::Key::End);
            true
        })),
        ("receipt light shot", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(800) {
                return false;
            }
            shot(&out3, "artifacts-20c-receipts-light");
            crate::view::apply_theme(window, "terminal", None);
            true
        })),
    ]
}

/// `--check receipts`: the receipt stages alone.
pub(super) fn receipts_check(out: String) {
    run_stages(receipt_stages(&out));
}

pub(super) fn artifacts_check(out: String) {
    let mut stages: Vec<Stage> = Vec::new();
    stages.extend(countdown_stages(&out));
    stages.extend(html_form_stages(&out));
    stages.extend(prompts::decision_stages(&out));
    stages.extend(prompts::question_stages(&out));
    stages.extend(receipt_stages(&out));
    stages.extend(content::plan_stages(&out));
    stages.extend(content::document_stages(&out));
    stages.extend(content::research_stages(&out));
    stages.extend(content::code_change_stages(&out));
    stages.extend(content::data_stages(&out));
    stages.extend(media::audio_stages(&out));
    stages.extend(media::video_stages(&out));
    stages.extend(media::file_stages(&out));
    stages.extend(project::release_stages(&out));
    stages.extend(project::directory_stages(&out));
    stages.extend(project::workflow_stages(&out));
    stages.extend(images::image_stages(&out));
    stages.extend(scroll_stages(&out));
    run_stages(stages);
}

// ---- summary lists (artifact_summary_v1)

/// GETs of `path` in the fake Host's log (`CLARP_TEST_HOST_LOG`). The
/// chat's own event reads happen before summary lists are on; the check
/// counts from there (`READS_BEFORE`).
fn host_gets(path: &str) -> usize {
    let Some(log) = std::env::var_os("CLARP_TEST_HOST_LOG") else { return 0 };
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| r["method"] == "GET" && r["path"] == path)
        .count()
}

thread_local! {
    /// Item reads of the two reports when summary lists came on.
    static READS_BEFORE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// Reads of `big-report` and `big-net` since summary lists came on.
fn reads_since() -> (usize, usize) {
    let (report, net) = READS_BEFORE.with(Cell::get);
    (host_gets("/artifacts/big-report") - report, host_gets("/artifacts/big-net") - net)
}

fn listed_row(app: &crate::App, id: &str) -> Value {
    app.engine.borrow().update_artifacts().iter().find(|a| a["artifact_id"] == id).cloned().unwrap_or(Value::Null)
}

/// `--check artifact-summary`: on a Host offering summary lists, the
/// 1.16 MB reports' cards show without their bodies; the report viewer,
/// asked twice quickly, reads one once and shows it; its card then opens
/// in the browser from what was read; and one deleted meanwhile leaves the
/// chat and says so.
pub(super) fn artifact_summary_check(out: String) {
    let before = Rc::new(Cell::new(0usize));
    let before2 = before.clone();
    // The chat first: a new artifact an event names is read whole once
    // (its size is not known yet); these are then listed in summary shape.
    let mut stages = load_chat("art-summary", &["html_big"]);
    stages.extend::<Vec<Stage>>(vec![
        ("summary on", Box::new(|app, window, elapsed| {
            if !placed(window, &["big-report", "big-net"], elapsed) {
                return false;
            }
            READS_BEFORE.with(|r| r.set((host_gets("/artifacts/big-report"), host_gets("/artifacts/big-net"))));
            check(control("/__control/artifact-summary", &json!({"on": true, "item_delay": 0.4})).is_ok(), "the Host offers summary lists");
            app.engine.borrow_mut().reconnect();
            true
        })),
        ("advertised", Box::new(|app, _, elapsed| {
            let on = app.engine.borrow().artifact_summary_enabled() && app.engine.borrow().connection_state() == "live";
            if !on && elapsed < Duration::from_secs(10) {
                return false;
            }
            check(on, "the desktop reads the feature from /server-info");
            true
        })),
    ]);
    stages.extend::<Vec<Stage>>(vec![
        ("summary cards", Box::new(|app, window, elapsed| {
            let big = listed_row(app, "big-report");
            if (!placed(window, &["big-report", "big-net"], elapsed) || big.get("content_omitted").is_none()) && elapsed < Duration::from_secs(10) {
                return false;
            }
            check(big.get("content").is_none() && big["content_omitted"]["bytes"].as_u64().is_some_and(|b| b > 1_000_000), &format!("the list left the report's body out: {}", big["content_omitted"]));
            check(card(window, "big-report").is_some_and(|c| c.label == "REPORT" && c.action == "Open report"), "its card is whole without it");
            check(reads_since() == (0, 0), &format!("nothing is read before it is opened: {:?}", reads_since()));
            // Updates' Open, twice quickly.
            let updates = window.global::<crate::UpdatesBridge>();
            updates.invoke_open_report("big-report".into());
            updates.invoke_open_report("big-report".into());
            true
        })),
        ("report shows", Box::new(|_, window, elapsed| {
            if (window.get_overlay() != "report" || window.global::<crate::ReportBridge>().get_blocks().row_count() == 0) && elapsed < Duration::from_secs(10) {
                return false;
            }
            check(window.get_overlay() == "report" && window.global::<crate::ReportBridge>().get_title() == "Agentretten, offentlig stil" && window.global::<crate::ReportBridge>().get_blocks().row_count() > 0,
                &format!("the report is read, then shows: overlay {:?} title {:?}", window.get_overlay(), window.global::<crate::ReportBridge>().get_title()));
            check(reads_since().0 == 1, &format!("two quick opens read it once: {:?}", reads_since()));
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("report closed", Box::new(move |_, window, elapsed| {
            if !window.get_overlay().is_empty() && elapsed < Duration::from_secs(2) {
                return false;
            }
            before.set(opened().len());
            window.global::<ArtifactBridge>().invoke_open("big-report".into());
            true
        })),
        ("browser page", Box::new(move |_, _, elapsed| {
            let urls = opened();
            if urls.len() <= before2.get() {
                if elapsed > Duration::from_secs(10) {
                    check(false, &format!("the card opens the report in the browser: {urls:?}"));
                    return true;
                }
                return false;
            }
            let page = urls.last().map(|url| fetch("GET", url, "", None)).unwrap_or_else(|| Err("no page".into()));
            check(page.as_ref().is_ok_and(|(status, body)| *status == 200 && body.contains("Agentretten") && body.len() > 1_000_000),
                &format!("its page holds the body read: {:?}", page.map(|(s, b)| (s, b.len()))));
            check(reads_since().0 == 1, &format!("from the cache, not read again: {:?}", reads_since()));
            true
        })),
        ("deleted meanwhile", Box::new(|_, window, _| {
            check(control("/__control/fail", &json!({"path": "/artifacts/big-net", "status": 404})).is_ok(), "the Host deletes the other report");
            window.global::<ArtifactBridge>().invoke_open("big-net".into());
            true
        })),
        ("deleted", Box::new(move |_, window, elapsed| {
            let gone = card(window, "big-net").is_none();
            if !gone && elapsed < Duration::from_secs(10) {
                return false;
            }
            check(gone, "a report deleted on the Host leaves the chat when it is opened");
            check(window.get_error().contains("“The same report, with a connection” was deleted on the Host"), &format!("and says so: {:?}", window.get_error()));
            shot(&out, "artifact-summary");
            true
        })),
    ]);
    run_stages(stages);
}
