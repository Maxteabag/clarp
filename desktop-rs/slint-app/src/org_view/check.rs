//! Headless organization checks. See slint-app/tests/org_console.py for the
//! isolated servers and independent assertions on actual request bodies.
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::{AppWindow, OrgBridge, OrgConsole, OrgGovBridge, headless};
use i_slint_core::accessibility::AccessibleStringProperty;
use i_slint_core::item_tree::ItemRc;
use i_slint_core::window::WindowInner;
use slint::{ComponentHandle, Model};

fn item(w: &AppWindow, id: &str) -> Option<ItemRc> {
    fn find(item: ItemRc, id: &str) -> Option<ItemRc> {
        if item
            .accessible_string_property(AccessibleStringProperty::Id)
            .is_some_and(|s| s.as_str() == id)
        {
            return Some(item);
        }
        let mut child = item.first_child();
        while let Some(current) = child {
            child = current.next_sibling();
            if let Some(found) = find(current, id) {
                return Some(found);
            }
        }
        None
    }
    find(
        ItemRc::new_root(WindowInner::from_pub(w.window()).component()),
        id,
    )
}

fn center(w: &AppWindow, id: &str) -> (f32, f32) {
    let item = item(w, id).unwrap_or_else(|| panic!("missing control {id}"));
    let rect = item.geometry();
    let p = item.map_to_window(rect.origin);
    let (width, height, _) = headless::size_from_env();
    let (right, bottom) = (p.x + rect.size.width, p.y + rect.size.height);
    assert!(
        p.x >= 0.
            && right <= width as f32 + 1.
            && p.y >= 0.
            && bottom <= height as f32 + 1.
            && rect.size.width > 1.
            && rect.size.height > 1.,
        "{id} outside {width}x{height}: ({},{})-({right},{bottom})",
        p.x,
        p.y
    );
    ((p.x + right) / 2., (p.y + bottom) / 2.)
}

fn click(w: &AppWindow, id: &str) {
    let (x, y) = center(w, id);
    headless::click(x, y);
}

fn join(b: &OrgBridge<'_>, key: &str) {
    let base = std::env::var("CLARP_TEST_ORG").unwrap();
    assert!(base.starts_with("http://127.0.0.1:"));
    let mut url = url::Url::parse("clarp://org-join").unwrap();
    url.query_pairs_mut()
        .append_pair("code", key)
        .append_pair("url", &base);
    b.set_join_input(url.to_string().into());
    b.invoke_submit_join();
}

fn verify_warning(c: &OrgConsole<'_>, action: &str) {
    assert_eq!(c.get_confirm_label().as_str(), action);
    let question = c.get_question();
    for expected in [
        action,
        "Sky",
        "sky@example.test",
        "signs them out",
        "revokes their invitations and access",
        "suspends their personal managed Host",
    ] {
        assert!(
            question.contains(expected),
            "missing {expected} in {question}"
        );
    }
}

fn cleared(w: &AppWindow) {
    state_cleared(w);
    assert!(item(w, "org-members").is_none() && item(w, "org-budgets").is_none());
}

fn state_cleared(w: &AppWindow) {
    let b = w.global::<OrgBridge>();
    let c = w.global::<OrgConsole>();
    assert!(!c.get_allowed() && b.get_active_tab() == "connect");
    assert!(b.get_created_invite_code().is_empty() && b.get_created_invite_url().is_empty());
    assert!(b.get_invite_email().is_empty() && c.get_query().is_empty());
    assert_eq!(
        c.get_people().row_count()
            + c.get_caps().row_count()
            + c.get_usage().row_count()
            + c.get_targets().row_count(),
        0
    );
    assert!(c.get_amount().is_empty() && c.get_total().is_empty() && c.get_question().is_empty());
    b.invoke_select_tab("members".into());
    b.invoke_select_tab("budgets".into());
    assert_eq!(b.get_active_tab(), "connect");
}

const STAGES: [&str; 31] = [
    "signed out, both tabs hidden",
    "owner tabs and role options",
    "503 error and retry",
    "member details, statuses and invite fields",
    "create and duplicate submission",
    "copy destination-aware link and refresh",
    "search invites and cancel revocation",
    "confirm revocation",
    "revoked code removed, review role change",
    "role updated, disable",
    "disabled, re-enable",
    "enabled, offboard available",
    "offboard warning, cancel and review again",
    "confirm offboarding only once",
    "reloaded disabled member and revoked invitation, open budgets",
    "four services and totals, edit user cap",
    "saved user cap, choose group",
    "review hard zero cap",
    "confirm group cap",
    "exceeded group cap, refresh",
    "zero persists",
    "service breakdown",
    "start delayed directory load",
    "sign out while response pending",
    "signed-out frame contains neither tab",
    "admin tabs without owner role",
    "admin cannot manage owner or grant ownership",
    "old response ignored",
    "role loss clears both tabs",
    "group admin cannot open console",
    "request denied by server",
];

