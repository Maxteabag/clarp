//! `clarp-admin location`, `calendar`, `bookkeeping`, `voice`, `client-log`, and `paths`.

use std::path::Path;

use clarp_kernel::python;
use serde_json::{Value, json};

use super::{home, left_out, misread, not_here, share_dir, shown, usage};
use crate::agent::Unavailable;
use crate::artifact_tool::parse;
use crate::edge::App;
use crate::tools::ToolAnswer;

/// How long `clarp-admin location` waits between two looks for a place that was asked for.
const LOOKED_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// `clarp-admin location --session SESSION [--max-age SECONDS] [--timeout SECONDS]`: where
/// the agent's user is. The last place the phone said is given when it is no older than
/// `--max-age` (300); else the phone is asked, and the tool waits up to `--timeout` (35)
/// for a place said since. Printed as the Python tool prints it.
pub(super) async fn location(app: &App, args: &[String]) -> ToolAnswer {
    const LINE: &str = "--session SESSION [--max-age MAX_AGE] [--timeout TIMEOUT]";
    let valued = ["--session", "--max-age", "--timeout"];
    let parsed = match parse(args, &valued, &[], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return misread("location", LINE, &why),
    };
    if let Some(extra) = parsed.positional.first() {
        return misread(
            "location",
            LINE,
            &format!("unrecognized arguments: {extra}"),
        );
    }
    if let Some(why) = left_out(&parsed, &["--session"]) {
        return misread("location", LINE, &why);
    }
    let (max_age, timeout) = match (parsed.whole("--max-age"), parsed.whole("--timeout")) {
        (Ok(max_age), Ok(timeout)) => (max_age.unwrap_or(300), timeout.unwrap_or(35)),
        (Err(why), _) | (_, Err(why)) => return misread("location", LINE, &why),
    };
    let session = parsed.option("--session").unwrap_or_default();
    let unavailable =
        |why: Unavailable| ToolAnswer::said(1, format!("clarp-admin location: {}", why.0));
    let told = |place: &Value| {
        ToolAnswer::printed(0, serde_json::to_string_pretty(place).unwrap_or_default())
    };
    let said_at = |place: &Value| place["ts"].as_i64().filter(|at| *at != 0);
    let now = app.clock.now_ms();
    let current = match crate::places::last(app, session).await {
        Ok(current) => current,
        Err(why) => return unavailable(why),
    };
    if said_at(&current).is_some_and(|at| now - at <= max_age.saturating_mul(1_000)) {
        return told(&current);
    }
    crate::places::ask(app, python::strip(session));
    let waits_until = tokio::time::Instant::now()
        + std::time::Duration::from_secs(u64::try_from(timeout).unwrap_or(0));
    while tokio::time::Instant::now() < waits_until {
        tokio::time::sleep(LOOKED_EVERY).await;
        match crate::places::last(app, session).await {
            Ok(current) if said_at(&current).is_some_and(|at| at >= now) => return told(&current),
            Ok(_) => {}
            Err(why) => return unavailable(why),
        }
    }
    ToolAnswer::said(1, "location was not shared before timeout")
}

