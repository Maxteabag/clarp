//! Focused application wiring, startup, event-pump, and UI refresh submodules
//! decomposed out of `main.rs`.

pub mod events;
pub mod refresh;
#[cfg(test)]
mod refresh_tests;
pub mod startup;
pub mod wire;
