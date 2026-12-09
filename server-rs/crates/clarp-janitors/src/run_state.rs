//! Pure janitor run-state transition and cut-off classification logic.

/// Transport-free projection of a completed or ended turn outcome for a janitor run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcomeSummary {
    Completed,
    Failed(String),
    Interrupted(String),
    StoppedBy(String),
    Replaced,
    Withdrawn,
    FallbackStatus(String),
}

/// Decision produced when interpreting a janitor turn's end state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEndDecision {
    /// Turn was replaced and does not settle this run yet.
    Ignore,
    /// Run ended cleanly or with a failure reason.
    Ended { failed: bool, why: String },
}

/// Classifies how a janitor run's turn ended into a book-level end decision.
pub fn classify_turn_end(outcome: TurnOutcomeSummary) -> RunEndDecision {
    match outcome {
        TurnOutcomeSummary::Completed => RunEndDecision::Ended {
            failed: false,
            why: String::new(),
        },
        TurnOutcomeSummary::Failed(reason) | TurnOutcomeSummary::Interrupted(reason) => {
            RunEndDecision::Ended {
                failed: true,
                why: reason,
            }
        }
        TurnOutcomeSummary::StoppedBy(by) => RunEndDecision::Ended {
            failed: true,
            why: format!("Stopped by {by}"),
        },
        TurnOutcomeSummary::Replaced => RunEndDecision::Ignore,
        TurnOutcomeSummary::Withdrawn => RunEndDecision::Ended {
            failed: true,
            why: "Its turn was taken back before it started".to_string(),
        },
        TurnOutcomeSummary::FallbackStatus(status) => RunEndDecision::Ended {
            failed: status != "completed",
            why: String::new(),
        },
    }
}

/// Identifies `(agent_id, run_id)` pairs that were previously in-flight (`out`) and were cut off
/// by a book mutation.
pub fn find_cut_off_runs<'a>(
    before_out: impl IntoIterator<Item = (&'a str, &'a str)>,
    still_out: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    before_out
        .into_iter()
        .filter(|(_, run_id)| !still_out(run_id))
        .map(|(agent_id, run_id)| (agent_id.to_string(), run_id.to_string()))
        .collect()
}
