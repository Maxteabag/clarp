#![allow(clippy::unwrap_used)]
use clarp_kernel::heard::inventory;
use serde_json::{Value, json};

#[test]
fn the_linux_catalog_shows_the_models_in_the_reference_order() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/transcription-inventory.json")).unwrap();
    for case in fixture["catalog"].as_array().unwrap() {
        let record = &case["record"];
        let files = case["files"].as_array().unwrap();
        let mut models = Vec::new();
        if inventory::installed(record, |name| files.iter().any(|file| file == name)) {
            models.push(inventory::public_record(record).unwrap());
        }
        assert_eq!(json!(models), case["models"]);
        let installed = models
            .iter()
            .map(|record| record["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(json!(inventory::catalog(&installed)), case["catalog"]);
    }
}

#[test]
fn cohere_transcribe_records_validate_packed_or_unpacked_files_and_catalog_state() {
    let nano = inventory::install_model("cohere-transcribe:2.0-nano")
        .unwrap()
        .installed_record();
    assert!(!inventory::installed(&nano, |_| false));
    assert!(inventory::installed(&nano, |name| {
        inventory::COHERE_TRANSCRIBE_FILES.contains(&name)
    }));
    assert!(inventory::installed(&nano, |name| {
        inventory::COHERE_TRANSCRIBE_UNPACKED_FILES.contains(&name)
    }));
    // Dropping any single required file marks the installation incomplete.
    for missing in inventory::COHERE_TRANSCRIBE_FILES {
        assert!(
            !inventory::installed(&nano, |name| {
                name != *missing && inventory::COHERE_TRANSCRIBE_FILES.contains(&name)
            }),
            "missing {missing} should be rejected"
        );
    }
    let rows = inventory::catalog(&["cohere-transcribe:2.0-nano".to_owned()]);
    let nano_row = rows
        .iter()
        .find(|row| row["id"] == "cohere-transcribe:2.0-nano")
        .unwrap();
    assert_eq!(nano_row["installed"], true);
    assert_eq!(nano_row["status"], "installed");
    assert_eq!(nano_row["supported"], true);
    assert_eq!(nano_row["languages"], json!(["multilingual"]));
    let full_row = rows
        .iter()
        .find(|row| row["id"] == "cohere-transcribe:2.0")
        .unwrap();
    assert_eq!(full_row["installed"], false);
    assert_eq!(full_row["status"], "available");
    assert_eq!(full_row["weight"], "very-heavy");
    assert_eq!(full_row["download_bytes"], 2_300_000_000u64);
}
