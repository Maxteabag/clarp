//! A draft only styles the sample. Applying it atomically replaces the
//! in-memory Studio slot, then selects it through the ordinary preference path.
use std::rc::Rc;

use clarp_core::reading_theme::{self, CUSTOM_ID, CUSTOM_KEY};
use clarp_engine::Change;
use slint::ComponentHandle;

use crate::{App, AppWindow, Studio, commands, with_window};

const OVERLAY: &str = "theme-studio";

pub fn open(app: &Rc<App>, window: &AppWindow) {
    let id = app.engine.borrow().reading_theme();
    let mut spec = reading_theme::effective(&id).into_owned();
    spec.insert("id".into(), CUSTOM_ID.into());
    if id != CUSTOM_ID {
        let name = format!("{} · Custom", spec["label"].as_str().unwrap_or_default());
        spec.insert("label".into(), name.into());
    }
    let studio = window.global::<Studio>();
    studio.set_epoch(studio.get_epoch().wrapping_add(1));
    set_source(window, serde_json::to_string_pretty(&spec).unwrap());
    commands::open_overlay(app, window, OVERLAY);
}

fn set_source(window: &AppWindow, source: String) {
    window.global::<Studio>().set_source(source.clone().into());
    preview(window, &source);
}

fn preview(window: &AppWindow, source: &str) {
    let studio = window.global::<Studio>();
    match beauty_compiler::parse(source) {
        Ok(theme) => {
            studio.set_valid(true);
            studio.set_feedback(theme.feedback().into());
            studio.set_sample(crate::catalogue::themes::preview(&theme.spec));
            studio.set_name(theme.spec["label"].as_str().unwrap().into());
        }
        Err(error) => {
            studio.set_valid(false);
            studio.set_feedback(error.into());
        }
    }
}

fn apply(app: &Rc<App>, window: &AppWindow) {
    let studio = window.global::<Studio>();
    let source = studio.get_source();
    let Ok(mut verified) = beauty_compiler::parse(&source) else {
        preview(window, &source);
        return;
    };
    verified.spec.insert("id".into(), CUSTOM_ID.into());
    let value = serde_json::Value::Object(verified.spec);
    if let Err(e) = reading_theme::restore(Some(&value)) {
        studio.set_feedback(e.into());
        studio.set_valid(false);
        return;
    }
    {
        let mut engine = app.engine.borrow_mut();
        engine.settings_mut().set(CUSTOM_KEY, value);
        engine.set_reading_theme(CUSTOM_ID);
    }
    commands::close_overlay(app, window);
    app.refresh(&[Change::Panes, Change::Preferences]);
    crate::pump_now(app);
    crate::settings_view::show(app, window);
}

fn load(window: &AppWindow) {
    let studio = window.global::<Studio>();
    let epoch = studio.get_epoch().wrapping_add(1);
    studio.set_epoch(epoch);
    let before = studio.get_source().to_string();
    let result = std::thread::Builder::new()
        .name("theme-file".into())
        .spawn(move || {
            let Some(path) = rfd::FileDialog::new()
                .add_filter("Theme", &["json", "toml"])
                .pick_file()
            else {
                return;
            };
            let source = std::fs::read_to_string(&path);
            let _ = slint::invoke_from_event_loop(move || {
                with_window(|_, window| {
                    let studio = window.global::<Studio>();
                    if window.get_overlay() != OVERLAY
                        || studio.get_epoch() != epoch
                        || studio.get_source() != before
                    {
                        return;
                    }
                    match source {
                        Ok(source) => set_source(window, source),
                        Err(e) => studio.set_feedback(format!("{} · {e}", path.display()).into()),
                    }
                });
            });
        });
    if let Err(e) = result {
        studio.set_feedback(e.to_string().into());
    }
}

pub fn wire(window: &AppWindow) {
    let studio = window.global::<Studio>();
    studio.on_edited(|source| with_window(|_, window| preview(window, &source)));
    studio.on_apply(|| with_window(apply));
    studio.on_load(|| with_window(|_, window| load(window)));
    studio.on_cancel(|| with_window(|app, window| commands::close_overlay(app, window)));
}
