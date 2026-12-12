//! Exercise the same second executable and protocol arguments that the
//! per-user Windows URL registration launches. Never redeem a real invite.
use super::{check, run_stages};
use crate::{OrgBridge, commands};
use slint::ComponentHandle;
use std::time::{Duration, Instant};

const INVITE: &str = "pod://org-join?code=a%2Bb%26c&org_id=test&url=https%3A%2F%2Fexample.invalid";

fn launch(link: &str) {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--pod-url", link])
        .spawn()
        .expect("launch protocol handler");
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            check(status.success(), "the second executable forwarded the URL");
            return;
        }
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            check(false, "the URL handler must exit after handing over");
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn run() {
    assert_eq!(std::env::var("CLARP_SETTINGS").as_deref(), Ok("off"));
    assert_eq!(std::env::var("CLARP_KEYRING").as_deref(), Ok("off"));
    assert!(std::env::var_os("CLARP_TEST_INSTANCE").is_some());
    run_stages(vec![
        (
            "incoming invite",
            Box::new(|app, window, _| {
                commands::open_overlay(app, window, "connection");
                app.auto_connection_page.set(true);
                launch(INVITE);
                true
            }),
        ),
        (
            "review invite",
            Box::new(|app, window, _| {
                let bridge = window.global::<OrgBridge>();
                if bridge.get_join_input() != INVITE {
                    return false;
                }
                check(
                    window.get_overlay().is_empty(),
                    "onboarding no longer covers the invitation",
                );
                check(
                    window.get_surface() == "organization" && bridge.get_active_tab() == "connect",
                    "the invite opens Organization > Connect",
                );
                check(
                    !bridge.get_signed_in() && !bridge.get_busy(),
                    "the invite awaits review",
                );
                check(
                    app.launch.borrow().is_none(),
                    "no agent was launched by a link",
                );
                launch("pod://sso");
                true
            }),
        ),
        (
            "unconfigured SSO",
            Box::new(|_, window, _| {
                let bridge = window.global::<OrgBridge>();
                if !bridge.get_error_message().contains("HTTPS") {
                    return false;
                }
                check(
                    bridge.get_join_input() == INVITE,
                    "opening the invite did not change the configured organization",
                );
                true
            }),
        ),
    ]);
}
