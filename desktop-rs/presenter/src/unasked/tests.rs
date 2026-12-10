use super::*;

const VIEW: f32 = 480.0;

/// A chat at its end: `content` tall, the top row `top` at `top_y`, the
/// last row across the bottom, ending at the viewport's bottom.
fn pinned(content: f32, top_y: f32, last_h: f32) -> Shot {
    Shot {
        offset: VIEW - content,
        content,
        viewport: VIEW,
        top: "row-10".into(),
        top_index: 10,
        follow: true,
        rows: 20,
        top_y,
        top_h: 120.0,
        bottom: "row-19".into(),
        bottom_y: VIEW - last_h,
        bottom_h: last_h,
        bottom_trailing: false,
    }
}

fn frame(ms: u64, shot: Shot, events: &[&str]) -> Frame {
    Frame { at: Duration::from_millis(ms), shot, events: events.iter().map(|e| (*e).to_owned()).collect() }
}

/// A reply streaming above the Running box (a trailing live row that
/// stays at the end) is the follow slide; a message growing above
/// another message row that stays at the end is counted.
#[test]
fn a_reply_above_the_running_box_slides_and_one_above_a_message_counts() {
    let mut before = pinned(2000.0, 40.0, 60.0);
    let mut after = pinned(2100.0, -60.0, 60.0);
    before.bottom = "live:fold:t1".into();
    after.bottom = "live:fold:t1".into();
    before.bottom_trailing = true;
    after.bottom_trailing = true;
    let step = movement(&frame(0, before.clone(), &[]), &frame(16, after.clone(), &["live"])).expect("rows moved");
    assert!(!step.counted, "above the Running box: the slide {step:?}");
    before.bottom = "r-2".into();
    after.bottom = "r-2".into();
    before.bottom_trailing = false;
    after.bottom_trailing = false;
    let step = movement(&frame(0, before, &[]), &frame(16, after, &["height"])).expect("rows moved");
    assert!(step.counted, "a message growing above another message counts {step:?}");
}

/// No row on screen in both frames, the rows and content held, nobody
/// following: a big jump is counted from the offset.
#[test]
fn a_big_jump_with_no_row_in_both_frames_is_counted_from_the_offset() {
    let mut before = pinned(2000.0, 40.0, 200.0);
    before.follow = false;
    before.offset = -800.0;
    let mut after = before.clone();
    after.offset = -1500.0;
    after.top = "row-15".into();
    after.bottom = "row-18".into();
    let step = movement(&frame(0, before, &[]), &frame(16, after, &[])).expect("the jump is seen");
    assert!(step.counted && (step.dy + 700.0).abs() < 0.5, "{step:?}");
}

/// A reply taller than the window lands at the end while the chat
/// follows it: no row is on screen in both frames, the content grew and
/// the view moved up to the new end. That is the follow slide, never a
/// shift (the offset, an estimate once the content changed, says nothing).
#[test]
fn a_reply_taller_than_the_window_landing_while_following_is_no_shift() {
    let before = pinned(2000.0, 40.0, 200.0);
    let mut after = pinned(2900.0, 0.0, 900.0);
    after.rows = 21;
    after.top = "row-20".into();
    after.top_index = 20;
    after.top_h = 900.0;
    after.bottom = "row-20".into();
    after.bottom_y = VIEW - 900.0;
    after.bottom_h = 900.0;
    let step = movement(&frame(0, before.clone(), &[]), &frame(16, after.clone(), &["rows -0 +1 ~0"]));
    assert!(step.as_ref().is_none_or(|s| !s.counted), "no shift for the expected slide: {step:?}");
    // The same tall reply growing on screen in both frames slides up as
    // it grows: the follow slide too.
    let mut growing = after.clone();
    growing.content = 3100.0;
    growing.offset = VIEW - 3100.0;
    growing.top_y = -200.0;
    growing.top_h = 1100.0;
    growing.bottom_y = VIEW - 1100.0;
    growing.bottom_h = 1100.0;
    let step = movement(&frame(16, after, &[]), &frame(32, growing, &["live"])).expect("the reply moved");
    assert!(!step.counted, "a tall reply growing at the end while following is the slide: {step:?}");
}

