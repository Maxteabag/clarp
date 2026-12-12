use super::*;

// ---- the chat flashing another scroll state (`--check scroll-paint`)

/// What the frames drawn while the chat streamed showed.
#[derive(Default)]
struct Painted {
    /// Frames drawn while the chat followed, and those of them that did not
    /// show its end.
    following: usize,
    off_end: Vec<String>,
    done: usize,
    begun: Option<Instant>,
}

/// `--check scroll-paint --out DIR`: a chat following its end shows its
/// end in every frame drawn, pixel for pixel. Frames are drawn as the real
/// window draws them (only what changed is repainted, at 60 Hz), and every
/// other one is compared with a whole repaint of the same state: a region
/// the partial repaint missed keeps an older frame's rows on screen, the
/// flash of another scroll state. Agent turns stream into a 200-row chat
/// (tools come and go, rows are filed, a live reply grows and is replaced,
/// rows land in bursts, the working footer comes and goes), the composer
/// unfolds and folds under it, and the reader switches to another chat and
/// back.
pub(in crate::e2e) fn scroll_paint_check(out: String) {
    const SESSION: &str = "paint";
    const ROWS: usize = 200;
    const STEP_MS: u64 = 120;
    let mut steps: Vec<AgentStep> = Vec::new();
    for turn in 0..3 {
        steps.extend(agent_turn(SESSION, turn));
        steps.push((format!("turn {turn}: three rows land at once"), Box::new(move || {
            upsert(SESSION, json!((0..3).map(|n| json!({"id": format!("paint-burst-{turn}-{n}"), "role": if n == 0 { "user" } else { "assistant" }, "text": LOREM.repeat(1 + n)})).collect::<Vec<_>>()));
        })));
        for n in 0..6 {
            steps.push((format!("turn {turn}: a fast reply grows ({n})"), Box::new(move || {
                upsert(SESSION, json!([{"id": format!("paint-fast-{turn}"), "role": "assistant", "kind": "live", "text": streamed(n)}]));
            })));
        }
        steps.push((format!("turn {turn}: the fast reply is filed"), Box::new(move || {
            upsert(SESSION, json!([{"id": format!("paint-fast-done-{turn}"), "role": "assistant", "text": streamed(6)}]));
        })));
        // The composer unfolds under the chat and folds again: the view
        // shrinks and grows while it follows.
        steps.push((format!("turn {turn}: the composer takes the keyboard"), Box::new(|| app_now().focus_composer())));
        steps.push((format!("turn {turn}: the chat takes it back"), Box::new(|| app_now().focus_transcript())));
        steps.push((format!("turn {turn}: another chat"), Box::new(|| {
            app_now().engine.borrow_mut().select("rachel");
            crate::pump();
        })));
        steps.push((format!("turn {turn}: back to the streaming chat"), Box::new(|| {
            app_now().engine.borrow_mut().select(SESSION);
            crate::pump();
        })));
    }
    let steps = Rc::new(steps);
    let count = steps.len();
    let state = Rc::new(RefCell::new(Painted::default()));
    let (s1, s2) = (state.clone(), state.clone());
    let saved = out.clone();
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/add-agent", &json!({"session": SESSION, "persona": "Paint"})).is_ok(), "the Host takes a new chat");
            true
        })),
        ("select", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find(SESSION).is_none() {
                return false;
            }
            app.engine.borrow_mut().select(SESSION);
            crate::pump();
            true
        })),
        ("fill", Box::new(|app, _, elapsed| {
            if app.engine.borrow().conversation(SESSION).is_none() || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(control("/__control/rich", &json!({"session": SESSION, "count": ROWS})).is_ok(), &format!("the Host fills the chat with {ROWS} varied rows"));
            true
        })),
        ("at the end", Box::new(move |app, window, elapsed| {
            if rows(window).len() < ROWS || elapsed < Duration::from_millis(1200) {
                return false;
            }
            if !(report().follows && report().at_end && last_row_visible().0) {
                app.to_latest();
                return false;
            }
            headless::pace(headless::Pacing { partial: true, hz: 60 });
            headless::verify_paint(true, Some(saved.clone()));
            let watch = s1.clone();
            headless::after_draw(Some(Box::new(move || {
                let mut st = watch.borrow_mut();
                let app = app_now();
                // Only the streaming chat, and only once it is drawn again.
                if app.engine.borrow().selected_session() != SESSION || app.active_messages().is_none_or(|m| slint::Model::row_count(&*m) < ROWS) {
                    return;
                }
                let now = report();
                if !now.follows {
                    return;
                }
                st.following += 1;
                // Both what the transcript says and where its last row is
                // drawn: its bottom edge inside the view, and on the
                // view's bottom (not above it with blank below: past the end).
                let (visible, numbers) = last_row_visible();
                let geo = geometry();
                let past = geo.find(&last_id()).is_some_and(|(top, bottom)| top > geo.top + 1.0 && geo.bottom - bottom > 12.0 && geo.rows.first().is_some_and(|r| r.1 < geo.top - 1.0));
                if !now.at_end || !visible || past {
                    let at = st.begun.map_or(0, |b| b.elapsed().as_millis());
                    st.off_end.push(format!("frame {} at {at}ms: at-end {}, offset {:.0}, top row #{}: {numbers}", headless::frames_drawn(), now.at_end, now.offset, now.top));
                }
            })));
            s1.borrow_mut().begun = Some(Instant::now());
            true
        })),
        ("streams", Box::new(move |_, _, elapsed| {
            let due = (elapsed.as_millis() as u64 / STEP_MS) as usize;
            loop {
                let next = {
                    let st = s2.borrow();
                    (st.done < count && st.done <= due).then_some(st.done)
                };
                let Some(next) = next else { break };
                (steps[next].1)();
                s2.borrow_mut().done += 1;
            }
            if s2.borrow().done < count || elapsed < Duration::from_millis(STEP_MS * count as u64 + 1500) {
                return false;
            }
            headless::after_draw(None);
            let paint = headless::paint();
            headless::verify_paint(false, None);
            headless::pace(headless::Pacing::default());
            let st = s2.borrow();
            check(paint.compared >= 5, &format!("the paint check compared partial frames with whole repaints while {count} updates streamed in ({} compared)", paint.compared));
            check(paint.stale.is_empty(), &format!("every partial frame shows what a whole repaint shows: {} of {} differed (first: {:?}; saved as stale-*.png)", paint.stale.len(), paint.compared, paint.stale.iter().take(4).collect::<Vec<_>>()));
            check(st.following >= 10, &format!("frames were drawn while the chat followed ({} frames)", st.following));
            check(st.off_end.is_empty(), &format!("no frame of the following chat is drawn off its end: {} of {} were: {:?}", st.off_end.len(), st.following, st.off_end.iter().take(6).collect::<Vec<_>>()));
            let (visible, numbers) = last_row_visible();
            check(report().follows && visible, &format!("the chat still follows and shows its last row whole: {numbers}"));
            shot(&out, "scroll-paint-01-streamed");
            true
        })),
    ];
    run_stages(stages);
}