struct Check {
    out: String,
    control: PathBuf,
    stage: u32,
    since: Instant,
    signed_out_frame: u64,
}

impl Check {
    fn mark(&self, name: &str) {
        std::fs::write(self.control.join(name), []).unwrap();
    }
    fn shot(&self, name: &str) {
        headless::save_frame(&format!("{}/{name}.png", self.out)).unwrap();
    }
    fn tick(&mut self) {
        let w = crate::window().unwrap();
        let b = w.global::<OrgBridge>();
        let c = w.global::<OrgConsole>();
        assert!(
            self.since.elapsed() < Duration::from_secs(25),
            "stage {} timed out: {} {}",
            self.stage,
            b.get_error_message(),
            c.get_error()
        );
        if c.get_loading() && self.stage != 23 || b.get_busy() {
            return;
        }
        let sky = || c.get_people().iter().find(|p| p.id == "sky").unwrap();
        match self.stage {
            0 => {
                assert!(crate::commands::run(
                    &crate::app().unwrap(),
                    &w,
                    "organization"
                ));
                cleared(&w);
                join(&b, "owner");
            }
            1 => {
                assert_eq!(b.get_user_role(), "org_owner");
                assert_eq!(c.get_invite_roles().row_count(), 4);
                assert_eq!(c.get_roles().row_count(), 5);
                center(&w, "org-budgets");
                click(&w, "org-members");
            }
            2 => {
                assert_eq!(b.get_active_tab(), "members");
                assert!(!c.get_error().is_empty());
                self.shot("retry");
                click(&w, "org-retry");
            }
            3 => {
                assert!(c.get_error().is_empty());
                assert_eq!(c.get_people().row_count(), 8);
                assert!(sky().detail.contains("Blue") && sky().detail.contains("design"));
                assert!(
                    !c.get_people()
                        .iter()
                        .find(|p| p.id == "guest")
                        .unwrap()
                        .active
                );
                assert!(
                    !c.get_people()
                        .iter()
                        .find(|p| p.id == "owner")
                        .unwrap()
                        .manageable
                );
                for status in ["Accepted", "Expired", "Revoked"] {
                    assert!(
                        c.get_people()
                            .iter()
                            .any(|p| p.invitation && p.status.as_str() == status && !p.revocable)
                    );
                }
                self.shot("members");
                center(&w, "invite-role");
                click(&w, "invite-name");
                headless::type_text("New");
                click(&w, "invite-email");
                headless::type_text("new@example.test");
                assert_eq!(b.get_invite_name(), "New");
                assert_eq!(b.get_invite_email(), "new@example.test");
                b.set_invite_groups("design, research".into());
                c.set_invite_index(4);
                b.invoke_submit_create_invite();
                assert!(!c.get_loading());
                c.set_invite_index(1);
                super::refresh_active(&w);
            }
            4 => {
                click(&w, "invite-create");
                assert!(c.get_loading());
                b.invoke_submit_create_invite();
            }
            5 => {
                assert_eq!(b.get_created_invite_code(), "once+&");
                let url = b.get_created_invite_url();
                assert!(url.starts_with("pod://org-join?org_id=team&code=once%2B%26&url="));
                assert_eq!(url.matches("url=").count(), 1);
                assert_eq!(
                    clarp_core::org_client::parse_org_join_link(&url).server_url,
                    std::env::var("CLARP_TEST_ORG").ok()
                );
                self.shot("receipt");
                click(&w, "invite-copy");
                assert_eq!(
                    crate::platform::clipboard::text().as_deref(),
                    Some(url.as_str())
                );
                super::refresh_active(&w);
            }
            6 => {
                assert_eq!(b.get_created_invite_code(), "once+&");
                c.set_query("NEW@".into());
                c.invoke_search();
                assert_eq!(c.get_people().row_count(), 1);
                assert!(c.get_people().row_data(0).unwrap().revocable);
                c.invoke_revoke("fresh".into());
                assert!(!c.get_question().is_empty());
                c.invoke_confirm(false);
                assert!(!c.get_loading());
                c.invoke_revoke("fresh".into());
            }
            7 => click(&w, "org-confirm"),
            8 => {
                assert!(b.get_created_invite_code().is_empty());
                assert!(!c.get_people().row_data(0).unwrap().revocable);
                c.set_query("sky".into());
                c.invoke_search();
                c.invoke_offboard("owner".into());
                c.invoke_change_role("owner".into(), 0);
                c.invoke_toggle_active("owner".into());
                assert!(c.get_question().is_empty());
                c.invoke_change_role("sky".into(), 1);
                assert!(c.get_question().contains("Sky"));
                c.invoke_confirm(true);
            }
            9 => {
                assert_eq!(sky().role, "Group admin");
                c.invoke_toggle_active("sky".into());
                verify_warning(&c, "Disable");
                c.invoke_confirm(true);
            }
            10 => {
                assert!(!sky().active);
                assert!(item(&w, "org-offboard:sky").is_none());
                c.invoke_offboard("sky".into());
                assert!(c.get_question().is_empty());
                c.invoke_toggle_active("sky".into());
                c.invoke_confirm(true);
            }
            11 => {
                assert!(sky().active);
                self.shot("filtered");
                click(&w, "org-offboard:sky");
            }
            12 => {
                verify_warning(&c, "Offboard");
                self.shot("offboard");
                c.invoke_confirm(false);
                assert!(sky().active && !c.get_loading());
                c.invoke_offboard("sky".into());
            }
            13 => {
                verify_warning(&c, "Offboard");
                click(&w, "org-confirm");
                assert!(c.get_loading());
                c.invoke_confirm(true);
            }
            14 => {
                assert!(!sky().active && sky().detail.contains("No Host assigned"));
                assert!(
                    c.get_people()
                        .iter()
                        .any(|r| r.id == "withdrawn" && r.status == "Revoked")
                );
                assert!(item(&w, "org-offboard:sky").is_none());
                self.shot("offboarded");
                click(&w, "org-budgets");
            }
            15 => {
                assert_eq!(b.get_active_tab(), "budgets");
                assert_eq!(c.get_usage().row_count(), 4);
                assert_eq!(c.get_total(), "1.00 USD · 10.00 NOK");
                for service in [
                    "Language models",
                    "Live voice",
                    "Text to speech",
                    "Speech to text",
                ] {
                    assert!(c.get_usage().iter().any(|r| r.service.as_str() == service
                        && r.user.contains("Sky")
                        && r.units.contains("Cached 3")));
                }
                assert!(c.get_usage().iter().any(|r| r.group.contains("design")));
                center(&w, "budget-target");
                center(&w, "budget-save");
                self.shot("budgets");
                let cap = c.get_caps().row_data(0).unwrap();
                assert!(cap.target.contains("Sky") && cap.spend.contains("2.00"));
                c.invoke_choose_target(cap.index);
                assert_eq!(c.get_amount(), "10");
                c.set_amount("-1".into());
                c.invoke_save_cap();
                assert!(!c.get_error().is_empty() && !c.get_loading());
                c.set_amount("3,5".into());
                c.invoke_save_cap();
            }
            16 => {
                assert!(c.get_caps().row_data(0).unwrap().spend.contains("3.50"));
                let i = c
                    .get_targets()
                    .iter()
                    .position(|s| s == "Group: design")
                    .unwrap();
                c.invoke_choose_target(i as i32);
                assert!(c.get_amount().is_empty());
                c.set_amount("0".into());
            }
            17 => {
                click(&w, "budget-hard");
                click(&w, "budget-save");
                assert!(c.get_question().contains("design"));
            }
            18 => click(&w, "org-confirm"),
            19 => {
                assert!(
                    c.get_caps()
                        .iter()
                        .any(|r| r.exceeded && r.hard && r.target.contains("design"))
                );
                super::refresh_active(&w);
            }
            20 => {
                assert_eq!(c.get_amount(), "0");
                assert!(c.get_hard());
                self.shot("limits");
                let (width, height, _) = headless::size_from_env();
                headless::wheel(width as f32 / 2., height as f32 * 0.75, -1600.);
            }
            21 => self.shot("services"),
            22 => {
                self.mark("hold");
                w.global::<OrgGovBridge>().invoke_provision_managed_host();
                click(&w, "org-members");
            }
            23 => {
                if !self.control.join("waiting").exists()
                    || !self.control.join("preparing").exists()
                {
                    return;
                }
                assert!(c.get_loading());
                b.set_invite_email("draft@example.test".into());
                assert!(w.global::<OrgGovBridge>().get_managed_host_busy());
                b.invoke_sign_out();
                assert!(!w.global::<OrgGovBridge>().get_managed_host_busy());
                state_cleared(&w);
                // The model clears synchronously. Slint removes the conditional
                // tab elements when it next lays out and paints the window.
                self.signed_out_frame = headless::frames_drawn();
                headless::full_frame();
            }
            24 => {
                if headless::frames_drawn() == self.signed_out_frame {
                    return;
                }
                cleared(&w);
                self.shot("signed-out");
                join(&b, "admin");
            }
            25 => {
                assert!(c.get_allowed());
                assert_eq!(c.get_roles().row_count(), 4);
                click(&w, "org-members");
            }
            26 => {
                assert!(
                    !c.get_people()
                        .iter()
                        .find(|p| p.id == "owner")
                        .unwrap()
                        .manageable
                );
                c.invoke_change_role("sky".into(), 4);
                c.invoke_offboard("owner".into());
                c.invoke_change_role("owner".into(), 0);
                c.invoke_toggle_active("owner".into());
                assert!(c.get_question().is_empty());
                self.mark("release");
            }
            27 => {
                if !self.control.join("released").exists() {
                    return;
                }
                assert!(c.get_people().iter().all(|p| p.id != "stale"));
                self.mark("demote");
                b.invoke_check_health();
            }
            28 => {
                assert_eq!(b.get_user_role(), "member");
                cleared(&w);
                self.shot("demoted");
                join(&b, "lead");
            }
            29 => {
                assert_eq!(b.get_user_role(), "group_admin");
                cleared(&w);
                join(&b, "owner");
            }
            30 => {
                self.mark("deny");
                click(&w, "org-members");
            }
            31 => {
                assert!(!b.get_error_message().is_empty());
                cleared(&w);
                println!("E2E_PASS");
                slint::quit_event_loop().unwrap();
                return;
            }
            _ => unreachable!(),
        }
        println!("ok  org-console {}", STAGES[self.stage as usize]);
        self.stage += 1;
        self.since = Instant::now();
    }
}

