-- Retain the original attribution even if a member leaves or a group is renamed.
CREATE TABLE IF NOT EXISTS usage_ledger (
    event_id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    group_slug TEXT,
    service TEXT NOT NULL CHECK (service IN ('llm','live_voice','tts','stt')),
    input_units INTEGER NOT NULL CHECK (input_units >= 0),
    output_units INTEGER NOT NULL CHECK (output_units >= 0),
    cached_units INTEGER NOT NULL CHECK (cached_units >= 0),
    cost_usd_micros INTEGER NOT NULL CHECK (cost_usd_micros >= 0),
    cost_nok_micros INTEGER NOT NULL CHECK (cost_nok_micros >= 0),
    ts_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS usage_window ON usage_ledger(ts_ms);
CREATE INDEX IF NOT EXISTS usage_user_window ON usage_ledger(user_id, ts_ms);

CREATE TABLE IF NOT EXISTS usage_budgets (
    user_id TEXT UNIQUE REFERENCES users(id) ON DELETE CASCADE,
    group_id TEXT UNIQUE REFERENCES groups(id) ON DELETE CASCADE,
    monthly_usd_micros INTEGER NOT NULL CHECK (monthly_usd_micros >= 0),
    enforcement TEXT NOT NULL CHECK (enforcement IN ('soft','hard')),
    CHECK ((user_id IS NULL) <> (group_id IS NULL))
) STRICT;

-- Count all memberships at charge time, including targets without a cap yet.
-- Never join this projection into the service summary.
CREATE TABLE IF NOT EXISTS usage_monthly_spend (
    month TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('user','group')),
    target_id TEXT NOT NULL,
    spent_usd_micros INTEGER NOT NULL CHECK (spent_usd_micros >= 0),
    PRIMARY KEY (month, kind, target_id)
) STRICT;

-- One optional member estimate per metered event. Attribution and currency
-- always come from the immutable ledger.
CREATE TABLE IF NOT EXISTS usage_feedback (
    event_id TEXT PRIMARY KEY REFERENCES usage_ledger(event_id) ON DELETE CASCADE,
    minutes_saved INTEGER NOT NULL CHECK(minutes_saved BETWEEN 0 AND 1440),
    submitted_ms INTEGER NOT NULL
) STRICT;

-- A provider call has no trustworthy price until its usage report arrives.
-- Track the payer so membership and cap changes use the same targets as settlement.
CREATE TABLE IF NOT EXISTS usage_inflight (
    reservation_id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS usage_inflight_user ON usage_inflight(user_id, expires_ms);
CREATE INDEX IF NOT EXISTS usage_inflight_expiry ON usage_inflight(expires_ms);
