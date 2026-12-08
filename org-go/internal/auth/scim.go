package auth

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"net/http"
	"regexp"
	"strings"

	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

const (
	scimSchemaUser         = "urn:ietf:params:scim:schemas:core:2.0:User"
	scimSchemaGroup        = "urn:ietf:params:scim:schemas:core:2.0:Group"
	scimSchemaListResponse = "urn:ietf:params:scim:api:messages:2.0:ListResponse"
)

func (s *Service) handleCreateSCIMToken(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	now := db.NowMS()
	tokID := db.NewID("scimtok")
	rawTok := "scim_" + db.RandomToken(32)

	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO tokens (id, user_id, device_id, host_id, kind, token_hash, revoked, used, expires_at, created_at)
		VALUES (?, ?, '', '', 'scim', ?, 0, 0, ?, ?)
	`, tokID, p.UserID, db.SHA256Hex([]byte(rawTok)), now+scimTokenTTL.Milliseconds(), now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "scim.token_create", "scim_token:"+tokID, "success", nil)
	httpx.WriteJSON(w, http.StatusCreated, map[string]any{
		"token_id": tokID,
		"token":    rawTok,
	})
}

func (s *Service) requireSCIM(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		tok := extractBearer(r)
		if tok == "" {
			httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing SCIM bearer token")
			return
		}
		var userID string
		var revoked int
		var expiresAt int64
		err := s.store.DB().QueryRowContext(r.Context(), `
			SELECT user_id, revoked, expires_at
			FROM tokens
			WHERE token_hash = ? AND kind = 'scim'
		`, db.SHA256Hex([]byte(tok))).Scan(&userID, &revoked, &expiresAt)
		if err != nil || revoked != 0 || expiresAt <= db.NowMS() {
			httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "invalid SCIM bearer token")
			return
		}
		p := &Principal{UserID: userID, Role: "org_owner"}
		next(w, r.WithContext(WithPrincipal(r.Context(), p)))
	}
}

type scimEmail struct {
	Value   string `json:"value"`
	Primary bool   `json:"primary,omitempty"`
}

type scimUserResp struct {
	Schemas     []string    `json:"schemas"`
	ID          string      `json:"id"`
	ExternalID  string      `json:"externalId,omitempty"`
	UserName    string      `json:"userName"`
	DisplayName string      `json:"displayName"`
	Active      bool        `json:"active"`
	Emails      []scimEmail `json:"emails"`
	Role        string      `json:"role,omitempty"`
}

func toSCIMUser(u *db.User) scimUserResp {
	return scimUserResp{
		Schemas:     []string{scimSchemaUser},
		ID:          u.ID,
		ExternalID:  u.ExternalID,
		UserName:    u.Email,
		DisplayName: u.DisplayName,
		Active:      u.Active,
		Emails:      []scimEmail{{Value: u.Email, Primary: true}},
		Role:        u.Role,
	}
}

func (s *Service) handleSCIMCreateUser(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	var req struct {
		UserName    string      `json:"userName"`
		DisplayName string      `json:"displayName"`
		ExternalID  string      `json:"externalId"`
		Active      *bool       `json:"active"`
		Emails      []scimEmail `json:"emails"`
		Role        string      `json:"role"`
		Name        struct {
			Formatted  string `json:"formatted"`
			GivenName  string `json:"givenName"`
			FamilyName string `json:"familyName"`
		} `json:"name"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	email := strings.ToLower(strings.TrimSpace(req.UserName))
	if email == "" && len(req.Emails) > 0 {
		email = strings.ToLower(strings.TrimSpace(req.Emails[0].Value))
	}
	if email == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "userName or emails is required")
		return
	}
	displayName := strings.TrimSpace(req.DisplayName)
	if displayName == "" {
		displayName = strings.TrimSpace(req.Name.Formatted)
	}
	if displayName == "" && (req.Name.GivenName != "" || req.Name.FamilyName != "") {
		displayName = strings.TrimSpace(req.Name.GivenName + " " + req.Name.FamilyName)
	}
	if displayName == "" {
		displayName = email
	}
	active := 1
	if req.Active != nil && !*req.Active {
		active = 0
	}
	role := req.Role
	if !validRole(role) || role == "org_owner" {
		role = "member"
	}

	userID := db.NewID("usr")
	now := db.NowMS()
	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO users (id, email, display_name, role, active, external_id, created_at, updated_at)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?)
	`, userID, email, displayName, role, active, req.ExternalID, now, now)
	if err != nil {
		if isUniqueErr(err) {
			httpx.WriteError(w, http.StatusConflict, "user_exists", "user with that email already exists")
			return
		}
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	u, _ := s.store.GetUserByID(r.Context(), userID)
	_ = s.auditLog.Record(r.Context(), p.UserID, "scim.user_create", "user:"+userID, "success", map[string]any{"active": u.Active})
	httpx.WriteJSON(w, http.StatusCreated, toSCIMUser(u))
}

func (s *Service) handleSCIMListUsers(w http.ResponseWriter, r *http.Request) {
	rows, err := s.store.DB().QueryContext(r.Context(), `
		SELECT id, email, display_name, role, active, external_id, created_at, updated_at
		FROM users
		ORDER BY created_at ASC
	`)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	defer rows.Close()

	resources := make([]scimUserResp, 0)
	for rows.Next() {
		var u db.User
		var active int
		if err := rows.Scan(&u.ID, &u.Email, &u.DisplayName, &u.Role, &active, &u.ExternalID, &u.CreatedAt, &u.UpdatedAt); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		u.Active = active != 0
		resources = append(resources, toSCIMUser(&u))
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"schemas":      []string{scimSchemaListResponse},
		"totalResults": len(resources),
		"startIndex":   1,
		"itemsPerPage": len(resources),
		"Resources":    resources,
	})
}

type scimPatchOp struct {
	Op    string `json:"op"`
	Path  string `json:"path"`
	Value any    `json:"value"`
}

func (s *Service) handleSCIMPatchUser(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	userID := r.PathValue("id")
	u, err := s.store.GetUserByID(r.Context(), userID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if u == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "user not found")
		return
	}

	var req struct {
		Active      *bool         `json:"active"`
		DisplayName *string       `json:"displayName"`
		Role        *string       `json:"role"`
		Operations  []scimPatchOp `json:"Operations"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}

	newActive := u.Active
	newDisplay := u.DisplayName
	newRole := u.Role

	if req.Active != nil {
		newActive = *req.Active
	}
	if req.DisplayName != nil && strings.TrimSpace(*req.DisplayName) != "" {
		newDisplay = strings.TrimSpace(*req.DisplayName)
	}
	if req.Role != nil && validRole(*req.Role) {
		newRole = *req.Role
	}

	for _, op := range req.Operations {
		opLower := strings.ToLower(op.Op)
		if opLower != "replace" && opLower != "add" {
			continue
		}
		pathLower := strings.ToLower(strings.TrimSpace(op.Path))
		switch pathLower {
		case "active":
			if b, ok := op.Value.(bool); ok {
				newActive = b
			}
		case "displayname":
			if sv, ok := op.Value.(string); ok && sv != "" {
				newDisplay = sv
			}
		case "role":
			if sv, ok := op.Value.(string); ok && validRole(sv) {
				newRole = sv
			}
		case "":
			if m, ok := op.Value.(map[string]any); ok {
				if b, ok := m["active"].(bool); ok {
					newActive = b
				}
				if sv, ok := m["displayName"].(string); ok && sv != "" {
					newDisplay = sv
				}
				if sv, ok := m["role"].(string); ok && validRole(sv) {
					newRole = sv
				}
			}
		}
	}

	activeInt := 0
	if newActive {
		activeInt = 1
	}
	_, err = s.store.DB().ExecContext(r.Context(), `
		UPDATE users SET active = ?, display_name = ?, role = ?, updated_at = ? WHERE id = ?
	`, activeInt, newDisplay, newRole, db.NowMS(), userID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	if !newActive {
		// Immediately revoke all active device tokens & host tokens for deactivated user!
		if err := s.revokeAllUserCredentials(r.Context(), userID); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "revoke_error", err.Error())
			return
		}
		_ = s.auditLog.Record(r.Context(), p.UserID, "scim.user_deactivate", "user:"+userID, "success", map[string]any{"tokens_revoked": true})
	} else {
		_ = s.auditLog.Record(r.Context(), p.UserID, "scim.user_patch", "user:"+userID, "success", map[string]any{"active": true})
	}

	updated, _ := s.store.GetUserByID(r.Context(), userID)
	httpx.WriteJSON(w, http.StatusOK, toSCIMUser(updated))
}

