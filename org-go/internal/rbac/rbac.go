package rbac

import (
	"database/sql"
	"errors"
	"net/http"
	"strings"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

// Handler serves Section 3 user profile, directory, group, and membership RBAC routes.
type Handler struct {
	store    *db.Store
	auditLog *audit.Logger
}

// New creates a new RBAC Handler.
func New(store *db.Store, auditLog *audit.Logger) *Handler {
	return &Handler{store: store, auditLog: auditLog}
}

// RegisterRoutes mounts RBAC routes on mux.
func (h *Handler) RegisterRoutes(mux *http.ServeMux, authSvc *auth.Service) {
	mux.HandleFunc("GET /v1/me", authSvc.RequireAuth(h.handleMe))
	mux.HandleFunc("GET /v1/users", authSvc.RequireAuth(h.handleListUsers))
	mux.HandleFunc("POST /v1/groups", authSvc.RequireOrgAdmin(h.handleCreateGroup))
	mux.HandleFunc("GET /v1/groups", authSvc.RequireAuth(h.handleListGroups))
	mux.HandleFunc("POST /v1/groups/{slug}/members", authSvc.RequireAuth(h.handleAddGroupMember))
}

func (h *Handler) handleMe(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	groups := p.Groups
	if groups == nil {
		groups = []string{}
	}
	adminGroups := p.AdminGroups
	if adminGroups == nil {
		adminGroups = []string{}
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"user": map[string]any{
			"id":           p.UserID,
			"email":        p.Email,
			"display_name": p.DisplayName,
			"role":         p.Role,
			"active":       true,
		},
		"user_id":            p.UserID,
		"email":              p.Email,
		"display_name":       p.DisplayName,
		"role":               p.Role,
		"groups":             groups,
		"group_admin_groups": adminGroups,
		"is_host":            p.IsHost,
		"host_id":            p.HostID,
	})
}

func (h *Handler) handleListUsers(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot list org directory")
		return
	}
	rows, err := h.store.DB().QueryContext(r.Context(), `
		SELECT id, email, display_name, role, active, external_id, created_at, updated_at
		FROM users
		ORDER BY created_at ASC
	`)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	defer rows.Close()

	users := make([]db.User, 0)
	for rows.Next() {
		var u db.User
		var active int
		if err := rows.Scan(&u.ID, &u.Email, &u.DisplayName, &u.Role, &active, &u.ExternalID, &u.CreatedAt, &u.UpdatedAt); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		u.Active = active != 0
		users = append(users, u)
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"users": users})
}

func validClassification(c string) bool {
	switch c {
	case "public", "internal", "confidential_local":
		return true
	default:
		return false
	}
}

func (h *Handler) handleCreateGroup(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	var req struct {
		Slug               string `json:"slug"`
		Name               string `json:"name"`
		DataClassification string `json:"data_classification"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	req.Slug = strings.ToLower(strings.TrimSpace(req.Slug))
	if req.Slug == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "slug is required")
		return
	}
	if strings.TrimSpace(req.Name) == "" {
		req.Name = req.Slug
	}
	if req.DataClassification == "" {
		req.DataClassification = "internal"
	}
	if !validClassification(req.DataClassification) {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_classification", "data_classification must be public, internal, or confidential_local")
		return
	}

	now := db.NowMS()
	_, err := h.store.DB().ExecContext(r.Context(), `
		INSERT INTO groups (slug, name, data_classification, created_at)
		VALUES (?, ?, ?, ?)
	`, req.Slug, strings.TrimSpace(req.Name), req.DataClassification, now)
	if err != nil {
		if strings.Contains(err.Error(), "UNIQUE") || strings.Contains(err.Error(), "PRIMARY KEY") || strings.Contains(err.Error(), "constraint") {
			httpx.WriteError(w, http.StatusConflict, "group_exists", "group slug already exists")
			return
		}
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = h.auditLog.Record(r.Context(), p.UserID, "group.create", "group:"+req.Slug, "success", map[string]any{"data_classification": req.DataClassification})
	httpx.WriteJSON(w, http.StatusCreated, map[string]any{
		"slug":                req.Slug,
		"name":                strings.TrimSpace(req.Name),
		"data_classification": req.DataClassification,
		"created_at":          now,
	})
}

func (h *Handler) handleListGroups(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot list org groups")
		return
	}
	var rows *sql.Rows
	var err error
	if p.IsOrgAdmin() {
		rows, err = h.store.DB().QueryContext(r.Context(), `SELECT slug, name, data_classification, created_at FROM groups ORDER BY slug ASC`)
	} else {
		rows, err = h.store.DB().QueryContext(r.Context(), `
			SELECT g.slug, g.name, g.data_classification, g.created_at
			FROM groups g
			JOIN group_members gm ON gm.group_slug = g.slug
			WHERE gm.user_id = ?
			ORDER BY g.slug ASC
		`, p.UserID)
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	defer rows.Close()

	type groupItem struct {
		Slug               string `json:"slug"`
		Name               string `json:"name"`
		DataClassification string `json:"data_classification"`
		CreatedAt          int64  `json:"created_at"`
	}
	out := make([]groupItem, 0)
	for rows.Next() {
		var g groupItem
		if err := rows.Scan(&g.Slug, &g.Name, &g.DataClassification, &g.CreatedAt); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		out = append(out, g)
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"groups": out})
}

func (h *Handler) handleAddGroupMember(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	slug := strings.ToLower(strings.TrimSpace(r.PathValue("slug")))
	if slug == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "group slug is required")
		return
	}
	if !p.CanAdminGroup(slug) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "insufficient permissions for group "+slug)
		return
	}

	var exists int
	if err := h.store.DB().QueryRowContext(r.Context(), `SELECT COUNT(*) FROM groups WHERE slug = ?`, slug).Scan(&exists); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if exists == 0 {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "group not found")
		return
	}

	var req struct {
		UserID       string `json:"user_id"`
		IsGroupAdmin bool   `json:"is_group_admin"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if req.UserID == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "user_id is required")
		return
	}

	u, err := h.store.GetUserByID(r.Context(), req.UserID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if u == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "user not found")
		return
	}

	isGA := 0
	if req.IsGroupAdmin {
		isGA = 1
	}
	_, err = h.store.DB().ExecContext(r.Context(), `
		INSERT INTO group_members (group_slug, user_id, is_group_admin, created_at)
		VALUES (?, ?, ?, ?)
		ON CONFLICT(group_slug, user_id) DO UPDATE SET is_group_admin = excluded.is_group_admin
	`, slug, req.UserID, isGA, db.NowMS())
	if err != nil {
		if errors.Is(err, sql.ErrNoRows) {
			httpx.WriteError(w, http.StatusNotFound, "not_found", "group or user not found")
			return
		}
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = h.auditLog.Record(r.Context(), p.UserID, "group.member_add", "group:"+slug, "success", map[string]any{"target_user_id": req.UserID, "is_group_admin": req.IsGroupAdmin})
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":             true,
		"group_slug":     slug,
		"user_id":        req.UserID,
		"is_group_admin": req.IsGroupAdmin,
	})
}
