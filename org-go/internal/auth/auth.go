package auth

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"net/http"
	"slices"
	"strings"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

const (
	accessTokenTTL  = 2 * time.Hour
	refreshTokenTTL = 30 * 24 * time.Hour
	hostTokenTTL    = 365 * 24 * time.Hour
	scimTokenTTL    = 365 * 24 * time.Hour
)

type ctxKey struct{}

// Principal represents the authenticated caller (user device, personal pod-host, or org runner).
type Principal struct {
	UserID      string
	Email       string
	DisplayName string
	Role        string
	DeviceID    string
	HostID      string
	IsHost      bool
	HostMode    string
	HostGroups  []string
	Groups      []string
	AdminGroups []string
}

// IsOwner reports whether the principal is the org_owner.
func (p *Principal) IsOwner() bool {
	return p != nil && p.Role == "org_owner"
}

// IsOrgAdmin reports whether the principal is org_owner or org_admin.
func (p *Principal) IsOrgAdmin() bool {
	return p != nil && (p.Role == "org_owner" || p.Role == "org_admin")
}

// IsGuest reports whether the principal is an external_guest.
func (p *Principal) IsGuest() bool {
	return p != nil && p.Role == "external_guest"
}

// InGroup reports whether the principal belongs to group slug.
func (p *Principal) InGroup(slug string) bool {
	if p == nil {
		return false
	}
	return slices.Contains(p.Groups, slug)
}

// CanAdminGroup reports whether the principal can administer group slug.
func (p *Principal) CanAdminGroup(slug string) bool {
	if p == nil || p.IsGuest() {
		return false
	}
	if p.IsOrgAdmin() {
		return true
	}
	return slices.Contains(p.AdminGroups, slug)
}

// FromContext extracts the authenticated Principal from ctx.
func FromContext(ctx context.Context) (*Principal, bool) {
	p, ok := ctx.Value(ctxKey{}).(*Principal)
	return p, ok && p != nil
}

// WithPrincipal attaches p to ctx (primarily useful in unit tests).
func WithPrincipal(ctx context.Context, p *Principal) context.Context {
	return context.WithValue(ctx, ctxKey{}, p)
}

// Service implements Tier 1 and Tier 2 authentication, token lifecycle, OIDC, and SCIM 2.0.
type Service struct {
	store      *db.Store
	auditLog   *audit.Logger
	httpClient *http.Client
}

// New creates a new auth Service.
func New(store *db.Store, auditLog *audit.Logger) *Service {
	return &Service{
		store:    store,
		auditLog: auditLog,
		httpClient: &http.Client{
			Timeout: 10 * time.Second,
		},
	}
}

// RegisterRoutes mounts all Tier 1 and Tier 2 auth, device, runner, OIDC, and SCIM routes.
func (s *Service) RegisterRoutes(mux *http.ServeMux) {
	// Tier 1
	mux.HandleFunc("POST /v1/auth/bootstrap", s.handleBootstrap)
	mux.HandleFunc("POST /v1/invites", s.RequireOrgAdmin(s.handleCreateInvite))
	mux.HandleFunc("POST /v1/auth/join", s.handleJoin)
	mux.HandleFunc("POST /v1/auth/refresh", s.handleRefresh)
	mux.HandleFunc("DELETE /v1/devices/{device_id}", s.RequireAuth(s.handleRevokeDevice))
	mux.HandleFunc("POST /v1/auth/device/start", s.handleDeviceStart)
	mux.HandleFunc("POST /v1/auth/device/approve", s.RequireAuth(s.handleDeviceApprove))
	mux.HandleFunc("POST /v1/auth/device/poll", s.handleDevicePoll)
	mux.HandleFunc("POST /v1/runners", s.RequireOrgAdmin(s.handleCreateRunner))
	mux.HandleFunc("POST /v1/runners/enroll", s.handleEnrollRunner)

	// Tier 2 OIDC/PKCE
	mux.HandleFunc("PUT /v1/auth/oidc/config", s.RequireOwner(s.handlePutOIDCConfig))
	mux.HandleFunc("GET /v1/auth/oidc/config", s.RequireOrgAdmin(s.handleGetOIDCConfig))
	mux.HandleFunc("POST /v1/auth/oidc/start", s.handleOIDCStart)
	mux.HandleFunc("POST /v1/auth/oidc/callback", s.handleOIDCCallback)

	// Tier 2 SCIM 2.0
	mux.HandleFunc("POST /v1/auth/scim/token", s.RequireOwner(s.handleCreateSCIMToken))
	mux.HandleFunc("POST /scim/v2/Users", s.requireSCIM(s.handleSCIMCreateUser))
	mux.HandleFunc("GET /scim/v2/Users", s.requireSCIM(s.handleSCIMListUsers))
	mux.HandleFunc("PATCH /scim/v2/Users/{id}", s.requireSCIM(s.handleSCIMPatchUser))
	mux.HandleFunc("POST /scim/v2/Groups", s.requireSCIM(s.handleSCIMCreateGroup))
	mux.HandleFunc("PATCH /scim/v2/Groups/{id}", s.requireSCIM(s.handleSCIMPatchGroup))
}