pub fn start(out: String) {
    let check = Check {
        out,
        control: std::env::var_os("CLARP_ORG_CONTROL").unwrap().into(),
        stage: 0,
        since: Instant::now(),
        signed_out_frame: 0,
    };
    let timer = slint::Timer::default();
    let state = std::cell::RefCell::new(check);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(140),
        move || state.borrow_mut().tick(),
    );
    thread_local! {static DRIVER:std::cell::RefCell<Option<slint::Timer>>=const {std::cell::RefCell::new(None)};}
    DRIVER.set(Some(timer));
}

/// Exercise the actual Slint event bindings with an isolated window. The
/// authenticated requests and callback server are covered in clarp-net.
#[test]
fn connectors_settings_and_org_controls_dispatch_the_displayed_row() {
    // Use a main-thread-sized stack to construct the full generated window.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(check_connector_controls)
        .unwrap()
        .join()
        .unwrap();
}

#[cfg(test)]
fn check_connector_controls() {
    use crate::SettingRow;
    use std::{cell::RefCell, rc::Rc};
    use slint::{ModelRc, VecModel};

    let (width, height, scale) = headless::size_from_env();
    headless::install(width, height, scale).unwrap();
    let w = AppWindow::new().unwrap();
    let actions = Rc::new(RefCell::new(Vec::new()));
    let events = actions.clone();
    w.on_setting_changed(move |id, delta| events.borrow_mut().push((id.to_string(), delta)));
    let events = actions.clone();
    let b = w.global::<OrgBridge>();
    b.on_connector_action(move |id| events.borrow_mut().push((id.to_string(), 0)));
    let rows = ModelRc::new(VecModel::from(vec![
        SettingRow {
            kind: "action".into(),
            id: "connector:sample:connect:0".into(),
            label: "Notes".into(),
            detail: "Connect".into(),
            ..Default::default()
        },
        SettingRow {
            kind: "toggle".into(),
            id: "connector:sample:policy:0".into(),
            label: "Approval".into(),
            detail: "Off".into(),
            ..Default::default()
        },
    ]));
    w.set_setting_rows(rows.clone());
    w.set_settings_scope("host".into());
    w.set_setting_current(0);
    w.set_surface("settings".into());
    w.show().unwrap();
    w.window().set_size(slint::LogicalSize::new(width as f32, height as f32));
    headless::set_active(true);
    w.invoke_focus_settings();
    headless::press(slint::platform::Key::Return);
    headless::press(slint::platform::Key::DownArrow);
    headless::press(slint::platform::Key::Return);

    w.set_surface("organization".into());
    b.set_signed_in(true);
    b.set_active_tab("connectors".into());
    b.set_connector_rows(rows);
    headless::after_draw(Some(Box::new(|| slint::quit_event_loop().unwrap())));
    slint::run_event_loop().unwrap();
    headless::after_draw(None);
    center(&w, "org-connectors");
    click(&w, "connector:sample:connect:0");
    click(&w, "connector:sample:policy:0");
    assert_eq!(*actions.borrow(), [
        ("connector:sample:connect:0".into(), 0),
        ("connector:sample:policy:0".into(), 0),
        ("connector:sample:connect:0".into(), 0),
        ("connector:sample:policy:0".into(), 0),
    ]);
    w.hide().unwrap();
}
