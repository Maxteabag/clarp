package artifacts

import (
	"context"
	"database/sql"
	"errors"
	"net/http"
	"slices"
	"strings"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

// Artifact represents a shared artifact stored in the library.
type Artifact struct {
	ID           string `json:"id"`
	ArtifactID   string `json:"artifact_id"`
	Title        string `json:"title"`
	Summary      string `json:"summary"`
	ContentType  string `json:"content_type"`
	Content      string `json:"content,omitempty"`
	SHA256       string `json:"sha256"`
	Scope        string `json:"scope"`
	SourceRoomID string `json:"source_room_id,omitempty"`
	SourceAgent  string `json:"source_agent,omitempty"`
	OwnerUserID  string `json:"owner_user_id"`
	CreatedAt    int64  `json:"created_at"`
}

// Handler serves Section 5 Shared Artifacts Library routes.
type Handler struct {
	store    *db.Store
	auditLog *audit.Logger
}

// New creates a new artifacts Handler.
func New(store *db.Store, auditLog *audit.Logger) *Handler {
	return &Handler{store: store, auditLog: auditLog}
}

// RegisterRoutes mounts artifact routes on mux.
func (h *Handler) RegisterRoutes(mux *http.ServeMux, authSvc *auth.Service) {
	mux.HandleFunc("POST /v1/artifacts", authSvc.RequireAuth(h.handleCreate))
	mux.HandleFunc("GET /v1/artifacts", authSvc.RequireAuth(h.handleList))
	mux.HandleFunc("GET /v1/artifacts/{id}", authSvc.RequireAuth(h.handleGet))
}

func (h *Handler) canAccessArtifact(ctx context.Context, p *auth.Principal, a *Artifact) (bool, error) {
	if a.OwnerUserID == p.UserID {
		return true, nil
	}
	// Check explicit grant (e.g. for external_guest assigned an artifact)
	var grantCount int
	if err := h.store.DB().QueryRowContext(ctx, `SELECT COUNT(*) FROM artifact_grants WHERE artifact_id = ? AND user_id = ?`, a.ID, p.UserID).Scan(&grantCount); err == nil && grantCount > 0 {
		return true, nil
	}
	// Check if artifact came from a room the caller explicitly has access to
	if a.SourceRoomID != "" && p.IsGuest() {
		ok, err := h.store.UserHasRoomAccess(ctx, p.UserID, p.Role, a.SourceRoomID)
		if err == nil && ok {
			return true, nil
		}
	}

	if p.IsGuest() {
		return false, nil
	}

	switch {
	case a.Scope == "private":
		return a.OwnerUserID == p.UserID, nil
	case a.Scope == "org":
		return true, nil
	case strings.HasPrefix(a.Scope, "group:"):
		slug := strings.TrimPrefix(a.Scope, "group:")
		if p.IsOrgAdmin() {
			return true, nil
		}
		return slices.Contains(p.Groups, slug), nil
	default:
		return false, nil
	}
}

func (h *Handler) handleCreate(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	var req struct {
		Title        string `json:"title"`
		Summary      string `json:"summary"`
		ContentType  string `json:"content_type"`
		Content      string `json:"content"`
		Scope        string `json:"scope"`
		SourceRoomID string `json:"source_room_id"`
		SourceAgent  string `json:"source_agent"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if strings.TrimSpace(req.Title) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "title is required")
		return
	}
	if req.ContentType == "" {
		req.ContentType = "text/markdown"
	}
	if req.Scope == "" {
		req.Scope = "private"
	}

	// Enforce scope write ACL
	if req.Scope == "org" {
		if p.IsGuest() {
			httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot publish org-scoped artifacts")
			return
		}
	} else if strings.HasPrefix(req.Scope, "group:") {
		if p.IsGuest() {
			httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot publish group-scoped artifacts")
			return
		}
		slug := strings.TrimPrefix(req.Scope, "group:")
		if !p.IsOrgAdmin() && !p.InGroup(slug) {
			httpx.WriteError(w, http.StatusForbidden, "forbidden", "caller is not a member of group "+slug)
			return
		}
	} else if req.Scope != "private" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_scope", "scope must be private, org, or group:<slug>")
		return
	}

	id := db.NewID("art")
	sha := db.SHA256Hex([]byte(req.Content))
	now := db.NowMS()

	_, err := h.store.DB().ExecContext(r.Context(), `
		INSERT INTO artifacts (id, title, summary, content_type, content, sha256, scope, source_room_id, source_agent, owner_user_id, created_at)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	`, id, req.Title, req.Summary, req.ContentType, req.Content, sha, req.Scope, req.SourceRoomID, req.SourceAgent, p.UserID, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = h.auditLog.Record(r.Context(), p.UserID, "artifact.create", "artifact:"+id, "success", map[string]any{"scope": req.Scope, "sha256": sha})
	httpx.WriteJSON(w, http.StatusCreated, map[string]any{
		"artifact_id": id,
		"sha256":      sha,
		"created_at":  now,
	})
}

func (h *Handler) handleList(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	scopeFilter := strings.TrimSpace(r.URL.Query().Get("scope"))
	q := strings.ToLower(strings.TrimSpace(r.URL.Query().Get("q")))

	rows, err := h.store.DB().QueryContext(r.Context(), `
		SELECT id, title, summary, content_type, content, sha256, scope, source_room_id, source_agent, owner_user_id, created_at
		FROM artifacts
		ORDER BY created_at DESC
	`)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	defer rows.Close()

	all := make([]Artifact, 0)
	for rows.Next() {
		var a Artifact
		if err := rows.Scan(&a.ID, &a.Title, &a.Summary, &a.ContentType, &a.Content, &a.SHA256, &a.Scope, &a.SourceRoomID, &a.SourceAgent, &a.OwnerUserID, &a.CreatedAt); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		a.ArtifactID = a.ID
		all = append(all, a)
	}
	if err := rows.Err(); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	_ = rows.Close()

	out := make([]Artifact, 0, len(all))
	for _, a := range all {
		if scopeFilter != "" && a.Scope != scopeFilter {
			continue
		}
		ok, err := h.canAccessArtifact(r.Context(), p, &a)
		if err != nil || !ok {
			continue
		}
		if q != "" {
			haystack := strings.ToLower(a.Title + "\n" + a.Summary + "\n" + a.Content)
			if !strings.Contains(haystack, q) {
				continue
			}
		}
		out = append(out, a)
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"artifacts": out})
}

func (h *Handler) handleGet(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	id := r.PathValue("id")
	var a Artifact
	err := h.store.DB().QueryRowContext(r.Context(), `
		SELECT id, title, summary, content_type, content, sha256, scope, source_room_id, source_agent, owner_user_id, created_at
		FROM artifacts WHERE id = ?
	`, id).Scan(&a.ID, &a.Title, &a.Summary, &a.ContentType, &a.Content, &a.SHA256, &a.Scope, &a.SourceRoomID, &a.SourceAgent, &a.OwnerUserID, &a.CreatedAt)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "artifact not found")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	a.ArtifactID = a.ID

	ok, err := h.canAccessArtifact(r.Context(), p, &a)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "acl_error", err.Error())
		return
	}
	if !ok {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "access denied to artifact")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, a)
}
