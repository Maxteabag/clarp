-- Nothing is added to this queue until the proposer consents to this exact
-- audience and the complete candidate has passed the sharing gate.
CREATE TABLE IF NOT EXISTS skill_proposals (
    id TEXT PRIMARY KEY,
    proposer_id TEXT NOT NULL REFERENCES users(id),
    scope TEXT NOT NULL,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    description TEXT NOT NULL,
    content TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','approved','rejected','withdrawn')),
    reviewer_id TEXT REFERENCES users(id),
    reviewed_at INTEGER,
    skill_id TEXT UNIQUE,
    CHECK ((status = 'approved') = (skill_id IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS proposals_by_author ON skill_proposals(proposer_id, created_at);
CREATE INDEX IF NOT EXISTS proposals_by_scope ON skill_proposals(scope, status);
CREATE UNIQUE INDEX IF NOT EXISTS pending_skill_submission
    ON skill_proposals(proposer_id,scope,name,version,sha256) WHERE status='pending';

-- Retain a receipt for the queue, but stop serving the submitted text on
-- withdrawal, including an automatic withdrawal at offboarding.
CREATE TRIGGER IF NOT EXISTS clear_withdrawn_draft AFTER UPDATE OF status ON skill_proposals
WHEN NEW.status='withdrawn'
BEGIN
    UPDATE skill_proposals SET content='',description='',name='',version='',sha256='' WHERE id=NEW.id;
END;

-- Consent belongs to the individual. Losing a membership also loses its opt-in.
CREATE TABLE IF NOT EXISTS skill_subscriptions (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    scope TEXT NOT NULL,
    PRIMARY KEY(user_id,scope)
);
CREATE TRIGGER IF NOT EXISTS leave_skill_group AFTER DELETE ON group_members
BEGIN
    DELETE FROM skill_subscriptions WHERE user_id=OLD.user_id
        AND scope='group:'||(SELECT slug FROM groups WHERE id=OLD.group_id);
    UPDATE skill_proposals SET status='withdrawn'
        WHERE proposer_id=OLD.user_id AND status='pending'
        AND scope='group:'||(SELECT slug FROM groups WHERE id=OLD.group_id);
END;
CREATE TRIGGER IF NOT EXISTS remove_skill_group BEFORE DELETE ON groups
BEGIN
    DELETE FROM skill_subscriptions WHERE scope='group:'||OLD.slug;
    UPDATE skill_proposals SET status='withdrawn'
        WHERE scope='group:'||OLD.slug AND status='pending';
    DELETE FROM skills WHERE scope='group:'||OLD.slug
        AND id IN (SELECT skill_id FROM skill_proposals WHERE status='approved');
END;
CREATE TRIGGER IF NOT EXISTS retire_skill_consent AFTER UPDATE OF role,active ON users
WHEN NEW.active=0 OR NEW.role='external_guest'
BEGIN
    DELETE FROM skill_subscriptions WHERE user_id=NEW.id;
    UPDATE skill_proposals SET status='withdrawn'
        WHERE proposer_id=NEW.id AND status='pending';
END;

-- A legacy upsert cannot replace approved bytes or widen their audience.
-- An administrator can still disable or remove a published skill.
CREATE TRIGGER IF NOT EXISTS preserve_promoted_skill BEFORE UPDATE ON skills
WHEN EXISTS(SELECT 1 FROM skill_proposals WHERE skill_id=OLD.id) AND
    (OLD.id<>NEW.id OR OLD.scope<>NEW.scope OR OLD.name<>NEW.name
    OR OLD.version<>NEW.version OR OLD.content<>NEW.content OR OLD.sha256<>NEW.sha256
    OR OLD.description<>NEW.description OR OLD.policy<>NEW.policy OR OLD.tags_json<>NEW.tags_json)
BEGIN
    SELECT RAISE(ABORT,'immutable approved skill');
END;
