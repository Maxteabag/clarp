package db

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	_ "modernc.org/sqlite"
)

// Store wraps the embedded SQLite database and organization signing identity.
type Store struct {
	db        *sql.DB
	OrgID     string
	OrgName   string
	DataDir   string
	PrivKey   ed25519.PrivateKey
	PubKey    ed25519.PublicKey
	PubKeyB64 string
}

// User represents a row in the users table.
type User struct {
	ID          string `json:"id"`
	Email       string `json:"email"`
	DisplayName string `json:"display_name"`
	Role        string `json:"role"`
	Active      bool   `json:"active"`
	ExternalID  string `json:"external_id,omitempty"`
	CreatedAt   int64  `json:"created_at"`
	UpdatedAt   int64  `json:"updated_at"`
}

// MCPServerPublic is the secret-stripped MCP server catalog entry included in bundles and list responses.
type MCPServerPublic struct {
	ID                    string   `json:"id"`
	Name                  string   `json:"name"`
	Transport             string   `json:"transport"`
	URL                   string   `json:"url,omitempty"`
	Command               string   `json:"command,omitempty"`
	Args                  []string `json:"args,omitempty"`
	Scope                 string   `json:"scope"`
	Policy                string   `json:"policy"`
	RequiresApprovalTools []string `json:"requires_approval_tools"`
	CreatedBy             string   `json:"created_by,omitempty"`
	CreatedAt             int64    `json:"created_at,omitempty"`
}

// Open opens (or initializes) the SQLite database at <dataDir>/org.db and Ed25519 key at <dataDir>/org.key.
func Open(dataDir, orgName string) (*Store, error) {
	if dataDir == "" {
		return nil, errors.New("data directory is required")
	}
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		return nil, fmt.Errorf("create data dir: %w", err)
	}

	priv, pub, err := loadOrCreateKey(filepath.Join(dataDir, "org.key"))
	if err != nil {
		return nil, fmt.Errorf("load/create org key: %w", err)
	}

	dbPath := filepath.Join(dataDir, "org.db")
	dsn := fmt.Sprintf("file:%s?_pragma=journal_mode(WAL)&_pragma=busy_timeout(5000)&_pragma=foreign_keys(ON)", dbPath)
	sqlDB, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, fmt.Errorf("open sqlite: %w", err)
	}
	// Single open connection avoids SQLITE_BUSY under concurrent writes and race detector.
	sqlDB.SetMaxOpenConns(1)
	sqlDB.SetMaxIdleConns(1)

	// Explicitly apply pragmas as well to guarantee WAL, busy_timeout, foreign_keys on every driver version.
	pragmas := []string{
		"PRAGMA journal_mode=WAL;",
		"PRAGMA busy_timeout=5000;",
		"PRAGMA foreign_keys=ON;",
	}
	for _, p := range pragmas {
		if _, err := sqlDB.Exec(p); err != nil {
			_ = sqlDB.Close()
			return nil, fmt.Errorf("apply pragma %q: %w", p, err)
		}
	}

	s := &Store{
		db:        sqlDB,
		DataDir:   dataDir,
		PrivKey:   priv,
		PubKey:    pub,
		PubKeyB64: base64.StdEncoding.EncodeToString(pub),
	}

	if err := s.migrate(); err != nil {
		_ = sqlDB.Close()
		return nil, fmt.Errorf("migrate schema: %w", err)
	}

	if err := s.initOrgMeta(orgName); err != nil {
		_ = sqlDB.Close()
		return nil, fmt.Errorf("init org meta: %w", err)
	}

	return s, nil
}

// Close closes the underlying SQLite database.
func (s *Store) Close() error {
	if s.db == nil {
		return nil
	}
	return s.db.Close()
}

// DB returns the underlying *sql.DB handle.
func (s *Store) DB() *sql.DB {
	return s.db
}

// Sign signs payload with the organization's Ed25519 private key and returns base64 standard encoding.
func (s *Store) Sign(payload []byte) string {
	sig := ed25519.Sign(s.PrivKey, payload)
	return base64.StdEncoding.EncodeToString(sig)
}

// Verify checks a base64-encoded Ed25519 signature against the organization's public key.
func (s *Store) Verify(payload []byte, sigB64 string) bool {
	sig, err := base64.StdEncoding.DecodeString(sigB64)
	if err != nil || len(sig) != ed25519.SignatureSize {
		return false
	}
	return ed25519.Verify(s.PubKey, payload, sig)
}

