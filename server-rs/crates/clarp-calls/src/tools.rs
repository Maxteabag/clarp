//! Pure live-call tool delegation, callback scheduling, and reconciliation policies.

use serde_json::{Value, json};

/// Ledger retention window (24 hours in seconds) before stale live-tool rows are pruned.
pub const LIVE_TOOL_LEDGER_TTL_SECS: f64 = 86_400.0;

/// Maximum number of function calls executed from a single voice router response.
pub const MAX_FUNCTION_CALLS_PER_ROUTE: usize = 8;

/// Returns whether a persisted live-tool ledger timestamp has expired.
pub fn ledger_row_expired(at_secs: Option<f64>, now_secs: f64) -> bool {
    at_secs.is_some_and(|at| now_secs - at >= LIVE_TOOL_LEDGER_TTL_SECS)
}

/// Builds the refusal receipt returned when the live-tool ledger is unavailable.
pub fn failed_ledger_receipt(tool: &str) -> Value {
    json!({"tool": tool, "status": "failed", "error": "ledger unavailable"})
}

/// Maps a delegation receipt status string to the persisted ledger status category.
pub fn classify_delegation_status(receipt_status: Option<&str>) -> &'static str {
    match receipt_status {
        Some("refused" | "not_forwarded") => "not_done",
        Some("unknown_delivery") => "unconfirmed",
        _ => "done",
    }
}

/// Maps a director reconciliation response (`intent_status`, `sent`) to a receipt status string.
pub fn classify_reconcile_status(intent_status: Option<&str>, sent: bool) -> &'static str {
    match intent_status {
        Some("sendt") if sent => "forwarded",
        Some("sender" | "venter") => "queued_at_regi",
        Some("feil") => "not_forwarded",
        _ => "unknown_delivery",
    }
}

/// Whether a tool execution receipt status counts as a recorded side-effect taken during a call.
pub fn is_recorded_tool_receipt_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some(
            "forwarded"
                | "queued_at_regi"
                | "already_present"
                | "unknown_delivery"
                | "scheduled"
                | "already_scheduled"
                | "cancelled"
                | "nothing_pending"
        )
    )
}

/// Whether a tool name controls live callback scheduling.
pub fn is_callback_tool(tool: Option<&str>) -> bool {
    matches!(tool, Some("schedule_callback" | "cancel_callback"))
}

/// Whether a delegation receipt represents an accepted delegation eligible for auto-callback.
pub fn is_delegation_accepted_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("forwarded" | "queued_at_regi" | "already_present")
    )
}

/// Returns the `schedule_callback` argument payload when automatic post-delegation callback
/// scheduling should fire, or `None` when disabled or already decided.
pub fn auto_callback_args(
    auto_config: &Value,
    auto_decided: bool,
    receipts: &[Value],
) -> Option<Value> {
    if auto_config.is_null() || auto_decided {
        return None;
    }
    let delegated = receipts.iter().any(|receipt| {
        receipt["tool"] == "delegate_to_agent"
            && is_delegation_accepted_status(receipt["status"].as_str())
    });
    delegated.then(|| {
        json!({
            "minutes": auto_config["minutes"],
            "reason": "status etter utdeling",
        })
    })
}

/// Merges a director outcome JSON object into a normalized delegation tool receipt.
pub fn merge_director_receipt(
    tool: &str,
    agent_name: &str,
    request_id: &str,
    outcome: &Value,
) -> Value {
    let mut receipt = json!({
        "tool": tool,
        "agent": agent_name,
        "request_id": request_id,
    });
    if let Some(fields) = outcome.as_object() {
        for (key, value) in fields {
            if key != "state" && !value.is_null() {
                receipt[key] = value.clone();
            }
        }
    }
    receipt
}