type scimGroupMember struct {
	Value string `json:"value"`
}

func (s *Service) buildSCIMGroupResp(ctx context.Context, slug string) (map[string]any, error) {
	var name string
	err := s.store.DB().QueryRowContext(ctx, `SELECT name FROM groups WHERE slug = ?`, slug).Scan(&name)
	if err != nil {
		return nil, err
	}
	rows, err := s.store.DB().QueryContext(ctx, `SELECT user_id FROM group_members WHERE group_slug = ? ORDER BY user_id ASC`, slug)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	members := make([]scimGroupMember, 0)
	for rows.Next() {
		var uid string
		if err := rows.Scan(&uid); err != nil {
			return nil, err
		}
		members = append(members, scimGroupMember{Value: uid})
	}
	return map[string]any{
		"schemas":     []string{scimSchemaGroup},
		"id":          slug,
		"displayName": name,
		"members":     members,
	}, nil
}

func (s *Service) handleSCIMCreateGroup(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	var req struct {
		DisplayName string            `json:"displayName"`
		Slug        string            `json:"slug"`
		Members     []scimGroupMember `json:"members"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	slug := slugify(req.Slug)
	if slug == "" {
		slug = slugify(req.DisplayName)
	}
	if slug == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "displayName is required")
		return
	}
	name := strings.TrimSpace(req.DisplayName)
	if name == "" {
		name = slug
	}

	now := db.NowMS()
	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO groups (slug, name, data_classification, created_at)
		VALUES (?, ?, 'internal', ?)
		ON CONFLICT(slug) DO UPDATE SET name = excluded.name
	`, slug, name, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	for _, m := range req.Members {
		if m.Value == "" {
			continue
		}
		_, _ = s.store.DB().ExecContext(r.Context(), `
			INSERT OR IGNORE INTO group_members (group_slug, user_id, is_group_admin, created_at)
			VALUES (?, ?, 0, ?)
		`, slug, m.Value, now)
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "scim.group_create", "group:"+slug, "success", map[string]any{"member_count": len(req.Members)})
	resp, err := s.buildSCIMGroupResp(r.Context(), slug)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusCreated, resp)
}