/// What the dashcam saw while a check streamed into a following chat: its
/// frames (by when they were drawn) and the flashes found before it began.
#[derive(Default)]
struct Dash {
    frames: Vec<crate::scroll_journal::Frame>,
    flashes: usize,
    posted: usize,
    pane: String,
    done: usize,
}

impl Dash {
    /// Takes the frames drawn since the last look.
    fn look(&mut self) {
        let last = self.frames.last().map(|f| f.at);
        let new: Vec<_> = crate::scroll_journal::frames(&self.pane).into_iter().filter(|f| last.is_none_or(|at| f.at > at)).collect();
        self.frames.extend(new);
    }
}

/// `--check scroll-flash --out DIR`: a chat following its end never draws
/// a frame anywhere else. Agent turns stream into a 200-row chat (tools
/// come and go, rows are filed, a live reply grows and is replaced by the
/// durable one, new rows land in bursts) while the dashcam keeps every
/// frame drawn: none may leave the end, and its flash detector finds none.
pub(in crate::e2e) fn scroll_flash_check(out: String) {
    const SESSION: &str = "flash";
    const TALL: &str = "flash-tall";
    const SHORT: &str = "flash-short";
    const ROWS: usize = 200;
    let state = Rc::new(RefCell::new(Dash::default()));
    let (s1, s2, s3) = (state.clone(), state.clone(), state.clone());
    let mut steps: Vec<AgentStep> = Vec::new();
    // Replies shorter than 75% of the viewport so this flash check stays in
    // continuous follow mode across all 54 updates without colliding with
    // #825's intentional long-reply follow-stop (covered by `--check scroll`).
    let short_streamed = |step: usize| -> String {
        let mut text = String::from("Working on it.");
        for n in 0..step {
            text.push_str(&format!("\n\nStep {n}. {LOREM}"));
        }
        if step >= 2 {
            text.push_str("\n\n```sh\ncargo test case_0\ncargo test case_1\n```");
        }
        text
    };
    for turn in 0..3 {
        let id = move |name: &str| format!("{SESSION}-t{turn}-{name}");
        steps.push(("the agent starts thinking".into(), Box::new(move || agent_state(SESSION, "thinking"))));
        steps.push(("a tool starts".into(), Box::new(move || {
            agent_state(SESSION, "tool");
            event(json!({"type": "agent-activity", "session": SESSION, "state": "tool", "activity_tool": "Read",
                         "activity_file_path": format!("src/file{turn}.rs"), "activity_summary": format!("src/file{turn}.rs"), "activity_status": "running"}));
            event(json!({"type": "agent-activity", "session": SESSION, "state": "tool", "activity_tool": "Bash",
                         "activity_summary": "cargo test --workspace", "activity_status": "running"}));
        })));
        steps.push(("the tools finish and are filed".into(), Box::new(move || {
            event(json!({"type": "agent-activity", "session": SESSION, "state": "tool", "activity_tool": "Read",
                         "activity_file_path": format!("src/file{turn}.rs"), "activity_summary": format!("src/file{turn}.rs"), "activity_status": "ok"}));
            upsert(SESSION, json!([
                {"id": id("tool-a"), "role": "assistant", "text": "", "tools": [{"name": "Read", "file_path": format!("src/file{turn}.rs"), "status": "completed", "result": "fn main() {}"}]},
                {"id": id("tool-b"), "role": "assistant", "text": "", "tools": [{"name": "Bash", "command": "cargo test --workspace", "status": "completed", "result": "test result: ok. 41 passed"}]}]));
        })));
        steps.push(("the agent thinks again".into(), Box::new(move || agent_state(SESSION, "thinking"))));
        for n in 0..4 {
            steps.push((format!("the live reply grows ({n})"), Box::new(move || {
                upsert(SESSION, json!([{"id": id("live"), "role": "assistant", "kind": "live", "text": short_streamed(n.min(2))}]));
            })));
        }
        steps.push(("the durable reply replaces the live one".into(), Box::new(move || {
            upsert(SESSION, json!([{"id": id("reply"), "role": "assistant", "text": short_streamed(2)}]));
        })));
        steps.push(("the agent goes idle".into(), Box::new(move || agent_state(SESSION, "idle"))));
        // A burst: three new rows at once, then a reply that grows fast.
        steps.push((format!("turn {turn}: three rows land at once"), Box::new(move || {
            upsert(SESSION, json!((0..3).map(|n| json!({"id": format!("flash-burst-{turn}-{n}"), "role": if n == 0 { "user" } else { "assistant" }, "text": LOREM.repeat(1 + n)})).collect::<Vec<_>>()));
        })));
        for n in 0..6 {
            steps.push((format!("turn {turn}: a fast reply grows ({n})"), Box::new(move || {
                upsert(SESSION, json!([{"id": format!("flash-fast-{turn}"), "role": "assistant", "kind": "live", "text": short_streamed((n / 2).min(2))}]));
            })));
        }
        steps.push((format!("turn {turn}: the fast reply is filed"), Box::new(move || {
            upsert(SESSION, json!([{"id": format!("flash-fast-done-{turn}"), "role": "assistant", "text": short_streamed(2)}]));
        })));
    }
    let steps = Rc::new(steps);
    let count = steps.len();
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            // The dashcam is off by default and records nothing then;
            // Settings → Diagnostics turns it on.
            check(!crate::scroll_journal::on(), "the scroll dashcam is off by default");
            check(crate::scroll_journal::frames(&app.active_id()).is_empty(), "and keeps no frames while off");
            app.engine.borrow_mut().settings_mut().set(crate::scroll_journal::SETTING, true);
            check(crate::scroll_journal::on(), "Settings → Diagnostics turns it on");
            check(control("/__control/add-agent", &json!({"session": SESSION, "persona": "Flash"})).is_ok(), "the Host takes a new chat");
            // Two more to switch to: one of a few very tall rows, one of
            // many short ones (the list's estimate of a row's height differs
            // most between them).
            check(control("/__control/add-agent", &json!({"session": TALL, "persona": "Tall"})).is_ok(), "the Host takes a chat of tall rows");
            check(control("/__control/add-agent", &json!({"session": SHORT, "persona": "Short"})).is_ok(), "the Host takes a chat of short rows");
            check(control("/__control/rich", &json!({"session": SHORT, "count": 300})).is_ok(), "the Host fills the short chat");
            upsert(TALL, json!((0..24).map(|n| json!({"id": format!("tall-{n}"), "role": if n % 4 == 0 { "user" } else { "assistant" },
                "text": if n % 4 == 0 { format!("Short question {n}?") } else { format!("Long answer {n}. {}", LOREM.repeat(20 + 7 * (n % 5))) }})).collect::<Vec<_>>()));
            true
        })),
        ("select", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find(SESSION).is_none() {
                return false;
            }
            app.engine.borrow_mut().select(SESSION);
            crate::pump();
            true
        })),
        ("fill", Box::new(|app, _, elapsed| {
            if app.engine.borrow().conversation(SESSION).is_none() || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(control("/__control/rich", &json!({"session": SESSION, "count": ROWS})).is_ok(), &format!("the Host fills the chat with {ROWS} varied rows"));
            true
        })),
        ("at the end", Box::new(move |app, window, elapsed| {
            if rows(window).len() < ROWS || elapsed < Duration::from_millis(1200) {
                return false;
            }
            if !(report().follows && report().at_end && last_row_visible().0) {
                app.to_latest();
                return false;
            }
            let mut st = s1.borrow_mut();
            st.pane = app.active_id().to_string();
            st.flashes = crate::scroll_journal::flashes_seen();
            st.posted = crate::scroll_journal::flashes().len();
            st.frames.clear();
            true
        })),
        ("streams", Box::new(move |_, _, elapsed| {
            let mut st = s2.borrow_mut();
            // A step every 150 ms, then a second and a half to settle.
            let due = (elapsed.as_millis() / 150) as usize;
            while st.done < count && st.done <= due {
                (steps[st.done].1)();
                st.done += 1;
            }
            st.look();
            if st.done < count || elapsed < Duration::from_millis(150 * count as u64 + 1500) {
                return false;
            }
            let following: Vec<&crate::scroll_journal::Frame> = st.frames.iter().filter(|f| f.shot.follow).collect();
            let off: Vec<&&crate::scroll_journal::Frame> = following
                .iter()
                .filter(|f| {
                    let s = &f.shot;
                    (s.place() - 1.0).abs() * (s.content - s.viewport).max(0.0) > 2.0
                })
                .collect();
            let worst = off.iter().map(|f| (f.shot.place() - 1.0).abs() * (f.shot.content - f.shot.viewport).max(0.0)).fold(0.0, f32::max);
            let sample: Vec<String> = off
                .iter()
                .take(6)
                .map(|f| format!("{:.0}ms place {:.3} offset {:.0} content {:.0} [{}]", f.at.as_secs_f64() * 1000.0, f.shot.place(), f.shot.offset, f.shot.content, f.events.join(", ")))
                .collect();
            check(following.len() >= count / 2, &format!("the dashcam kept the frames drawn while {count} updates streamed in ({} frames, {} following)", st.frames.len(), following.len()));
            check(off.is_empty(), &format!("no frame of the following chat is drawn off its end: {} of {} were, up to {worst:.0}px: {sample:?}", off.len(), following.len()));
            let flashes = crate::scroll_journal::flashes_seen() - st.flashes;
            check(flashes == 0, &format!("the dashcam finds no flash ({flashes} found; posted {:?})", &crate::scroll_journal::flashes()[st.posted..]));
            let (visible, numbers) = last_row_visible();
            check(report().follows && visible, &format!("the chat still follows and shows its last row whole: {numbers}"));
            shot(&out, "scroll-flash-01-streamed");
            *st = Dash { pane: st.pane.clone(), flashes: crate::scroll_journal::flashes_seen(), posted: crate::scroll_journal::flashes().len(), ..Dash::default() };
            true
        })),
        // The pane opens other chats and comes back, following: each opens
        // at its end, and no frame between shows any other place.
        ("switches", Box::new(move |app, _, elapsed| {
            const CHATS: [&str; 6] = [TALL, SESSION, SHORT, TALL, SHORT, SESSION];
            let mut st = s3.borrow_mut();
            let due = (elapsed.as_millis() / 1500) as usize;
            while st.done < CHATS.len() && st.done <= due {
                app.engine.borrow_mut().select(CHATS[st.done]);
                crate::pump();
                st.done += 1;
            }
            st.look();
            if st.done < CHATS.len() || elapsed < Duration::from_millis(1500 * CHATS.len() as u64 + 500) {
                return false;
            }
            let following: Vec<&crate::scroll_journal::Frame> = st.frames.iter().filter(|f| f.shot.follow).collect();
            let off: Vec<String> = following
                .iter()
                .filter(|f| (f.shot.place() - 1.0).abs() * (f.shot.content - f.shot.viewport).max(0.0) > 2.0)
                .take(8)
                .map(|f| format!("{:.0}ms place {:.3} offset {:.0} content {:.0} rows {} [{}]", f.at.as_secs_f64() * 1000.0, f.shot.place(), f.shot.offset, f.shot.content, f.shot.rows, f.events.join(", ")))
                .collect();
            check(off.is_empty(), &format!("opening chats while following, no frame is drawn off a chat's end ({} frames following): {off:?}", following.len()));
            let flashes = crate::scroll_journal::flashes_seen() - st.flashes;
            check(flashes == 0, &format!("opening chats, the dashcam finds no flash ({flashes} found; posted {:?})", &crate::scroll_journal::flashes()[st.posted..]));
            let (visible, numbers) = last_row_visible();
            check(report().follows && visible, &format!("the chat opened last follows and shows its last row whole: {numbers}"));
            true
        })),
    ];
    run_stages(stages);
}