func loadOrCreateKey(path string) (ed25519.PrivateKey, ed25519.PublicKey, error) {
	raw, err := os.ReadFile(path)
	if err == nil {
		trimmed := strings.TrimSpace(string(raw))
		if len(raw) == ed25519.PrivateKeySize {
			priv := ed25519.PrivateKey(raw)
			pub := priv.Public().(ed25519.PublicKey)
			return priv, pub, nil
		}
		if decoded, decErr := base64.StdEncoding.DecodeString(trimmed); decErr == nil && len(decoded) == ed25519.PrivateKeySize {
			priv := ed25519.PrivateKey(decoded)
			pub := priv.Public().(ed25519.PublicKey)
			return priv, pub, nil
		}
		return nil, nil, errors.New("corrupt org.key file")
	}
	if !os.IsNotExist(err) {
		return nil, nil, err
	}

	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return nil, nil, err
	}
	encoded := base64.StdEncoding.EncodeToString(priv) + "\n"
	if err := os.WriteFile(path, []byte(encoded), 0o600); err != nil {
		return nil, nil, err
	}
	_ = os.Chmod(path, 0o600)
	return priv, pub, nil
}

func (s *Store) migrate() error {
	schema := `
CREATE TABLE IF NOT EXISTS org_meta (
	key TEXT PRIMARY KEY,
	value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS users (
	id TEXT PRIMARY KEY,
	email TEXT UNIQUE NOT NULL,
	display_name TEXT NOT NULL,
	role TEXT NOT NULL,
	active INTEGER NOT NULL DEFAULT 1,
	external_id TEXT NOT NULL DEFAULT '',
	created_at INTEGER NOT NULL,
	updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS devices (
	id TEXT PRIMARY KEY,
	user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
	name TEXT NOT NULL,
	public_key TEXT NOT NULL DEFAULT '',
	revoked INTEGER NOT NULL DEFAULT 0,
	created_at INTEGER NOT NULL,
	revoked_at INTEGER
);

CREATE TABLE IF NOT EXISTS hosts (
	id TEXT PRIMARY KEY,
	user_id TEXT NOT NULL DEFAULT '',
	name TEXT NOT NULL,
	mode TEXT NOT NULL,
	public_key TEXT NOT NULL DEFAULT '',
	groups_json TEXT NOT NULL DEFAULT '[]',
	enrollment_token_hash TEXT UNIQUE,
	enrolled INTEGER NOT NULL DEFAULT 0,
	revoked INTEGER NOT NULL DEFAULT 0,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tokens (
	id TEXT PRIMARY KEY,
	user_id TEXT NOT NULL DEFAULT '',
	device_id TEXT NOT NULL DEFAULT '',
	host_id TEXT NOT NULL DEFAULT '',
	kind TEXT NOT NULL,
	token_hash TEXT UNIQUE NOT NULL,
	revoked INTEGER NOT NULL DEFAULT 0,
	used INTEGER NOT NULL DEFAULT 0,
	expires_at INTEGER NOT NULL,
	created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tokens_user_id ON tokens(user_id);
CREATE INDEX IF NOT EXISTS idx_tokens_device_id ON tokens(device_id);
CREATE INDEX IF NOT EXISTS idx_tokens_host_id ON tokens(host_id);

CREATE TABLE IF NOT EXISTS invites (
	id TEXT PRIMARY KEY,
	code_hash TEXT UNIQUE NOT NULL,
	email TEXT NOT NULL,
	display_name TEXT NOT NULL,
	role TEXT NOT NULL,
	groups_json TEXT NOT NULL DEFAULT '[]',
	room_ids_json TEXT NOT NULL DEFAULT '[]',
	created_by TEXT NOT NULL,
	used INTEGER NOT NULL DEFAULT 0,
	expires_at INTEGER NOT NULL,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS device_auth_codes (
	device_code TEXT PRIMARY KEY,
	user_code TEXT UNIQUE NOT NULL,
	host_name TEXT NOT NULL,
	host_public_key TEXT NOT NULL DEFAULT '',
	mode TEXT NOT NULL DEFAULT 'personal',
	status TEXT NOT NULL DEFAULT 'authorization_pending',
	host_id TEXT NOT NULL DEFAULT '',
	user_id TEXT NOT NULL DEFAULT '',
	host_token TEXT NOT NULL DEFAULT '',
	expires_at INTEGER NOT NULL,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS oidc_config (
	id INTEGER PRIMARY KEY CHECK (id = 1),
	enabled INTEGER NOT NULL DEFAULT 0,
	issuer_url TEXT NOT NULL DEFAULT '',
	client_id TEXT NOT NULL DEFAULT '',
	client_secret TEXT NOT NULL DEFAULT '',
	jwks_uri TEXT NOT NULL DEFAULT '',
	authorization_endpoint TEXT NOT NULL DEFAULT '',
	token_endpoint TEXT NOT NULL DEFAULT '',
	group_claim TEXT NOT NULL DEFAULT 'groups',
	group_role_map_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS oidc_states (
	state TEXT PRIMARY KEY,
	redirect_uri TEXT NOT NULL,
	code_challenge TEXT NOT NULL,
	code_challenge_method TEXT NOT NULL,
	device_name TEXT NOT NULL,
	expires_at INTEGER NOT NULL,
	used INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS groups (
	slug TEXT PRIMARY KEY,
	name TEXT NOT NULL,
	data_classification TEXT NOT NULL DEFAULT 'internal',
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS group_members (
	group_slug TEXT NOT NULL REFERENCES groups(slug) ON DELETE CASCADE,
	user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
	is_group_admin INTEGER NOT NULL DEFAULT 0,
	created_at INTEGER NOT NULL,
	PRIMARY KEY (group_slug, user_id)
);

CREATE TABLE IF NOT EXISTS org_policies (
	id INTEGER PRIMARY KEY CHECK (id = 1),
	rules_json TEXT NOT NULL DEFAULT '[]',
	denied_tools_json TEXT NOT NULL DEFAULT '[]',
	denied_domains_json TEXT NOT NULL DEFAULT '[]',
	data_classification TEXT NOT NULL DEFAULT 'internal',
	require_local_stt INTEGER NOT NULL DEFAULT 0,
	revision INTEGER NOT NULL DEFAULT 1,
	updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS group_policies (
	group_slug TEXT PRIMARY KEY REFERENCES groups(slug) ON DELETE CASCADE,
	rules_json TEXT NOT NULL DEFAULT '[]',
	skills_json TEXT NOT NULL DEFAULT '[]',
	denied_tools_json TEXT NOT NULL DEFAULT '[]',
	denied_domains_json TEXT NOT NULL DEFAULT '[]',
	data_classification TEXT NOT NULL DEFAULT '',
	require_local_stt INTEGER NOT NULL DEFAULT 0,
	updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS skills (
	id TEXT PRIMARY KEY,
	name TEXT NOT NULL,
	version TEXT NOT NULL,
	scope TEXT NOT NULL,
	content TEXT NOT NULL,
	sha256 TEXT NOT NULL,
	created_by TEXT NOT NULL,
	created_at INTEGER NOT NULL,
	UNIQUE(name, version, scope)
);

CREATE TABLE IF NOT EXISTS mcp_servers (
	id TEXT PRIMARY KEY,
	name TEXT NOT NULL,
	transport TEXT NOT NULL,
	url TEXT NOT NULL DEFAULT '',
	command TEXT NOT NULL DEFAULT '',
	args_json TEXT NOT NULL DEFAULT '[]',
	scope TEXT NOT NULL,
	policy TEXT NOT NULL,
	requires_approval_tools_json TEXT NOT NULL DEFAULT '[]',
	upstream_headers_json TEXT NOT NULL DEFAULT '{}',
	created_by TEXT NOT NULL,
	created_at INTEGER NOT NULL,
	updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS approvals (
	id TEXT PRIMARY KEY,
	server_id TEXT NOT NULL REFERENCES mcp_servers(id) ON DELETE CASCADE,
	tool_name TEXT NOT NULL,
	arguments_json TEXT NOT NULL DEFAULT '{}',
	requested_by TEXT NOT NULL,
	agent_id TEXT NOT NULL DEFAULT '',
	status TEXT NOT NULL DEFAULT 'pending',
	resolved_by TEXT NOT NULL DEFAULT '',
	resolution_note TEXT NOT NULL DEFAULT '',
	created_at INTEGER NOT NULL,
	resolved_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS artifacts (
	id TEXT PRIMARY KEY,
	title TEXT NOT NULL,
	summary TEXT NOT NULL DEFAULT '',
	content_type TEXT NOT NULL,
	content TEXT NOT NULL,
	sha256 TEXT NOT NULL,
	scope TEXT NOT NULL,
	source_room_id TEXT NOT NULL DEFAULT '',
	source_agent TEXT NOT NULL DEFAULT '',
	owner_user_id TEXT NOT NULL,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS artifact_grants (
	artifact_id TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
	user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
	PRIMARY KEY (artifact_id, user_id)
);

CREATE TABLE IF NOT EXISTS rooms (
	id TEXT PRIMARY KEY,
	name TEXT NOT NULL,
	kind TEXT NOT NULL,
	group_slug TEXT NOT NULL DEFAULT '',
	max_hops INTEGER NOT NULL DEFAULT 2,
	stopped INTEGER NOT NULL DEFAULT 0,
	created_by TEXT NOT NULL,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS room_members (
	room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
	user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
	is_guest INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (room_id, user_id)
);

CREATE TABLE IF NOT EXISTS room_messages (
	seq INTEGER PRIMARY KEY AUTOINCREMENT,
	id TEXT UNIQUE NOT NULL,
	room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
	body TEXT NOT NULL,
	from_user_id TEXT NOT NULL,
	from_display_name TEXT NOT NULL,
	from_agent TEXT NOT NULL DEFAULT '',
	mentions_json TEXT NOT NULL DEFAULT '[]',
	reply_to TEXT NOT NULL DEFAULT '',
	hop_count INTEGER NOT NULL DEFAULT 0,
	artifacts_json TEXT NOT NULL DEFAULT '[]',
	trust_tier TEXT NOT NULL DEFAULT 'internal',
	ts_ms INTEGER NOT NULL,
	org_signature TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_room_messages_room_seq ON room_messages(room_id, seq);

CREATE TABLE IF NOT EXISTS org_agents (
	id TEXT PRIMARY KEY,
	name TEXT NOT NULL,
	group_slug TEXT NOT NULL,
	mode TEXT NOT NULL,
	summary TEXT NOT NULL DEFAULT '',
	skills_json TEXT NOT NULL DEFAULT '[]',
	artifacts_json TEXT NOT NULL DEFAULT '[]',
	transcript_json TEXT NOT NULL DEFAULT '[]',
	redactions_count INTEGER NOT NULL DEFAULT 0,
	redacted_fields_json TEXT NOT NULL DEFAULT '[]',
	created_by TEXT NOT NULL,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_turns (
	id TEXT PRIMARY KEY,
	agent_id TEXT NOT NULL REFERENCES org_agents(id) ON DELETE CASCADE,
	from_user_id TEXT NOT NULL,
	from_display_name TEXT NOT NULL,
	body TEXT NOT NULL,
	attributed_prompt TEXT NOT NULL,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
	seq INTEGER PRIMARY KEY AUTOINCREMENT,
	ts_ms INTEGER NOT NULL,
	actor_user_id TEXT NOT NULL DEFAULT '',
	action TEXT NOT NULL,
	resource TEXT NOT NULL DEFAULT '',
	outcome TEXT NOT NULL,
	details_json TEXT NOT NULL DEFAULT '{}',
	prev_hash TEXT NOT NULL,
	entry_hash TEXT NOT NULL
);
`
	if _, err := s.db.Exec(schema); err != nil {
		return err
	}
	// Ensure singleton rows exist for org_policies and oidc_config.
	now := NowMS()
	if _, err := s.db.Exec(`INSERT OR IGNORE INTO org_policies (id, rules_json, denied_tools_json, denied_domains_json, data_classification, require_local_stt, revision, updated_at) VALUES (1, '[]', '[]', '[]', 'internal', 0, 1, ?)`, now); err != nil {
		return err
	}
	if _, err := s.db.Exec(`INSERT OR IGNORE INTO oidc_config (id, enabled, group_claim, group_role_map_json) VALUES (1, 0, 'groups', '{}')`); err != nil {
		return err
	}
	return nil
}

