//! Measure the live item tree in logical pixels, then inspect the exact PNG
//! written by the headless software renderer in physical pixels.
use std::{collections::BTreeMap, fs};

use i_slint_core::{
    accessibility::AccessibleStringProperty,
    item_tree::{ItemRc, ParentItemTraversalMode},
    items::{Clip, ComplexText, SimpleText},
    window::WindowInner,
};
use image::RgbImage;
use serde_json::{Value, json};
use slint::ComponentHandle;

use super::{Case, DRAFT};
use crate::e2e::{Rect, check, explorer_row, labelled, row_overlap_checks, within};
use crate::{App, AppWindow, Palette, headless};

fn bounds(item: &ItemRc) -> Rect {
    let g = item.geometry();
    let p = item.map_to_window(g.origin);
    (p.x, p.y, g.size.width, g.size.height)
}

// Reading the containing clip also works without Slint debug element names.
fn enclosing_clip(item: &ItemRc) -> Option<Rect> {
    let mut parent = item.parent_item(ParentItemTraversalMode::StopAtPopups);
    while let Some(p) = parent {
        if p.downcast::<Clip>()
            .is_some_and(|clip| clip.as_pin_ref().clip())
        {
            return Some(bounds(&p));
        }
        parent = p.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    None
}

#[derive(Default)]
struct Tree {
    ids: BTreeMap<String, ItemRc>,
    text: BTreeMap<String, ItemRc>,
}

impl Tree {
    fn visit(&mut self, item: ItemRc) {
        if !item.is_visible() {
            return;
        }
        if let Some(id) = item.accessible_string_property(AccessibleStringProperty::Id)
            && !id.is_empty()
        {
            self.ids.insert(id.to_string(), item.clone());
        }
        let words = if let Some(t) = item.downcast::<SimpleText>() {
            Some(t.as_pin_ref().text().to_string())
        } else {
            item.downcast::<ComplexText>()
                .map(|t| t.as_pin_ref().text().to_string())
        };
        if let Some(text) = words {
            self.text.insert(text, item.clone());
        }
        let mut child = item.first_child();
        while let Some(current) = child {
            child = current.next_sibling();
            self.visit(current);
        }
    }
}

struct Audit {
    screen: Rect,
    boxes: BTreeMap<String, Rect>,
    errors: Vec<String>,
    pixels: BTreeMap<String, Value>,
}

impl Audit {
    fn require(&mut self, ok: bool, reason: impl Into<String>) {
        if !ok {
            self.errors.push(reason.into());
        }
    }

    fn add(&mut self, name: &str, r: Option<Rect>) -> Rect {
        let Some(r) = r else {
            self.errors.push(format!("missing {name}"));
            return Rect::default();
        };
        self.require(
            r.2 > 1. && r.3 > 1. && within(&r, &self.screen),
            format!("{name} {r:?} empty or outside window {:?}", self.screen),
        );
        self.boxes.insert(name.into(), r);
        r
    }

    fn inside(&mut self, name: &str, r: Rect, outer: Rect) {
        self.require(
            within(&r, &outer),
            format!("{name} {r:?} escapes {outer:?}"),
        );
    }

    fn above(&mut self, a: Rect, b: Rect, what: &str) {
        self.require(
            a.1 + a.3 <= b.1 + 1.,
            format!("{what} overlap vertically {a:?} {b:?}"),
        );
    }

    fn left(&mut self, a: Rect, b: Rect, what: &str) {
        self.require(
            a.0 + a.2 <= b.0 + 1.,
            format!("{what} overlap horizontally {a:?} {b:?}"),
        );
    }

    fn geometry(&mut self, case: &Case, scene: &str, app: &App, w: &AppWindow, tree: &Tree) {
        let id = |key: &str| tree.ids.get(key).map(bounds);
        let text = |key: &str| tree.text.get(key).map(bounds);
        let surface = w.get_surface();
        let overlay = w.get_overlay();
        let expected = match scene {
            "settings" => "settings",
            "members" | "budgets" => "organization",
            _ => "chats",
        };
        let modal = matches!(scene, "keymap" | "connection");
        self.require(
            surface == expected && overlay.as_str() == (if modal { scene } else { "" }),
            format!("unexpected surface {surface} or overlay {overlay}"),
        );
        if modal {
            // The keymap has a row with the same text as the heading. Its
            // nearest clip is the scrollable list, not the modal card.
            let (heading, action) = if scene == "keymap" {
                ("keymap-heading", "Reset defaults")
            } else {
                ("connection-heading", "Connect")
            };
            let title = self.add("title", id(heading));
            let button = self.add("action", labelled(action));
            let card = self.add("dialog", tree.ids.get(heading).and_then(enclosing_clip));
            self.inside("title", title, card);
            self.inside("action", button, card);
            self.above(title, button, "dialog title and action");
            self.require(
                (card.0 * 2. + card.2 - self.screen.2).abs() <= 2.
                    && (card.1 * 2. + card.3 - self.screen.3).abs() <= 2.,
                "off-centre dialog",
            );
            return;
        }

        let sidebar = self.add(
            "sidebar",
            tree.ids.get("sidebar-new-chat").and_then(enclosing_clip),
        );
        let new_chat = self.add("new-chat", id("sidebar-new-chat"));
        let target = w.global::<crate::Design>().get_target();
        self.require(
            new_chat.2 >= target - 1. && new_chat.3 >= target - 1.,
            format!("New chat target {new_chat:?} below {target}px"),
        );
        if let Some(filter) = id("sidebar-filter-toggle") {
            let filter = self.add("filter", Some(filter));
            self.left(new_chat, filter, "header actions");
            self.inside("filter", filter, sidebar);
            self.require(
                filter.2 >= target - 1. && filter.3 >= target - 1.,
                "undersized search target",
            );
        }
        if id("explorer-scopes").is_some() {
            let mut previous = None;
            for key in [
                "scope-all",
                "scope-working",
                "scope-needs-you",
                "scope-snoozed",
            ] {
                let scope = self.add(key, id(key));
                self.inside(key, scope, sidebar);
                self.require(
                    scope.2 >= 24. && scope.3 >= target - 1.,
                    format!("{key} undersized {scope:?}"),
                );
                if let Some(last) = previous {
                    self.left(last, scope, "filters");
                }
                previous = Some(scope);
            }
        }
        let rachel = self.add("rachel", explorer_row("Rachel"));
        let mike = self.add("mike", explorer_row("Mike"));
        let expected_width = case
            .width
            .map_or_else(|| w.get_explorer_compact_width(), |n| n as f32);
        self.require(
            w.get_sidebar_visible()
                && w.get_explorer_compact() == case.width.is_none()
                && (sidebar.2 - expected_width).abs() <= 1.,
            format!(
                "{} sidebar {:?}, expected {expected_width}px",
                case.layout, sidebar
            ),
        );
        for child in [new_chat, rachel, mike] {
            self.inside("sidebar child", child, sidebar);
        }
        self.require(
            rachel.1 + rachel.3 <= mike.1 + 1. || mike.1 + mike.3 <= rachel.1 + 1.,
            "sidebar rows overlap",
        );
        self.above(new_chat, rachel, "new chat and agent");
        self.above(new_chat, mike, "new chat and agent");

        match scene {
            "workspace" | "composer" => {
                let pane = app.active_id();
                let chat = self.add("transcript", id(&format!("chat:{pane}")));
                let composer = self.add("composer", id(&format!("composer-box:{pane}")));
                let editor = self.add("editor", id("composer-editor"));
                self.left(sidebar, chat, "sidebar and transcript");
                self.left(sidebar, composer, "sidebar and composer");
                self.above(chat, composer, "transcript and composer");
                self.inside("editor", editor, composer);
                self.require(
                    app.active_draft() == if scene == "composer" { DRAFT } else { "" },
                    "wrong draft",
                );
                if scene == "composer" {
                    let send = self.add("send", id("composer-send"));
                    self.inside("send", send, composer);
                    self.require(
                        send.2 >= 32. && send.3 >= 32.,
                        format!("send target {send:?} below 32px"),
                    );
                    self.left(editor, send, "editor and send");
                }
                if let Err(details) = row_overlap_checks::tiling() {
                    self.errors.push(details);
                }
                // The last question and answer must both fit, even if earlier
                // history is clipped at the top of the scroll viewport.
                let q = self.add("question", id("row:trip-back"));
                let a = self.add("answer", id("row:trip-end"));
                self.inside("question", q, chat);
                self.inside("answer", a, chat);
                self.above(q, a, "question and answer");
                let log = w.global::<crate::Design>().get_log();
                if log {
                    let gutter =
                        28. * w.global::<crate::Palette>().get_body_size() * case.scale / 15.;
                    self.require(
                        (q.0 - a.0 - gutter).abs() <= 2. && (q.0 + q.2 - a.0 - a.2).abs() <= 2.,
                        format!("log lane {q:?} vs {a:?} with {gutter}px gutter"),
                    );
                } else {
                    self.require(
                        q.0 >= a.0 + a.2 * 0.24 && (q.0 + q.2 - a.0 - a.2).abs() <= 2.,
                        format!("outgoing alignment {q:?} vs {a:?}"),
                    );
                }
            }
            "settings" => {
                let local = self.add("local", labelled("This Computer"));
                let host = self.add("host", labelled("Connected Host"));
                let search = self.add("search", labelled("Search settings"));
                let setting = self.add("setting", text("Timestamps"));
                self.left(sidebar, local, "sidebar and settings");
                self.left(local, host, "settings tabs");
                self.above(local, search, "tabs and search");
                self.above(search, setting, "search and first setting");
            }
            "members" | "budgets" => {
                self.require(
                    w.global::<crate::OrgConsole>().get_allowed()
                        && w.global::<crate::OrgBridge>().get_active_tab() == scene,
                    "wrong organization tab",
                );
                let members = self.add("members", id("org-members"));
                let budgets = self.add("budgets", id("org-budgets"));
                self.left(sidebar, members, "sidebar and organization");
                self.left(members, budgets, "organization tabs");
                let (field, button) = if scene == "members" {
                    let email = self.add("email", id("invite-email"));
                    let name = self.add("name", id("invite-name"));
                    self.left(email, name, "invite fields");
                    (email, self.add("invite", id("invite-create")))
                } else {
                    (
                        self.add("target", id("budget-target")),
                        self.add("save", id("budget-save")),
                    )
                };
                self.above(budgets, field, "tabs and form");
                self.above(field, button, "form and submit");
                self.left(sidebar, field, "sidebar and form");
            }
            _ => unreachable!(),
        }
    }

    fn paint(&mut self, image: &RgbImage, scale: f32, palette: &Palette<'_>) {
        let accent = palette.get_accent();
        let paper = palette.get_window();
        let ink = palette.get_text();
        for (name, &(x, y, width, height)) in &self.boxes {
            let px = |n: f32| (n * scale).round() as u32;
            let (l, t) = (px(x), px(y));
            let (r, b) = (
                px(x + width).min(image.width()),
                px(y + height).min(image.height()),
            );
            // Trim the outermost pixel so a border alone cannot supply ink.
            let mut histogram = [0u32; 256];
            let (mut accent_pixels, mut paper_pixels) = (0, 0);
            // Check both halves of the draft for glyphs in the theme's text
            // colour, allowing for antialiasing. The runner also checks growth.
            let check_ink =
                name == "answer" || (name == "editor" && self.boxes.contains_key("send"));
            let mut text_halves = [0u32; 2];
            for row in t.saturating_add(1)..b.saturating_sub(1) {
                for col in l.saturating_add(1)..r.saturating_sub(1) {
                    let [red, green, blue] = image.get_pixel(col, row).0;
                    histogram
                        [(54 * red as usize + 183 * green as usize + 19 * blue as usize) / 256] +=
                        1;
                    let near = |c: slint::Color| {
                        red.abs_diff(c.red()) <= 3
                            && green.abs_diff(c.green()) <= 3
                            && blue.abs_diff(c.blue()) <= 3
                    };
                    if check_ink
                        && red.abs_diff(ink.red()) <= 24
                        && green.abs_diff(ink.green()) <= 24
                        && blue.abs_diff(ink.blue()) <= 24
                    {
                        text_halves[usize::from(row >= t + (b - t) / 2)] += 1;
                    }
                    if near(accent) {
                        accent_pixels += 1;
                    }
                    if near(paper) {
                        paper_pixels += 1;
                    }
                }
            }
            // Require at least twelve pixels at either end of the range.
            // A lone cursor pixel or a corrupt speck cannot pass the check.
            let mut n = 0u32;
            let low = histogram
                .iter()
                .position(|count| {
                    n += *count;
                    n >= 12
                })
                .unwrap_or(255);
            n = 0;
            let high = histogram
                .iter()
                .rposition(|count| {
                    n += *count;
                    n >= 12
                })
                .unwrap_or(0);
            let range = high.saturating_sub(low);
            let mut stats = json!({"xyxy":[l,t,r,b], "lumaRange":range, "accent":accent_pixels, "window":paper_pixels});
            if check_ink {
                stats["textHalves"] = json!(text_halves);
                if (name == "editor" && text_halves.iter().any(|&n| n < 24))
                    || text_halves.iter().sum::<u32>() < 48
                {
                    self.errors
                        .push(format!("{name} lacks body text pixels {text_halves:?}"));
                }
            }
            self.pixels.insert(name.clone(), stats);
            if range < 24 {
                self.errors
                    .push(format!("{name} lacks visible ink (luma range {range})"));
            }
            if name == "send" && accent_pixels < 24 {
                self.errors
                    .push(format!("send lacks theme accent ({accent_pixels} pixels)"));
            }
            if name == "transcript" && paper_pixels < 100 {
                self.errors.push(format!(
                    "transcript lacks theme window colour ({paper_pixels} pixels)"
                ));
            }
        }
    }
}

pub(super) fn capture(case: &Case, scene: &str, app: &App, w: &AppWindow) {
    let scale = w.window().scale_factor();
    let look = w.global::<crate::Look>();
    let unit = look.get_unit();
    let zoom = look.get_zoom();
    let size = w.window().size();
    let root = ItemRc::new_root(WindowInner::from_pub(w.window()).component());
    let screen = bounds(&root);
    let mut tree = Tree::default();
    tree.visit(root);
    let mut audit = Audit {
        screen,
        boxes: BTreeMap::new(),
        errors: vec![],
        pixels: BTreeMap::new(),
    };
    let design = w.global::<crate::Design>();
    let grammar = clarp_core::reading_theme::grammar(&case.theme);
    let live = json!({
        "material":design.get_material().to_string(), "rhythm":design.get_rhythm().to_string(),
        "stream":design.get_stream().to_string(), "chrome":design.get_chrome().to_string(),
        "weight":design.get_weight(), "stroke":design.get_stroke(), "inner":design.get_inner(),
        "inset":design.get_inset(), "radius":design.get_radius(), "target":design.get_target(),
        "tracking":design.get_tracking(), "damping":design.get_damping(), "duration":design.get_duration_ms(),
        "ratio":design.get_ratio(), "leading":design.get_leading(), "uiLeading":design.get_ui_leading(),
        "measure":look.get_measure()
    });
    let palette = w.global::<Palette>();
    let theme = clarp_core::reading_theme::theme(&case.theme);
    for (key, value) in live.as_object().unwrap() {
        let expected = if matches!(key.as_str(), "radius" | "measure") {
            &theme[key]
        } else {
            &theme["grammar"][key]
        };
        let same = match (value.as_f64(), expected.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() < 0.0001,
            _ => value == expected,
        };
        audit.require(same, format!("live {key} {value} differs from {expected}"));
    }
    audit.require(
        design.get_log() == (grammar.stream == beauty_compiler::grammar::Stream::Log),
        "wrong stream mode",
    );
    audit.require(
        app.engine.borrow().reading_theme() == case.theme,
        "theme selection mismatch",
    );
    for (role, color) in [
        ("window", palette.get_window()),
        ("accent", palette.get_accent()),
        ("text", palette.get_text()),
    ] {
        audit.require(
            theme[role].as_str().and_then(crate::view::color) == Some(color),
            format!("wrong palette {role}"),
        );
    }
    audit.require(
        (unit - case.scale).abs() < 0.001
            && (zoom - case.scale).abs() < 0.001
            && (scale - 1.).abs() < 0.001
            && (screen.2 * scale - size.width as f32).abs() <= 1.
            && (screen.3 * scale - size.height as f32).abs() <= 1.,
        format!(
            "window {screen:?} at {scale} with unit {unit}, zoom {zoom} does not match {:?} at {}",
            size, case.scale
        ),
    );
    audit.geometry(case, scene, app, w, &tree);
    let file = format!("{scene}.png");
    let path = format!("{}/{file}", case.out);
    match headless::save_frame(&path).and_then(|_| image::open(&path).map_err(|e| e.to_string())) {
        Ok(frame) => {
            audit.require(
                (frame.width(), frame.height()) == (size.width, size.height),
                "PNG size differs from window",
            );
            audit.paint(&frame.to_rgb8(), scale, &palette);
        }
        Err(error) => audit.errors.push(error),
    }
    let report = json!({
        "scene":scene, "file":file, "surface":w.get_surface().to_string(), "overlay":w.get_overlay().to_string(),
        "theme":case.theme, "layout":case.layout, "scale":unit, "chatZoom":zoom, "deviceScale":scale, "screen":screen, "physical":[size.width,size.height],
        "grammar":live, "frame":headless::frames_drawn(), "logicalXYWH":audit.boxes, "pixels":audit.pixels, "errors":audit.errors,
    });
    if let Err(e) = fs::write(format!("{}/{scene}.json", case.out), report.to_string()) {
        audit.errors.push(e.to_string());
    }
    check(
        audit.errors.is_empty(),
        &format!(
            "{} {} @{} {scene} {}",
            case.theme,
            case.layout,
            case.scale,
            audit.errors.join(", ")
        ),
    );
}