/// The unasked-movement rules' detections so far: shift, shake, layout_shift.
fn moved_now() -> [usize; 3] {
    ["shift", "shake", "layout_shift"].map(crate::scroll_journal::moved_seen)
}

/// What `scroll-shake` counted before each part.
#[derive(Default)]
struct Shake {
    pane: String,
    moved: [usize; 3],
    flashes: usize,
    posted: usize,
    done: usize,
    frames: Vec<crate::scroll_journal::Frame>,
    /// The newest frame looked at (kept when the frames are let go).
    seen: Option<Duration>,
}

impl Shake {
    /// Takes the frames drawn since the last look.
    fn look(&mut self) {
        let last = self.seen;
        let new: Vec<_> = crate::scroll_journal::frames(&self.pane).into_iter().filter(|f| last.is_none_or(|at| f.at > at)).collect();
        if let Some(newest) = new.last() {
            self.seen = Some(newest.at);
        }
        self.frames.extend(new);
    }

    /// Prints each step of 2 px or more the frames looked at show (the
    /// two frames, what happened before the second), then forgets them.
    fn steps(&mut self, part: &str) {
        let mut shown = 0;
        for pair in self.frames.windows(2) {
            let Some(step) = crate::unasked::movement(&pair[0], &pair[1]) else { continue };
            if step.dy.abs() < crate::unasked::STEP || shown >= 40 {
                continue;
            }
            shown += 1;
            let line = |f: &crate::scroll_journal::Frame| {
                let s = &f.shot;
                format!("{:.0}ms offset {:.1} content {:.1} view {:.1} follow {} rows {} top {}#{} y {:.1} h {:.1} bottom {} y {:.1} h {:.1}",
                        f.at.as_secs_f64() * 1000.0, s.offset, s.content, s.viewport, s.follow, s.rows, s.top, s.top_index, s.top_y, s.top_h, s.bottom, s.bottom_y, s.bottom_h)
            };
            println!("note {part} step {:.1} share {:.2} counted {}: {} -> {} [{}]", step.dy, step.fraction, step.counted, line(&pair[0]), line(&pair[1]), pair[1].events.join(", "));
        }
        println!("note {part}: {} frames, {shown} steps of 2 px or more", self.frames.len());
        self.frames.clear();
    }
}

