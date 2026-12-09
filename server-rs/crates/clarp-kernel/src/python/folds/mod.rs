//! The signs Python folds to something else when it folds the case of a text (`str.casefold()`), and what to.
//!
//! Written by `server-rs/tools/casefold-table.py` from the Python Host's interpreter (Unicode 15.1.0): do not
//! change it by hand. Split across `lower` and `upper` in the order of the signs, so that one is found by halving.

mod lower;
mod upper;

pub(super) fn lookup(codepoint: u32) -> Option<&'static str> {
    let table: &[(u32, &str)] = if codepoint <= lower::MAX_CODEPOINT {
        &lower::FOLDS
    } else {
        &upper::FOLDS
    };
    table
        .binary_search_by_key(&codepoint, |(from, _)| *from)
        .ok()
        .map(|at| table[at].1)
}