func (s *Store) initOrgMeta(orgName string) error {
	orgID, err := s.GetMeta("org_id")
	if err != nil {
		return err
	}
	if orgID == "" {
		orgID = NewID("org")
		if err := s.SetMeta("org_id", orgID); err != nil {
			return err
		}
	}
	storedName, err := s.GetMeta("org_name")
	if err != nil {
		return err
	}
	if orgName != "" {
		storedName = orgName
		if err := s.SetMeta("org_name", storedName); err != nil {
			return err
		}
	} else if storedName == "" {
		storedName = "Pod Organization"
		if err := s.SetMeta("org_name", storedName); err != nil {
			return err
		}
	}
	s.OrgID = orgID
	s.OrgName = storedName
	return nil
}

// GetMeta retrieves a key from org_meta, returning "" if not found.
func (s *Store) GetMeta(key string) (string, error) {
	var val string
	err := s.db.QueryRow(`SELECT value FROM org_meta WHERE key = ?`, key).Scan(&val)
	if errors.Is(err, sql.ErrNoRows) {
		return "", nil
	}
	return val, err
}

// SetMeta upserts a key/value pair into org_meta.
func (s *Store) SetMeta(key, value string) error {
	_, err := s.db.Exec(`INSERT INTO org_meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value`, key, value)
	return err
}

