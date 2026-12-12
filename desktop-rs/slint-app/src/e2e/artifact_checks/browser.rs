use super::*;

// ---- opening an HTML artifact in the browser

/// The fake browser's launches (`CLARP_TEST_BROWSER_LOG`): its pid, then
/// its arguments, once it has fetched the page as a browser would.
fn browser_launches() -> Vec<(String, Vec<String>)> {
    let log = std::env::var("CLARP_TEST_BROWSER_LOG").unwrap_or_default();
    std::fs::read_to_string(&log).unwrap_or_default().lines().filter_map(|line| {
        let mut words = line.split_whitespace().map(str::to_owned);
        Some((words.next()?, words.collect()))
    }).collect()
}

/// The response the fake browser launched as `pid` got for its page.
fn browser_page(pid: &str) -> String {
    let log = std::env::var("CLARP_TEST_BROWSER_LOG").unwrap_or_default();
    std::fs::read_to_string(format!("{log}.page{pid}")).unwrap_or_default()
}

/// Whether the window is shown, as the compositor would be told.
fn shown(window: &crate::AppWindow) -> (bool, bool) {
    (window.window().is_visible(), window.window().is_minimized())
}

/// What a page and its URL must not carry: the Host's credential or address.
fn leaks(text: &str) -> Vec<&'static str> {
    let token = std::env::var("CLARP_TOKEN").unwrap_or_default();
    let host = std::env::var("CLARP_BASE_URL").unwrap_or_default();
    let mut found = Vec::new();
    if !token.is_empty() && text.contains(&token) { found.push("the token"); }
    if !host.is_empty() && text.contains(host.trim_end_matches('/')) { found.push("the Host's address"); }
    if text.to_ascii_lowercase().contains("set-cookie") { found.push("a cookie"); }
    found
}

/// Checks one launch: a new window of the default browser, with its own
/// options kept, on a loopback page that names no credential.
fn check_launch(what: &str, args: &[String], page: &str, content: &str) {
    let url = args.last().cloned().unwrap_or_default();
    check(args.iter().any(|a| a == "--new-window") && args.iter().any(|a| a == "--ozone-platform=wayland"),
        &format!("the {what} opens in a new window of the default browser, with its own options: {args:?}"));
    check(url.starts_with("http://127.0.0.1:") && url.contains("/form/"), &format!("from a loopback page: {url}"));
    check(leaks(&url).is_empty(), &format!("its address names no credential: {:?}", leaks(&url)));
    check(page.starts_with("HTTP/1.1 200") && page.contains(content), &format!("the browser got the {what}: {:?}", page.lines().next()));
    check(page.to_ascii_lowercase().contains("referrer-policy: no-referrer"), "which sends no referrer to the origins it reaches");
    check(leaks(page).is_empty(), &format!("and carries no credential: {:?}", leaks(page)));
}