// RequireAuth validates Bearer access/host tokens and attaches *Principal to the request context.
func (s *Service) RequireAuth(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		tok := extractBearer(r)
		if tok == "" {
			httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing bearer token")
			return
		}
		p, err := s.authenticateToken(r.Context(), tok)
		if err != nil || p == nil {
			httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "invalid or revoked token")
			return
		}
		next(w, r.WithContext(WithPrincipal(r.Context(), p)))
	}
}

// RequireOrgAdmin enforces authentication and org_owner or org_admin role.
func (s *Service) RequireOrgAdmin(next http.HandlerFunc) http.HandlerFunc {
	return s.RequireAuth(func(w http.ResponseWriter, r *http.Request) {
		p, _ := FromContext(r.Context())
		if !p.IsOrgAdmin() {
			httpx.WriteError(w, http.StatusForbidden, "forbidden", "org_owner or org_admin role required")
			return
		}
		next(w, r)
	})
}

// RequireOwner enforces authentication and org_owner role.
func (s *Service) RequireOwner(next http.HandlerFunc) http.HandlerFunc {
	return s.RequireAuth(func(w http.ResponseWriter, r *http.Request) {
		p, _ := FromContext(r.Context())
		if !p.IsOwner() {
			httpx.WriteError(w, http.StatusForbidden, "forbidden", "org_owner role required")
			return
		}
		next(w, r)
	})
}

func extractBearer(r *http.Request) string {
	h := strings.TrimSpace(r.Header.Get("Authorization"))
	if len(h) > 7 && strings.EqualFold(h[:7], "Bearer ") {
		return strings.TrimSpace(h[7:])
	}
	return ""
}

func (s *Service) authenticateToken(ctx context.Context, rawToken string) (*Principal, error) {
	hash := db.SHA256Hex([]byte(rawToken))
	var userID, deviceID, hostID, kind string
	var revoked, used int
	var expiresAt int64
	err := s.store.DB().QueryRowContext(ctx, `
		SELECT user_id, device_id, host_id, kind, revoked, used, expires_at
		FROM tokens
		WHERE token_hash = ?
	`, hash).Scan(&userID, &deviceID, &hostID, &kind, &revoked, &used, &expiresAt)
	if err != nil {
		return nil, err
	}
	if revoked != 0 || expiresAt <= db.NowMS() {
		return nil, errors.New("token revoked or expired")
	}
	if kind != "access" && kind != "host" {
		return nil, errors.New("unsupported token kind")
	}

	if kind == "access" {
		if deviceID != "" {
			var devRevoked int
			if err := s.store.DB().QueryRowContext(ctx, `SELECT revoked FROM devices WHERE id = ?`, deviceID).Scan(&devRevoked); err != nil || devRevoked != 0 {
				return nil, errors.New("device revoked")
			}
		}
		return s.buildUserPrincipal(ctx, userID, deviceID, "", false, "", nil)
	}

	// Host token (personal host or dedicated org runner)
	var hostMode, hostName, groupsJSON string
	var hostRevoked int
	if err := s.store.DB().QueryRowContext(ctx, `SELECT mode, name, groups_json, revoked FROM hosts WHERE id = ?`, hostID).
		Scan(&hostMode, &hostName, &groupsJSON, &hostRevoked); err != nil || hostRevoked != 0 {
		return nil, errors.New("host revoked or missing")
	}
	var hostGroups []string
	_ = json.Unmarshal([]byte(groupsJSON), &hostGroups)
	if hostGroups == nil {
		hostGroups = []string{}
	}

	if userID != "" {
		return s.buildUserPrincipal(ctx, userID, "", hostID, true, hostMode, hostGroups)
	}
	// Shared org runner without a single human owner
	return &Principal{
		UserID:      hostID,
		DisplayName: hostName,
		Role:        "member",
		HostID:      hostID,
		IsHost:      true,
		HostMode:    hostMode,
		HostGroups:  hostGroups,
		Groups:      hostGroups,
		AdminGroups: []string{},
	}, nil
}