// EnsureBootstrapToken configures the one-time bootstrap token if no org_owner exists yet.
// Returns (token, needsBootstrap, err).
func (s *Store) EnsureBootstrapToken(supplied string) (string, bool, error) {
	var ownerCount int
	if err := s.db.QueryRow(`SELECT COUNT(*) FROM users WHERE role = 'org_owner'`).Scan(&ownerCount); err != nil {
		return "", false, err
	}
	if ownerCount > 0 {
		return "", false, nil
	}
	tok := supplied
	if tok == "" {
		tok = "boot_" + RandomToken(24)
	}
	if err := s.SetMeta("bootstrap_token_hash", SHA256Hex([]byte(tok))); err != nil {
		return "", false, err
	}
	return tok, true, nil
}

// GetUserByID fetches a user by ID.
func (s *Store) GetUserByID(ctx context.Context, userID string) (*User, error) {
	var u User
	var active int
	err := s.db.QueryRowContext(ctx, `SELECT id, email, display_name, role, active, external_id, created_at, updated_at FROM users WHERE id = ?`, userID).
		Scan(&u.ID, &u.Email, &u.DisplayName, &u.Role, &active, &u.ExternalID, &u.CreatedAt, &u.UpdatedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	u.Active = active != 0
	return &u, nil
}

// UserGroups returns sorted group slugs the user belongs to.
func (s *Store) UserGroups(ctx context.Context, userID string) ([]string, error) {
	rows, err := s.db.QueryContext(ctx, `SELECT group_slug FROM group_members WHERE user_id = ? ORDER BY group_slug ASC`, userID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]string, 0)
	for rows.Next() {
		var slug string
		if err := rows.Scan(&slug); err != nil {
			return nil, err
		}
		out = append(out, slug)
	}
	return out, rows.Err()
}

