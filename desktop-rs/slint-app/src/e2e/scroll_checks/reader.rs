use super::*;

/// `--check scroll --out DIR`.
pub(in crate::e2e) fn scroll_check(out: String) {
    use slint::platform::Key;
    let state = Rc::new(RefCell::new(State::default()));
    let s = || state.clone();
    let (out1, out2, out3, out4, out5) = (out.clone(), out.clone(), out.clone(), out.clone(), out.clone());
    const LONG: usize = 400;
    let streams: usize = 5;
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/add-agent", &json!({"session": "scroll", "persona": "Scroll"})).is_ok(), "the Host takes a new chat");
            true
        })),
        ("select", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find("scroll").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("scroll");
            crate::pump();
            true
        })),
        ("fill", Box::new(|app, _, elapsed| {
            if app.engine.borrow().conversation("scroll").is_none() || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(control("/__control/rich", &json!({"session": "scroll", "count": LONG})).is_ok(), &format!("the Host fills the chat with {LONG} varied rows"));
            true
        })),
        ("filled", Box::new(|app, window, elapsed| {
            if rows(window).len() < LONG || elapsed < Duration::from_millis(800) {
                return false;
            }
            app.engine.borrow_mut().select("rachel");
            crate::pump();
            true
        })),
        ("away", Box::new(|app, _, elapsed| {
            if app.engine.borrow().selected_session() != "rachel" || elapsed < Duration::from_millis(400) {
                return false;
            }
            app.engine.borrow_mut().select("scroll");
            crate::pump();
            true
        })),
        // 1. A chat opens at its latest message, fully visible.
        ("opens at the latest", Box::new(move |_, window, elapsed| {
            if rows(window).len() < LONG || elapsed < Duration::from_millis(1200) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(report().follows && report().at_end, &format!("a {LONG}-row chat opens following at its end (follows {}, at end {}, offset {})", report().follows, report().at_end, report().offset));
            check(visible, &format!("the opened chat shows its last row whole: {numbers}"));
            shot(&out1, "scroll-01-opened");
            true
        })),
        // 2. One wheel notch up from the end leaves the end and stays there.
        ("one notch up", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                st.step += 1;
                if st.step == 1 {
                    st.anchor = middle_row();
                    wheel(120.0);
                    return false;
                }
                if st.step < 8 {
                    return false;
                }
                let geo = geometry();
                let moved = st.anchor.as_ref().and_then(|a| geo.find(&a.0).map(|(top, _)| top - geo.top - a.1));
                check(
                    moved.is_some_and(|m| (m - 120.0).abs() <= 2.0) && !report().follows,
                    &format!("one wheel notch (120px) up from the end moves the rows down {moved:?}px and stops following (follows {})", report().follows),
                );
                st.step = 0;
                true
            }
        })),
        // 3. The owner's bug: an agent works while the reader is just above
        // the end (the latest rows partly on screen).
        reader_holds(s(), "an agent works just above the reader's place", agent_turn("scroll", 1)),
        // 4. The wheel scrolls up into the history and stops following.
        ("wheel up", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                if st.step == 0 {
                    st.offset = report().offset;
                }
                st.step += 1;
                if st.step <= 6 {
                    wheel(240.0);
                    return false;
                }
                if st.step < 12 {
                    return false;
                }
                let moved = report().offset - st.offset;
                check(moved > 400.0, &format!("the wheel scrolls up ({:.1} → {:.1}, {moved:.1}px)", st.offset, report().offset));
                check(!report().follows && !report().at_end, &format!("a reader who wheeled up stops following (follows {}, at end {})", report().follows, report().at_end));
                st.anchor = geometry().anchor();
                st.step = 0;
                true
            }
        })),
        ("holds still", Box::new({
            let state = s();
            move |_, _, elapsed| {
                if elapsed < Duration::from_millis(800) {
                    return false;
                }
                let mut st = state.borrow_mut();
                let Some(anchor) = st.anchor.clone() else {
                    check(false, "a row shows after wheeling up");
                    return true;
                };
                let (held, numbers) = anchor_moved(&anchor);
                check(held, &format!("with nothing happening the reader's place holds: {numbers}"));
                st.anchor = geometry().anchor();
                (st.above, st.below) = tool_rows_around();
                true
            }
        })),
        // 5. An agent works and its reply streams while the reader is deep
        // in the history; their place must not change at all (measured
        // against where they stopped, not step by step).
        ("streams while reading", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                let step = st.step;
                if step > 0 {
                    if !holds("stream-1", &streamed(step - 1)) {
                        return false;
                    }
                    if st.since.is_none() {
                        st.since = Some(Instant::now());
                    }
                    if !settled(&st, 400) {
                        return false;
                    }
                    let Some(anchor) = st.anchor.clone() else {
                        check(false, "a row shows after wheeling up");
                        return true;
                    };
                    let (held, numbers) = anchor_moved(&anchor);
                    check(held && !report().follows, &format!("an agent streams (update {step} of {streams}) while the reader is up: the reader stays put (follows {}): {numbers}", report().follows));
                }
                st.since = None;
                st.step += 1;
                if step == 0 {
                    check(control("/__control/agent", &json!({"session": "scroll", "set": {"latest_state": "thinking"}})).is_ok(), "the agent starts working");
                }
                if st.step <= streams {
                    upsert("scroll", json!([{"id": "stream-1", "role": "assistant", "text": streamed(st.step - 1)}]));
                    return false;
                }
                st.step = 0;
                st.anchor = geometry().anchor();
                true
            }
        })),
        reader_holds(s(), "an agent works while the reader is deep in the history", agent_turn("scroll", 2)),
        // Each wheel notch moves the rows by its own distance, with and
        // without an agent streaming meanwhile.
        wheel_steps(s(), "wheeling up in the history", 120.0, 8, None),
        wheel_steps(s(), "wheeling down in the history", -120.0, 8, None),
        wheel_steps(s(), "wheeling up while an agent streams", 120.0, 8, Some("scroll")),
        wheel_steps(s(), "wheeling down while an agent streams", -120.0, 8, Some("scroll")),
        // 6. Other activity does not move a reader in the history either.
        ("activity while reading", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                let step = st.step;
                if step == 0 {
                    st.anchor = geometry().anchor();
                    (st.above, st.below) = tool_rows_around();
                }
                if step > 0 {
                    let landed = match step {
                        1 => has_row("scroll-new-3"),
                        2 => st.below.as_deref().is_none_or(expanded),
                        _ => st.above.as_deref().is_none_or(expanded),
                    };
                    if !landed {
                        return false;
                    }
                    if st.since.is_none() {
                        st.since = Some(Instant::now());
                    }
                    if !settled(&st, 400) {
                        return false;
                    }
                    let what = ["", "three rows arrive", "tool calls open below the reader", "tool calls open above the reader"][step];
                    let Some(anchor) = st.anchor.clone() else { return true };
                    let (held, numbers) = anchor_moved(&anchor);
                    check(held && !report().follows, &format!("{what}: the reader stays put (follows {}): {numbers}", report().follows));
                    // Measure each change on its own.
                    st.anchor = geometry().anchor();
                    (st.above, st.below) = tool_rows_around();
                }
                st.since = None;
                st.step += 1;
                match st.step {
                    1 => {
                        upsert("scroll", json!([
                            {"id": "scroll-new-1", "role": "user", "text": "One more thing"},
                            {"id": "scroll-new-2", "role": "assistant", "text": LOREM.repeat(6)},
                            {"id": "scroll-new-3", "role": "assistant", "text": format!("```\n{}\n```", "line\n".repeat(12))}]));
                    }
                    2 => match st.below.clone() {
                        Some(id) => toggle(&id),
                        None => check(false, "a row with tool calls lies below the reader"),
                    },
                    3 => match st.above.clone() {
                        Some(id) => toggle(&id),
                        None => check(false, "a row with tool calls lies above the reader"),
                    },
                    _ => {
                        st.step = 0;
                        st.still = 0;
                        return true;
                    }
                }
                false
            }
        })),
        // 7. The wheel reaches the true end and following resumes.
        ("wheel to the end", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                if !until_still(&mut st, 150, || wheel(-300.0)) {
                    return false;
                }
                let (visible, numbers) = last_row_visible();
                check(visible && report().at_end, &format!("wheeling down reaches the end (at end {}, offset {}): {numbers}", report().at_end, report().offset));
                check(report().follows, "reaching the end by wheel follows again");
                shot(&out2, "scroll-02-wheeled-down");
                st.step = 0;
                st.still = 0;
                st.offset = report().offset;
                app_now().focus_transcript();
                true
            }
        })),
        // 8. Following a streaming reply: it is followed until its first
        // line reaches the top of the view; then the view holds there while
        // it grows, and the dot says there is more below.
        ("follows a stream", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                let step = st.step;
                // Each update: wait for it to land, then measure.
                if step > 0 {
                    if !holds("stream-2", &streamed(step - 1)) {
                        return false;
                    }
                    if st.since.is_none() {
                        st.since = Some(Instant::now());
                    }
                    if !settled(&st, 250) {
                        return false;
                    }
                    let (visible, numbers) = last_row_visible();
                    let (top, placed) = at_top("stream-2");
                    if st.still == 0 && report().follows {
                        check(visible, &format!("following, update {step} keeps the reply's end in view: {numbers}"));
                    } else {
                        // Stopped: from now on the reply's first line stays at the top.
                        st.still = 1;
                        check(top && !report().follows, &format!("update {step}: following stopped with the reply's first line at the top (follows {}): {placed}", report().follows));
                        check(news(), &format!("update {step}: the jump-to-latest dot says there is more below"));
                    }
                }
                st.since = None;
                st.step += 1;
                let next = st.step;
                if next <= streams {
                    upsert("scroll", json!([{"id": "stream-2", "role": "assistant", "text": streamed(next - 1)}]));
                    return false;
                }
                check(st.still == 1, &format!("a reply {:.0}px tall in a {:.0}px view stops being followed at its first line", row_height("stream-2"), { let g = geometry(); g.bottom - g.top }));
                shot(&out4, "scroll-03-stopped-at-first-line");
                st.step = 0;
                st.still = 0;
                true
            }
        })),
        // Back at the end (End), a short reply is followed to its end.
        ("short reply", Box::new(|app, _, _| {
            app.to_latest();
            true
        })),
        ("short reply arrives", Box::new({
            let state = s();
            move |_, _, elapsed| {
                let mut st = state.borrow_mut();
                if st.step == 0 {
                    if elapsed < Duration::from_millis(500) {
                        return false;
                    }
                    check(report().follows && report().at_end && !news(), &format!("End follows again and the news is read (follows {}, news {})", report().follows, news()));
                    upsert("scroll", json!([{"id": "scroll-user-2", "role": "user", "text": "Thanks, and the docs?"},
                                            {"id": "scroll-reply-2", "role": "assistant", "text": LOREM.repeat(4)}]));
                    st.step = 1;
                    return false;
                }
                if !has_row("scroll-reply-2") || elapsed < Duration::from_millis(1000) {
                    return false;
                }
                let (visible, numbers) = last_row_visible();
                check(visible && report().follows, &format!("a reply shorter than the view is followed to its end (follows {}): {numbers}", report().follows));
                st.step = 0;
                true
            }
        })),
        // A reply many views tall arriving whole: its first line ends at the top.
        ("long reply arrives", Box::new(|_, _, _| {
            upsert("scroll", json!([{"id": "scroll-long", "role": "assistant", "text": format!("{}\n\n{}", "First line of the long reply.", LOREM.repeat(80))}]));
            true
        })),
        ("long reply read from its top", Box::new(|_, _, elapsed| {
            if !has_row("scroll-long") || elapsed < Duration::from_millis(1200) {
                return false;
            }
            let (top, placed) = at_top("scroll-long");
            check(top && !report().follows && !report().at_end, &format!("a reply many views tall stops at its first line (follows {}, at end {}): {placed}", report().follows, report().at_end));
            check(news(), "and the jump-to-latest dot says there is more below");
            true
        })),
        // Opening the chat again lands on its newest message, as always.
        ("away again", Box::new(|app, _, _| {
            app.engine.borrow_mut().select("rachel");
            crate::pump();
            true
        })),
        ("back again", Box::new(|app, _, elapsed| {
            if app.engine.borrow().selected_session() != "rachel" || elapsed < Duration::from_millis(400) {
                return false;
            }
            app.engine.borrow_mut().select("scroll");
            crate::pump();
            true
        })),
        ("opens at the newest", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(1200) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(visible && report().follows && report().at_end, &format!("the chat opened again lands on its newest message and follows (follows {}): {numbers}", report().follows));
            app_now().focus_transcript();
            true
        })),
        // 9. Page Down from the history reaches the true end.
        ("page up", Box::new({
            let state = s();
            move |_, _, _| {
                if !report().transcript_focused {
                    return false;
                }
                let mut st = state.borrow_mut();
                st.step += 1;
                if st.step <= 8 {
                    headless::press(Key::PageUp);
                    return false;
                }
                if st.step < 12 {
                    return false;
                }
                check(!report().follows && !report().at_end, &format!("Page Up scrolls into the history (offset {})", report().offset));
                st.step = 0;
                st.still = 0;
                true
            }
        })),
        ("page down to the end", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                if !until_still(&mut st, 150, || headless::press(Key::PageDown)) {
                    return false;
                }
                let (visible, numbers) = last_row_visible();
                check(visible && report().at_end, &format!("Page Down reaches the end (at end {}, offset {}): {numbers}", report().at_end, report().offset));
                st.step = 0;
                st.still = 0;
                headless::press(Key::Home);
                true
            }
        })),
        // 10. End (and Ctrl+End) return to the latest and follow again.
        ("end", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            check(report().offset > -50.0 && !report().follows, &format!("Home reaches the top (offset {})", report().offset));
            true
        })),
        reader_holds(s(), "an agent works while the reader is at the top", agent_turn("scroll", 4)),
        ("press end", Box::new(|_, _, _| {
            headless::press(Key::End);
            true
        })),
        ("at the end", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(visible && report().follows && report().at_end, &format!("End returns to the latest and follows (follows {}): {numbers}", report().follows));
            upsert("scroll", json!([{"id": "scroll-after-end", "role": "assistant", "text": LOREM.repeat(5)}]));
            true
        })),
        ("follows after end", Box::new(|_, _, elapsed| {
            if !has_row("scroll-after-end") || elapsed < Duration::from_millis(500) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(visible && report().follows, &format!("after End a new reply stays in view: {numbers}"));
            for _ in 0..4 {
                headless::press(Key::PageUp);
            }
            true
        })),
        ("ctrl end", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            check(!report().follows, "Page Up leaves the end again");
            headless::press_with(&[Key::Control], Key::End);
            true
        })),
        ("at the end again", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(visible && report().follows && report().at_end, &format!("Ctrl+End returns to the latest and follows (follows {}): {numbers}", report().follows));
            true
        })),
        // A touchpad swipe up from the end (gesture phases, then a glide)
        // stops following, and the agent's activity leaves the reader alone.
        ("touchpad swipe up", Box::new({
            let state = s();
            move |_, _, _| {
                let mut st = state.borrow_mut();
                let geo = geometry();
                let (x, y) = (geo.left + geo.width / 2.0, (geo.top + geo.bottom) / 2.0);
                st.step += 1;
                match st.step {
                    1 => headless::scroll(x, y, 0.0, headless::Phase::Started),
                    2..=7 => headless::scroll(x, y, 40.0, headless::Phase::Moved),
                    8 => headless::scroll(x, y, 0.0, headless::Phase::Ended),
                    9..=20 => {}
                    _ => {
                        check(!report().follows && !report().at_end, &format!("a touchpad swipe up from the end stops following (follows {}, at end {})", report().follows, report().at_end));
                        st.step = 0;
                        return true;
                    }
                }
                false
            }
        })),
        reader_holds(s(), "an agent works after a touchpad swipe up", agent_turn("scroll", 3)),
        // 10b. Sending while scrolled up respects conversation/scrollOnSend:
        // off by default keeps the reader's place, on jumps to the latest,
        // and sending while already at the bottom keeps following.
        ("focus composer for scroll-on-send", Box::new(|_, _, _| {
            app_now().focus_composer();
            true
        })),
        ("send scrolled up with default off", Box::new({
            let state = s();
            move |app, _, elapsed| {
                if !report().composer_focused || elapsed < Duration::from_millis(200) {
                    return false;
                }
                check(!clarp_core::prefs::flag(app.engine.borrow().settings(), "scrollonsend"), "conversation/scrollOnSend defaults to false");
                check(
                    !report().follows && !report().at_end,
                    &format!("the reader is scrolled up before sending (follows {}, at end {})", report().follows, report().at_end),
                );
                let mut st = state.borrow_mut();
                st.anchor = geometry().anchor();
                st.offset = report().offset;
                headless::type_text("Stay scrolled up");
                true
            }
        })),
        ("submit scrolled up default off", Box::new(|_, _, elapsed| {
            if app_now().active_draft() != "Stay scrolled up" || elapsed < Duration::from_millis(150) {
                return false;
            }
            headless::press(Key::Return);
            true
        })),
        ("stays scrolled up after send", Box::new({
            let state = s();
            move |app, window, elapsed| {
                let echoed = app.engine.borrow().conversation("scroll").is_some_and(|c| c.rows().iter().any(|m| m.text == "Echo: Stay scrolled up"));
                if !echoed || elapsed < Duration::from_millis(800) {
                    return false;
                }
                let st = state.borrow();
                let Some(anchor) = st.anchor.clone() else {
                    check(false, "an anchor row was recorded before sending");
                    return true;
                };
                let (held, numbers) = anchor_moved(&anchor);
                check(
                    held && !report().follows && !report().at_end,
                    &format!("sending while scrolled up with default off keeps the reader's place (follows {}, at end {}): {numbers}", report().follows, report().at_end),
                );
                check((report().offset - st.offset).abs() <= 1.0, &format!("and keeps the scroll offset ({:.1} → {:.1})", st.offset, report().offset));
                check(news(), "and the jump-to-latest dot marks the new messages below");
                crate::settings_view::change(&app_now(), window, "scrollonsend", 1);
                check(clarp_core::prefs::flag(app.engine.borrow().settings(), "scrollonsend"), "Scroll to bottom on send is turned on");
                headless::type_text("Jump on send");
                true
            }
        })),
        ("submit scrolled up setting on", Box::new(|_, _, elapsed| {
            if app_now().active_draft() != "Jump on send" || elapsed < Duration::from_millis(150) {
                return false;
            }
            headless::press(Key::Return);
            true
        })),
        ("scrolls down on send when enabled", Box::new(|app, window, elapsed| {
            let echoed = app.engine.borrow().conversation("scroll").is_some_and(|c| c.rows().iter().any(|m| m.text == "Echo: Jump on send"));
            if !echoed || elapsed < Duration::from_millis(800) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(
                visible && report().follows && report().at_end,
                &format!("with Scroll to bottom on send on, sending jumps to the bottom and follows (follows {}, at end {}): {numbers}", report().follows, report().at_end),
            );
            crate::settings_view::change(&app_now(), window, "scrollonsend", 1);
            check(!clarp_core::prefs::flag(app.engine.borrow().settings(), "scrollonsend"), "Scroll to bottom on send is turned back off");
            headless::type_text("Follow at bottom");
            true
        })),
        ("submit at bottom default off", Box::new(|_, _, elapsed| {
            if app_now().active_draft() != "Follow at bottom" || elapsed < Duration::from_millis(150) {
                return false;
            }
            headless::press(Key::Return);
            true
        })),
        ("follows at bottom after send", Box::new(|app, _, elapsed| {
            let echoed = app.engine.borrow().conversation("scroll").is_some_and(|c| c.rows().iter().any(|m| m.text == "Echo: Follow at bottom"));
            if !echoed || elapsed < Duration::from_millis(800) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(
                visible && report().follows && report().at_end,
                &format!("already at the bottom, sending keeps following with the setting off (follows {}, at end {}): {numbers}", report().follows, report().at_end),
            );
            true
        })),
        // 11. An older page loading above keeps the reader's place.
        ("older pages", Box::new(|_, _, _| {
            check(
                control("/__control/older-delay", &json!({"seconds": 1.5})).is_ok()
                    && control("/__control/add-agent", &json!({"session": "paged", "persona": "Paged"})).is_ok()
                    && control("/__control/rich", &json!({"session": "paged", "count": 350})).is_ok(),
                "the Host holds a 350-row chat whose older pages come slowly",
            );
            true
        })),
        ("open paged", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find("paged").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("paged");
            crate::pump();
            true
        })),
        ("first page", Box::new({
            let state = s();
            move |_, window, elapsed| {
                let rows = rows(window);
                if rows.len() != 100 || elapsed < Duration::from_millis(1000) {
                    return false;
                }
                let (visible, numbers) = last_row_visible();
                check(visible, &format!("the paged chat opens at its end: {numbers}"));
                let mut st = state.borrow_mut();
                st.step = 0;
                st.still = 0;
                true
            }
        })),
        ("wheel to the top", Box::new({
            let state = s();
            move |_, window, _| {
                let mut st = state.borrow_mut();
                if rows(window).len() > 100 {
                    check(false, "the older page came before the reader stopped (delay too short)");
                    return true;
                }
                if !until_still(&mut st, 150, || wheel(400.0)) {
                    return false;
                }
                check(report().offset > -1.0, &format!("the wheel reaches the top (offset {})", report().offset));
                st.anchor = geometry().anchor();
                true
            }
        })),
        ("older page lands", Box::new({
            let state = s();
            move |_, window, _| {
                let mut st = state.borrow_mut();
                if rows(window).len() < 200 {
                    // Keep the place the reader has right before it lands.
                    st.anchor = geometry().anchor();
                    st.since = None;
                    return false;
                }
                if st.since.is_none() {
                    st.since = Some(Instant::now());
                }
                if !settled(&st, 600) {
                    return false;
                }
                let Some(anchor) = st.anchor.clone() else {
                    check(false, "a row shows at the top");
                    return true;
                };
                let (held, numbers) = anchor_moved(&anchor);
                check(held && !report().follows, &format!("an older page loading above keeps the reader's place (follows {}): {numbers}", report().follows));
                shot(&out3, "scroll-03-older-page");
                true
            }
        })),
        // 12. A long reply in Conversation view, as the Host sends a turn
        // with no live items: the user's message, the Running box at the
        // end while the agent works, then the reply in the box's place (the
        // row count as it was). It stops at its first line all the same.
        ("conversation chat", Box::new(|app, _, _| {
            let mut turns: Vec<serde_json::Value> = (0..14)
                .map(|i| json!({"id": format!("convo-{i}"), "role": if i % 2 == 0 { "user" } else { "assistant" }, "text": LOREM.repeat(2),
                                "view": "conversation", "phase": "final", "timestamp": "2026-11-25T09:00:00Z"}))
                .collect();
            turns.push(json!({"id": "convo-hello", "role": "assistant", "text": "Hello.", "view": "conversation", "phase": "final", "timestamp": "2026-11-25T09:00:00Z"}));
            check(
                control("/__control/add-agent", &json!({"session": "convo", "persona": "Convo"})).is_ok()
                    && control("/__control/turns", &json!({"session": "convo", "turns": turns})).is_ok()
                    && control("/__control/agent", &json!({"session": "convo", "set": {"chat_view": "conversation"}})).is_ok()
                    && control("/__control/chat-view", &json!({"on": true})).is_ok(),
                "the Host holds a chat in Conversation view",
            );
            app.engine.borrow_mut().reconnect();
            true
        })),
        ("open conversation chat", Box::new(|app, _, _| {
            if !app.engine.borrow().chat_view_offered("convo") {
                return false;
            }
            app.engine.borrow_mut().select("convo");
            crate::pump();
            true
        })),
        ("conversation opens at the newest", Box::new(|_, _, elapsed| {
            if !has_row("convo-hello") || elapsed < Duration::from_millis(1200) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(visible && report().follows, &format!("the conversation chat opens at its newest message and follows (follows {}): {numbers}", report().follows));
            // The user's message lands and the agent works on it: no live
            // turn says so, so a Running box stands at the end.
            upsert("convo", json!([{"id": "convo-ask-a", "role": "user", "text": "Write a detailed guide to starting a small bakery.", "origin": "user",
                                    "trace_id": "convo-ta", "view": "conversation", "timestamp": "2026-11-25T09:01:00Z"}]));
            check(control("/__control/agent", &json!({"session": "convo", "set": {"latest_state": "thinking", "busy": true, "turn_started_at": now_ms() - 5_000}})).is_ok(), "the agent starts working");
            true
        })),
        ("running box at the end", Box::new(|_, _, elapsed| {
            if last_id() != "live:fold:convo-ta" || elapsed < Duration::from_millis(800) {
                return false;
            }
            let (visible, numbers) = last_row_visible();
            check(visible && report().follows, &format!("the Running box is followed at the end (follows {}): {numbers}", report().follows));
            // The turn ends: the reply takes the box's place.
            upsert("convo", json!([{"id": "convo-long-a", "role": "assistant", "text": format!("{}\n\n{}", "First line of the bakery guide.", LOREM.repeat(80)),
                                    "phase": "final", "trace_id": "convo-ta", "view": "conversation", "session_rows": 0, "timestamp": "2026-11-25T09:01:50Z",
                                    "turn": {"turn_id": "convo-ta", "status": "completed", "started_at_ms": 1_000, "ended_at_ms": 51_000, "worked_ms": 50_000, "tool_count": 0}}]));
            check(control("/__control/agent", &json!({"session": "convo", "set": {"latest_state": "idle", "busy": false}})).is_ok(), "the agent goes idle");
            true
        })),
        ("reply in the box's place read from its top", Box::new({
            let out = out5;
            move |_, _, elapsed| {
                if !has_row("convo-long-a") || has_row("live:fold:convo-ta") || elapsed < Duration::from_millis(1500) {
                    return false;
                }
                let (top, placed) = at_top("convo-long-a");
                check(top && !report().follows && !report().at_end, &format!("a long reply in the Running box's place stops at its first line (follows {}, at end {}): {placed}", report().follows, report().at_end));
                check(news(), "and the jump-to-latest dot says there is more below");
                shot(&out, "scroll-04-conversation-reply-top");
                app_now().to_latest();
                true
            }
        })),
        // A reply's row that comes first without text and fills in place.
        ("reply row fills in place", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            check(report().follows && report().at_end, &format!("End follows again (follows {}, at end {})", report().follows, report().at_end));
            upsert("convo", json!([{"id": "convo-ask-b", "role": "user", "text": "And the permits?", "origin": "user", "trace_id": "convo-tb", "view": "conversation", "timestamp": "2026-11-25T09:02:00Z"},
                                   {"id": "convo-long-b", "role": "assistant", "text": "", "phase": "final", "trace_id": "convo-tb", "view": "conversation", "session_rows": 0, "timestamp": "2026-11-25T09:02:01Z"}]));
            true
        })),
        ("empty reply row followed", Box::new(|_, _, elapsed| {
            if !has_row("convo-long-b") || elapsed < Duration::from_millis(800) {
                return false;
            }
            check(report().follows, &format!("the empty reply row is followed (follows {})", report().follows));
            upsert("convo", json!([{"id": "convo-long-b", "role": "assistant", "text": format!("{}\n\n{}", "First line of the permits answer.", LOREM.repeat(80)),
                                    "phase": "final", "trace_id": "convo-tb", "view": "conversation", "session_rows": 0, "timestamp": "2026-11-25T09:02:40Z"}]));
            true
        })),
        ("filled reply read from its top", Box::new(|_, _, elapsed| {
            if !holds("convo-long-b", &format!("{}\n\n{}", "First line of the permits answer.", LOREM.repeat(80))) || elapsed < Duration::from_millis(1500) {
                return false;
            }
            let (top, placed) = at_top("convo-long-b");
            check(top && !report().follows && !report().at_end, &format!("a reply that fills its row in place stops at its first line (follows {}, at end {}): {placed}", report().follows, report().at_end));
            check(news(), "and the jump-to-latest dot says there is more below");
            true
        })),
    ];
    run_stages(stages);
}
