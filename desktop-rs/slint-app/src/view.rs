//! Engine state as Slint rows: chats, messages, tool cards, attachments,
//! and the reading theme's palette.

use clarp_core::presentation::PresentedRow;
use clarp_core::reading_theme::{FontFamily, FontOverride, ResolvedFont};
use slint::{ModelRc, SharedString, VecModel};

use crate::{AppWindow, Attachment, ChatRow, MessageBlock, MessageRow, Palette, TableRow, ToolRow, WidgetPalette};
use slint::ComponentHandle;

pub(crate) fn color(value: &str) -> Option<slint::Color> {
    let hex = value.strip_prefix('#')?;
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some(match hex.len() {
        6 => slint::Color::from_rgb_u8((n >> 16) as u8, (n >> 8) as u8, n as u8),
        8 => slint::Color::from_argb_u8((n >> 24) as u8, (n >> 16) as u8, (n >> 8) as u8, n as u8),
        _ => return None,
    })
}

/// The installed fonts, as `fc-list` lists them.
pub(crate) struct Fonts {
    /// Every name a family answers to (its other names too).
    names: std::collections::HashSet<String>,
    /// The families, once each, for the font picker.
    list: Vec<FontFamily>,
}

thread_local! {
    /// Installed font families, once they are listed.
    static FONTS: std::cell::RefCell<Option<Fonts>> = const { std::cell::RefCell::new(None) };
}

