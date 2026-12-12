-- An idle Host has no entry. A new random revision on every report fences
-- outstanding probes, including across an idle/delete/re-enroll cycle.
CREATE TABLE IF NOT EXISTS host_activity (
    host_id TEXT PRIMARY KEY REFERENCES managed_hosts(id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL REFERENCES tokens(token_hash) ON DELETE CASCADE,
    revision TEXT NOT NULL,
    due_ms INTEGER NOT NULL,
    expires_ms INTEGER NOT NULL,
    failures INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS activity_due ON host_activity(due_ms);
CREATE INDEX IF NOT EXISTS activity_token ON host_activity(token_hash);
CREATE INDEX IF NOT EXISTS activity_binding ON tokens(host_id, user_id, kind);

CREATE TRIGGER IF NOT EXISTS activity_assignment_changed
AFTER UPDATE ON managed_hosts
WHEN NEW.disabled != 0 OR NEW.user_id IS NOT OLD.user_id
 OR NEW.group_slug IS NOT OLD.group_slug OR NEW.org_id != OLD.org_id
 OR NEW.host_mode != OLD.host_mode OR NEW.host_url != OLD.host_url
 OR NEW.host_token_enc != OLD.host_token_enc
BEGIN
    DELETE FROM host_activity WHERE host_id = OLD.id;
END;

-- An upsert that retains a previous secret must never retarget that secret.
CREATE TRIGGER IF NOT EXISTS activity_owner_origin
BEFORE UPDATE OF host_url ON managed_hosts
WHEN NEW.host_url != OLD.host_url AND OLD.host_token_enc != ''
 AND NEW.host_token_enc = OLD.host_token_enc
 AND (OLD.user_id IS NOT NULL OR NEW.user_id IS NOT NULL)
BEGIN
    SELECT RAISE(ABORT, 'new Host origin requires a new owner credential');
END;

CREATE TRIGGER IF NOT EXISTS activity_token_revoked
AFTER UPDATE ON tokens
WHEN OLD.kind = 'host' AND (NEW.revoked != 0 OR NEW.kind != 'host'
 OR NEW.user_id IS NOT OLD.user_id OR NEW.host_id IS NOT OLD.host_id)
BEGIN
    DELETE FROM host_activity WHERE token_hash = OLD.token_hash;
END;

CREATE TRIGGER IF NOT EXISTS activity_owner_disabled
AFTER UPDATE OF active, role ON users
WHEN NEW.active = 0 OR NEW.role = 'external_guest'
BEGIN
    DELETE FROM host_activity WHERE token_hash IN
        (SELECT token_hash FROM tokens WHERE user_id = NEW.id AND kind = 'host');
END;
