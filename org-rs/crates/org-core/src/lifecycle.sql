-- Keep reservations independent of the visible directory. A stopped ID is
-- never reused, even if its assignment has been removed by an administrator.
CREATE TABLE IF NOT EXISTS host_jobs (
    host_id TEXT PRIMARY KEY,
    org_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    phase TEXT NOT NULL CHECK (phase IN ('pending','ready','stopping','stopped')),
    developer INTEGER NOT NULL DEFAULT 0,
    org_hash TEXT,
    authority TEXT,
    pending_secret TEXT,
    owner_hash TEXT UNIQUE,
    lease TEXT,
    lease_until INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS one_personal_job
    ON host_jobs(org_id,user_id) WHERE phase IN ('pending','ready');
CREATE INDEX IF NOT EXISTS stop_jobs ON host_jobs(org_id,user_id,phase);
CREATE INDEX IF NOT EXISTS pending_host_stops
    ON host_jobs(org_id,lease_until,host_id) WHERE phase='stopping';
CREATE INDEX IF NOT EXISTS host_credentials ON tokens(host_id) WHERE kind='host';
CREATE INDEX IF NOT EXISTS personal_assignments ON managed_hosts(org_id,user_id,disabled);

CREATE TRIGGER IF NOT EXISTS retire_host_tokens
AFTER UPDATE OF disabled,user_id,group_slug,host_url,host_token_enc ON managed_hosts
WHEN NEW.disabled != 0 OR NEW.user_id IS NOT OLD.user_id
    OR NEW.group_slug IS NOT OLD.group_slug OR NEW.host_url != OLD.host_url
    OR NEW.host_token_enc != OLD.host_token_enc
BEGIN
    UPDATE tokens SET revoked=1 WHERE kind='host' AND host_id=OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS delete_host_tokens
AFTER DELETE ON managed_hosts
BEGIN
    UPDATE tokens SET revoked=1 WHERE kind='host' AND host_id=OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS revoke_retired_job
AFTER UPDATE OF phase ON host_jobs WHEN NEW.phase='stopping'
BEGIN
    UPDATE tokens SET revoked=1 WHERE kind='host' AND host_id=NEW.host_id;
END;

-- Old SCIM issuers are recorded by the existing audit chain.
INSERT OR IGNORE INTO org_meta(key,value)
    SELECT 'scim_issuer',actor_user_id FROM audit_log
    WHERE action='scim.token_create' AND outcome='success' AND actor_user_id IS NOT NULL
      AND EXISTS(SELECT 1 FROM org_meta WHERE key='scim_token_hash')
    ORDER BY seq DESC LIMIT 1;
CREATE TRIGGER IF NOT EXISTS retire_scim_issuer
AFTER UPDATE OF active,role ON users
WHEN (NEW.active=0 OR NEW.role!='org_owner')
 AND OLD.id=(SELECT value FROM org_meta WHERE key='scim_issuer')
BEGIN
    DELETE FROM org_meta WHERE key IN ('scim_token_hash','scim_issuer');
END;

-- A callback carries no user ID until after the network exchange. Fence it
-- against account transitions using a monotonic counter, even in the same ms.
CREATE TABLE IF NOT EXISTS login_boundaries (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id TEXT NOT NULL UNIQUE
);
CREATE TRIGGER IF NOT EXISTS fence_login
AFTER UPDATE OF active ON users WHEN NEW.active!=OLD.active
BEGIN
    DELETE FROM login_boundaries WHERE user_id=NEW.id;
    INSERT INTO login_boundaries(user_id) VALUES(NEW.id);
END;
CREATE TABLE IF NOT EXISTS login_starts (
    state TEXT PRIMARY KEY REFERENCES oidc_states(state) ON DELETE CASCADE,
    generation INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS begin_login
AFTER INSERT ON oidc_states
BEGIN
    INSERT INTO login_starts(state,generation)
        VALUES(NEW.state,coalesce((SELECT max(generation) FROM login_boundaries),0));
END;
CREATE TABLE IF NOT EXISTS login_issuers (
    user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    issuer TEXT NOT NULL
);
INSERT OR IGNORE INTO login_issuers(user_id,issuer)
    SELECT u.id,json_extract(m.value,'$.issuer_url') FROM users u,org_meta m
    WHERE m.key='oidc_config' AND json_valid(m.value) AND u.external_id IS NOT NULL
    AND EXISTS(SELECT 1 FROM audit_log a WHERE a.actor_user_id=u.id
               AND a.action='oidc.login' AND a.outcome='success');

-- The existing chain detects tampering. Keep the member retirement receipt
-- immutable even through maintenance SQL, including replacement by sequence.
CREATE TRIGGER IF NOT EXISTS offboarding_no_update
BEFORE UPDATE ON audit_log
WHEN OLD.action='user_offboarded' OR EXISTS(
    SELECT 1 FROM audit_log WHERE seq=NEW.seq AND action='user_offboarded')
BEGIN
    SELECT RAISE(ABORT, 'offboarding history is append-only');
END;
CREATE TRIGGER IF NOT EXISTS offboarding_no_delete
BEFORE DELETE ON audit_log WHEN OLD.action='user_offboarded'
BEGIN
    SELECT RAISE(ABORT, 'offboarding history is append-only');
END;
CREATE TRIGGER IF NOT EXISTS offboarding_no_replace
BEFORE INSERT ON audit_log WHEN EXISTS(
    SELECT 1 FROM audit_log WHERE seq=NEW.seq AND action='user_offboarded')
BEGIN
    SELECT RAISE(ABORT, 'offboarding history is append-only');
END;

-- The owner may prepare an isolated identity and volume before login.
-- A reservation holds neither a credential nor a published assignment.
CREATE TABLE IF NOT EXISTS host_reservations (
    org_id TEXT NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    host_id TEXT NOT NULL UNIQUE,
    PRIMARY KEY (org_id,user_id)
);
CREATE TRIGGER IF NOT EXISTS retire_host_reservation
AFTER UPDATE OF active, role ON users
WHEN NEW.active=0 OR NEW.role='external_guest'
BEGIN
    DELETE FROM host_reservations WHERE user_id=NEW.id;
END;