/// `--check scroll-shake --out DIR`: unasked movement in a chat following
/// its end (unasked.rs). The last row's height settles up and down
/// (16 updates 180 ms apart) while the chat is pinned to its end: the dashcam
/// finds a shake and posts one `scroll_flash` event with rule `shake`, its
/// reversals and largest step. Then a settled, following chat that only
/// gets rows at its end and a reply that grows finds none of the new
/// rules. Last, whole agent turns stream in (tools come and go, the live
/// reply is replaced by the durable one): what they measure is printed.
pub(in crate::e2e) fn scroll_shake_check(out: String) {
    const SESSION: &str = "shake";
    const ROWS: usize = 60;
    const FLIPS: usize = 16;
    // Apart enough that two updates seldom land in one frame (and cancel),
    // near enough that three steps fall within the shake's 500 ms.
    const FLIP_MS: u64 = 180;
    let state = Rc::new(RefCell::new(Shake::default()));
    let (s1, s2, s3, s4, s5, s6) = (state.clone(), state.clone(), state.clone(), state.clone(), state.clone(), state.clone());
    let settle = |n: usize| -> serde_json::Value { json!([{"id": "shake-settling", "role": "assistant", "text": LOREM.repeat(if n.is_multiple_of(2) { 1 } else { 6 })}]) };
    let quiet: Rc<Vec<AgentStep>> = Rc::new(
        (0..12)
            .map(|n| -> AgentStep {
                if n % 3 == 0 {
                    (format!("a row lands at the end ({n})"), Box::new(move || {
                        upsert(SESSION, json!([{"id": format!("shake-quiet-{n}"), "role": if n % 2 == 0 { "user" } else { "assistant" }, "text": LOREM.repeat(1 + n % 3)}]));
                    }))
                } else {
                    (format!("a reply grows ({n})"), Box::new(move || {
                        upsert(SESSION, json!([{"id": format!("shake-growing-{}", n / 3), "role": "assistant", "text": streamed(n % 3 + 1)}]));
                    }))
                }
            })
            .collect(),
    );
    let turns: Rc<Vec<AgentStep>> = Rc::new((0..2).flat_map(|turn| agent_turn(SESSION, turn)).collect());
    let (quiet_count, turn_count) = (quiet.len(), turns.len());
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            app.engine.borrow_mut().settings_mut().set(crate::scroll_journal::SETTING, true);
            check(crate::scroll_journal::on(), "the scroll dashcam is on (Settings → Diagnostics)");
            check(control("/__control/add-agent", &json!({"session": SESSION, "persona": "Shake"})).is_ok(), "the Host takes a new chat");
            true
        })),
        ("select", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find(SESSION).is_none() {
                return false;
            }
            app.engine.borrow_mut().select(SESSION);
            crate::pump();
            true
        })),
        ("fill", Box::new(|app, _, elapsed| {
            if app.engine.borrow().conversation(SESSION).is_none() || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(control("/__control/rich", &json!({"session": SESSION, "count": ROWS})).is_ok(), &format!("the Host fills the chat with {ROWS} varied rows"));
            true
        })),
        ("at the end", Box::new(move |app, window, elapsed| {
            if rows(window).len() < ROWS || elapsed < Duration::from_millis(1500) {
                return false;
            }
            if !(report().follows && report().at_end && last_row_visible().0) {
                app.to_latest();
                return false;
            }
            let mut st = s1.borrow_mut();
            st.pane = app.active_id().to_string();
            st.moved = moved_now();
            st.posted = crate::scroll_journal::flashes().len();
            st.frames.clear();
            true
        })),
        // The last row grows and shrinks every 180 ms, nobody scrolling.
        ("heights settle up and down", Box::new(move |_, _, elapsed| {
            let mut st = s2.borrow_mut();
            st.look();
            let due = (elapsed.as_millis() / u128::from(FLIP_MS)) as usize;
            while st.done < FLIPS && st.done <= due {
                upsert(SESSION, settle(st.done));
                st.done += 1;
            }
            // Then a second: the shake is posted half a second after it is found.
            st.done >= FLIPS && elapsed >= Duration::from_millis(FLIP_MS * FLIPS as u64 + 1000)
        })),
        ("a shake is found and posted", Box::new(move |_, _, _| {
            let mut st = s3.borrow_mut();
            st.look();
            st.steps("scroll-shake fixture");
            let now = moved_now();
            let found: Vec<usize> = (0..3).map(|i| now[i] - st.moved[i]).collect();
            println!("note scroll-shake fixture: found shift {} shake {} layout_shift {}", found[0], found[1], found[2]);
            check(found[1] >= 1, &format!("the dashcam finds a shake while the last row settles up and down ({} found)", found[1]));
            check(found[0] >= 1, &format!("and shifts: rows moving down while the end is pinned ({} found)", found[0]));
            let posted = crate::scroll_journal::flashes()[st.posted..].to_vec();
            let shakes: Vec<&serde_json::Value> = posted.iter().filter(|d| d["rule"] == "shake").collect();
            check(shakes.len() == 1, &format!("one scroll_flash event with rule shake is posted, not one per step ({} posted; rules {:?})", shakes.len(), posted.iter().map(|d| d["rule"].clone()).collect::<Vec<_>>()));
            if let Some(shake) = shakes.first() {
                println!("note scroll-shake fixture event: reversals {} max_step {} score {} frames {}", shake["reversals"], shake["max_step"], shake["score"], shake["frames"].as_array().map_or(0, Vec::len));
                check(shake["reversals"].as_u64().is_some_and(|r| r >= 2), &format!("with its reversals ({})", shake["reversals"]));
                check(shake["max_step"].as_f64().is_some_and(|s| s >= 2.0), &format!("and its largest step ({})", shake["max_step"]));
                check(shake["chat"] == SESSION && shake["window"] == st.pane.as_str(), &format!("for this chat and window ({} {})", shake["chat"], shake["window"]));
                check(shake["screen"].as_i64().is_some_and(|s| s > 0) && shake["build"].as_str().is_some_and(|b| !b.is_empty()), "with the screen's height and the build");
                check(shake["frames"].as_array().is_some_and(|f| !f.is_empty()), "and the frames around it");
            }
            st.done = 0;
            true
        })),
        // Rows at the end and replies that only grow: the follow slide, no more.
        ("a settled chat streams at its end", Box::new(move |_, _, elapsed| {
            let mut st = s4.borrow_mut();
            st.look();
            if st.done == 0 && elapsed < Duration::from_millis(800) {
                return false;
            }
            if st.done == 0 {
                st.moved = moved_now();
                st.flashes = crate::scroll_journal::flashes_seen();
                st.frames.clear();
                st.look();
            }
            let due = ((elapsed.as_millis().saturating_sub(800)) / 150) as usize;
            while st.done < quiet_count && st.done <= due {
                (quiet[st.done].1)();
                st.done += 1;
            }
            st.done >= quiet_count && elapsed >= Duration::from_millis(800 + 150 * quiet_count as u64 + 1500)
        })),
        ("none of the new rules", Box::new(move |_, _, _| {
            let mut st = s5.borrow_mut();
            st.look();
            st.steps("scroll-shake settled streaming");
            let now = moved_now();
            let found: Vec<usize> = (0..3).map(|i| now[i] - st.moved[i]).collect();
            println!("note scroll-shake settled streaming: found shift {} shake {} layout_shift {}", found[0], found[1], found[2]);
            check(found == [0, 0, 0], &format!("a settled, following chat finds no shift, shake or layout shift ({found:?})"));
            check(crate::scroll_journal::flashes_seen() == st.flashes, "nor a flash");
            let (visible, numbers) = last_row_visible();
            check(report().follows && visible, &format!("it still follows and shows its last row whole: {numbers}"));
            shot(&out, "scroll-shake-01-settled");
            st.moved = now;
            st.posted = crate::scroll_journal::flashes().len();
            st.done = 0;
            true
        })),
        // Whole agent turns, measured (not judged): what the app does today.
        ("agent turns stream", Box::new(move |_, _, elapsed| {
            let mut st = s6.borrow_mut();
            st.look();
            let due = (elapsed.as_millis() / 200) as usize;
            while st.done < turn_count && st.done <= due {
                (turns[st.done].1)();
                st.done += 1;
            }
            if st.done < turn_count || elapsed < Duration::from_millis(200 * turn_count as u64 + 1500) {
                return false;
            }
            st.steps("scroll-shake agent turns");
            let now = moved_now();
            let found: Vec<usize> = (0..3).map(|i| now[i] - st.moved[i]).collect();
            let posted: Vec<String> = crate::scroll_journal::flashes()[st.posted..]
                .iter()
                .map(|d| format!("{} step {} reversals {} max_step {} score {}", d["rule"], d["step"], d["reversals"], d["max_step"], d["score"]))
                .collect();
            println!("note scroll-shake agent turns ({turn_count} updates): found shift {} shake {} layout_shift {}; posted {posted:?}", found[0], found[1], found[2]);
            true
        })),
    ];
    run_stages(stages);
}
