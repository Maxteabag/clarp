//! Toolkit-free headless presenter and view-model projection layer (`clarp-presenter`).
//!
//! This crate sits between `clarp-engine` and `clarp-slint` in the desktop
//! workspace DAG:
//!
//! ```text
//! clarp-core -> clarp-net -> clarp-engine -> clarp-presenter -> clarp-slint
//! ```
//!
//! Every module in `clarp-presenter` compiles and unit-tests without Slint,
//! `slint-build`, or any GUI/windowing dependencies.

pub mod artifact_panel;
pub mod artifacts;
pub mod artifacts_library;
pub mod badges;
pub mod catalogue;
pub mod dashboards;
pub mod engine_adapters;
pub mod explorer_nav;
pub mod forms;
pub mod intentions;
pub mod launch;
pub mod live;
pub mod loaded_skills;
pub mod mentions;
pub mod org;
pub mod org_governance;
pub mod ports;
pub mod processes;
pub mod profile;
pub mod publications;
pub mod quick_summon;
pub mod refresh;
pub mod settings;
pub mod settings_layout;
pub mod settings_search;
pub mod stories;
pub mod teams;
pub mod triage;
pub mod unasked;
pub mod updates;