/// The fake third-party web's requests (`CLARP_TEST_THIRD_PARTY_LOG`):
/// each with its path and headers.
fn third_party() -> Vec<Value> {
    let log = std::env::var("CLARP_TEST_THIRD_PARTY_LOG").unwrap_or_default();
    std::fs::read_to_string(&log).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// A report's page: the report policy in the header and the page, no
/// bridge, links that leave it open in a new tab.
fn check_report_page(page: &str) {
    let head = page.split("\r\n\r\n").next().unwrap_or_default().to_ascii_lowercase();
    check(head.contains(&format!("content-security-policy: {}", crate::form_server::REPORT_POLICY.to_ascii_lowercase())),
        "the report's policy comes as a header, out of its HTML's reach");
    check(page.contains(crate::form_server::REPORT_POLICY) && !page.contains("clarpForm") && page.contains("a.target = '_blank'"),
        "a bridge-free page whose links away open in a new tab");
}

/// What the report rendered by a real Chrome reached on the third-party
/// web: its script, stylesheet, picture and fetch, over HTTPS, and never a
/// referrer, cookie, credential or the Host's address.
fn check_third_party_report(pid: &str) {
    check(!std::env::var("CLARP_TEST_CHROME").unwrap_or_default().is_empty(), "a real Chrome renders the pages");
    let requests: Vec<Value> = third_party().into_iter().filter(|r| r["path"].as_str().is_some_and(|p| p.contains("from=report"))).collect();
    let paths: Vec<&str> = requests.iter().filter_map(|r| r["path"].as_str()).collect();
    for wanted in ["/chart.js", "/css", "/logo.png", "/rates"] {
        check(paths.iter().any(|p| p.starts_with(wanted)), &format!("the report reached {wanted} over HTTPS: {paths:?}"));
    }
    check(!paths.iter().any(|p| p.starts_with("/away")), "and followed no link by itself");
    for request in &requests {
        let headers: Vec<String> = request["headers"].as_object().map(|h| h.keys().map(|k| k.to_ascii_lowercase()).collect()).unwrap_or_default();
        let named = |name: &str| headers.iter().any(|h| h == name);
        check(!named("referer") && !named("cookie") && !named("authorization"),
            &format!("{} carried no referrer, cookie or credential: {headers:?}", request["path"]));
        check(leaks(&request.to_string()).is_empty(), &format!("{} named neither the token nor the Host: {:?}", request["path"], leaks(&request.to_string())));
    }
    let dom = std::fs::read_to_string(format!("{}.page{pid}.dom", std::env::var("CLARP_TEST_BROWSER_LOG").unwrap_or_default())).unwrap_or_default();
    check(dom.contains("<title>fetched 42</title>"), &format!("and its fetch read the answer: {:?}", dom.split("</title>").next().unwrap_or_default()));
    // Never in the clear: Chrome refused each, and none reached the web.
    let refused = dom.split("id=\"refused\">").nth(1).and_then(|r| r.split("</p>").next()).unwrap_or_default().to_owned();
    for scheme in ["ws://sock.example.com", "wss://sock.example.com", "http://plain.example.com/http-fetch", "http://plain.example.com/http-img"] {
        check(refused.contains(&format!("REFUSED[{scheme}")), &format!("the report's policy refuses {scheme}: {refused:?}"));
    }
    check(!paths.iter().any(|p| p.contains("plain") || p.contains("secure") || p.contains("http-")), &format!("and none of them reached the web: {paths:?}"));
}

/// `--check artifact-open`: HTML artifacts open for real (check.sh gives
/// the app a fake default browser), by a click and by the keyboard, and
/// Clarp stays: the window is still shown, the browser was not left as a
/// zombie, and nothing it got names the Host or its token.
pub(in crate::e2e) fn artifact_open_check(out: String) {
    let before: Rc<Cell<(bool, bool)>> = Rc::default();
    let (before2, before3) = (before.clone(), before.clone());
    let big = big_report_stages(&out);
    let mut stages = load_chat("art-open", &["html_open"]);
    stages.extend::<Vec<Stage>>(vec![
        ("cards", Box::new(move |_, window, elapsed| {
            if !placed(window, &["open-report", "open-form"], elapsed) {
                return false;
            }
            before.set(shown(window));
            // As a click on the card does.
            window.global::<ArtifactBridge>().invoke_open("open-report".into());
            true
        })),
        ("report opens", Box::new(move |app, window, elapsed| {
            let launches = browser_launches();
            // The fake browser logs once a real Chrome rendered the page.
            if launches.is_empty() {
                if elapsed > Duration::from_secs(40) {
                    check(false, "a click on the report opens it in the browser");
                    return true;
                }
                return false;
            }
            let (pid, args) = &launches[0];
            let page = browser_page(pid);
            check_launch("report", args, &page, "<h1 id=\"top\">Rates</h1>");
            check_report_page(&page);
            check_third_party_report(pid);
            check(window.get_overlay().is_empty(), &format!("and not in Clarp's viewer: overlay {:?}", window.get_overlay()));
            check(shown(window) == before2.get() && !shown(window).1, &format!("Clarp's window stays shown: {:?} before {:?}", shown(window), before2.get()));
            // The keyboard leaves the card the click selected.
            crate::artifacts_view::leave(app);
            app.focus_transcript();
            true
        })),
        ("keyboard on the chat", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press("k");
            true
        })),
        ("form selected", Box::new(|_, window, elapsed| {
            if selected(window) != "open-form" {
                if elapsed > Duration::from_secs(2) {
                    check(false, &format!("K selects the form: {:?}", selected(window)));
                    return true;
                }
                return false;
            }
            headless::press("o");
            true
        })),
        ("form opens", Box::new(move |_, window, elapsed| {
            let launches = browser_launches();
            if launches.len() < 2 {
                if elapsed > Duration::from_secs(40) {
                    check(false, &format!("O opens the form in the browser: {launches:?}"));
                    return true;
                }
                return false;
            }
            let (pid, args) = &launches[1];
            let page = browser_page(pid);
            check_launch("form", args, &page, "name=\"currency\"");
            check(page.contains("window.clarpForm"), "with its answer bridge");
            check(page.contains("img-src data:; font-src data:; media-src data:; connect-src http://127.0.0.1:") && page.contains("frame-src 'none'")
                && !page.contains("https:;") && !page.to_ascii_lowercase().contains("content-security-policy: default-src"),
                "and the form's policy unchanged: no external sources");
            let dom = std::fs::read_to_string(format!("{}.page{pid}.dom", std::env::var("CLARP_TEST_BROWSER_LOG").unwrap_or_default())).unwrap_or_default();
            let reached = third_party().into_iter().filter(|r| r["path"].as_str().is_some_and(|p| p.contains("from=form"))).count();
            check(dom.contains("currency") && reached == 0, &format!("rendered by Chrome, the form reached no third-party origin: {reached} requests"));
            check(shown(window) == before3.get() && !shown(window).1, &format!("Clarp's window stays shown: {:?}", shown(window)));
            true
        })),
        ("openers reaped", Box::new(move |_, _, elapsed| {
            // A reaped child is gone from /proc; a zombie stays there.
            let lingering: Vec<String> = browser_launches().into_iter().map(|(pid, _)| pid).filter(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists()).collect();
            if !lingering.is_empty() && elapsed < Duration::from_secs(3) {
                return false;
            }
            check(lingering.is_empty(), &format!("the browsers it started were waited for, not left as zombies: {lingering:?}"));
            shot(&out, "artifact-open");
            true
        })),
    ]);
    stages.extend(big);
    run_stages(stages);
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status").unwrap_or_default().lines()
        .find_map(|l| l.strip_prefix("VmRSS:")).and_then(|v| v.split_whitespace().next()?.parse().ok()).unwrap_or(0)
}