#[test]
fn the_follow_slide_is_no_shift_and_scores_nothing() {
    // The last row grows by 40 px, the chat stays at its end: the rows
    // above slide up 40 px.
    let a = frame(0, pinned(4000.0, -20.0, 100.0), &[]);
    let b = frame(16, pinned(4040.0, -60.0, 140.0), &["live"]);
    let step = movement(&a, &b).expect("rows moved");
    assert_eq!((step.dy, step.counted), (-40.0, false));
    assert!(Motion::default().frame(&a, &b).is_empty());
    // Drawn short of the end, then pinned a frame later: the slide too.
    let short = frame(16, Shot { offset: VIEW - 4000.0, bottom_y: VIEW - 100.0, ..pinned(4040.0, -20.0, 140.0) }, &["live"]);
    let late = frame(32, pinned(4040.0, -60.0, 140.0), &["follow"]);
    assert_eq!(movement(&a, &short), None, "the last row grew below the viewport; nothing visible moved");
    assert_eq!(movement(&short, &late).map(|s| s.counted), Some(false));
}

/// Following stops with a new reply's first line at the top: the slide
/// up to it scores nothing; the reply growing below afterwards moves
/// nothing on screen.
#[test]
fn stopping_at_a_reply_first_line_is_the_slide() {
    let a = frame(0, pinned(4000.0, -20.0, 300.0), &[]);
    let mut stopped = Shot { offset: VIEW - 4100.0 + 80.0, follow: false, top_y: -110.0, bottom_y: VIEW - 300.0 - 90.0, bottom_h: 400.0, ..pinned(4100.0, -110.0, 400.0) };
    stopped.bottom = "row-19".into();
    let b = frame(16, stopped.clone(), &["rows -0 +0 ~1", "follow-stop"]);
    let step = movement(&a, &b).expect("rows moved");
    assert!(!step.counted, "the stop is the slide: {step:?}");
    assert!(Motion::default().frame(&a, &b).is_empty());
    // The reply grows below a view that holds still.
    let grown = frame(32, Shot { content: 4300.0, bottom_h: 600.0, ..stopped }, &["live"]);
    assert_eq!(movement(&b, &grown), None);
    // The same move with no stop, nobody following after it, counts.
    let b = frame(16, b.shot, &["rows -0 +0 ~1"]);
    assert!(movement(&a, &b).is_some_and(|s| s.counted));
}

#[test]
fn a_row_landing_while_the_estimate_shrinks_is_the_slide_and_other_rows_are_no_move() {
    // Seen in CI: a row lands at the end, the list's estimate of the
    // content drops 248 px, the rows on screen slide up 74 px.
    let a = frame(0, pinned(7015.0, -36.0, 157.0), &[]);
    let b = frame(16, Shot { rows: 21, bottom: "row-20".into(), ..pinned(6767.0, -110.0, 74.0) }, &["rows -0 +1 ~0", "follow", "height"]);
    assert_eq!(movement(&a, &b).map(|s| (s.dy, s.counted)), Some((-74.0, false)));
    // Neither row drawn in both, a row more: the offset (an estimate)
    // says nothing.
    let other = Shot { top: "row-11".into(), bottom: "row-20".into(), rows: 21, offset: -9000.0, content: 9480.0, ..pinned(4000.0, -20.0, 100.0) };
    assert_eq!(movement(&a, &frame(16, other, &["rows -0 +1 ~0"])), None);
}