func (s *Service) buildUserPrincipal(ctx context.Context, userID, deviceID, hostID string, isHost bool, hostMode string, hostGroups []string) (*Principal, error) {
	u, err := s.store.GetUserByID(ctx, userID)
	if err != nil || u == nil || !u.Active {
		return nil, errors.New("user inactive or missing")
	}
	groups, err := s.store.UserGroups(ctx, userID)
	if err != nil {
		return nil, err
	}
	adminGroups, err := s.store.UserAdminGroups(ctx, userID)
	if err != nil {
		return nil, err
	}
	return &Principal{
		UserID:      u.ID,
		Email:       u.Email,
		DisplayName: u.DisplayName,
		Role:        u.Role,
		DeviceID:    deviceID,
		HostID:      hostID,
		IsHost:      isHost,
		HostMode:    hostMode,
		HostGroups:  hostGroups,
		Groups:      groups,
		AdminGroups: adminGroups,
	}, nil
}

func (s *Service) issueTokenPair(ctx context.Context, userID, deviceID string) (accessToken, refreshToken string, err error) {
	now := db.NowMS()
	accessToken = "pat_" + db.RandomToken(32)
	refreshToken = "prt_" + db.RandomToken(32)

	_, err = s.store.DB().ExecContext(ctx, `
		INSERT INTO tokens (id, user_id, device_id, host_id, kind, token_hash, revoked, used, expires_at, created_at)
		VALUES (?, ?, ?, '', 'access', ?, 0, 0, ?, ?)
	`, db.NewID("tok"), userID, deviceID, db.SHA256Hex([]byte(accessToken)), now+accessTokenTTL.Milliseconds(), now)
	if err != nil {
		return "", "", err
	}

	_, err = s.store.DB().ExecContext(ctx, `
		INSERT INTO tokens (id, user_id, device_id, host_id, kind, token_hash, revoked, used, expires_at, created_at)
		VALUES (?, ?, ?, '', 'refresh', ?, 0, 0, ?, ?)
	`, db.NewID("tok"), userID, deviceID, db.SHA256Hex([]byte(refreshToken)), now+refreshTokenTTL.Milliseconds(), now)
	if err != nil {
		return "", "", err
	}
	return accessToken, refreshToken, nil
}

func (s *Service) issueHostToken(ctx context.Context, userID, hostID string) (string, error) {
	now := db.NowMS()
	tok := "pht_" + db.RandomToken(32)
	_, err := s.store.DB().ExecContext(ctx, `
		INSERT INTO tokens (id, user_id, device_id, host_id, kind, token_hash, revoked, used, expires_at, created_at)
		VALUES (?, ?, '', ?, 'host', ?, 0, 0, ?, ?)
	`, db.NewID("tok"), userID, hostID, db.SHA256Hex([]byte(tok)), now+hostTokenTTL.Milliseconds(), now)
	return tok, err
}

func (s *Service) createDevice(ctx context.Context, userID, deviceName, pubKey string) (string, error) {
	if deviceName == "" {
		deviceName = "default-device"
	}
	devID := db.NewID("dev")
	_, err := s.store.DB().ExecContext(ctx, `
		INSERT INTO devices (id, user_id, name, public_key, revoked, created_at)
		VALUES (?, ?, ?, ?, 0, ?)
	`, devID, userID, deviceName, pubKey, db.NowMS())
	return devID, err
}

func (s *Service) ensureGroupExists(ctx context.Context, slug, displayName string) error {
	slug = strings.ToLower(strings.TrimSpace(slug))
	if slug == "" {
		return nil
	}
	if displayName == "" {
		displayName = slug
	}
	_, err := s.store.DB().ExecContext(ctx, `
		INSERT OR IGNORE INTO groups (slug, name, data_classification, created_at)
		VALUES (?, ?, 'internal', ?)
	`, slug, displayName, db.NowMS())
	return err
}

func (s *Service) revokeAllUserCredentials(ctx context.Context, userID string) error {
	now := db.NowMS()
	if _, err := s.store.DB().ExecContext(ctx, `UPDATE tokens SET revoked = 1 WHERE user_id = ?`, userID); err != nil {
		return err
	}
	if _, err := s.store.DB().ExecContext(ctx, `UPDATE devices SET revoked = 1, revoked_at = ? WHERE user_id = ?`, now, userID); err != nil {
		return err
	}
	if _, err := s.store.DB().ExecContext(ctx, `UPDATE hosts SET revoked = 1 WHERE user_id = ?`, userID); err != nil {
		return err
	}
	return nil
}

func validRole(role string) bool {
	switch role {
	case "org_owner", "org_admin", "group_admin", "member", "external_guest":
		return true
	default:
		return false
	}
}

func isUniqueErr(err error) bool {
	if err == nil {
		return false
	}
	if errors.Is(err, sql.ErrNoRows) {
		return false
	}
	msg := err.Error()
	return strings.Contains(msg, "UNIQUE constraint failed") || strings.Contains(msg, "constraint failed")
}