/// The installed families and whether they are monospace, as
/// `fc-list -f '%{family}\t%{spacing}\n'` prints them.
#[cfg(not(target_os = "macos"))]
fn font_lines() -> Result<String, String> {
    let output = std::process::Command::new("fc-list")
        .args(["-f", "%{family}\\t%{spacing}\\n"])
        .output()
        .map_err(|error| format!("cannot list fonts: {error}"))?;
    if !output.status.success() {
        return Err(format!("fc-list failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// macOS has no fontconfig: the system's font folders, scanned, in the
/// same lines (spacing 100 for monospace, 0 otherwise).
#[cfg(target_os = "macos")]
fn font_lines() -> Result<String, String> {
    let mut fonts = fontdb::Database::new();
    fonts.load_system_fonts();
    if fonts.is_empty() {
        return Err("cannot list fonts: no system fonts found".into());
    }
    Ok(fonts
        .faces()
        .filter_map(|face| face.families.first().map(|(name, _)| format!("{name}\t{}\n", if face.monospaced { 100 } else { 0 })))
        .collect())
}

fn list_fonts() -> Result<Fonts, String> {
    let text = font_lines()?;
    let names = text
        .lines()
        .flat_map(|line| line.split('\t').next().unwrap_or_default().split(',').map(|f| f.trim().to_owned()).collect::<Vec<_>>())
        .filter(|f| !f.is_empty())
        .collect();
    Ok(Fonts { names, list: clarp_core::reading_theme::parse_font_list(&text) })
}

/// Reads the installed families off the UI thread, then applies the theme
/// again with the family it can really use (`chosen` is the reader's own,
/// for a window without its app yet).
pub(crate) fn load_fonts(theme: String, chosen: Option<FontOverride>) {
    let spawned = std::thread::Builder::new().name("font-list".into()).spawn(move || {
        let fonts = match list_fonts() {
            Ok(fonts) => fonts,
            Err(error) => {
                eprintln!("clarp-slint: {error}");
                return;
            }
        };
        let applied = slint::invoke_from_event_loop(move || {
            FONTS.with(|f| *f.borrow_mut() = Some(fonts));
            if let Some(window) = crate::window() {
                match crate::app() {
                    Some(app) => apply_app_theme(&app, &window),
                    None => apply_theme(&window, &theme, chosen.as_ref()),
                }
            }
        });
        if let Err(error) = applied {
            eprintln!("clarp-slint: dropped the font list: {error}");
        }
    });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot list fonts: {error}");
    }
}

/// The installed families for the font picker; listed now if the
/// background listing has not answered yet.
pub(crate) fn font_list() -> Vec<FontFamily> {
    if let Some(list) = FONTS.with(|f| f.borrow().as_ref().map(|fonts| fonts.list.clone())) {
        return list;
    }
    match list_fonts() {
        Ok(fonts) => {
            let list = fonts.list.clone();
            FONTS.with(|f| *f.borrow_mut() = Some(fonts));
            list
        }
        Err(error) => {
            eprintln!("clarp-slint: {error}");
            Vec::new()
        }
    }
}

fn installed(family: &str) -> bool {
    FONTS.with(|fonts| fonts.borrow().as_ref().is_none_or(|f| f.names.contains(family)))
}

/// Whether `family` is a monospace family (unknown until the list loads).
fn monospace(family: &str) -> bool {
    family == "monospace" || FONTS.with(|fonts| fonts.borrow().as_ref().is_some_and(|f| f.list.iter().any(|l| l.monospace && l.name == family)))
}

/// Interface font family: proportional sans-serif in Standard mode, and
/// JetBrains Mono in Keyboard focus mode or terminal-styled themes.
pub(crate) fn chrome_family(theme_id: &str, keyboard_focus: bool) -> String {
    if keyboard_focus || theme_id == "hacker" {
        return "JetBrains Mono".to_owned();
    }
    ["Inter", "Noto Sans", "Liberation Sans", "sans-serif"]
        .into_iter()
        .find(|f| *f == "sans-serif" || installed(f))
        .unwrap_or("sans-serif")
        .to_owned()
}

/// The theme's first installed family (its first choice until the font
/// list is known).
pub(crate) fn theme_font(theme: &clarp_core::json::Object) -> String {
    clarp_core::reading_theme::resolve_font(theme, installed)
}

/// The font `theme` draws in with the reader's `chosen` one over it.
pub(crate) fn resolved_font(theme: &clarp_core::json::Object, chosen: Option<&FontOverride>) -> ResolvedFont {
    clarp_core::reading_theme::resolve(theme, chosen, installed)
}

/// The app's theme with the font the reader sees: the picker's while it is
/// open, else the theme's saved one.
pub(crate) fn apply_app_theme(app: &crate::App, window: &AppWindow) {
    let engine = app.engine.borrow();
    let theme = engine.reading_theme();
    let chosen = crate::font_view::previewed().or_else(|| engine.font_override(&theme));
    drop(engine);
    apply_theme(window, &theme, chosen.as_ref());
}

pub(crate) fn apply_theme(window: &AppWindow, id: &str, chosen: Option<&FontOverride>) {
    let theme = clarp_core::reading_theme::theme(id);
    let pick = |key: &str| theme.get(key).and_then(|v| v.as_str()).and_then(color);
    let palette = window.global::<Palette>();
    palette.set_light(theme.get("light").and_then(|v| v.as_bool()).unwrap_or(false));
    let pairs: [(&str, &dyn Fn(slint::Color)); 20] = [
        ("window", &|c| palette.set_window(c)),
        ("raised", &|c| palette.set_raised(c)),
        ("sunken", &|c| palette.set_sunken(c)),
        ("control", &|c| palette.set_control(c)),
        ("hover", &|c| palette.set_hover(c)),
        ("border", &|c| palette.set_border(c)),
        ("rule", &|c| palette.set_rule(c)),
        ("text", &|c| palette.set_text(c)),
        ("chromeText", &|c| palette.set_chrome_text(c)),
        ("mutedText", &|c| palette.set_muted(c)),
        ("faintText", &|c| palette.set_faint(c)),
        ("accent", &|c| palette.set_accent(c)),
        ("accentText", &|c| palette.set_accent_text(c)),
        ("bubble", &|c| palette.set_bubble(c)),
        ("success", &|c| palette.set_success(c)),
        ("warning", &|c| palette.set_warning(c)),
        ("danger", &|c| palette.set_danger(c)),
        ("dangerSurface", &|c| palette.set_danger_surface(c)),
        ("link", &|c| palette.set_link(c)),
        ("selection", &|c| palette.set_selection(c)),
    ];
    // The focused frame's colour: the theme's own, else its accent.
    if let Some(focus) = pick("focus").or_else(|| pick("accent")) {
        palette.set_focus(focus);
    }
    // Text selection colours: the theme's own, else a translucent accent wash
    // over the theme's normal text colour.
    if pick("selection").is_none() {
        if let Some(accent) = pick("accent") {
            palette.set_selection(slint::Color::from_argb_u8(90, accent.red(), accent.green(), accent.blue()));
        }
    }
    if let Some(text) = pick("selectedText").or_else(|| pick("text")) {
        palette.set_selected_text(text);
    }
    for (key, apply) in pairs {
        match pick(key) {
            Some(value) => apply(value),
            None if key != "selection" => eprintln!("clarp-slint: theme {id} has no colour {key}"),
            None => {}
        }
    }
    // The standard widgets follow the theme's light or dark scheme.
    let light = theme.get("light").and_then(|v| v.as_bool()).unwrap_or(false);
    window.global::<WidgetPalette>().set_color_scheme(if light { slint::language::ColorScheme::Light } else { slint::language::ColorScheme::Dark });
    let font = resolved_font(theme, chosen);
    palette.set_body_size(font.size as f32);
    // Code keeps JetBrains Mono unless the reader chose a monospace family.
    let own = chosen.is_some_and(|c| !c.family.is_empty()) && font.missing.is_none();
    palette.set_code_family(if own && monospace(&font.family) { font.family.as_str() } else { "JetBrains Mono" }.into());
    palette.set_body_family(font.family.into());
    let keyboard_focus = window.global::<crate::Look>().get_keyboard_focus();
    palette.set_chrome_family(chrome_family(id, keyboard_focus).into());
    // A working row's shimmer, per tone.
    let shimmer = |tone: &str| crate::live_view::shimmer_colours(theme, tone).and_then(|(low, high)| Some((color(&low)?, color(&high)?)));
    match (shimmer("accent"), shimmer("mutedText")) {
        (Some((accent_low, accent_high)), Some((muted_low, muted_high))) => {
            palette.set_shimmer_accent_low(accent_low);
            palette.set_shimmer_accent_high(accent_high);
            palette.set_shimmer_muted_low(muted_low);
            palette.set_shimmer_muted_high(muted_high);
        }
        _ => eprintln!("clarp-slint: theme {id} has no shimmer colours"),
    }
    // The reader's own colours and size over the theme's.
    crate::look::over_theme(window, id);
}

thread_local! {
    /// Settings → Fold agent prompts: whether a prompt from another agent
    /// shows folded until it is opened (opening flips it either way).
    static PROMPTS_FOLDED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(crate) fn set_prompts_folded(folded: bool) {
    PROMPTS_FOLDED.with(|f| f.set(folded));
}

/// Whether the prompt `key` shows open: toggled from the default.
pub(crate) fn prompt_open(expanded: &std::collections::HashSet<String>, key: &str) -> bool {
    expanded.contains(key) == PROMPTS_FOLDED.with(std::cell::Cell::get)
}

/// Opens a local file with the desktop's app for it; checks record it to
/// `CLARP_TEST_OPEN_URL` instead.
pub(crate) fn open_file(path: &std::path::Path) -> Result<(), String> {
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(record) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(record).map_err(|e| e.to_string())?;
        return writeln!(log, "file://{}", path.display()).map_err(|e| e.to_string());
    }
    crate::platform::opener::open(&path.to_string_lossy(), false);
    Ok(())
}

pub(crate) fn stamp(epoch_millis: i64) -> String {
    if epoch_millis <= 0 {
        return String::new();
    }
    clarp_core::time_format::chat_stamp(epoch_millis, &chrono::Local::now())
}

/// A working agent's row shows its turn's running time where the last
/// message's time stands (#354), said as a running time ("working 15s") so
/// it never reads as a message's stamp beside the others' clock times; idle,
/// or from a Host that does not say when the turn started, the last
/// message's time.
pub(crate) fn row_stamp(busy: bool, turn_started_at: Option<i64>, last_activity: i64) -> String {
    match turn_started_at {
        // i18n: chat list row stamp while the agent works; {} is how long ("6m 39s") (lowercase)
        Some(started) if busy => clarp_core::tr!("working {}", clarp_core::time_format::turn_elapsed(chrono::Utc::now().timestamp_millis() - started)),
        _ => stamp(last_activity),
    }
}

thread_local! {
    static TURN_CLOCK: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
}

/// Ticks the running turns' times once a second, rewriting only the rows
/// whose stamp changed, not the list.
pub(crate) fn start_turn_clock() {
    let timer = slint::Timer::default();
    // Why an agent cannot answer (#918) ticks every tenth second only.
    let ticks = std::cell::Cell::new(0u32);
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), move || {
        if let Some(app) = crate::app() {
            app.tick_turn_stamps();
            app.tick_stall_notices();
            ticks.set((ticks.get() + 1) % 10);
            if ticks.get() == 0 {
                app.tick_availability();
            }
            crate::queue_strip::tick(&app);
            crate::triage::tick(&app);
        }
    });
    TURN_CLOCK.with(|t| *t.borrow_mut() = Some(timer));
}

pub(crate) fn initial(name: &str) -> SharedString {
    name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into()
}

/// Text for a one-line slot: runs of whitespace (newlines and tabs too)
/// become one space, since `overflow: elide` still draws every line.
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `host_offset_ms`: the row's Host clock minus this machine's, for the
/// wait in its availability line.
pub(crate) fn chat_row(row: &clarp_core::roster::AgentRow, depth: usize, selected: &str, host_offset_ms: i64) -> ChatRow {
    // A chat with no message yet says so in words (or shows its live status);
    // its folder is no subtitle (a Host's internal path read as noise, #910 VQ-22).
    let last = row.preview();
    let preview = if !last.is_empty() {
        one_line(&last)
    } else if !row.status_text.trim().is_empty() {
        one_line(&row.status_text)
    } else {
        // i18n: chat list, subtitle of a chat that has no messages yet
        clarp_core::tr!("No messages yet")
    };
    let activity = row_activity(row, clarp_core::availability::Clock::now(host_offset_ms));
    let mut chat = ChatRow {
        session: row.session.clone().into(),
        initial: initial(&row.name),
        name: row.name.clone().into(),
        stamp: row_stamp(row.busy, row.turn_started_at, row.last_activity).into(),
        preview: preview.into(),
        activity: activity.into(),
        depth: depth as i32,
        queued: queued_shown(&row.session, row.queue_count),
        queue_paused: row.queue_paused,
        busy: row.busy,
        unread: row.unread,
        muted: row.muted,
        selected: row.session == selected,
        jobs: row.background_job_count,
        sub_agents: row.sub_agent_count,
        children: row.running_children,
        host: row.host.clone().into(),
        moved: row.moved.clone().into(),
        ..ChatRow::default()
    };
    (chat.running_helpers, chat.running_processes) = running_work(&chat, 0);
    chat
}

/// The row's status line: why the agent cannot answer now (#918), else a
/// stalled turn's "Seems stuck" (#249), else a working agent's status.
pub(crate) fn row_activity(row: &clarp_core::roster::AgentRow, clock: clarp_core::availability::Clock) -> String {
    if let Some(line) = row.availability.as_ref().and_then(|a| clarp_core::availability::line(a, clock)) {
        line
    } else if row.stalled_since.is_some() {
        clarp_core::stall::row_status()
    } else if row.busy && !row.status_text.is_empty() {
        one_line(&row.status_text)
    } else {
        String::new()
    }
}

/// What an explorer row shows running: (sub-agents and helpers, background
/// processes). A helper is both a running child and its mirror job, so it
/// counts once; `nested` is the unfinished helpers listed under the row
/// (a finished one stays listed while its "helpers done" line is open).
pub(crate) fn running_work(chat: &ChatRow, nested: i32) -> (i32, i32) {
    let helpers = chat.sub_agents.max(chat.children).max(nested).max(0);
    (helpers, (chat.jobs - chat.sub_agents).max(0))
}

/// True when `markdown` already contains link syntax (Markdown `[text](url)`
/// or angle-bracket autolinks `<https://...>`, `<http://...>`, `<mailto:...>`).
fn has_markdown_link(markdown: &str) -> bool {
    markdown.contains("](")
        || markdown.contains("<https://")
        || markdown.contains("<http://")
        || markdown.contains("<mailto:")
}

/// Escapes angle brackets that Slint's strict Markdown parser rejects as
/// unsupported HTML tags (like `<agent>`, `<id>`, `<N>`), while preserving
/// autolinks (`<https://...>`, `<http://...>`, `<mailto:...>`) and Slint's
/// supported inline tags (`<u>`, `</u>`, `<span ...>`, `</span>`).
fn escape_unsupported_angle_tags(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len() + 8);
    let bytes = markdown.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &markdown[i..];
            let keep = rest.starts_with("<https://")
                || rest.starts_with("<http://")
                || rest.starts_with("<mailto:")
                || rest.starts_with("<u>")
                || rest.starts_with("</u>")
                || rest.starts_with("<span ")
                || rest.starts_with("<span>")
                || rest.starts_with("</span>");
            if !keep && let Some(close) = rest[1..].find('>') {
                let inner = &rest[1..1 + close];
                let looks_like_tag = !inner.is_empty()
                    && !inner.contains('\n')
                    && inner.as_bytes().first().is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/' || *b == b'!');
                if looks_like_tag {
                    out.push_str("\\<");
                    out.push_str(inner);
                    out.push_str("\\>");
                    i += close + 2;
                    continue;
                }
            }
        }
        let ch = markdown[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Inline Markdown as Slint styled text, together with whether the block has
/// no clickable links or active search highlights and can render directly as
/// a selectable read-only TextInput. Runs `linkify` / `literal_with_links` at
/// most once per block.
fn styled_and_plain(markdown: &str, literal: bool) -> (slint::StyledText, bool) {
    let plain_fallback = || slint::StyledText::from_plain_text(markdown);
    let parse = |m: &str| slint::StyledText::from_markdown(m).ok().map(|s| highlighted(m, &s).unwrap_or(s));
    let marking = HIGHLIGHT.with(|h| h.borrow().is_some());
    if literal {
        if marking {
            let m = clarp_engine::blocks::literal_markdown(markdown);
            return (parse(&m).unwrap_or_else(plain_fallback), false);
        }
        return match clarp_engine::blocks::literal_with_links(markdown) {
            Some(m) => (parse(&m).unwrap_or_else(plain_fallback), false),
            None => (plain_fallback(), true),
        };
    }
    let linked = clarp_engine::blocks::linkify(markdown);
    let has_links = linked != markdown || has_markdown_link(markdown);
    let plain = !marking && !has_links;
    let parsed = parse(&linked)
        .or_else(|| {
            let sanitized = escape_unsupported_angle_tags(&linked);
            (sanitized != linked).then(|| parse(&sanitized)).flatten()
        })
        .or_else(|| parse(markdown))
        .or_else(|| clarp_engine::blocks::literal_with_links(markdown).and_then(|m| parse(&m)))
        .unwrap_or_else(plain_fallback);
    (parsed, plain)
}

/// Inline Markdown as Slint styled text; plain text if Slint cannot parse it.
/// Bare web addresses are links, in literal text too (the user's own
/// words), so a click or a link hint opens them.
pub(crate) fn styled(markdown: &str, literal: bool) -> slint::StyledText {
    styled_and_plain(markdown, literal).0
}

/// The words the find bar marks in the rows being built, and the inline
/// HTML that marks them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Highlight {
    pub terms: Vec<String>,
    pub open: String,
    pub close: String,
}