#[test]
fn rows_moving_while_the_end_stays_put_are_a_shift() {
    let a = frame(0, pinned(4000.0, -20.0, 100.0), &[]);
    // Same content, same end, yet the top row is drawn 6 px lower.
    let b = frame(16, Shot { top_y: -14.0, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    let found = Motion::default().frame(&a, &b);
    assert_eq!(found.iter().map(|f| (f.rule, f.step)).collect::<Vec<_>>(), [("shift", 6.0)]);
    // A slide down while following (the chat shrank under the reader) is one too.
    let shrunk = frame(16, pinned(3960.0, 20.0, 60.0), &["live"]);
    assert!(movement(&a, &shrunk).is_some_and(|s| s.counted && s.dy == 40.0));
    // Under 2 px is not.
    let tiny = frame(16, Shot { top_y: -18.5, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    assert!(Motion::default().frame(&a, &tiny).is_empty());
}

/// The chat resized (its height and rows' places changed) at `ms`.
fn resized_at(ms: u64, events: &[&str]) -> Frame {
    frame(ms, Shot { viewport: 420.0, top_y: -80.0, ..pinned(4000.0, -20.0, 100.0) }, events)
}

fn shifts(found: &[Found]) -> usize {
    found.iter().filter(|f| f.rule == "shift").count()
}

/// A resize right after the user's input (dragging the window or a
/// divider, zooming, typing in the composer) is theirs: it and the rows
/// settling in the 0.15 s after it post nothing; a jump later counts.
#[test]
fn a_resize_right_after_input_and_its_settling_post_nothing() {
    let a = frame(0, pinned(4000.0, -20.0, 100.0), &[]);
    let typed = frame(100, pinned(4000.0, -20.0, 100.0), &[INPUT]);
    let wider = resized_at(450, &["resize"]);
    let mut motion = Motion::default();
    assert!(motion.frame(&a, &typed).is_empty());
    assert!(motion.frame(&typed, &wider).is_empty(), "the resize 0.35 s after input");
    let settle = frame(550, Shot { viewport: 420.0, top_y: -40.0, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    assert!(motion.frame(&wider, &settle).is_empty(), "rows settling within 0.15 s after it");
    let later = frame(900, Shot { viewport: 420.0, top_y: 60.0, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    assert_eq!(shifts(&motion.frame(&settle, &later)), 1, "a jump well after the resize counts");
    // Input in the resize's own frame (the window's size changed).
    let mut motion = Motion::default();
    assert!(motion.frame(&a, &resized_at(16, &[INPUT, "resize"])).is_empty());
}

/// A resize the app made by itself (a side pane, overlay or banner
/// opening, a restored draft growing the composer) is a shift.
#[test]
fn a_resize_with_no_input_before_it_is_a_shift() {
    let a = frame(0, pinned(4000.0, -20.0, 100.0), &[]);
    assert_eq!(shifts(&Motion::default().frame(&a, &resized_at(16, &["resize"]))), 1, "a pane or banner opening");
    assert_eq!(shifts(&Motion::default().frame(&a, &resized_at(16, &[]))), 1, "the height alone changed");
}

#[test]
fn a_resize_half_a_second_after_input_is_a_shift() {
    let typed = frame(0, pinned(4000.0, -20.0, 100.0), &[INPUT]);
    let mut motion = Motion::default();
    assert!(motion.frame(&frame(0, pinned(4000.0, -20.0, 100.0), &[]), &typed).is_empty());
    let still = frame(300, pinned(4000.0, -20.0, 100.0), &["live"]);
    assert!(motion.frame(&typed, &still).is_empty());
    assert_eq!(shifts(&motion.frame(&still, &resized_at(500, &["resize"]))), 1);
}

/// The list settling within 0.35 s after the reader's own scroll is
/// theirs; movement after that counts again.
#[test]
fn the_settling_after_the_readers_scroll_is_theirs() {
    let a = frame(0, pinned(4000.0, -20.0, 100.0), &[]);
    let scrolled = frame(16, Shot { top_y: -60.0, ..pinned(4000.0, -20.0, 100.0) }, &["reader"]);
    let mut motion = Motion::default();
    assert!(motion.frame(&a, &scrolled).is_empty());
    let settle = frame(300, Shot { top_y: -40.0, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    assert!(motion.frame(&scrolled, &settle).is_empty(), "settling 0.28 s after the scroll");
    let later = frame(800, Shot { top_y: 60.0, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    assert!(motion.frame(&settle, &later).iter().any(|f| f.rule == "shift"), "a jump 0.8 s after it counts");
}

#[test]
fn what_the_reader_asked_for_is_not_movement() {
    let a = frame(0, pinned(4000.0, -20.0, 100.0), &[]);
    let moved = pinned(4000.0, 200.0, 100.0);
    for asked in ["reader", "key:End", "vim:row", "bar:drag", "seek", "reveal", "load-older", "jump-latest"] {
        assert_eq!(movement(&a, &frame(16, moved.clone(), &[asked])), None, "{asked}");
    }
    // Another chat opened: other rows.
    assert_eq!(movement(&a, &frame(16, moved, &["reset:chat"])), None);
    // A re-estimate moves the offset and no row drawn in both.
    let other = Shot { top: "row-3".into(), bottom: "row-5".into(), offset: -9000.0, ..pinned(4000.0, -20.0, 100.0) };
    assert_eq!(movement(&a, &frame(16, other.clone(), &["estimate"])), None);
    // Without one, the offset is what moved.
    assert_eq!(movement(&a, &frame(16, other, &[])).map(|s| (s.dy, s.fraction)), Some((-9000.0 - (VIEW - 4000.0), 1.0)));
}

/// Row heights settling up and down while pinned to the end.
fn settling(start: u64, every: u64, heights: &[f32]) -> Vec<Frame> {
    heights
        .iter()
        .enumerate()
        .map(|(i, h)| frame(start + every * i as u64, pinned(4000.0 + h, -20.0 - h, 100.0 + h), &["live"]))
        .collect()
}

#[test]
fn heights_settling_up_and_down_at_the_end_are_one_shake() {
    let frames = settling(0, 60, &[0.0, 30.0, 0.0, 30.0, 0.0, 30.0, 0.0]);
    let mut motion = Motion::default();
    let found: Vec<Found> = frames.windows(2).flat_map(|w| motion.frame(&w[0], &w[1])).collect();
    let shakes: Vec<&Found> = found.iter().filter(|f| f.rule == "shake").collect();
    assert_eq!(shakes.len(), 1, "one event, not one per step: {found:?}");
    assert_eq!((shakes[0].reversals, shakes[0].max_step, shakes[0].at), (2, 30.0, Duration::from_millis(180)));
    assert_eq!(motion.shake, Some(Tally { reversals: 5, max_step: 30.0 }), "the shake goes on counting");
    // The slides up are expected; the slides down are shifts.
    assert_eq!(found.iter().filter(|f| f.rule == "shift").count(), 3);
    assert!(found.iter().all(|f| f.rule != "shift" || f.step == 30.0));
    // Still for half a second: the next is another shake.
    let more = settling(1000, 60, &[0.0, 30.0, 0.0, 30.0]);
    let again: Vec<Found> = std::iter::once((&frames[6], &more[0])).chain(more.windows(2).map(|w| (&w[0], &w[1]))).flat_map(|(a, b)| motion.frame(a, b)).collect();
    assert_eq!(again.iter().filter(|f| f.rule == "shake").count(), 1);
}

#[test]
fn slow_turns_and_one_way_slides_are_no_shake() {
    // One way only (a streaming reply growing): no reversal.
    let growing = settling(0, 30, &[0.0, 20.0, 40.0, 60.0, 80.0, 100.0]);
    let mut motion = Motion::default();
    assert!(growing.windows(2).flat_map(|w| motion.frame(&w[0], &w[1])).next().is_none());
    // Turning back each 300 ms: two reversals are never within 500 ms.
    let slow = settling(0, 300, &[0.0, 30.0, 0.0, 30.0, 0.0]);
    let mut motion = Motion::default();
    let found: Vec<Found> = slow.windows(2).flat_map(|w| motion.frame(&w[0], &w[1])).collect();
    assert!(found.iter().all(|f| f.rule != "shake"), "{found:?}");
    // A reversal the reader made is theirs.
    let mut frames = settling(0, 60, &[0.0, 30.0, 0.0, 30.0]);
    frames[2].events.push("reader".into());
    let mut motion = Motion::default();
    assert!(frames.windows(2).flat_map(|w| motion.frame(&w[0], &w[1])).all(|f| f.rule != "shake"));
}

#[test]
fn the_layout_score_is_share_times_distance_and_sent_at_two_hundredths() {
    // The whole viewport moves 6 px down: 1 × 6/480 = 0.0125 a frame.
    let a = frame(0, pinned(4000.0, -20.0, 100.0), &[]);
    let down = |ms: u64, by: f32| frame(ms, Shot { top_y: -20.0 + by, bottom_y: VIEW - 100.0 + by, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    let b = down(16, 6.0);
    let step = movement(&a, &b).unwrap();
    assert_eq!(step.fraction, 1.0, "both ends moved down together");
    assert!((score(&step, VIEW) - 0.0125).abs() < 1e-6);
    let mut motion = Motion::default();
    assert!(motion.frame(&a, &b).iter().all(|f| f.rule != "layout_shift"), "0.0125 is under 0.02");
    let found = motion.frame(&b, &a);
    let sent: Vec<(f32, &str)> = found.iter().filter(|f| f.rule == "layout_shift").map(|f| (f.score, f.scope)).collect();
    assert_eq!(sent.len(), 1);
    assert!((sent[0].0 - 0.025).abs() < 1e-6 && sent[0].1 == "open", "{sent:?}");
    // Only the top row moved: its own span, not the viewport.
    let top_only = frame(16, Shot { top_y: -14.0, ..pinned(4000.0, -20.0, 100.0) }, &[]);
    let step = movement(&a, &top_only).unwrap();
    assert!((step.fraction - 106.0 / VIEW).abs() < 1e-6, "{step:?}");
    // The minute: another open's movement goes on into the same minute;
    // one past it starts the next.
    let mut motion = Motion::default();
    let mut sent = Vec::new();
    for i in 0..4u64 {
        let (x, y) = if i % 2 == 0 { (a.clone(), down(16, 6.0)) } else { (down(16, 6.0), a.clone()) };
        let y = Frame { at: Duration::from_secs(i * 25), events: if i == 2 { vec!["reset:chat".into()] } else { vec![] }, ..y };
        sent.extend(motion.frame(&x, &y).into_iter().filter(|f| f.rule == "layout_shift").map(|f| f.scope));
    }
    assert_eq!(sent, ["open"], "the reset frame itself is no movement; the open is new but under 0.02");
}

#[test]
fn one_report_per_rule_a_minute_across_windows() {
    let mut limit = Limit::default();
    let now = Instant::now();
    assert_eq!(limit.allow("shake", now), Some(0));
    assert_eq!(limit.allow("shake", now + Duration::from_secs(10)), None);
    assert_eq!(limit.allow("shift", now + Duration::from_secs(10)), Some(0), "each rule its own");
    assert_eq!(limit.allow("shake", now + Duration::from_secs(59)), None);
    assert_eq!(limit.allow("shake", now + REPORT_EVERY), Some(2), "the held-back ones are counted");
}

#[test]
fn shot_place_and_distance_measure_normalized_scroll_travel() {
    let top = Shot { offset: 0.0, content: 1480.0, viewport: 480.0, ..Shot::default() };
    let end = Shot { offset: -1000.0, content: 1480.0, viewport: 480.0, ..Shot::default() };
    assert!((top.place() - 0.0).abs() < 1e-6);
    assert!((end.place() - 1.0).abs() < 1e-6);
    assert!((top.distance(&end) - 1000.0).abs() < 1e-4);
    let short = Shot { offset: 0.0, content: 200.0, viewport: 480.0, ..Shot::default() };
    assert!((short.place() - 1.0).abs() < 1e-6);
}
