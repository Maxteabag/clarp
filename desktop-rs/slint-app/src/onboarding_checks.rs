//! Isolated first-run journeys, driven by slint-app/tests/onboarding.py.
//! The desktop renders its usual controls. Both servers are loopback fixtures.
use std::time::{Duration, Instant};

use crate::org_view::check::{center, click, item};
use crate::{AppWindow, HostDownBridge, LaunchHub, OrgBridge, headless};
use slint::ComponentHandle;

struct Walk {
    start: Instant,
    stage: usize,
    out: String,
    prefix: String,
    prompt: String,
    original: String,
}

impl Walk {
    fn shot(&self, name: &str) {
        headless::save_frame(&format!("{}/{name}.png", self.out)).unwrap();
    }

    fn welcome(&mut self, w: &AppWindow) -> bool {
        let org = w.global::<OrgBridge>();
        let down = w.global::<HostDownBridge>();
        match self.stage {
            0 => {
                if w.get_overlay() == "connection" && item(w, "connection-demo").is_some() {
                    self.prefix = "connection-".to_owned();
                } else if down.get_full_page()
                    && down.get_page().first_run
                    && w.get_overlay().is_empty()
                {
                    self.prefix = "onboarding-".to_owned();
                } else {
                    return false;
                }
                assert!(down.get_invite_enabled());
                assert!(w.get_error().is_empty(), "first run must not report a failed local probe");
                assert!(w.global::<crate::ConnectionBridge>().get_dialog_error().is_empty());
                self.shot("welcome");
                click(w, &format!("{}demo", self.prefix));
            }
            1 => {
                center(w, &format!("{}demo-reply", self.prefix));
                println!(
                    "ok  sample reply at {} ms",
                    self.start.elapsed().as_millis()
                );
                self.shot("sample");
                click(w, &format!("{}demo-next", self.prefix));
            }
            2 => {
                self.shot("reminder");
                click(w, &format!("{}demo", self.prefix));
            }
            3 => {
                click(w, &format!("{}show-install", self.prefix));
            }
            4 => {
                assert!(down.get_show_install());
                self.shot("install");
                click(w, &format!("{}show-install", self.prefix));
            }
            5 => {
                if self.prefix == "onboarding-" {
                    click(w, "onboarding-pair-remote");
                }
            }
            6 => {
                assert_eq!(w.get_overlay(), "connection");
                center(w, "connection-code");
                self.shot("pair");
                click(w, "connection-invite");
            }
            7 => {
                assert_eq!(w.get_surface(), "organization");
                assert!(w.get_overlay().is_empty());
                assert!(!org.get_signed_in());
                self.shot("invite");
                let base = std::env::var("CLARP_TEST_ORG").unwrap();
                assert!(base.starts_with("http://127.0.0.1:"));
                let mut url = url::Url::parse("pod://org-join").unwrap();
                url.query_pairs_mut()
                    .append_pair("code", "sky")
                    .append_pair("url", &base);
                click(w, "org-invite-input");
                headless::type_text(url.as_str());
                assert_eq!(org.get_join_input().as_str(), url.as_str());
                assert!(
                    org.invoke_invite_preview(org.get_join_input(), org.get_server_url())
                        .contains(&base)
                );
            }
            8 => {
                assert!(!org.get_signed_in());
                self.shot("review");
                click(w, "org-invite-join");
            }
            9 => {
                if org.get_busy() || !org.get_signed_in() {
                    assert!(
                        org.get_error_message().is_empty(),
                        "{}",
                        org.get_error_message()
                    );
                    return false;
                }
                assert!(org.get_join_input().is_empty());
                assert_eq!(org.get_user_id(), "sky");
                self.shot("joined");
                click(w, "org-start-rooms");
            }
            _ => {
                if org.get_busy() {
                    return false;
                }
                assert!(
                    org.get_error_message().is_empty(),
                    "{}",
                    org.get_error_message()
                );
                assert_eq!(org.get_active_tab(), "rooms");
                assert!(w.get_overlay().is_empty());
                self.shot("rooms");
                return finish();
            }
        }
        true
    }

    fn draft(&mut self, w: &AppWindow) -> bool {
        let app = crate::app().unwrap();
        let hub = w.global::<LaunchHub>();
        match self.stage {
            0 => {
                if !app.engine.borrow().connected() || app.active_session().is_empty() {
                    return false;
                }
                self.original = app.active_session();
                app.set_draft_at(&app.active_id(), "keep", 4);
                crate::launch_view::open_instant(&app, w);
            }
            1 => {
                self.shot("starters");
                click(w, "instant-starter-1");
            }
            2 => {
                self.prompt = app.active_draft();
                assert!(!self.prompt.is_empty());
                assert!(!hub.get_instant_launching());
                assert_eq!(app.engine.borrow().draft(&self.original), "keep");
                hub.invoke_instant_starter("must not overwrite".into());
                assert_eq!(app.active_draft(), self.prompt);
                self.shot("editable");
                crate::launch_view::close_instant(&app, w);
            }
            3 => {
                assert_eq!(app.active_draft(), "keep");
                crate::launch_view::open_instant(&app, w);
            }
            4 => click(w, "instant-starter-1"),
            5 => {
                assert_eq!(app.active_draft(), self.prompt);
                assert!(hub.get_instant_open() && !hub.get_instant_launching());
                click(w, "composer-send");
            }
            _ => {
                if hub.get_instant_open() || app.active_session() == self.original {
                    return false;
                }
                let log =
                    std::fs::read_to_string(std::env::var("CLARP_TEST_HOST_LOG").unwrap()).unwrap();
                let requests: Vec<_> = log
                    .lines()
                    .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                    .filter(|row| row["method"] == "POST")
                    .collect();
                let sends: Vec<_> = requests.iter().filter(|r| r["path"] == "/send").collect();
                if sends.is_empty() {
                    return false;
                }
                assert_eq!(
                    requests.iter().filter(|r| r["path"] == "/agents").count(),
                    1
                );
                assert_eq!(sends.len(), 1);
                assert_eq!(sends[0]["body"]["session"], app.active_session());
                assert_eq!(sends[0]["body"]["text"], self.prompt);
                assert_eq!(app.engine.borrow().draft(&self.original), "keep");
                self.shot("sent");
                return finish();
            }
        }
        true
    }
}

fn finish() -> bool {
    println!("E2E_PASS");
    slint::quit_event_loop().unwrap();
    false
}

pub fn start(name: &str, out: String) {
    let welcome = name == "onboarding";
    let state = std::cell::RefCell::new(Walk {
        start: Instant::now(),
        stage: 0,
        out,
        prefix: String::new(),
        prompt: String::new(),
        original: String::new(),
    });
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        move || {
            let Some(w) = crate::window() else { return };
            let mut walk = state.borrow_mut();
            if walk.start.elapsed() >= Duration::from_secs(45) {
                walk.shot("timeout");
                panic!("first-run stage {} timed out", walk.stage);
            }
            if if welcome {
                walk.welcome(&w)
            } else {
                walk.draft(&w)
            } {
                println!(
                    "ok  stage {} in {} ms",
                    walk.stage,
                    walk.start.elapsed().as_millis()
                );
                walk.stage += 1;
            }
        },
    );
    thread_local! { static DRIVER: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) }; }
    DRIVER.set(Some(timer));
}