thread_local! {
    static HIGHLIGHT: std::cell::RefCell<Option<Highlight>> = const { std::cell::RefCell::new(None) };
}

/// Builds with `highlight`'s words marked in the text `styled` makes.
pub(crate) fn with_highlight<R>(highlight: Option<&Highlight>, build: impl FnOnce() -> R) -> R {
    let before = HIGHLIGHT.with(|h| std::mem::replace(&mut *h.borrow_mut(), highlight.cloned()));
    let built = build();
    HIGHLIGHT.with(|h| *h.borrow_mut() = before);
    built
}

/// `markdown` (parsed as `parsed`) with the find bar's words marked; None
/// when none are, or when marking would change what the text says.
fn highlighted(markdown: &str, parsed: &slint::StyledText) -> Option<slint::StyledText> {
    let highlight = HIGHLIGHT.with(|h| h.borrow().clone())?;
    let marked = clarp_core::chat_find::highlight_markdown(markdown, &highlight.terms, &highlight.open, &highlight.close);
    if marked == markdown {
        return None;
    }
    let styled = slint::StyledText::from_markdown(&marked).ok()?;
    use i_slint_core::styled_text::get_raw_text;
    (get_raw_text(&styled) == get_raw_text(parsed)).then_some(styled)
}

/// Positions in the original monospace lines, measured in the same font by Slint.
fn code_marks(text: &str) -> ModelRc<crate::CodeMark> {
    HIGHLIGHT.with_borrow(|highlight| {
        let Some(mark) = highlight else { return ModelRc::default() };
        let mut marks = Vec::new();
        for (line_index, line) in text.split('\n').enumerate() {
            for range in clarp_core::chat_find::ranges(line, &mark.terms) {
                marks.push(crate::CodeMark {
                    line_index: line_index as i32,
                    prefix: line[..range.start].into(),
                    matched: line[range].into(),
                });
            }
        }
        ModelRc::new(VecModel::from(marks))
    })
}

/// True when a prose, heading, or quote block has no clickable links or active
/// search highlights and can render directly as a selectable read-only TextInput.
fn is_plain_block(markdown: &str, literal: bool) -> bool {
    if HIGHLIGHT.with(|h| h.borrow().is_some()) {
        return false;
    }
    if literal {
        return clarp_engine::blocks::literal_with_links(markdown).is_none();
    }
    !has_markdown_link(markdown) && clarp_engine::blocks::linkify(markdown) == markdown
}

/// True when `line` starts with a bullet or numbered list marker.
fn is_list_item_text(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("• ")
        || trimmed.starts_with("◦ ")
        || trimmed.starts_with("▪ ")
        || trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
    {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && trimmed[digits..].starts_with(". ")
}

/// Merges consecutive plain selectable prose blocks into a single multi-line
/// `MessageBlock` so mouse drag-selection flows smoothly across paragraphs and
/// list items instead of stopping at each block boundary.
pub(crate) fn coalesce_plain_prose(blocks: Vec<MessageBlock>) -> Vec<MessageBlock> {
    let mut out: Vec<MessageBlock> = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.kind == "prose" && block.plain {
            if let Some(prev) = out.last_mut() {
                if prev.kind == "prose" && prev.plain {
                    let prev_last = prev
                        .text
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("");
                    let sep = if is_list_item_text(prev_last) && is_list_item_text(block.text.as_str()) {
                        "\n"
                    } else {
                        "\n\n"
                    };
                    let mut combined = String::with_capacity(prev.text.len() + sep.len() + block.text.len());
                    combined.push_str(prev.text.as_str());
                    combined.push_str(sep);
                    combined.push_str(block.text.as_str());
                    prev.text = combined.into();
                    continue;
                }
            }
        }
        out.push(block);
    }
    out
}

pub(crate) fn message_block(block: &clarp_engine::blocks::Block, literal: bool) -> MessageBlock {
    use clarp_engine::blocks::Block;
    use i_slint_core::styled_text::get_raw_text;
    let empty = || ModelRc::<TableRow>::default();
    match block {
        Block::Prose(markdown) => {
            let (parsed, plain) = styled_and_plain(markdown, literal);
            let raw = get_raw_text(&parsed).into_owned();
            MessageBlock {
                kind: "prose".into(),
                styled: parsed,
                text: raw.into(),
                plain,
                level: 0,
                rows: empty(),
                ..MessageBlock::default()
            }
        }
        Block::Heading { level, markdown } => {
            let parsed = styled(&format!("**{markdown}**"), false);
            let plain = is_plain_block(markdown, false);
            let raw = get_raw_text(&parsed).into_owned();
            MessageBlock {
                kind: "heading".into(),
                styled: parsed,
                text: raw.into(),
                plain,
                level: i32::from(*level),
                rows: empty(),
                ..MessageBlock::default()
            }
        }
        Block::Code { language, text } => MessageBlock {
            kind: "code".into(),
            code_marks: code_marks(text),
            styled: slint::StyledText::default(),
            text: text.clone().into(),
            plain: true,
            language: language_name(language).into(),
            level: 0,
            rows: empty(),
            ..MessageBlock::default()
        },
        Block::Quote(markdown) => {
            let (parsed, plain) = styled_and_plain(markdown, false);
            let raw = get_raw_text(&parsed).into_owned();
            MessageBlock {
                kind: "quote".into(),
                styled: parsed,
                text: raw.into(),
                plain,
                level: 0,
                rows: empty(),
                ..MessageBlock::default()
            }
        }
        Block::Table { rows, source } => {
            let columns = table_columns(rows);
            MessageBlock {
                kind: "table".into(),
                table_chars: columns.iter().sum(),
                columns: ModelRc::new(VecModel::from(columns)),
                source: source.as_str().into(),
                styled: slint::StyledText::default(),
                text: SharedString::new(),
                level: 0,
                rows: ModelRc::new(VecModel::from(
                    rows.iter()
                        .enumerate()
                        .map(|(index, cells)| TableRow {
                            cells: ModelRc::new(VecModel::from(cells.iter().map(|c| styled(c, false)).collect::<Vec<_>>())),
                            header: index == 0,
                        })
                        .collect::<Vec<_>>(),
                )),
                ..MessageBlock::default()
            }
        }
        Block::Rule => MessageBlock { kind: "rule".into(), styled: slint::StyledText::default(), text: SharedString::new(), level: 0, rows: empty(), ..MessageBlock::default() },
    }
}

/// A code fence's tag as its header names it: "python" is Python, "sh"
/// Shell, an unknown tag gets a capital letter; "" for none (the header
/// then says Code).
pub(crate) fn language_name(tag: &str) -> String {
    let tag = tag.split(|c: char| c.is_whitespace() || c == ',' || c == '{').next().unwrap_or_default().trim();
    let known = match tag.to_ascii_lowercase().as_str() {
        "py" | "python" | "python3" => "Python",
        "swift" => "Swift",
        "sh" | "shell" | "console" | "shellsession" => "Shell",
        "bash" => "Bash",
        "zsh" => "Zsh",
        "fish" => "Fish",
        "ps" | "ps1" | "powershell" | "pwsh" => "PowerShell",
        "js" | "javascript" | "mjs" | "cjs" => "JavaScript",
        "jsx" => "JSX",
        "ts" | "typescript" => "TypeScript",
        "tsx" => "TSX",
        "rs" | "rust" => "Rust",
        "go" | "golang" => "Go",
        "kt" | "kotlin" | "kts" => "Kotlin",
        "java" => "Java",
        "c" | "h" => "C",
        "cpp" | "c++" | "cc" | "cxx" | "hpp" => "C++",
        "cs" | "csharp" | "c#" => "C#",
        "fs" | "fsharp" | "f#" => "F#",
        "objc" | "objective-c" => "Objective-C",
        "rb" | "ruby" => "Ruby",
        "php" => "PHP",
        "json" | "jsonc" | "json5" => "JSON",
        "jsonl" | "ndjson" => "JSON Lines",
        "yaml" | "yml" => "YAML",
        "toml" => "TOML",
        "xml" => "XML",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "scss" => "SCSS",
        "sql" => "SQL",
        "md" | "markdown" => "Markdown",
        "diff" | "patch" => "Diff",
        "dockerfile" | "docker" => "Dockerfile",
        "makefile" | "make" => "Makefile",
        "graphql" | "gql" => "GraphQL",
        "lua" => "Lua",
        "r" => "R",
        "dart" => "Dart",
        "scala" => "Scala",
        "svelte" => "Svelte",
        "vue" => "Vue",
        "slint" => "Slint",
        "nix" => "Nix",
        "ini" => "INI",
        "csv" => "CSV",
        "text" | "txt" | "plaintext" | "plain" => "Text",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    let mut chars = tag.chars();
    chars.next().map_or(String::new(), |first| first.to_uppercase().chain(chars).collect())
}

/// The characters each column of a table needs: its widest cell's longest
/// word, or the cell's whole text up to `ROOM` (a longer cell wraps), and
/// at most `CAP` (a longer word breaks). At least 3.
pub(crate) fn table_columns(rows: &[Vec<String>]) -> Vec<i32> {
    const ROOM: usize = 24;
    const CAP: usize = 32;
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    (0..count)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| {
                    let word = cell.split_whitespace().map(|w| w.chars().count()).max().unwrap_or(0);
                    word.max(cell.chars().count().min(ROOM)).clamp(3, CAP)
                })
                .max()
                .unwrap_or(3) as i32
        })
        .collect()
}

