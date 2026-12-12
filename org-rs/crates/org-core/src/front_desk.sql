-- A desk belongs to one group. No reassignment of existing requests to a
-- different owner, even if the public desk name is later reused.
CREATE TABLE IF NOT EXISTS front_desks (
    id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    accepted INTEGER NOT NULL CHECK(accepted IN (0,1)),
    UNIQUE(id,group_id),
    FOREIGN KEY(group_id,owner_user_id) REFERENCES group_members(group_id,user_id) ON DELETE CASCADE
);

-- Only registration can project team publications into this table. Lookup
-- does not need an artifact reader, a room, an agent or a Host credential.
CREATE TABLE IF NOT EXISTS desk_publications (
    desk_id TEXT NOT NULL REFERENCES front_desks(id) ON DELETE CASCADE,
    artifact_id TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    content TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    PRIMARY KEY(desk_id,artifact_id)
);
CREATE INDEX IF NOT EXISTS desk_artifact ON desk_publications(artifact_id);
CREATE TRIGGER IF NOT EXISTS withdraw_desk_publication AFTER UPDATE ON artifacts
BEGIN
    DELETE FROM desk_publications WHERE artifact_id=OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS withdraw_renamed_desk AFTER UPDATE OF slug ON groups
WHEN OLD.slug<>NEW.slug
BEGIN
    DELETE FROM front_desks WHERE group_id=OLD.id;
END;

-- An opinion is separate from executable tool approvals. A desk ID can
-- never be consumed as authorization to call a tool.
CREATE TABLE IF NOT EXISTS desk_approvals (
    id TEXT PRIMARY KEY,
    desk_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    requester_id TEXT NOT NULL,
    question TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','approved','rejected')),
    resolved_at INTEGER,
    FOREIGN KEY(desk_id,group_id) REFERENCES front_desks(id,group_id) ON DELETE CASCADE,
    FOREIGN KEY(group_id,requester_id) REFERENCES group_members(group_id,user_id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX IF NOT EXISTS one_pending_desk_question
    ON desk_approvals(desk_id,requester_id,question) WHERE status='pending';
CREATE INDEX IF NOT EXISTS owner_inbox ON front_desks(owner_user_id,accepted);
CREATE INDEX IF NOT EXISTS approvals_by_desk ON desk_approvals(desk_id,status);
CREATE TRIGGER IF NOT EXISTS withdraw_inactive_desk AFTER UPDATE OF role,active ON users
WHEN NEW.active=0 OR NEW.role='external_guest'
BEGIN
    DELETE FROM front_desks WHERE owner_user_id=NEW.id;
    DELETE FROM desk_approvals WHERE requester_id=NEW.id;
END;