/// Waits for one more browser launch than `before`, then checks its page.
fn launched(what: &'static str, before: Rc<Cell<usize>>, content: &'static str) -> Stage {
    (what, Box::new(move |_, window, elapsed| {
        let launches = browser_launches();
        if launches.len() <= before.get() {
            if elapsed > Duration::from_secs(10) {
                check(false, &format!("{what}: the big report opens in the browser"));
                return true;
            }
            return false;
        }
        let (pid, args) = launches.last().cloned().unwrap_or_default();
        let page = browser_page(&pid);
        check(args.iter().any(|a| a == "--new-window") && page.starts_with("HTTP/1.1 200") && page.len() > 1_158_099
            && page.matches("data:image/webp").count() == 12 && page.contains(content),
            &format!("{what}: the big report is served whole to a new browser window: {} bytes", page.len()));
        check(leaks(&page).is_empty(), &format!("{what}: with no credential"));
        check(shown(window) == (true, false), &format!("{what}: Clarp stays shown: {:?}", shown(window)));
        before.set(launches.len());
        true
    }))
}

/// A report of the shape that was said to close Clarp: 1.16 MB, twelve
/// data: pictures, a data: font, an inline script, plain links. With
/// pictures it opens in the browser from its card (click, O, B, Ctrl+K);
/// Updates shows the quick preview, B there the whole page. Clarp must
/// stay shown and responsive throughout.
fn big_report_stages(_out: &str) -> Vec<Stage> {
    let rss = Rc::new(Cell::new(0u64));
    let rss2 = rss.clone();
    let seen = Rc::new(Cell::new(0usize));
    let cells: Vec<Rc<Cell<usize>>> = (0..9).map(|_| seen.clone()).collect();
    let mut stages = load_chat("art-big", &["html_big"]);
    let c0 = cells[0].clone();
    stages.extend::<Vec<Stage>>(vec![
        ("big cards", Box::new(move |_, window, elapsed| {
            if !placed(window, &["big-report", "big-net"], elapsed) {
                return false;
            }
            rss.set(rss_kb());
            c0.set(browser_launches().len());
            let started = std::time::Instant::now();
            // As a click on the card does.
            window.global::<ArtifactBridge>().invoke_open("big-report".into());
            let took = started.elapsed().as_millis();
            check(took < 1_500, &format!("the click held the window {took} ms (a debug build)"));
            true
        })),
        launched("click", cells[1].clone(), "Agentretten"),
        ("from Updates", Box::new(|_, window, _| {
            window.global::<crate::UpdatesBridge>().invoke_open_report("big-report".into());
            true
        })),
        ("Updates previews", Box::new(|_, window, elapsed| {
            if window.get_overlay() != "report" && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(window.get_overlay() == "report" && window.global::<crate::ReportBridge>().get_blocks().row_count() > 0 && window.global::<crate::ReportBridge>().get_browser(),
                &format!("Updates shows the big report's quick preview, the browser a key away: overlay {:?}", window.get_overlay()));
            headless::press("b");
            true
        })),
        launched("B in the preview", cells[2].clone(), "Agentretten"),
        ("preview closes", Box::new(|_, window, elapsed| {
            if window.get_overlay() == "report" {
                headless::press(slint::platform::Key::Escape);
                return elapsed > Duration::from_secs(2);
            }
            true
        })),
        ("keyboard", Box::new(|app, _, _| {
            crate::artifacts_view::leave(app);
            app.focus_transcript();
            true
        })),
        ("keyboard on the chat", Box::new(|_, _, elapsed| {
            if !report().transcript_focused && elapsed < Duration::from_secs(2) {
                return false;
            }
            headless::press("k");
            headless::press("k");
            true
        })),
        ("O on the report", Box::new(|_, window, elapsed| {
            if selected(window) != "big-report" {
                if elapsed > Duration::from_secs(2) {
                    check(false, &format!("K K selects the big report: {:?}", selected(window)));
                    return true;
                }
                return false;
            }
            // O, not Enter: Enter belongs to the composer.
            headless::press("o");
            true
        })),
        launched("O", cells[3].clone(), "Agentretten"),
        ("B on the card", Box::new(|_, _, _| {
            headless::press("b");
            true
        })),
        launched("B on the card", cells[4].clone(), "Agentretten"),
        ("Ctrl+K", Box::new(|app, _, _| {
            crate::artifacts_view::leave(app);
            headless::press_with(&[slint::platform::Key::Control], "k");
            true
        })),
        ("Ctrl+K open", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() {
                if elapsed > Duration::from_secs(3) {
                    check(false, "Ctrl+K opens the commands");
                    return true;
                }
                return false;
            }
            headless::type_text("open report in browser");
            true
        })),
        ("Ctrl+K row", Box::new(|_, window, elapsed| {
            let rows: Vec<(String, String)> = window.get_switcher_rows().iter().map(|r| (r.label.to_string(), r.key.to_string())).collect();
            let Some(index) = rows.iter().position(|(label, _)| label == "Open report in browser") else {
                if elapsed > Duration::from_secs(3) {
                    check(false, &format!("Ctrl+K finds Open report in browser: {rows:?}"));
                    return true;
                }
                return false;
            };
            check(rows[index].1 == "B", &format!("Ctrl+K lists Open report in browser with its key: {:?}", rows[index]));
            // As Enter on that row does.
            window.invoke_switcher_chosen(index as i32);
            true
        })),
        launched("Ctrl+K", cells[5].clone(), "Agentretten"),
        ("connected copy", Box::new(|_, window, _| {
            window.global::<ArtifactBridge>().invoke_open("big-net".into());
            true
        })),
        launched("a report with a grant", cells[6].clone(), "Agentretten"),
        ("pointer click", Box::new({
            let before = cells[7].clone();
            move |app, window, _| {
                app.focus_transcript();
                let mut clicked = None;
                for y in (300..=700).rev().step_by(12) {
                    crate::e2e::click_at(window, 560.0, y as f32);
                    if browser_launches().len() > before.get() {
                        clicked = Some(y);
                        break;
                    }
                }
                check(clicked.is_some(), &format!("a real click on the latest big card opens it (at y {clicked:?})"));
                true
            }
        })),
        launched("pointer", cells[8].clone(), "Agentretten"),
        ("alive", Box::new(move |_, window, _| {
            let grew = rss_kb().saturating_sub(rss2.get());
            check(shown(window) == (true, false), &format!("Clarp is alive and shown after every route; memory grew {grew} kB"));
            true
        })),
    ]);
    stages
}