/// Only web and mail links open, in the desktop's browser; tests record
/// them to `CLARP_TEST_OPEN_URL` instead.
pub(crate) fn open_link(url: &str) {
    open_url(url, false);
}

/// An HTML artifact's loopback page, in a browser window of its own (see
/// `platform::opener`): a tab in the browser's last window could take the
/// compositor, and Clarp with it, to another workspace.
pub(crate) fn open_page(url: &str) {
    open_url(url, true);
}

fn open_url(url: &str, own_window: bool) {
    let openable = url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:");
    if !openable {
        eprintln!("clarp-slint: not opening {url}: only web and mail links open");
        return;
    }
    // Settings → Opening links: copy the address instead.
    let copy = crate::app().is_some_and(|app| app.engine.try_borrow().is_ok_and(|e| clarp_core::prefs::choice_of(e.settings(), "linkopen") == "copy"));
    if copy {
        if let Err(error) = crate::platform::clipboard::copy(url) {
            eprintln!("clarp-slint: could not copy {url}: {error}");
        }
        return;
    }
    // Empty: open for real (the artifact-open check runs a fake browser).
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(path) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let written = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| writeln!(f, "{url}"));
        if let Err(error) = written {
            eprintln!("clarp-slint: could not record {url}: {error}");
        }
        return;
    }
    crate::platform::opener::open(url, own_window);
}

const ATTACHMENT_THUMB_CAP: usize = 32;
type AttachmentThumbKey = (String, u128, u64);

thread_local! {
    static ATTACHMENT_THUMBS: std::cell::RefCell<crate::model_sync::LruCache<AttachmentThumbKey, slint::Image>> =
        std::cell::RefCell::new(crate::model_sync::LruCache::new(ATTACHMENT_THUMB_CAP));
}

/// Drops cached composer attachment thumbnails when the window is hidden or occluded.
pub(crate) fn trim_caches() {
    ATTACHMENT_THUMBS.with(|cache| cache.borrow_mut().clear());
}

/// Loads and caches a composer image attachment thumbnail by `(path, mtime, size)`
/// so repeated composer refreshes never re-decode the image from disk on the UI thread.
fn cached_attachment_thumbnail(local: &str) -> slint::Image {
    let path = std::path::Path::new(local);
    let stamp = std::fs::metadata(path).ok().map(|m| {
        let modified = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        (modified, m.len())
    });
    let Some((modified, len)) = stamp else {
        eprintln!("clarp-slint: no thumbnail for {local}");
        return slint::Image::default();
    };
    let key = (local.to_owned(), modified, len);
    ATTACHMENT_THUMBS.with(|cache| {
        cache.borrow_mut().get_or_insert_with(key, || {
            slint::Image::load_from_path(path).unwrap_or_else(|_| {
                eprintln!("clarp-slint: no thumbnail for {local}");
                slint::Image::default()
            })
        })
    })
}

/// A composer chip; images show a thumbnail of the local file.
pub(crate) fn attachment(value: &serde_json::Value) -> Attachment {
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
    let local = if !text("local_source").is_empty() {
        text("local_source")
    } else if value.get("local").and_then(serde_json::Value::as_bool) == Some(true) {
        text("path")
    } else {
        String::new()
    };
    let thumbnail = if text("content_type").starts_with("image/") && !local.is_empty() {
        cached_attachment_thumbnail(&local)
    } else {
        slint::Image::default()
    };
    let status = text("status");
    Attachment {
        id: text("id").into(),
        name: if text("name").is_empty() { "file".into() } else { text("name").into() },
        status: if status.is_empty() { "ready".into() } else { status.into() },
        thumbnail,
    }
}

/// Picks files to attach to the open chat. The chooser is the desktop's
/// portal dialog, opened off the UI thread; `CLARP_TEST_ATTACH_FILE` names
/// the file instead, so checks never open a chooser.
pub(crate) fn choose_attachment(session: String) {
    use crate::{app, pump_now};
    if session.is_empty() {
        return;
    }
    let attach = move |paths: Vec<std::path::PathBuf>| {
        let Some(app) = app() else { return };
        for path in paths {
            app.engine.borrow_mut().attach_file(&session, &path);
        }
        pump_now(&app);
    };
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(path) = std::env::var_os("CLARP_TEST_ATTACH_FILE") {
        attach(vec![path.into()]);
        return;
    }
    let spawned = std::thread::Builder::new().name("attach-dialog".into()).spawn(move || {
        // i18n: composer, title of the system file dialog for attaching files (imperative)
        let title = clarp_core::tr!("Attach files");
        let chosen = rfd::FileDialog::new().set_title(title).pick_files().unwrap_or_default();
        if chosen.is_empty() {
            return;
        }
        if let Err(error) = slint::invoke_from_event_loop(move || attach(chosen)) {
            eprintln!("clarp-slint: dropped the chosen files: {error}");
        }
    });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot open the attach dialog: {error}");
    }
}

/// Brings the transcript model to `rows` touching only what changed: the
/// rows kept at the start and end are updated in place (and only when their
/// source differs), so streaming does not rebuild the list and an older page
/// is inserted above rather than replacing everything.
/// A shown row's source: the presented row, whether it is open, its
/// artifacts' ids and revisions, and its place: the key the list keeps it
/// by (its id, a live item's key, or for a durable row that took over
/// live items the key of the row whose place it took).
pub(crate) type Shown = (PresentedRow, bool, String, String);

