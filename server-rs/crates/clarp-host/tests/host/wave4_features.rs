//! Calls, Voice, Meetings, and the 4 events-only features (Podcasts, CarMode, Watch, Flic):
//! all 14 optional modules are `PodHostFeature`s in `features::CATALOG` with zero legacy
//! fallback. Disabling them removes them from `/server-info`'s `modules` manifest, skips
//! listen-first speech generation (`data/backups`), and leaves core chats and `/events` healthy.

use super::*;

const TOKEN: &str = "wave4-owner-token";

#[test]
fn disabled_calls_voice_meetings_and_events_only_modules_leave_manifest_and_skip_generation() {
    let place = Place::new("wave4-features-off");
    let off = [
        "calls", "voice", "meetings", "podcasts", "car_mode", "watch", "flic",
    ];
    let host = place.start_in(TOKEN, &[], &[("CLARP_MODULES_DISABLE", &off.join(","))]);

    let info = host.get("/server-info");
    let expected: Vec<&str> = clarp_host::modules::Module::ALL
        .iter()
        .map(|module| module.key())
        .filter(|key| !off.contains(key))
        .collect();
    assert_eq!(info["modules"], json!(expected), "{info}");

    // Calls + Voice are both off, so the listen-first generation directory is never created.
    assert!(
        !place.root.join("data/backups").exists(),
        "data/backups must not be created when calls and voice are disabled"
    );

    // Core chats still work normally with all 7 modules disabled.
    let ada = host.new_agent("Ada");
    host.send(&ada, "Hello wave 4 host", "wave4-off-1");
    wait_for("Ada answers with wave 4 modules disabled", || {
        host.turns(&ada).len() >= 2 && host.state(&ada) == "done"
    });
}

#[test]
fn full_host_publishes_all_19_modules_including_events_only_features() {
    let place = Place::new("wave4-features-on");
    let host = place.start_with(TOKEN, &[]);

    let info = host.get("/server-info");
    let modules = info["modules"].as_array().unwrap();
    for key in [
        "calls", "voice", "meetings", "podcasts", "car_mode", "watch", "flic",
    ] {
        assert!(modules.contains(&json!(key)), "{key}: {info}");
    }
    assert_eq!(modules.len(), clarp_host::modules::Module::ALL.len());
    // Calls and Voice are on, so the listen-first generation directory is prepared at boot.
    assert!(place.root.join("data/backups").is_dir());
}