/// `clarp-admin calendar --session SESSION --title TITLE --start START --end END ...`: an
/// agent asks for an event in its user's calendar. What the Host answers is printed as the
/// Python tool prints it; what it refuses is said in a line, with exit 1.
pub(super) fn calendar(app: &App, args: &[String]) -> ToolAnswer {
    const LINE: &str = "--session SESSION --title TITLE --start START --end END \
                        [--time-zone TIME_ZONE] [--location LOCATION] [--notes NOTES] [--url URL] \
                        [--calendar CALENDAR] [--all-day]";
    let valued = [
        "--session",
        "--title",
        "--start",
        "--end",
        "--time-zone",
        "--location",
        "--notes",
        "--url",
        "--calendar",
    ];
    let parsed = match parse(args, &valued, &["--all-day"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return misread("calendar", LINE, &why),
    };
    if let Some(extra) = parsed.positional.first() {
        return misread(
            "calendar",
            LINE,
            &format!("unrecognized arguments: {extra}"),
        );
    }
    if let Some(why) = left_out(&parsed, &["--session", "--title", "--start", "--end"]) {
        return misread("calendar", LINE, &why);
    }
    let said = |name: &str| parsed.option(name).unwrap_or_default();
    let asked = json!({
        "session": said("--session"), "title": said("--title"),
        "start": said("--start"), "end": said("--end"),
        "time_zone": said("--time-zone"), "location": said("--location"),
        "notes": said("--notes"), "url": said("--url"), "calendar": said("--calendar"),
        "all_day": parsed.flags.contains("--all-day"),
    });
    let Some(asked) = asked.as_object() else {
        return ToolAnswer::said(1, "clarp-admin calendar: the request could not be written");
    };
    match crate::calendar::request(app, asked) {
        Ok(answered) => ToolAnswer::printed(
            0,
            serde_json::to_string_pretty(&answered).unwrap_or_default(),
        ),
        Err(why) => ToolAnswer::said(
            1,
            format!("clarp-admin calendar: HTTP Error 400: Bad Request ({why})"),
        ),
    }
}

/// Answers `clarp-admin`.
pub(super) async fn bookkeeping(app: &App, args: &[String]) -> ToolAnswer {
    use crate::fleet::delegations::Request;
    let Some((action, args)) = args.split_first() else {
        return usage("bookkeeping requires enable, stop or status");
    };
    let flags: &[&str] = match action.as_str() {
        "enable" => &["--principal", "--delegate", "--reason"],
        "stop" => &["--delegation", "--reason"],
        "status" => &["--session"],
        _ => return usage("bookkeeping requires enable, stop or status"),
    };
    let fields = match parse(args, flags, &[], &[]) {
        Ok(v) => v,
        Err(why) => return usage(&why),
    };
    let missing: Vec<_> = flags
        .iter()
        .copied()
        .filter(|key| fields.option(key).is_none())
        .collect();
    if !missing.is_empty() {
        return usage(&format!(
            "the following arguments are required: {}",
            missing.join(", ")
        ));
    }
    let get = |key| fields.option(key).unwrap_or_default().to_owned();
    let request = match action.as_str() {
        "enable" => Request::Enable {
            principal: get("--principal"),
            delegate: get("--delegate"),
            reason: get("--reason"),
        },
        "stop" => Request::Stop {
            id: get("--delegation"),
            reason: get("--reason"),
        },
        _ => Request::List(get("--session")),
    };
    match app.fleet.goal_delegation(request).await {
        Ok(v) => shown(&v),
        Err(e) => ToolAnswer::said(
            if e.status().is_client_error() { 4 } else { 5 },
            format!(
                "clarp-admin bookkeeping: HTTP {}: {}",
                e.status().as_u16(),
                json!({"error":e.message()})
            ),
        ),
    }
}

pub(super) async fn voice_migrate(app: &App, args: &[String]) -> ToolAnswer {
    let Some((action, args)) = args.split_first() else {
        return ToolAnswer::said(
            2,
            "usage: clarp-admin voice migrate [--apply DIGEST] [--json]",
        );
    };
    if action != "migrate" {
        return not_here(&format!("voice {action}"));
    }
    let args = match parse(args, &["--apply"], &["--json"], &[]) {
        Ok(args) => args,
        Err(why) => return ToolAnswer::said(2, why),
    };
    let view = app.mouth.speech_view(&app.mouth.owners());
    let mode = args
        .option("--apply")
        .map_or(crate::fleet::VoiceMigration::Plan, |digest| {
            crate::fleet::VoiceMigration::Reviewed(digest.to_owned())
        });
    match app.fleet.migrate_voices(view, mode).await {
        Ok(Ok(report)) => shown(&report),
        Ok(Err(why)) => ToolAnswer::said(3, why),
        Err(why) => ToolAnswer::said(1, why.0),
    }
}

pub(super) async fn client_log(app: &App, args: &[String]) -> ToolAnswer {
    let args = match parse(
        args,
        &["--device", "--since", "--level", "--event", "--limit"],
        &[],
        &[],
    ) {
        Ok(args) => args,
        Err(why) => return ToolAnswer::said(2, why),
    };
    let options = |name: &str| args.option(&format!("--{name}"));
    match crate::client_events::events(app.clone(), options).await {
        Ok(events) => {
            let mut answer = ToolAnswer::code(0);
            for row in events {
                answer.stdout.push_str(&row.to_string());
                answer.stdout.push('\n');
            }
            answer
        }
        Err(why) => ToolAnswer::said(1, why.message()),
    }
}

/// Installed Pod Host paths. Its runtime is part of the same service, reached over HTTP.
pub(super) fn paths(data: &Path) -> ToolAnswer {
    let from_env = |name| {
        std::env::var_os(name)
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
    };
    let share = share_dir();
    // Where the installer puts the unit. Only a path to show: nothing is read from it.
    let service = from_env("XDG_CONFIG_HOME")
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home().join(".config"))
        .join("systemd/user/clarp-host.service");
    shown(&json!({
        "platform": std::env::consts::OS,
        "share": share,
        // The settings file of the folder this Host was named (`--config`); none, null.
        "config": crate::config::host_config_file(),
        "database": data.join("fleet.db"),
        "cache": from_env("CLARP_CACHE_DIR").unwrap_or_else(|| share.join("cache")),
        "logs": from_env("CLAUDE_PWA_LOG_DIR").unwrap_or_else(|| share.join("logs")),
        "service": service,
        "runtime_service": service,
        "runtime_socket": null,
        "toolchain": share.join("tools"),
    }))
}

/// `clarp-admin url [--qr] [--json]`: prints the Host's reachable (or local) URL.
pub(super) fn url(app: &App, args: &[String]) -> ToolAnswer {
    const LINE: &str = "[--qr] [--json]";
    let parsed = match parse(args, &[], &["--qr", "--json"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return misread("url", LINE, &why),
    };
    if let Some(extra) = parsed.positional.first() {
        return misread("url", LINE, &format!("unrecognized arguments: {extra}"));
    }
    let urls = crate::admin_pair::resolved_urls(app);
    format_url_answer(&urls, parsed.flags.contains("--qr"), parsed.flags.contains("--json"))
}

pub(super) fn format_url_answer(
    urls: &crate::admin_pair::HostUrls,
    with_qr: bool,
    as_json: bool,
) -> ToolAnswer {
    if as_json {
        return shown(&json!({
            "url": urls.primary,
            "local_url": urls.local,
            "public_url": urls.public,
            "relay_url": urls.relay,
            "tailscale_url": urls.tailscale,
            "listen": urls.listen.to_string(),
            "reachable": urls.reachable,
        }));
    }
    let mut output = String::new();
    if with_qr {
        output.push_str(&crate::admin_pair::render_qr(&urls.primary));
    }
    output.push_str(&urls.primary);
    if !urls.reachable {
        let port = urls.listen.port();
        output.push_str(&format!(
            "\n(Loopback only — to reach this Host from a phone, run `tailscale serve --bg {port}` \
             or restart with `--listen 0.0.0.0:{port}`.)"
        ));
    }
    ToolAnswer::printed(0, output)
}
