use super::*;

// ---- audio

pub(super) fn audio_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let (out_idle, out_end) = (out.clone(), out.clone());
    // The clip's height while idle, which playing, pausing and ending keep.
    let idle: Rc<Cell<f32>> = Rc::default();
    let (idle2, idle3, idle4) = (idle.clone(), idle.clone(), idle.clone());
    let ids = ["aud-brief", "aud-gone", "aud-elsewhere"];
    let mut stages = load_chat("art-audio", &["audio"]);
    stages.extend::<Vec<Stage>>(vec![
        ("audio cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let brief = card(window, "aud-brief").expect("brief");
            // iOS titles only a file card with its file's name.
            check(brief.label == "AUDIO" && brief.title.starts_with("This morning's stand-up") && brief.action == "Play", &format!("an audio card keeps its title and offers to play: {:?} {:?}", brief.title, brief.action));
            check(brief.media_state == "idle" && brief.media_length == "1:12", &format!("idle, with its length: {:?} {:?}", brief.media_state, brief.media_length));
            let elsewhere = card(window, "aud-elsewhere").expect("elsewhere");
            check(elsewhere.media_text == "Audio unavailable" && elsewhere.action.is_empty(), &format!("audio not on the Host cannot play: {:?}", elsewhere.media_text));
            app.focus_transcript();
            true
        })),
        ("audio keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("audio first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("aud-brief") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            idle.set(height_of(app, "aud-brief"));
            shot(&out_idle, "artifacts-10a-audio-idle");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("audio plays", Box::new(move |app, window, elapsed| {
            let brief = card(window, "aud-brief").expect("brief");
            if brief.media_state != "playing" || elapsed < Duration::from_millis(1600) {
                return elapsed > Duration::from_secs(4) && { check(false, &format!("O plays it: {:?} {:?}", brief.media_state, brief.media_text)); true };
            }
            let fetched = crate::e2e::requests("GET", "/media/aud1");
            check(fetched.last().is_some_and(|r| r["authorization"] == "Bearer probe-token"), "the clip comes from the Host with the app's token");
            check(brief.media_text == "Playing" && brief.action == "Pause", &format!("it says it plays and offers to pause: {:?} {:?}", brief.media_text, brief.action));
            let bridge = window.global::<ArtifactBridge>();
            let position = bridge.invoke_media_position(brief.media_played, brief.media_started, bridge.get_now());
            check(position.as_str() != "0:00" && position.starts_with("0:0"), &format!("its position moves: {position}"));
            let (before, now) = (idle2.get(), height_of(app, "aud-brief"));
            check(before > 0.0 && (before - now).abs() < 0.5, &format!("playing keeps the card's height: {before} then {now}"));
            shot(&out, "artifacts-10-audio");
            headless::press("o");
            true
        })),
        ("audio paused", Box::new(move |app, window, elapsed| {
            let brief = card(window, "aud-brief").expect("brief");
            if brief.media_state != "paused" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("O again pauses it: {:?}", brief.media_state)); true };
            }
            check(brief.media_text == "Paused" && brief.action == "Play" && brief.media_played >= 1, &format!("paused where it was: {:?} {}s", brief.media_text, brief.media_played));
            let (before, now) = (idle3.get(), height_of(app, "aud-brief"));
            check((before - now).abs() < 0.5, &format!("pausing keeps it: {before} then {now}"));
            headless::press("o");
            true
        })),
        ("audio resumes", Box::new(|_, window, elapsed| {
            let brief = card(window, "aud-brief").expect("brief");
            if brief.media_state != "playing" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("and again resumes it: {:?}", brief.media_state)); true };
            }
            check(true, "and again resumes it");
            true
        })),
        ("audio ends", Box::new(move |app, window, elapsed| {
            let brief = card(window, "aud-brief").expect("brief");
            if brief.media_state != "idle" {
                return elapsed > Duration::from_secs(8) && { check(false, &format!("the clip ends: {:?}", brief.media_state)); true };
            }
            check(brief.action == "Play", "at its end it can play again");
            let (before, now) = (idle4.get(), height_of(app, "aud-brief"));
            check((before - now).abs() < 0.5, &format!("and the card is as tall as before it played: {before} then {now}"));
            let end = format!("{out_end}/artifacts-10c-audio-ended.png");
            shot(&out_end, "artifacts-10c-audio-ended");
            let shift = vertical_shift(&format!("{out_end}/artifacts-10a-audio-idle.png"), &end);
            check(shift.as_ref().is_ok_and(|s| s.abs() <= 1), &format!("nothing in the chat moved while it played: {shift:?} px"));
            window.global::<ArtifactBridge>().invoke_open("aud-gone".into());
            true
        })),
        ("audio gone", Box::new(|_, window, elapsed| {
            let gone = card(window, "aud-gone").expect("gone");
            if gone.media_state != "failed" {
                return elapsed > Duration::from_secs(3) && { check(false, &format!("an expired clip fails: {:?}", gone.media_state)); true };
            }
            check(gone.media_text == "Couldn't prepare audio" && gone.action == "Play", &format!("an expired clip says it could not be prepared, and can be tried again: {:?}", gone.media_text));
            true
        })),
    ]);
    stages
}

// ---- video