// UserAdminGroups returns sorted group slugs where the user is a group admin.
func (s *Store) UserAdminGroups(ctx context.Context, userID string) ([]string, error) {
	rows, err := s.db.QueryContext(ctx, `SELECT group_slug FROM group_members WHERE user_id = ? AND is_group_admin = 1 ORDER BY group_slug ASC`, userID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]string, 0)
	for rows.Next() {
		var slug string
		if err := rows.Scan(&slug); err != nil {
			return nil, err
		}
		out = append(out, slug)
	}
	return out, rows.Err()
}

// UserInGroup reports whether userID is a member of groupSlug.
func (s *Store) UserInGroup(ctx context.Context, userID, groupSlug string) (bool, error) {
	var count int
	err := s.db.QueryRowContext(ctx, `SELECT COUNT(*) FROM group_members WHERE user_id = ? AND group_slug = ?`, userID, groupSlug).Scan(&count)
	return count > 0, err
}

// UserIsGroupAdmin reports whether userID is a group admin of groupSlug.
func (s *Store) UserIsGroupAdmin(ctx context.Context, userID, groupSlug string) (bool, error) {
	var count int
	err := s.db.QueryRowContext(ctx, `SELECT COUNT(*) FROM group_members WHERE user_id = ? AND group_slug = ? AND is_group_admin = 1`, userID, groupSlug).Scan(&count)
	return count > 0, err
}

