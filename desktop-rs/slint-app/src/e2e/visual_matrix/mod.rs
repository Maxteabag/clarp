//! One isolated theme, sidebar and scale per fake Host. tools/visual-matrix
//! drives the product of those axes and verifies that every scene arrived.
mod inspect;

use std::{env, fs, rc::Rc, time::Duration};

use clarp_core::reading_theme;
use serde_json::json;
use slint::{ComponentHandle, ModelRc, VecModel, platform::Key};

use super::{Stage, app_now, check, control, run_stages};
use crate::{AppWindow, headless};

const DRAFT: &str =
    "Keep the first train.\nPlease add the platform number and the walk to the ferry.";
const SCENES: [&str; 7] = [
    "workspace",
    "composer",
    "settings",
    "keymap",
    "connection",
    "members",
    "budgets",
];

struct Case {
    out: String,
    theme: String,
    scale: f32,
    layout: String,
    width: Option<u32>,
}

impl Case {
    fn load(out: String) -> Result<Self, String> {
        let ids: Vec<_> = reading_theme::themes()
            .iter()
            .map(|t| t["id"].as_str().expect("theme id"))
            .collect();
        let theme = env::var("CLARP_VISUAL_THEME").unwrap_or_else(|_| ids[0].to_owned());
        if !ids.contains(&theme.as_str()) {
            return Err(format!("unknown theme {theme}"));
        }
        let layout = env::var("CLARP_VISUAL_LAYOUT").unwrap_or_else(|_| "narrow".into());
        let width = match layout.as_str() {
            "compact" => None,
            "narrow" => Some(200),
            "wide" => Some(420),
            _ => return Err(format!("unknown sidebar {layout}")),
        };
        let scale = match env::var("CLARP_VISUAL_SCALE").as_deref() {
            Ok("0.85") => 0.85,
            Ok("1.25") => 1.25,
            Ok("1.5") => 1.5,
            Ok("1.8") => 1.8,
            Ok("1") | Err(env::VarError::NotPresent) => 1.0,
            _ => return Err("expected scale 0.85, 1, 1.25, 1.5 or 1.8".into()),
        };
        // Compare both the literal input (the driver checks this against
        // disk) and the verified bytes. An OKLCH-only change is observable.
        let source = [
            include_str!("../../../../core/src/reading_themes.json"),
            include_str!("../../../../core/src/personalities.json"),
        ]
        .into_iter()
        .flat_map(|doc| serde_json::from_str::<Vec<beauty_compiler::Object>>(doc).unwrap())
        .find(|item| item["id"] == theme)
        .ok_or("missing source document")?;
        let normalized = beauty_compiler::validate(source.clone())?;
        if normalized.spec != *reading_theme::theme(&theme) {
            return Err(format!(
                "compiled theme differs from normalized source for {theme}"
            ));
        }
        let manifest = json!({
            "themes": ids, "theme": theme, "scale": scale, "layout": layout,
            "definition": normalized.spec, "source": source, "scenes": SCENES,
        });
        fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        fs::write(format!("{out}/case.json"), manifest.to_string()).map_err(|e| e.to_string())?;
        Ok(Self {
            out,
            theme,
            scale,
            layout,
            width,
        })
    }

    fn prepare(&self, w: &AppWindow) {
        let app = app_now();
        let pref = |key: &str, value: &str| crate::look::set_pref(&app, w, key, value);
        pref("uiscale", "1");
        let percent = format!("{:.0}", self.scale * 100.0);
        pref("chromesize", &percent);
        pref("chatzoom", &percent);
        if let Some(width) = self.width {
            pref("explorerwidth", &width.to_string());
        }
        pref(
            "compactexplorer",
            if self.width.is_none() { "on" } else { "off" },
        );
        app.engine.borrow_mut().set_reading_theme(&self.theme);
        crate::pump();
        let now = chrono::Utc::now().timestamp_millis();
        for (session, stamp, message) in [
            ("rachel", now - 120_000, "The ferry leaves at 09:40."),
            ("mike", now - 1_200_000, "I added the trail map."),
        ] {
            let patch =
                json!({"session":session,"set":{"last_activity":stamp,"last_message":message}});
            check(
                control("/__control/agent", &patch).is_ok(),
                "fixture updates sidebar preview",
            );
        }
        let sample = json!({"session":"rachel", "turns":[
            {"id":"trip-q","role":"user","text":"Can I get from Oslo to the island before lunch on Friday?"},
            {"id":"trip-a","role":"assistant","text":"## Friday morning\n\nThe **08:20 train** gives you time to pick up breakfast on the quay. Take the footbridge at the north end of the station.\n\n- 09:12 · Arrive at the harbour\n- 09:40 · Ferry to the island"},
            {"id":"trip-back","role":"user","text":"What if the train runs late?"},
            {"id":"trip-end","role":"assistant","text":"There’s another sailing at **10:15**. Your ticket is valid on either crossing, so keep the booking reference `F-2048` handy."}
        ]});
        let loaded = control("/__control/turns", &sample);
        check(
            loaded.is_ok(),
            &format!("fake Host accepts itinerary {loaded:?}"),
        );
        app.engine.borrow_mut().select("rachel");
        crate::pump();
        app.focus_composer();
    }
}