pub(super) fn video_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let ids = ["vid-demo", "vid-plain", "vid-gone", "vid-none"];
    let first: Rc<Cell<f32>> = Rc::default();
    let first2 = first.clone();
    let mut stages = load_chat("art-video", &["video"]);
    stages.extend::<Vec<Stage>>(vec![
        ("video cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let demo = card(window, "vid-demo").expect("demo");
            check(demo.label == "VIDEO" && demo.action == "Play video" && demo.media_length == "1:35", &format!("a video offers to play, with its length: {:?} {:?}", demo.action, demo.media_length));
            check(!demo.has_poster, "its poster is still on its way (the Host is slow)");
            let none = card(window, "vid-none").expect("none");
            check(none.media_text == "Video unavailable" && none.action.is_empty(), &format!("no url, nothing to play: {:?}", none.media_text));
            app.focus_transcript();
            true
        })),
        ("video keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("video first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("vid-demo") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            first.set(height_of(app, "vid-demo"));
            true
        })),
        ("poster lands", Box::new(move |app, window, elapsed| {
            let demo = card(window, "vid-demo").expect("demo");
            if !demo.has_poster || elapsed < Duration::from_millis(400) {
                return elapsed > Duration::from_secs(5) && { check(false, "the poster arrives from the Host"); true };
            }
            let (before, after) = (first2.get(), height_of(app, "vid-demo"));
            check(demo.poster.size().width == 320 && before > 0.0 && (before - after).abs() < 0.5, &format!("the poster lands in the space kept for it: {before} then {after}"));
            check(card(window, "vid-plain").is_some_and(|c| !c.has_poster), "a video without a poster keeps its placeholder");
            shot(&out, "artifacts-11-video");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("video opens", Box::new(|_, window, elapsed| {
            let found = opened().into_iter().find(|u| u.starts_with("file://") && u.ends_with("cards-demo.mp4"));
            let Some(url) = found else {
                return elapsed > Duration::from_secs(4) && { check(false, &format!("O opens the video in the system's player: {:?}", opened())); true };
            };
            let fetched = crate::e2e::requests("GET", "/media/vid1");
            check(fetched.last().is_some_and(|r| r["authorization"] == "Bearer probe-token"), "the video comes from the Host with the app's token");
            let path = url.trim_start_matches("file://").to_owned();
            check(std::fs::read(&path).is_ok_and(|b| b.ends_with(b"fixture-video")), &format!("saved whole where it opened: {path}"));
            check(card(window, "vid-demo").is_some_and(|c| c.status_text == "Opened in your video player"), "the card says where it went");
            window.global::<ArtifactBridge>().invoke_open("vid-gone".into());
            true
        })),
        ("video gone", Box::new(|_, window, elapsed| {
            let gone = card(window, "vid-gone").map(|c| c.status_text.to_string()).unwrap_or_default();
            if !gone.starts_with("Couldn't download") {
                return elapsed > Duration::from_secs(3) && { check(false, &format!("an expired video says so: {gone:?}")); true };
            }
            check(gone.contains("404"), &format!("an expired video says why, and O tries again: {gone:?}"));
            true
        })),
    ]);
    stages
}

// ---- file

pub(super) fn file_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let ids = ["file-pdf", "file-csv", "file-gone", "file-elsewhere"];
    let mut stages = load_chat("art-file", &["file"]);
    stages.extend::<Vec<Stage>>(vec![
        ("file cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            // iOS titles a file card with its file's name.
            let pdf = card(window, "file-pdf").expect("pdf");
            check(pdf.label == "FILE" && pdf.title == "contract-2026-signed.pdf" && pdf.file_info == "PDF · 1.2 MB" && pdf.action == "Open file", &format!("a file, named, its kind and size: {:?} {:?} {:?}", pdf.title, pdf.file_info, pdf.action));
            check(card(window, "file-csv").is_some_and(|c| c.file_info == "CSV · 2.0 KB"), "a small one in KB");
            let elsewhere = card(window, "file-elsewhere").expect("elsewhere");
            check(elsewhere.action.is_empty() && elsewhere.file_info.starts_with("File unavailable"), &format!("a file not on the Host cannot open: {:?}", elsewhere.file_info));
            app.focus_transcript();
            true
        })),
        ("file keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("file first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("file-pdf") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            headless::press("j");
            headless::press("o");
            true
        })),
        ("file opens", Box::new(move |_, window, elapsed| {
            let found = opened().into_iter().find(|u| u.starts_with("file://") && u.ends_with("contract-2026-signed.pdf"));
            let Some(url) = found else {
                return elapsed > Duration::from_secs(4) && { check(false, &format!("O opens the file with the desktop's app: {:?}", opened())); true };
            };
            let fetched = crate::e2e::requests("GET", "/media/pdf1");
            check(fetched.last().is_some_and(|r| r["authorization"] == "Bearer probe-token"), "the file comes from the Host with the app's token");
            check(std::fs::read(url.trim_start_matches("file://")).is_ok_and(|b| b.starts_with(b"%PDF")), "saved whole under its own name");
            check(card(window, "file-pdf").is_some_and(|c| c.status_text == "Opened"), "the card says it opened");
            shot(&out, "artifacts-12-file");
            window.global::<ArtifactBridge>().invoke_open("file-gone".into());
            true
        })),
        ("file gone", Box::new(|_, window, elapsed| {
            let gone = card(window, "file-gone").map(|c| c.status_text.to_string()).unwrap_or_default();
            if !gone.starts_with("Couldn't download") {
                return elapsed > Duration::from_secs(3) && { check(false, &format!("an expired file says so: {gone:?}")); true };
            }
            check(gone.contains("404"), &format!("an expired file says why, and O tries again: {gone:?}"));
            true
        })),
    ]);
    stages
}