thread_local! {
    /// Rows the transcripts updated in place and inserted, since start.
    static SYNC_STATS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// (updated in place, inserted) rows across the transcripts so far.
pub(crate) fn sync_stats() -> (usize, usize) {
    SYNC_STATS.with(std::cell::Cell::get)
}

/// Records an in-place row update performed on the fast live-streaming path.
pub(crate) fn record_in_place_update() {
    SYNC_STATS.with(|s| s.set((s.get().0 + 1, s.get().1)));
}

/// Synchronizes `old`'s backing `VecModel<MessageBlock>` in place from `new`
/// so streaming token updates touch only the growing tail block and keep
/// earlier paragraph, code, table, and image widgets alive without teardown.
pub(crate) fn reuse_message_blocks(old: &ModelRc<MessageBlock>, new: &mut ModelRc<MessageBlock>) -> bool {
    crate::model_sync::reuse_nested_model_rc_with(old, new, |old_b, new_b| {
        if old_b.kind != new_b.kind {
            return false;
        }
        let mut nested = false;
        nested |= crate::model_sync::reuse_nested_model_rc(&old_b.code_marks, &mut new_b.code_marks);
        nested |= crate::model_sync::reuse_nested_model_rc(&old_b.images, &mut new_b.images);
        nested |= crate::model_sync::reuse_nested_model_rc(&old_b.columns, &mut new_b.columns);
        nested |= crate::model_sync::reuse_nested_model_rc_with(&old_b.rows, &mut new_b.rows, |old_r, new_r| {
            crate::model_sync::reuse_nested_model_rc(&old_r.cells, &mut new_r.cells)
        });
        nested
    })
}

/// Preserves existing nested `ModelRc` handles on a `MessageRow` (`blocks`,
/// `tools`, `cells`, `live.lines`, `live.letters`, `error.actions`), diffing
/// their backing `VecModel`s in place. Returns `true` if any nested model
/// changed.
pub(crate) fn reuse_message_row_models(old: &MessageRow, new: &mut MessageRow) -> bool {
    let mut changed = false;
    changed |= reuse_message_blocks(&old.blocks, &mut new.blocks);
    changed |= crate::model_sync::reuse_nested_model_rc(&old.tools, &mut new.tools);
    changed |= crate::model_sync::reuse_nested_model_rc_with(&old.cells, &mut new.cells, |old_c, new_c| {
        crate::model_sync::reuse_nested_model_rc(&old_c.lines, &mut new_c.lines)
    });
    changed |= crate::model_sync::reuse_nested_model_rc(&old.live.lines, &mut new.live.lines);
    changed |= crate::model_sync::reuse_nested_model_rc(&old.live.letters, &mut new.live.letters);
    changed |= crate::model_sync::reuse_nested_model_rc(&old.error.actions, &mut new.error.actions);
    changed
}

/// What it did: rows (removed, inserted, updated in place), invoking
/// `on_in_place_nested` for any row whose nested `VecModel` mutated in place
/// so `HeightBook` can re-measure its height even when scalar fields stayed equal.
pub(crate) fn sync_rows(
    model: &VecModel<MessageRow>,
    shown: &mut Vec<Shown>,
    fresh: Vec<Shown>,
    rows: Vec<MessageRow>,
    mut on_in_place_nested: impl FnMut(&str),
) -> (usize, usize, usize) {
    use slint::Model;
    let prefix = shown.iter().zip(&fresh).take_while(|(a, b)| a.3 == b.3).count();
    let most = shown.len().min(fresh.len()) - prefix;
    let suffix = shown.iter().rev().zip(fresh.iter().rev()).take(most).take_while(|(a, b)| a.3 == b.3).count();
    let mut rows: Vec<Option<MessageRow>> = rows.into_iter().map(Some).collect();
    let mut updated = 0;
    for index in (0..prefix).chain(fresh.len() - suffix..fresh.len()) {
        let old = if index < prefix { index } else { index + shown.len() - fresh.len() };
        if shown[old] != fresh[index] {
            updated += 1;
            let mut next = rows[index].take().expect("each row is used once");
            if let Some(prev) = model.row_data(old)
                && prev.id == next.id
            {
                let nested_changed = reuse_message_row_models(&prev, &mut next);
                if nested_changed && prev == next {
                    on_in_place_nested(next.id.as_str());
                }
            }
            model.set_row_data(old, next);
            record_in_place_update();
        }
    }
    let (old_middle, new_middle) = (shown.len() - prefix - suffix, fresh.len() - prefix - suffix);
    for _ in 0..old_middle {
        model.remove(prefix);
    }
    for (offset, row) in rows[prefix..prefix + new_middle].iter_mut().enumerate() {
        model.insert(prefix + offset, row.take().expect("each row is used once"));
        SYNC_STATS.with(|s| s.set((s.get().0, s.get().1 + 1)));
    }
    *shown = fresh;
    (old_middle, new_middle, updated)
}

pub(crate) fn tool_row(tool: &serde_json::Value) -> ToolRow {
    let text = |key: &str| tool.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
    let first = |keys: &[&str], fallback: &str| {
        keys.iter().map(|k| text(k)).find(|v| !v.is_empty()).unwrap_or_else(|| fallback.to_owned())
    };
    let mut detail = Vec::new();
    if !text("command").is_empty() {
        detail.push(text("command"));
    } else if let Some(input) = tool.get("input") {
        detail.push(input.as_str().map_or_else(|| serde_json::to_string_pretty(input).unwrap_or_default(), str::to_owned));
    }
    // A refused tool's result reads as its reason, without the tags.
    let result = text("result");
    if !result.is_empty() {
        detail.push(clarp_core::live_present::refusal(&result).unwrap_or(result));
    }
    ToolRow {
        name: first(&["name", "action"], "Tool").into(),
        summary: first(&["summary", "description", "file_path"], "").into(),
        status: first(&["status"], "recorded").into(),
        detail: detail.join("\n\n").into(),
        ..ToolRow::default()
    }
}

/// How long a message of one's own may stay unsent before its bubble says
/// so ("Sending…"): the iPhone's 1.75 s (clarp-ios 7bdc0d3). Most sends are
/// confirmed well within it: the bubble is drawn at its final size straight
/// away instead of with a status line that is gone a moment later. A send
/// that will not be confirmed shows at once: the desktop never retries one
/// by itself, so that is a failed send ("Not delivered", on an error or the
/// delivery timeout).
pub(crate) const SEND_STATUS_GRACE: std::time::Duration = std::time::Duration::from_millis(1750);

/// Queued-turn labels (the composer's line, the explorer's and overview's
/// counts) wait the same grace period before a rise shows: a send queued
/// behind a turn is most often taken at once. A fall shows at once, and a
/// chat's count is shown as it is the first time it is seen.
#[derive(Default)]
pub(crate) struct QueueGrace {
    /// Session → the count shown, and since when a higher one has waited.
    shown: std::collections::HashMap<String, (i32, Option<std::time::Instant>)>,
}

impl QueueGrace {
    /// The count to show for `actual` at `now`, and how long until a rise
    /// still waiting is due (to look again then).
    pub(crate) fn shown(&mut self, session: &str, actual: i32, now: std::time::Instant) -> (i32, Option<std::time::Duration>) {
        let entry = self.shown.entry(session.to_owned()).or_insert((actual, None));
        if actual <= entry.0 {
            *entry = (actual, None);
            return (actual, None);
        }
        let since = *entry.1.get_or_insert(now);
        match send_status_due(now.duration_since(since)) {
            Ok(()) => {
                *entry = (actual, None);
                (actual, None)
            }
            Err(left) => (entry.0, Some(left)),
        }
    }
}

thread_local! {
    static QUEUE_GRACE: std::cell::RefCell<QueueGrace> = std::cell::RefCell::default();
    /// Sessions with a refresh already set for a waiting rise.
    static QUEUE_DUE: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::default();
}

/// The queued-turn count `session`'s labels show (`QueueGrace`); a rise
/// still waiting brings the labels up to date once it is due.
pub(crate) fn queued_shown(session: &str, actual: i32) -> i32 {
    let (shown, wait) = QUEUE_GRACE.with(|g| g.borrow_mut().shown(session, actual, std::time::Instant::now()));
    if let Some(left) = wait
        && QUEUE_DUE.with(|d| d.borrow_mut().insert(session.to_owned()))
    {
        let session = session.to_owned();
        slint::Timer::single_shot(left + std::time::Duration::from_millis(10), move || {
            QUEUE_DUE.with(|d| d.borrow_mut().remove(&session));
            if let Some(app) = crate::app() {
                app.refresh(&[clarp_engine::Change::Roster, clarp_engine::Change::Composer(session)]);
            }
        });
    }
    shown
}

/// Whether an unsent message's status is due after `pending_for`, or how
/// long until it is.
pub(crate) fn send_status_due(pending_for: std::time::Duration) -> Result<(), std::time::Duration> {
    if pending_for >= SEND_STATUS_GRACE { Ok(()) } else { Err(SEND_STATUS_GRACE - pending_for) }
}

/// "HH:MM" in local time for an RFC 3339 stamp.
pub(crate) fn message_stamp(timestamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

pub(crate) fn message_row(
    row: &clarp_core::presentation::PresentedRow,
    always_show_tools: bool,
    expanded: &std::collections::HashSet<String>,
    session: &str,
    image_host: Option<&str>,
) -> MessageRow {
    let m = &row.message;
    // A row the Host writes itself (role "system", e.g. "Now on Codex ·
    // GPT-5.5. The conversation came along." after a backend move) reads as
    // a quiet line, not as the agent's reply. Notices that only carry origin
    // "system" (a failed turn) stay as they are, so a failure stays loud,
    // except a turn whose process was ended from outside (`failure_kind`
    // `ended_from_outside`, contract 191): that is no fault of the tool or
    // the agent, so it reads as the Host's quiet line too.
    // A failure the Host explains (`turn_error_explained`) is its card.
    let author = if row.activity {
        "activity"
    } else if m.turn_error.is_some() && m.role != "user" && !m.automated {
        "error"
    } else if m.role == "user" {
        "user"
    } else if m.role == "system" || m.failure_kind == clarp_core::protocol::ENDED_FROM_OUTSIDE {
        "system"
    } else {
        "assistant"
    };
    // A reply is only ever its written form: a row whose voice markup was
    // all there was shows nothing rather than the tags.
    let text = if row.body.is_empty() && !row.activity && author == "user" { m.text.clone() } else { row.body.clone() };
    // A reply that holds a spoken part shows it as a quiet summary line
    // above its written part (#823); spoken only, its words are its text.
    let (spoken, text) = if author == "assistant" && clarp_core::text::carries_speech(&m.text) {
        clarp_core::text::reply_parts(&m.text, m.kind == "live")
    } else {
        (String::new(), text)
    };
    let receipt = if author == "user" { receipt_row(m) } else { None };
    // Another agent's message folds to one line until opened by its key
    // (a resolved decision is its receipt instead).
    let prompt = if author == "user" && receipt.is_none() { clarp_core::agent_prompt::of(m) } else { None };
    let prompt_open = prompt.as_ref().is_some_and(|p| prompt_open(expanded, &p.key));
    // The user's own words stay literal; replies and opened prompts are
    // Markdown. A resolved decision is its receipt, never the Host's prompt.
    let blocks = match &prompt {
        _ if receipt.is_some() => Vec::new(),
        // The card draws the sentence; the raw words wait in its Details.
        _ if author == "error" => Vec::new(),
        Some(_) if !prompt_open => Vec::new(),
        None if author == "user" => vec![clarp_engine::blocks::Block::Prose(text.clone())],
        _ => clarp_engine::blocks::blocks(&text),
    };
    let count = (row.activity_count as usize).max(row.tools.len()).max(row.display_cells.len());
    let has_activity = !row.activity && count > 0;
    let inline = always_show_tools || row.activity_inline;
    let label = if !has_activity || inline {
        String::new()
    } else if !row.group_label.is_empty() {
        row.group_label.clone()
    } else if !row.activity_label.is_empty() {
        row.activity_label.clone()
    } else {
        // i18n: chat, label of a group of tool calls in the transcript; {n} is how many
        clarp_core::tr!("{n} tool call" | "{n} tool calls" % count)
    };
    // A group is keyed by its first member (presentation `toggle_group`).
    let group_id = if row.group_label.is_empty() { String::new() } else { m.id.clone() };
    let open = has_activity && (inline || if group_id.is_empty() { expanded.contains(&m.id) } else { row.group_expanded });
    let literal = author == "user" && prompt.is_none();
    let raw_shown: Vec<crate::MessageBlock> = blocks.iter()
        .flat_map(|b| crate::artifacts_view::with_images(b, literal, session, image_host))
        .collect();
    let raw_block_count = raw_shown.len();
    let mut shown = coalesce_plain_prose(raw_shown);
    // Image blocks the keyboard reaches (J/K) and enlarges: not the
    // web's, which are never fetched.
    for (index, block) in shown.iter_mut().enumerate() {
        if block.kind == "images" && slint::Model::iter(&block.images).any(|i| !i.foreign) {
            block.key = crate::artifacts_view::image_key(&m.id, index).into();
        }
    }
    let has_rich_text = shown.iter().any(|b| matches!(b.kind.as_str(), "prose" | "heading" | "quote") && !b.plain);
    let can_open_panel = author == "assistant"
        && (raw_block_count > 1
            || text.len() > 280
            || shown.iter().any(|b| matches!(b.kind.as_str(), "code" | "table")));
    MessageRow {
        id: m.id.clone().into(),
        author: author.into(),
        spoken: spoken.into(),
        blocks: ModelRc::new(VecModel::from(shown)),
        has_rich_text,
        can_open_panel,
        stamp: message_stamp(&m.timestamp).into(),
        meta: SharedString::new(),
        pending: m.pending,
        // The pane decides once the grace period has passed.
        status_due: false,
        failed: m.delivery_failed,
        failure: m.delivery_error.as_str().into(),
        // A Stop withdrew this send before handoff (F4); never shown on a
        // send this client still has pending or failed.
        stopped: m.send_state == "stopped" && !m.pending && !m.delivery_failed,
        activity_label: label.into(),
        group_id: group_id.into(),
        expanded: open,
        tools: {
            let tools: Vec<ToolRow> = row.tools.iter().filter(|t| crate::cells_view::shows_tool(row, t)).map(tool_row).collect();
            if tools.is_empty() { ModelRc::default() } else { ModelRc::new(VecModel::from(tools)) }
        },
        cells: {
            let cells = crate::cells_view::cells(row);
            if cells.is_empty() { ModelRc::default() } else { ModelRc::new(VecModel::from(cells)) }
        },
        artifacts: ModelRc::default(),
        live: crate::LiveRow::default(),
        receipt: receipt.unwrap_or_default(),
        prompt: prompt.map_or_else(crate::PromptRow::default, |p| crate::PromptRow {
            initial: p.sender.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
            key: p.key.into(),
            sender: p.sender.into(),
            line: p.line.into(),
            expanded: prompt_open,
        }),
        // The pane fills in Show work (Conversation view, #702).
        work_key: SharedString::new(),
        work_open: false,
        // The pane puts the rows of opened work in one box (#727).
        work_box: SharedString::new(),
        // The pane fills in the count, the buttons and their state.
        error: m.turn_error.as_ref().map(crate::turn_error_view::card).unwrap_or_default(),
    }
}

/// The receipt a resolved-decision prompt shows as (its agent, kind and
/// whether its card is in the chat are the pane's to fill in).
pub(crate) fn receipt_row(m: &clarp_core::protocol::Message) -> Option<crate::ReceiptRow> {
    let receipt = clarp_core::decision_receipt::parse(&m.text)?;
    let kind = if matches!(receipt.outcome, clarp_core::decision_receipt::Outcome::Answered(_)) { "QUESTION" } else { "DECISION" };
    Some(crate::ReceiptRow {
        key: receipt_key(&m.id).into(),
        question: receipt.question.into(),
        mark: receipt.outcome.mark().into(),
        outcome: receipt.outcome.label().into(),
        tone: receipt.outcome.tone().into(),
        kind: kind.into(),
        agent: SharedString::new(),
        artifact_id: receipt.artifact_id.into(),
        linked: false,
    })
}

/// A receipt's key: J/K and link hints reach it by its message.
pub(crate) fn receipt_key(message_id: &str) -> String {
    format!("receipt:{message_id}")
}

/// What a cached row was built from: an equal source builds an equal row.
#[derive(PartialEq)]
struct RowSource {
    row: PresentedRow,
    always: bool,
    open: bool,
    /// Another agent's prompt is open (by its key).
    prompt_open: bool,
    /// Rows with images are built again when a picture lands.
    pictures: Option<u64>,
    /// The find bar's words marked in it.
    highlight: Option<Highlight>,
}

/// Each transcript row as `message_row` built it (Markdown blocks, styled
/// text, tools and cells), kept per message id while its presented source
/// is unchanged, so an update re-parses only the rows that changed: a
/// streamed reply's tick rebuilds one row, not the whole chat.
#[derive(Default)]
pub(crate) struct RowCache {
    rows: std::collections::HashMap<String, (RowSource, MessageRow)>,
    image_host: Option<String>,
    /// Live item rows (docs/live-items.md): key → the entry's signature
    /// (revision, status, revealed text, …) and the row built from it.
    live: std::collections::HashMap<String, (String, MessageRow)>,
    /// Rows built (not reused) so far.
    pub(crate) built: u64,
}

impl RowCache {
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.live.clear();
    }

    /// A live item's row, built again only when its signature changed (a
    /// streaming message's blocks then come from the committed-block cache,
    /// so only its tail is parsed).
    pub(crate) fn live_row(&mut self, entry: &clarp_core::live_present::Entry) -> MessageRow {
        let signature = crate::live_view::signature(entry);
        if let Some((seen, row)) = self.live.get(&entry.key)
            && *seen == signature
        {
            return row.clone();
        }
        self.built += 1;
        let row = crate::live_view::row(entry, crate::live_view::cached_blocks(entry));
        self.live.insert(entry.key.clone(), (signature, row.clone()));
        row
    }

    /// Drops live rows no longer shown.
    pub(crate) fn keep_live(&mut self, keys: &std::collections::HashSet<&str>) {
        self.live.retain(|key, _| keys.contains(key.as_str()));
    }

    /// `highlight`: the find bar's words, marked in the rows in its set.
    pub(crate) fn rows(
        &mut self,
        presented: &[PresentedRow],
        always: bool,
        expanded: &std::collections::HashSet<String>,
        session: &str,
        image_host: Option<&str>,
        highlight: Option<(&Highlight, &std::collections::HashSet<String>)>,
    ) -> Vec<MessageRow> {
        if self.image_host.as_deref() != image_host {
            self.rows.clear();
            self.image_host = image_host.map(str::to_owned);
        }
        let pictures = crate::artifacts_view::pictures_landed();
        let mut kept = std::collections::HashMap::with_capacity(presented.len());
        let rows = presented
            .iter()
            .map(|row| {
                let id_str = row.message.id.as_str();
                let open = expanded.contains(id_str);
                let prompt_open = row.message.origin == "agent" && prompt_open(expanded, &clarp_core::agent_prompt::key(id_str));
                let marked = highlight.filter(|(_, ids)| ids.contains(id_str)).map(|(h, _)| h);
                let reused = self.rows.remove_entry(id_str).filter(|(_, (source, _))| {
                    source.always == always
                        && source.open == open
                        && source.prompt_open == prompt_open
                        && source.pictures.is_none_or(|p| p == pictures)
                        && source.highlight.as_ref() == marked
                        && source.row == *row
                });
                let (id, (source, shown)) = reused.unwrap_or_else(|| {
                    self.built += 1;
                    let shown = with_highlight(marked, || message_row(row, always, expanded, session, image_host));
                    let images = slint::Model::iter(&shown.blocks).any(|b| b.kind == "images");
                    (
                        id_str.to_owned(),
                        (RowSource { row: row.clone(), always, open, prompt_open, pictures: images.then_some(pictures), highlight: marked.cloned() }, shown),
                    )
                });
                let copy = shown.clone();
                kept.insert(id, (source, shown));
                copy
            })
            .collect();
        self.rows = kept;
        rows
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_table_column_is_as_wide_as_its_widest_cell_needs() {
        let row = |cells: &[&str]| cells.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>();
        let rows = vec![row(&["Id", "Description", "x"]), row(&["1", "a long sentence that goes on well past the room a cell has", "y"]), row(&["2"])];
        // The long cell wraps at its room; a short column keeps 3.
        assert_eq!(super::table_columns(&rows), vec![3, 24, 3]);
        let url = row(&["https://example.com/a/very/long/path/that/does/not/break/anywhere"]);
        assert_eq!(super::table_columns(&[url]), vec![32]);
        assert!(super::table_columns(&[]).is_empty());
    }

    #[test]
    fn a_code_fence_tag_reads_as_its_language() {
        assert_eq!(super::language_name("python"), "Python");
        assert_eq!(super::language_name("sh"), "Shell");
        assert_eq!(super::language_name("JSON"), "JSON");
        assert_eq!(super::language_name("rust ignore"), "Rust");
        assert_eq!(super::language_name("elixir"), "Elixir");
        assert_eq!(super::language_name(""), "");
    }



    /// The explorer's preview and activity lines are one line each: a helper
    /// running a multi-line command must not spill over the next chat.
    #[test]
    fn an_unsent_message_says_so_only_after_the_grace_period() {
        use std::time::Duration;
        assert_eq!(super::send_status_due(Duration::ZERO), Err(super::SEND_STATUS_GRACE));
        assert_eq!(super::send_status_due(Duration::from_millis(1000)), Err(super::SEND_STATUS_GRACE - Duration::from_millis(1000)));
        assert_eq!(super::send_status_due(super::SEND_STATUS_GRACE), Ok(()));
        assert_eq!(super::send_status_due(Duration::from_secs(5)), Ok(()));
    }

    #[test]
    fn a_queued_count_rises_only_after_the_grace_period_and_falls_at_once() {
        use std::time::{Duration, Instant};
        let mut grace = super::QueueGrace::default();
        let start = Instant::now();
        assert_eq!(grace.shown("a", 2, start), (2, None), "a chat's count first seen shows as it is");
        assert_eq!(grace.shown("a", 3, start), (2, Some(super::SEND_STATUS_GRACE)), "a rise waits");
        let later = start + Duration::from_millis(1000);
        assert_eq!(grace.shown("a", 3, later), (2, Some(super::SEND_STATUS_GRACE - Duration::from_millis(1000))));
        assert_eq!(grace.shown("a", 3, start + super::SEND_STATUS_GRACE), (3, None), "and shows once due");
        assert_eq!(grace.shown("a", 0, start + super::SEND_STATUS_GRACE), (0, None), "a fall shows at once");
        assert_eq!(grace.shown("a", 1, start + Duration::from_secs(10)), (0, Some(super::SEND_STATUS_GRACE)), "a new rise waits again");
        assert_eq!(grace.shown("a", 0, start + Duration::from_secs(11)), (0, None), "taken within the grace period: never shown");
    }

    #[test]
    fn explorer_lines_stay_on_one_line() {
        let row = clarp_core::roster::AgentRow {
            session: "jasper".into(),
            name: "Jasper".into(),
            busy: true,
            status_text: "helper: python3 - <<'EOF'\np = 'core/tests/x.rs'\n\tassert_eq!(a, b)".into(),
            last_message: "First line\n\nsecond line".into(),
            ..Default::default()
        };
        let chat = super::chat_row(&row, 0, "", 0);
        assert_eq!(chat.activity.as_str(), "helper: python3 - <<'EOF' p = 'core/tests/x.rs' assert_eq!(a, b)");
        assert_eq!(chat.preview.as_str(), "First line second line");
        let quiet = clarp_core::roster::AgentRow { working_directory: "/state/ws".into(), ..Default::default() };
        assert_eq!(super::chat_row(&quiet, 0, "", 0).preview.as_str(), "No messages yet", "a chat with no message never shows its folder");
    }

    /// #918: why the agent cannot answer is the row's one status line,
    /// ahead of a stall and of the working status; gone, the row is as
    /// before.
    #[test]
    fn the_availability_line_is_the_row_status() {
        let mut row = clarp_core::roster::AgentRow {
            session: "sam".into(),
            busy: true,
            status_text: "Reading files".into(),
            stalled_since: Some(1),
            availability: clarp_core::availability::parse(&serde_json::json!({"state": "busy", "queue_ahead": 25})),
            ..Default::default()
        };
        let clock = clarp_core::availability::Clock::default();
        assert_eq!(super::row_activity(&row, clock), "Busy · 25 messages ahead of you");
        // A state this desktop does not know, without a reason, says nothing.
        row.availability = clarp_core::availability::parse(&serde_json::json!({"state": "napping"}));
        assert_eq!(super::row_activity(&row, clock), clarp_core::stall::ROW_STATUS);
        row.availability = None;
        assert_eq!(super::row_activity(&row, clock), clarp_core::stall::ROW_STATUS);
        row.stalled_since = None;
        assert_eq!(super::row_activity(&row, clock), "Reading files");
    }

    /// The compact explorer's marks count what the full row's badges count:
    /// nothing, a helper (its mirror job and its running child are one), two
    /// processes, or both.
    #[test]
    fn running_work_counts_helpers_and_processes() {
        let row = |jobs, sub_agents, children| crate::ChatRow { jobs, sub_agents, children, ..Default::default() };
        assert_eq!(super::running_work(&row(0, 0, 0), 0), (0, 0), "nothing runs");
        assert_eq!(super::running_work(&row(1, 1, 1), 0), (1, 0), "one helper");
        assert_eq!(super::running_work(&row(0, 0, 0), 1), (1, 0), "one helper listed under the row");
        assert_eq!(super::running_work(&row(2, 0, 0), 0), (0, 2), "two processes");
        assert_eq!(super::running_work(&row(3, 1, 0), 2), (2, 2), "both");
    }

    use clarp_core::protocol::Message;

    /// An agent's reply with code blocks inside a numbered list (a real one,
    /// anonymised) must show as Markdown, not fall back to raw plain text.
    #[test]
    fn a_reply_with_code_inside_a_list_renders_as_markdown() {
        // As the Host sends it: the app cleans the voice tags out on parsing.
        let json = serde_json::json!({"id": "a1", "role": "assistant", "text": include_str!("../tests/fixtures/nested-code-reply.md")});
        let message = Message::from_json(json.as_object().expect("an object"));
        let presented = clarp_core::presentation::present(&[message], &mut clarp_core::presentation::Settings::default(), None);
        let row = presented.rows.first().expect("the reply is presented");
        let text = if row.body.is_empty() { row.message.text.clone() } else { row.body.clone() };
        let blocks = clarp_engine::blocks::blocks(&text);
        let codes = blocks.iter().filter(|b| matches!(b, clarp_engine::blocks::Block::Code { .. })).count();
        assert_eq!(codes, 2, "both commands are code blocks: {blocks:#?}");
        for block in &blocks {
            if let clarp_engine::blocks::Block::Prose(markdown) = block {
                let parsed = slint::StyledText::from_markdown(markdown);
                assert!(parsed.is_ok(), "Slint parses this prose as Markdown ({:?}):\n{markdown}", parsed.err().map(|e| e.to_string()));
            }
        }
    }

    /// Bare web addresses become links Slint can parse, in replies and in
    /// the user's literal text (escaped punctuation, kept blank lines).
    #[test]
    fn bare_addresses_parse_as_links() {
        let reply = clarp_engine::blocks::linkify("Raw: https://bare.example/path?x=1. and [guide](https://example.com/guide)");
        assert!(slint::StyledText::from_markdown(&reply).is_ok(), "{reply}");
        let literal = clarp_engine::blocks::literal_with_links("Check https://user.example/page *now*\n\n  1. [x](y) <b> # `c`\n> q").expect("a link");
        let parsed = slint::StyledText::from_markdown(&literal);
        assert!(parsed.is_ok(), "{literal:?}: {:?}", parsed.err().map(|e| e.to_string()));
    }

    /// A streamed reply's tick re-parses its own row only; the rest of a
    /// long chat is reused as it was.
    #[test]
    fn an_update_rebuilds_only_the_rows_that_changed() {
        let message = |id: &str, role: &str, text: &str, revision: i64| {
            Message::from_json(serde_json::json!({"id": id, "role": role, "text": text, "revision": revision}).as_object().expect("an object"))
        };
        let mut messages: Vec<Message> = (0..30)
            .map(|i| message(&format!("m{i}"), if i % 2 == 0 { "user" } else { "assistant" }, &format!("Row {i} with **bold** and `code`"), i))
            .collect();
        messages.push(message("live", "assistant", "Partial", 31));
        let present = |messages: &[Message]| {
            clarp_core::presentation::present(messages, &mut clarp_core::presentation::Settings::default(), None).rows
        };
        let expanded = std::collections::HashSet::new();
        let mut cache = super::RowCache::default();
        let first = cache.rows(&present(&messages), false, &expanded, "", None, None);
        assert_eq!(cache.built, 31);
        messages[30] = message("live", "assistant", "Partial answer, growing", 32);
        let second = cache.rows(&present(&messages), false, &expanded, "", None, None);
        assert_eq!(cache.built, 32, "one row changed, one row built");
        assert_eq!(second.len(), first.len());
        assert!(first.iter().zip(&second).take(30).all(|(a, b)| a.id == b.id && slint::Model::row_count(&a.blocks) == slint::Model::row_count(&b.blocks)));
        let text = |row: &crate::MessageRow| slint::Model::row_data(&row.blocks, 0).map(|b| b.styled).unwrap_or_default();
        assert_eq!(text(&second[30]), super::styled("Partial answer, growing", false), "the changed row shows its new text");
        cache.rows(&present(&messages), true, &expanded, "", None, None);
        assert_eq!(cache.built, 63, "a presentation setting builds every row again");
    }

    fn prompt_rows(messages: &[serde_json::Value]) -> Vec<clarp_core::presentation::PresentedRow> {
        let messages: Vec<Message> = messages.iter().map(|m| Message::from_json(m.as_object().expect("an object"))).collect();
        clarp_core::presentation::present(&messages, &mut clarp_core::presentation::Settings::default(), None).rows
    }

    fn block_kinds(row: &crate::MessageRow) -> Vec<String> {
        slint::Model::iter(&row.blocks).map(|b| b.kind.to_string()).collect()
    }

    /// Another agent's message shows folded to one line, "Rachel prompted ·
    /// <first line>"; its key opens it to the whole message as Markdown.
    #[test]
    fn an_agents_prompt_is_one_line_until_opened() {
        let rows = prompt_rows(&[serde_json::json!({"id": "u7", "role": "user", "origin": "agent", "sender_name": "Rachel",
            "text": "## Build plan\n\nRun `cargo test` first.\n\n- then report"})]);
        let closed = super::message_row(&rows[0], false, &std::collections::HashSet::new(), "", None);
        assert_eq!(closed.prompt.key, "a2a:u7");
        assert_eq!(closed.prompt.sender, "Rachel");
        assert_eq!(closed.prompt.initial, "R");
        assert_eq!(closed.prompt.line, "Build plan");
        assert!(!closed.prompt.expanded, "folded by default");
        let open = super::message_row(&rows[0], false, &["a2a:u7".to_owned()].into_iter().collect(), "", None);
        assert!(open.prompt.expanded);
        // Consecutive plain prose/list blocks coalesce into one selectable block
        // while still rendering Markdown (headings, bullets, inline code stripped).
        assert_eq!(block_kinds(&open), ["heading", "prose"], "opened, the whole message as Markdown");
        let blocks: Vec<_> = slint::Model::iter(&open.blocks).collect();
        assert_eq!(blocks[0].text.as_str(), "Build plan");
        assert!(blocks[1].text.contains("Run cargo test first.\n\n• then report"), "rendered as Markdown, not literal: {:?}", blocks[1].text);
    }

    /// The user's own words and the agent's replies are not folded.
    #[test]
    fn own_messages_and_replies_are_not_prompts() {
        let rows = prompt_rows(&[
            serde_json::json!({"id": "u1", "role": "user", "text": "Hello\nthere"}),
            serde_json::json!({"id": "a1", "role": "assistant", "text": "Hi"}),
        ]);
        for row in &rows {
            let shown = super::message_row(row, false, &std::collections::HashSet::new(), "", None);
            assert_eq!(shown.prompt.key, "", "{}", shown.id);
        }
    }

    /// Opening a prompt builds its row again (the cache never shows a stale
    /// fold); the other rows are reused.
    #[test]
    fn a_prompts_open_state_is_kept_by_id_through_the_cache() {
        let rows = prompt_rows(&[
            serde_json::json!({"id": "u1", "role": "user", "text": "Hello"}),
            serde_json::json!({"id": "u7", "role": "user", "origin": "agent", "sender_name": "Rachel", "text": "Line one\nLine two"}),
        ]);
        let mut cache = super::RowCache::default();
        let mut expanded = std::collections::HashSet::new();
        assert!(!cache.rows(&rows, false, &expanded, "", None, None)[1].prompt.expanded);
        expanded.insert("a2a:u7".to_owned());
        let open = cache.rows(&rows, false, &expanded, "", None, None);
        assert!(open[1].prompt.expanded, "opened by its key");
        assert_eq!(cache.built, 3, "only the prompt is built again");
        assert!(cache.rows(&rows, false, &expanded, "", None, None)[1].prompt.expanded, "and stays open when presented again");
        expanded.remove("a2a:u7");
        assert!(!cache.rows(&rows, false, &expanded, "", None, None)[1].prompt.expanded, "folds again");
    }

    /// A live item's row is reused until its entry changes; a streaming
    /// message is built again per revealed step, each from the block cache.
    #[test]
    fn live_rows_are_built_again_only_when_their_entry_changes() {
        use clarp_core::live_present::{Entry, Kind};
        let mut cache = super::RowCache::default();
        let tool = Entry { key: "live:cl:t1".into(), kind: Kind::Tool, status: "running".into(), title: "Running npm test".into(), meta: "0:01".into(), rev: 1, ..Entry::default() };
        cache.live_row(&tool);
        cache.live_row(&tool);
        assert_eq!(cache.built, 1, "an unchanged entry reuses its row");
        let ticked = Entry { meta: "0:02".into(), ..tool.clone() };
        assert_eq!(cache.live_row(&ticked).live.meta, "0:02");
        assert_eq!(cache.built, 2, "a ticking elapsed time builds it again");
        let message = Entry { key: "live:cl:m".into(), kind: Kind::Message, text: "First.\n\nSecond".into(), rev: 3, ..Entry::default() };
        let row = cache.live_row(&message);
        assert_eq!(slint::Model::row_count(&row.blocks), 1);
        assert_eq!(slint::Model::row_data(&row.blocks, 0).unwrap().text.as_str(), "First.\n\nSecond");
        cache.keep_live(&["live:cl:m"].into_iter().collect());
        cache.live_row(&ticked);
        assert_eq!(cache.built, 4, "a dropped row is built afresh");
    }

    /// The Host's resolved-decision prompt (origin automation, role user)
    /// shows as its receipt: no protocol line reaches the chat.
    #[test]
    fn a_resolved_decision_shows_as_its_receipt_not_the_prompt() {
        let text = "[Clarp decision resolved]\nDecision ID: dec-7\nArtifact ID: art-42\nResolved by: user\nQuestion: Deploy to production?\nContext: CI is green.\nReference: \nPayload: {}\nThe user rejected this exact action: Deploy to production? Do not perform it or a broader version of it.";
        let messages = [Message::from_json(serde_json::json!({"id": "m1", "role": "user", "origin": "automation", "text": text}).as_object().unwrap())];
        let rows = clarp_core::presentation::present(&messages, &mut clarp_core::presentation::Settings::default(), None).rows;
        let row = super::message_row(&rows[0], false, &Default::default(), "", None);
        assert_eq!(row.author, "user");
        assert_eq!(slint::Model::row_count(&row.blocks), 0, "no prompt text");
        assert_eq!(row.receipt.key, "receipt:m1");
        assert_eq!(row.receipt.question, "Deploy to production?");
        assert_eq!((row.receipt.outcome.as_str(), row.receipt.tone.as_str(), row.receipt.mark.as_str()), ("Declined", "danger", "✕"));
        assert_eq!(row.receipt.artifact_id, "art-42");
        assert_eq!(row.receipt.kind, "DECISION");
        let plain = [Message::from_json(serde_json::json!({"id": "m2", "role": "user", "text": "The user chose: accepted."}).as_object().unwrap())];
        let rows = clarp_core::presentation::present(&plain, &mut clarp_core::presentation::Settings::default(), None).rows;
        assert_eq!(super::message_row(&rows[0], false, &Default::default(), "", None).receipt.key, "", "the user's own words stay a message");
    }

    /// A reply that was only spoken markup shows nothing, not its tags.
    #[test]
    fn coalesce_plain_prose_merges_paragraphs_and_lists_without_merging_links_or_code() {
        let md = "First line.\n\nSecond line:\n- Bullet one\n- Bullet two\n\nClosing line.\n\n```rs\nlet x = 1;\n```\n\nSee https://example.com here.\n\nAfter link.";
        let raw: Vec<_> = clarp_engine::blocks::blocks(md)
            .iter()
            .map(|b| super::message_block(b, false))
            .collect();
        let merged = super::coalesce_plain_prose(raw);
        assert_eq!(merged.len(), 4, "plain prose+bullets, code, link prose, plain prose");
        assert_eq!(merged[0].kind, "prose");
        assert!(merged[0].plain);
        assert!(merged[0].text.contains("First line.\n\nSecond line:"));
        assert!(merged[0].text.contains("• Bullet one\n• Bullet two"));
        assert!(merged[0].text.contains("\n\nClosing line."));
        assert_eq!(merged[1].kind, "code");
        assert_eq!(merged[2].kind, "prose");
        assert!(!merged[2].plain);
        assert_eq!(merged[3].kind, "prose");
        assert!(merged[3].plain);
    }

    #[test]
    fn a_reply_of_voice_markup_only_shows_no_tags() {
        let messages = [Message::from_json(serde_json::json!({"id": "a1", "role": "assistant", "text": "<speak><vox>um</vox> <break time=\"350ms\"/></speak>", "tools": [{"name": "Read"}]}).as_object().unwrap())];
        let rows = clarp_core::presentation::present(&messages, &mut clarp_core::presentation::Settings::default(), None).rows;
        let row = super::message_row(&rows[0], true, &Default::default(), "", None);
        assert_eq!(slint::Model::row_count(&row.blocks), 0, "the raw text is never the fallback");
    }

    #[test]
    fn reuse_message_row_models_preserves_blocks_and_updates_tail_in_place() {
        use clarp_core::live_present::{Entry, Kind};
        use slint::Model;

        let e1 = Entry {
            key: "live:stream".into(),
            kind: Kind::Message,
            status: "running".into(),
            text: "```rs\nfn a() {}\n```\n\nGrowing".into(),
            rev: 1,
            ..Entry::default()
        };
        let prev = crate::live_view::row(&e1, crate::live_view::message_blocks(&e1.text));
        let original_blocks = prev.blocks.clone();
        assert_eq!(original_blocks.row_count(), 2);

        let e2 = Entry {
            text: "```rs\nfn a() {}\n```\n\nGrowing faster now".into(),
            rev: 2,
            ..e1
        };
        let mut next = crate::live_view::row(&e2, crate::live_view::message_blocks(&e2.text));
        assert_ne!(next.blocks, original_blocks, "fresh row allocates a distinct ModelRc");
        assert!(super::reuse_message_row_models(&prev, &mut next));
        assert_eq!(next.blocks, original_blocks, "blocks ModelRc pointer identity stays preserved");
        assert_eq!(original_blocks.row_data(0).unwrap().kind, "code");
        assert_eq!(original_blocks.row_data(1).unwrap().text.as_str(), "Growing faster now");

        // A running tool whose elapsed clock ticks keeps its shimmer letters handle.
        let t1 = Entry {
            key: "live:tool".into(),
            kind: Kind::Tool,
            status: "running".into(),
            title: "Running check".into(),
            meta: "0:01".into(),
            rev: 1,
            ..Entry::default()
        };
        let prev_tool = crate::live_view::row(&t1, Vec::new());
        let original_letters = prev_tool.live.letters.clone();
        let t2 = Entry { meta: "0:02".into(), rev: 2, ..t1 };
        let mut next_tool = crate::live_view::row(&t2, Vec::new());
        assert!(!super::reuse_message_row_models(&prev_tool, &mut next_tool));
        assert_eq!(next_tool.live.letters, original_letters);
    }

    #[test]
    fn autolinks_inline_code_urls_and_angle_tags_stay_clickable() {
        let (st1, plain1) = super::styled_and_plain("See <https://example.com/a> now", false);
        assert!(!plain1, "angle-bracket autolink must not render as plain TextInput");
        assert!(i_slint_core::styled_text::get_raw_text(&st1).contains("https://example.com/a"));

        let (st2, plain2) = super::styled_and_plain("Pod Org: `https://example-host.tail0000.ts.net/pod-org` live", false);
        assert!(!plain2, "standalone URL inside inline code must stay clickable");
        assert!(i_slint_core::styled_text::get_raw_text(&st2).contains("https://example-host.tail0000.ts.net/pod-org"));

        let (st3, plain3) = super::styled_and_plain("Pass <agent> to [docs](https://docs.example.com) or https://example.com/b", false);
        assert!(!plain3, "paragraph with unsupported <tag> must keep links clickable");
        let raw3 = i_slint_core::styled_text::get_raw_text(&st3);
        assert!(raw3.contains("<agent>") && raw3.contains("docs") && raw3.contains("https://example.com/b"));
        assert!(!raw3.contains("[docs]("), "markdown link must be parsed, not fallen back to raw text");
    }

}