var scimMemberFilterRe = regexp.MustCompile(`(?i)members\[value\s+eq\s+"([^"]+)"\]`)

func (s *Service) handleSCIMPatchGroup(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	slug := slugify(r.PathValue("id"))
	var exists int
	if err := s.store.DB().QueryRowContext(r.Context(), `SELECT COUNT(*) FROM groups WHERE slug = ?`, slug).Scan(&exists); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if exists == 0 {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "group not found")
		return
	}

	var req struct {
		Operations    []scimPatchOp     `json:"Operations"`
		AddMembers    []string          `json:"add_members"`
		RemoveMembers []string          `json:"remove_members"`
		Members       []scimGroupMember `json:"members"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}

	now := db.NowMS()
	for _, uid := range req.AddMembers {
		_, _ = s.store.DB().ExecContext(r.Context(), `INSERT OR IGNORE INTO group_members (group_slug, user_id, is_group_admin, created_at) VALUES (?, ?, 0, ?)`, slug, uid, now)
	}
	for _, uid := range req.RemoveMembers {
		_, _ = s.store.DB().ExecContext(r.Context(), `DELETE FROM group_members WHERE group_slug = ? AND user_id = ?`, slug, uid)
	}
	if req.Members != nil && len(req.Operations) == 0 {
		_, _ = s.store.DB().ExecContext(r.Context(), `DELETE FROM group_members WHERE group_slug = ?`, slug)
		for _, m := range req.Members {
			if m.Value != "" {
				_, _ = s.store.DB().ExecContext(r.Context(), `INSERT OR IGNORE INTO group_members (group_slug, user_id, is_group_admin, created_at) VALUES (?, ?, 0, ?)`, slug, m.Value, now)
			}
		}
	}

	for _, op := range req.Operations {
		opLower := strings.ToLower(op.Op)
		path := strings.TrimSpace(op.Path)
		pathLower := strings.ToLower(path)

		// Handle members[value eq "<uid>"] filter syntax for remove
		if m := scimMemberFilterRe.FindStringSubmatch(path); len(m) == 2 {
			if opLower == "remove" {
				_, _ = s.store.DB().ExecContext(r.Context(), `DELETE FROM group_members WHERE group_slug = ? AND user_id = ?`, slug, m[1])
			}
			continue
		}

		if pathLower == "members" || pathLower == "" {
			memberIDs := extractMemberValues(op.Value)
			switch opLower {
			case "add":
				for _, uid := range memberIDs {
					_, _ = s.store.DB().ExecContext(r.Context(), `INSERT OR IGNORE INTO group_members (group_slug, user_id, is_group_admin, created_at) VALUES (?, ?, 0, ?)`, slug, uid, now)
				}
			case "remove":
				for _, uid := range memberIDs {
					_, _ = s.store.DB().ExecContext(r.Context(), `DELETE FROM group_members WHERE group_slug = ? AND user_id = ?`, slug, uid)
				}
			case "replace":
				_, _ = s.store.DB().ExecContext(r.Context(), `DELETE FROM group_members WHERE group_slug = ?`, slug)
				for _, uid := range memberIDs {
					_, _ = s.store.DB().ExecContext(r.Context(), `INSERT OR IGNORE INTO group_members (group_slug, user_id, is_group_admin, created_at) VALUES (?, ?, 0, ?)`, slug, uid, now)
				}
			}
		}
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "scim.group_patch", "group:"+slug, "success", nil)
	resp, err := s.buildSCIMGroupResp(r.Context(), slug)
	if err != nil {
		if errors.Is(err, sql.ErrNoRows) {
			httpx.WriteError(w, http.StatusNotFound, "not_found", "group not found")
			return
		}
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}

func extractMemberValues(v any) []string {
	out := make([]string, 0)
	raw, err := json.Marshal(v)
	if err != nil {
		return out
	}
	var list []scimGroupMember
	if json.Unmarshal(raw, &list) == nil && len(list) > 0 {
		for _, m := range list {
			if m.Value != "" {
				out = append(out, m.Value)
			}
		}
		return out
	}
	var single scimGroupMember
	if json.Unmarshal(raw, &single) == nil && single.Value != "" {
		return []string{single.Value}
	}
	var strList []string
	if json.Unmarshal(raw, &strList) == nil && len(strList) > 0 {
		return strList
	}
	var obj struct {
		Members []scimGroupMember `json:"members"`
	}
	if json.Unmarshal(raw, &obj) == nil && len(obj.Members) > 0 {
		for _, m := range obj.Members {
			if m.Value != "" {
				out = append(out, m.Value)
			}
		}
	}
	return out
}