// Use the real organization view and its rendered controls. Only its data is
// synthetic. No sign-in, network operation or privileged action is exercised.
fn organization(w: &AppWindow) {
    crate::org_view::open(&app_now(), w);
    let org = w.global::<crate::OrgBridge>();
    org.set_server_url("https://studio.invalid".into());
    org.set_signed_in(true);
    org.set_user_role("org_owner".into());
    org.set_user_display_name("Alex Morgan".into());
    org.set_user_email("alex@example.org".into());
    let console = w.global::<crate::OrgConsole>();
    console.set_verified_url(org.get_server_url());
    console.set_role_label("Owner".into());
    console.set_invite_roles(model(vec!["Member".into(), "Administrator".into()]));
    console.set_people(model(vec![crate::MemberRow {
        id: "member-1".into(),
        name: "Iris Lee".into(),
        email: "iris@example.org".into(),
        role: "Member".into(),
        status: "Active".into(),
        active: true,
        tone: "success".into(),
        detail: "Design".into(),
        ..Default::default()
    }]));
    console.set_targets(model(vec!["Design".into()]));
    console.set_target_index(0);
    console.set_amount("250.00".into());
    console.set_caps(model(vec![crate::CapRow {
        target: "Design".into(),
        spend: "$82.40 of $250.00".into(),
        ..Default::default()
    }]));
    console.set_total("$82.40".into());
    console.set_usage(model(vec![crate::UsageRow {
        user: "Iris Lee".into(),
        group: "Design".into(),
        service: "Transcription".into(),
        units: "412 minutes".into(),
        cost: "$82.40".into(),
    }]));
    org.set_active_tab("members".into());
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

pub(super) fn start(out: String) {
    let case = match Case::load(out) {
        Ok(case) => Rc::new(case),
        Err(error) => {
            check(false, &error);
            return run_stages(Vec::new());
        }
    };
    let init = case.clone();
    let mut stages: Vec<Stage> = vec![(
        "itinerary",
        Box::new(move |app, w, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            init.prepare(w);
            true
        }),
    )];
    for scene in SCENES {
        let case = case.clone();
        let mut frame = None;
        stages.push((
            scene,
            Box::new(move |app, w, elapsed| {
                if frame.is_none() {
                    match scene {
                        "workspace" => {
                            let ready =
                                app.engine
                                    .borrow()
                                    .conversation("rachel")
                                    .is_some_and(|chat| {
                                        !chat.loading()
                                            && chat
                                                .rows()
                                                .iter()
                                                .any(|r| r.id.as_str() == "trip-end")
                                    });
                            if !ready {
                                return false;
                            }
                            app.focus_composer();
                        }
                        "composer" => app.set_draft_at(&app.active_id(), DRAFT, DRAFT.len()),
                        "settings" => headless::press_with(&[Key::Control], ","),
                        "keymap" => w.invoke_run_command("edit-keymap".into()),
                        "connection" => w.invoke_run_command("connection".into()),
                        "members" => organization(w),
                        "budgets" => w
                            .global::<crate::OrgBridge>()
                            .set_active_tab("budgets".into()),
                        _ => unreachable!(),
                    }
                    frame = Some((headless::frames_drawn(), elapsed));
                    return false;
                }
                let (before, since) = frame.unwrap();
                // Allow the longest motion token and at least two actual repaints.
                let settle = if scene == "workspace" { 1200 } else { 600 };
                if headless::frames_drawn() < before + 2
                    || elapsed - since < Duration::from_millis(settle)
                    || (scene == "settings" && app.engine.borrow().host_status_loading())
                {
                    return false;
                }
                inspect::capture(&case, scene, app, w);
                if matches!(scene, "settings" | "keymap" | "connection") {
                    headless::press(Key::Escape);
                }
                true
            }),
        ));
    }
    run_stages(stages);
}