// UserHasRoomAccess reports whether userID with role has access to roomID.
func (s *Store) UserHasRoomAccess(ctx context.Context, userID, role, roomID string) (bool, error) {
	var kind, groupSlug, createdBy string
	err := s.db.QueryRowContext(ctx, `SELECT kind, group_slug, created_by FROM rooms WHERE id = ?`, roomID).Scan(&kind, &groupSlug, &createdBy)
	if errors.Is(err, sql.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	// Explicit room membership (including guests assigned to this room)
	var memberCount int
	if err := s.db.QueryRowContext(ctx, `SELECT COUNT(*) FROM room_members WHERE room_id = ? AND user_id = ?`, roomID, userID).Scan(&memberCount); err != nil {
		return false, err
	}
	if memberCount > 0 {
		return true, nil
	}
	if role == "external_guest" {
		return false, nil
	}
	if role == "org_owner" || role == "org_admin" {
		return true, nil
	}
	if createdBy == userID {
		return true, nil
	}
	if kind == "group" && groupSlug != "" {
		return s.UserInGroup(ctx, userID, groupSlug)
	}
	return false, nil
}

// ListMCPServersForCaller returns all caller-visible MCP servers with upstream_headers stripped.
func (s *Store) ListMCPServersForCaller(ctx context.Context, role string, groups []string) ([]MCPServerPublic, error) {
	if role == "external_guest" {
		return []MCPServerPublic{}, nil
	}
	rows, err := s.db.QueryContext(ctx, `SELECT id, name, transport, url, command, args_json, scope, policy, requires_approval_tools_json, created_by, created_at FROM mcp_servers ORDER BY id ASC`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	isAdmin := role == "org_owner" || role == "org_admin"
	out := make([]MCPServerPublic, 0)
	for rows.Next() {
		var srv MCPServerPublic
		var argsJSON, reqJSON string
		if err := rows.Scan(&srv.ID, &srv.Name, &srv.Transport, &srv.URL, &srv.Command, &argsJSON, &srv.Scope, &srv.Policy, &reqJSON, &srv.CreatedBy, &srv.CreatedAt); err != nil {
			return nil, err
		}
		_ = json.Unmarshal([]byte(argsJSON), &srv.Args)
		_ = json.Unmarshal([]byte(reqJSON), &srv.RequiresApprovalTools)
		if srv.RequiresApprovalTools == nil {
			srv.RequiresApprovalTools = []string{}
		}
		visible := false
		if srv.Scope == "org" || isAdmin {
			visible = true
		} else if strings.HasPrefix(srv.Scope, "group:") {
			slug := strings.TrimPrefix(srv.Scope, "group:")
			if slices.Contains(groups, slug) {
				visible = true
			}
		}
		if visible {
			out = append(out, srv)
		}
	}
	return out, rows.Err()
}

// BumpPolicyRevision atomically increments org_policies.revision and returns the new revision.
func (s *Store) BumpPolicyRevision(ctx context.Context) (int64, error) {
	now := NowMS()
	if _, err := s.db.ExecContext(ctx, `UPDATE org_policies SET revision = revision + 1, updated_at = ? WHERE id = 1`, now); err != nil {
		return 0, err
	}
	var rev int64
	err := s.db.QueryRowContext(ctx, `SELECT revision FROM org_policies WHERE id = 1`).Scan(&rev)
	return rev, err
}

// NowMS returns current UTC Unix timestamp in milliseconds.
func NowMS() int64 {
	return time.Now().UTC().UnixMilli()
}

// NewID generates a random URL-safe prefixed identifier.
func NewID(prefix string) string {
	b := make([]byte, 12)
	_, _ = rand.Read(b)
	return prefix + "_" + hex.EncodeToString(b)
}

// RandomToken generates a cryptographically random base64url token (no padding).
func RandomToken(nBytes int) string {
	b := make([]byte, nBytes)
	_, _ = rand.Read(b)
	return base64.RawURLEncoding.EncodeToString(b)
}

// SHA256Hex computes lowercase hex SHA-256 of data.
func SHA256Hex(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

// CanonicalJSON marshals v to deterministic compact JSON with all object keys
// sorted recursively in lexicographical order (preserving exact integer numbers).
func CanonicalJSON(v any) ([]byte, error) {
	raw, err := json.Marshal(v)
	if err != nil {
		return nil, err
	}
	return CanonicalizeJSON(raw)
}

// CanonicalizeJSON parses raw JSON bytes and re-encodes them with recursively
// sorted object keys and compact whitespace.
func CanonicalizeJSON(raw []byte) ([]byte, error) {
	dec := json.NewDecoder(strings.NewReader(string(raw)))
	dec.UseNumber()
	var generic any
	if err := dec.Decode(&generic); err != nil {
		return nil, err
	}
	return json.Marshal(generic)
}
