package auth

import (
	"crypto/rand"
	"crypto/subtle"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

func (s *Service) handleBootstrap(w http.ResponseWriter, r *http.Request) {
	var req struct {
		BootstrapToken  string `json:"bootstrap_token"`
		DisplayName     string `json:"display_name"`
		Email           string `json:"email"`
		DeviceName      string `json:"device_name"`
		DevicePublicKey string `json:"device_public_key"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}

	var ownerCount int
	if err := s.store.DB().QueryRowContext(r.Context(), `SELECT COUNT(*) FROM users WHERE role = 'org_owner'`).Scan(&ownerCount); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if ownerCount > 0 {
		httpx.WriteError(w, http.StatusConflict, "already_bootstrapped", "organization already has an org_owner")
		return
	}

	expectedHash, err := s.store.GetMeta("bootstrap_token_hash")
	if err != nil || expectedHash == "" {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_bootstrap_token", "bootstrap token not configured")
		return
	}
	providedHash := db.SHA256Hex([]byte(req.BootstrapToken))
	if subtle.ConstantTimeCompare([]byte(expectedHash), []byte(providedHash)) != 1 {
		_ = s.auditLog.Record(r.Context(), "", "auth.bootstrap", "org", "denied", map[string]any{"reason": "invalid_token"})
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_bootstrap_token", "invalid bootstrap token")
		return
	}

	if strings.TrimSpace(req.Email) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "email is required")
		return
	}
	if strings.TrimSpace(req.DisplayName) == "" {
		req.DisplayName = req.Email
	}

	now := db.NowMS()
	userID := db.NewID("usr")
	_, err = s.store.DB().ExecContext(r.Context(), `
		INSERT INTO users (id, email, display_name, role, active, external_id, created_at, updated_at)
		VALUES (?, ?, ?, 'org_owner', 1, '', ?, ?)
	`, userID, strings.ToLower(strings.TrimSpace(req.Email)), strings.TrimSpace(req.DisplayName), now, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	devID, err := s.createDevice(r.Context(), userID, req.DeviceName, req.DevicePublicKey)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	accessTok, refreshTok, err := s.issueTokenPair(r.Context(), userID, devID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "token_error", err.Error())
		return
	}

	u, _ := s.store.GetUserByID(r.Context(), userID)
	_ = s.auditLog.Record(r.Context(), userID, "auth.bootstrap", "user:"+userID, "success", map[string]any{"device_id": devID})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"user":          u,
		"device_id":     devID,
		"access_token":  accessTok,
		"refresh_token": refreshTok,
	})
}

func (s *Service) handleCreateInvite(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	var req struct {
		Email       string   `json:"email"`
		DisplayName string   `json:"display_name"`
		Role        string   `json:"role"`
		Groups      []string `json:"groups"`
		RoomIDs     []string `json:"room_ids"`
		TTLSeconds  int64    `json:"ttl_seconds"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	req.Email = strings.ToLower(strings.TrimSpace(req.Email))
	if req.Email == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "email is required")
		return
	}
	if req.DisplayName == "" {
		req.DisplayName = req.Email
	}
	if req.Role == "" {
		req.Role = "member"
	}
	if !validRole(req.Role) || req.Role == "org_owner" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_role", "role must be member, group_admin, org_admin, or external_guest")
		return
	}
	if req.TTLSeconds == 0 {
		req.TTLSeconds = 3600
	}
	if req.Groups == nil {
		req.Groups = []string{}
	}
	if req.RoomIDs == nil {
		req.RoomIDs = []string{}
	}

	inviteID := db.NewID("inv")
	code := "inv_" + db.RandomToken(24)
	groupsJSON, _ := json.Marshal(req.Groups)
	roomsJSON, _ := json.Marshal(req.RoomIDs)
	now := db.NowMS()
	expiresAt := now + req.TTLSeconds*1000

	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO invites (id, code_hash, email, display_name, role, groups_json, room_ids_json, created_by, used, expires_at, created_at)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?)
	`, inviteID, db.SHA256Hex([]byte(code)), req.Email, req.DisplayName, req.Role, string(groupsJSON), string(roomsJSON), p.UserID, expiresAt, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	joinURL := fmt.Sprintf("pod://org-join?org_id=%s&code=%s", url.QueryEscape(s.store.OrgID), url.QueryEscape(code))
	_ = s.auditLog.Record(r.Context(), p.UserID, "invite.create", "invite:"+inviteID, "success", map[string]any{"role": req.Role, "groups": req.Groups})

	httpx.WriteJSON(w, http.StatusCreated, map[string]any{
		"invite_id": inviteID,
		"code":      code,
		"join_url":  joinURL,
	})
}

func (s *Service) handleJoin(w http.ResponseWriter, r *http.Request) {
	var req struct {
		Code            string `json:"code"`
		DeviceName      string `json:"device_name"`
		DevicePublicKey string `json:"device_public_key"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if strings.TrimSpace(req.Code) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "code is required")
		return
	}

	var inviteID, email, displayName, role, groupsJSON, roomsJSON string
	var used int
	var expiresAt int64
	err := s.store.DB().QueryRowContext(r.Context(), `
		SELECT id, email, display_name, role, groups_json, room_ids_json, used, expires_at
		FROM invites
		WHERE code_hash = ?
	`, db.SHA256Hex([]byte(req.Code))).Scan(&inviteID, &email, &displayName, &role, &groupsJSON, &roomsJSON, &used, &expiresAt)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_invite", "invalid invite code")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if used != 0 {
		httpx.WriteError(w, http.StatusConflict, "invite_already_used", "invite has already been redeemed")
		return
	}
	now := db.NowMS()
	if expiresAt <= now {
		httpx.WriteError(w, http.StatusGone, "invite_expired", "invite has expired")
		return
	}

	res, err := s.store.DB().ExecContext(r.Context(), `UPDATE invites SET used = 1 WHERE id = ? AND used = 0`, inviteID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		httpx.WriteError(w, http.StatusConflict, "invite_already_used", "invite has already been redeemed")
		return
	}

	// Create or update user by email
	var userID string
	err = s.store.DB().QueryRowContext(r.Context(), `SELECT id FROM users WHERE email = ?`, email).Scan(&userID)
	if errors.Is(err, sql.ErrNoRows) {
		userID = db.NewID("usr")
		_, err = s.store.DB().ExecContext(r.Context(), `
			INSERT INTO users (id, email, display_name, role, active, external_id, created_at, updated_at)
			VALUES (?, ?, ?, ?, 1, '', ?, ?)
		`, userID, email, displayName, role, now, now)
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
	} else if err == nil {
		_, err = s.store.DB().ExecContext(r.Context(), `
			UPDATE users SET display_name = ?, role = ?, active = 1, updated_at = ? WHERE id = ?
		`, displayName, role, now, userID)
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
	} else {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	var groups []string
	_ = json.Unmarshal([]byte(groupsJSON), &groups)
	isGroupAdmin := 0
	if role == "group_admin" {
		isGroupAdmin = 1
	}
	for _, g := range groups {
		slug := strings.ToLower(strings.TrimSpace(g))
		if slug == "" {
			continue
		}
		_ = s.ensureGroupExists(r.Context(), slug, slug)
		_, _ = s.store.DB().ExecContext(r.Context(), `
			INSERT INTO group_members (group_slug, user_id, is_group_admin, created_at)
			VALUES (?, ?, ?, ?)
			ON CONFLICT(group_slug, user_id) DO UPDATE SET is_group_admin = MAX(group_members.is_group_admin, excluded.is_group_admin)
		`, slug, userID, isGroupAdmin, now)
	}

	var roomIDs []string
	_ = json.Unmarshal([]byte(roomsJSON), &roomIDs)
	isGuest := 0
	if role == "external_guest" {
		isGuest = 1
	}
	for _, rid := range roomIDs {
		if strings.TrimSpace(rid) == "" {
			continue
		}
		_, _ = s.store.DB().ExecContext(r.Context(), `
			INSERT OR IGNORE INTO room_members (room_id, user_id, is_guest)
			VALUES (?, ?, ?)
		`, rid, userID, isGuest)
	}

	devID, err := s.createDevice(r.Context(), userID, req.DeviceName, req.DevicePublicKey)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	accessTok, refreshTok, err := s.issueTokenPair(r.Context(), userID, devID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "token_error", err.Error())
		return
	}

	u, _ := s.store.GetUserByID(r.Context(), userID)
	_ = s.auditLog.Record(r.Context(), userID, "auth.join", "invite:"+inviteID, "success", map[string]any{"device_id": devID, "role": role})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"user":          u,
		"device_id":     devID,
		"access_token":  accessTok,
		"refresh_token": refreshTok,
	})
}

func (s *Service) handleRefresh(w http.ResponseWriter, r *http.Request) {
	var req struct {
		RefreshToken string `json:"refresh_token"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if strings.TrimSpace(req.RefreshToken) == "" {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_token", "refresh_token is required")
		return
	}

	hash := db.SHA256Hex([]byte(req.RefreshToken))
	var tokID, userID, deviceID, kind string
	var revoked, used int
	var expiresAt int64
	err := s.store.DB().QueryRowContext(r.Context(), `
		SELECT id, user_id, device_id, kind, revoked, used, expires_at
		FROM tokens
		WHERE token_hash = ?
	`, hash).Scan(&tokID, &userID, &deviceID, &kind, &revoked, &used, &expiresAt)
	if err != nil || kind != "refresh" {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_refresh_token", "invalid refresh token")
		return
	}

	if used != 0 {
		// Refresh token reuse detected: revoke all tokens for this device immediately.
		if deviceID != "" {
			_, _ = s.store.DB().ExecContext(r.Context(), `UPDATE tokens SET revoked = 1 WHERE device_id = ?`, deviceID)
		}
		_ = s.auditLog.Record(r.Context(), userID, "auth.refresh_reuse", "device:"+deviceID, "denied", nil)
		httpx.WriteError(w, http.StatusUnauthorized, "refresh_token_reused", "refresh token was already used")
		return
	}

	if revoked != 0 || expiresAt <= db.NowMS() {
		httpx.WriteError(w, http.StatusUnauthorized, "refresh_token_revoked", "refresh token is revoked or expired")
		return
	}

	// Ensure user is active and device is not revoked.
	u, err := s.store.GetUserByID(r.Context(), userID)
	if err != nil || u == nil || !u.Active {
		httpx.WriteError(w, http.StatusUnauthorized, "user_inactive", "user account is inactive")
		return
	}
	if deviceID != "" {
		var devRevoked int
		if err := s.store.DB().QueryRowContext(r.Context(), `SELECT revoked FROM devices WHERE id = ?`, deviceID).Scan(&devRevoked); err != nil || devRevoked != 0 {
			httpx.WriteError(w, http.StatusUnauthorized, "device_revoked", "device is revoked")
			return
		}
	}

	// Rotate atomically.
	res, err := s.store.DB().ExecContext(r.Context(), `UPDATE tokens SET used = 1, revoked = 1 WHERE id = ? AND used = 0 AND revoked = 0`, tokID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		httpx.WriteError(w, http.StatusUnauthorized, "refresh_token_reused", "refresh token was already used")
		return
	}

	accessTok, refreshTok, err := s.issueTokenPair(r.Context(), userID, deviceID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "token_error", err.Error())
		return
	}
	_ = s.auditLog.Record(r.Context(), userID, "auth.refresh", "device:"+deviceID, "success", nil)

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"access_token":  accessTok,
		"refresh_token": refreshTok,
	})
}

func (s *Service) handleRevokeDevice(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	deviceID := r.PathValue("device_id")
	if deviceID == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "device_id is required")
		return
	}

	var ownerUserID string
	err := s.store.DB().QueryRowContext(r.Context(), `SELECT user_id FROM devices WHERE id = ?`, deviceID).Scan(&ownerUserID)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "device not found")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	if ownerUserID != p.UserID && !p.IsOrgAdmin() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "cannot revoke another user's device")
		return
	}

	now := db.NowMS()
	if _, err := s.store.DB().ExecContext(r.Context(), `UPDATE devices SET revoked = 1, revoked_at = ? WHERE id = ?`, now, deviceID); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if _, err := s.store.DB().ExecContext(r.Context(), `UPDATE tokens SET revoked = 1 WHERE device_id = ?`, deviceID); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "device.revoke", "device:"+deviceID, "success", map[string]any{"target_user_id": ownerUserID})
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"ok": true})
}

func generateUserCode() string {
	const alphabet = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"
	b := make([]byte, 8)
	_, _ = rand.Read(b)
	out := make([]byte, 9)
	for i := 0; i < 4; i++ {
		out[i] = alphabet[int(b[i])%len(alphabet)]
	}
	out[4] = '-'
	for i := 4; i < 8; i++ {
		out[i+1] = alphabet[int(b[i])%len(alphabet)]
	}
	return string(out)
}

func (s *Service) handleDeviceStart(w http.ResponseWriter, r *http.Request) {
	var req struct {
		HostName      string `json:"host_name"`
		HostPublicKey string `json:"host_public_key"`
		Mode          string `json:"mode"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if req.HostName == "" {
		req.HostName = "pod-host"
	}
	if req.Mode == "" {
		req.Mode = "personal"
	}
	if req.Mode != "personal" && req.Mode != "runner" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_mode", "mode must be personal or runner")
		return
	}

	deviceCode := "dc_" + db.RandomToken(24)
	userCode := generateUserCode()
	now := db.NowMS()
	expiresIn := int64(300)
	expiresAt := now + expiresIn*1000

	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO device_auth_codes (device_code, user_code, host_name, host_public_key, mode, status, expires_at, created_at)
		VALUES (?, ?, ?, ?, ?, 'authorization_pending', ?, ?)
	`, deviceCode, userCode, req.HostName, req.HostPublicKey, req.Mode, expiresAt, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"device_code": deviceCode,
		"user_code":   userCode,
		"expires_in":  expiresIn,
		"interval":    2,
	})
}

func (s *Service) handleDeviceApprove(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot approve hosts")
		return
	}

	var req struct {
		UserCode string `json:"user_code"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	req.UserCode = strings.ToUpper(strings.TrimSpace(req.UserCode))
	if req.UserCode == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "user_code is required")
		return
	}

	var deviceCode, hostName, hostPubKey, mode, status string
	var expiresAt int64
	err := s.store.DB().QueryRowContext(r.Context(), `
		SELECT device_code, host_name, host_public_key, mode, status, expires_at
		FROM device_auth_codes
		WHERE user_code = ?
	`, req.UserCode).Scan(&deviceCode, &hostName, &hostPubKey, &mode, &status, &expiresAt)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "unknown user_code")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if expiresAt <= db.NowMS() {
		httpx.WriteError(w, http.StatusGone, "code_expired", "device code expired")
		return
	}
	if status != "authorization_pending" {
		httpx.WriteError(w, http.StatusConflict, "already_approved", "device code already approved")
		return
	}
	if mode == "runner" && !p.IsOrgAdmin() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "org admin required to approve runner hosts")
		return
	}

	hostID := db.NewID("host")
	now := db.NowMS()
	_, err = s.store.DB().ExecContext(r.Context(), `
		INSERT INTO hosts (id, user_id, name, mode, public_key, groups_json, enrolled, revoked, created_at)
		VALUES (?, ?, ?, ?, ?, '[]', 1, 0, ?)
	`, hostID, p.UserID, hostName, mode, hostPubKey, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	hostTok, err := s.issueHostToken(r.Context(), p.UserID, hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "token_error", err.Error())
		return
	}

	_, err = s.store.DB().ExecContext(r.Context(), `
		UPDATE device_auth_codes
		SET status = 'approved', host_id = ?, user_id = ?, host_token = ?
		WHERE device_code = ?
	`, hostID, p.UserID, hostTok, deviceCode)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "auth.device_approve", "host:"+hostID, "success", map[string]any{"mode": mode})
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":      true,
		"host_id": hostID,
	})
}

func (s *Service) handleDevicePoll(w http.ResponseWriter, r *http.Request) {
	var req struct {
		DeviceCode string `json:"device_code"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if req.DeviceCode == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "device_code is required")
		return
	}

	var status, hostID, userID, hostToken string
	var expiresAt int64
	err := s.store.DB().QueryRowContext(r.Context(), `
		SELECT status, host_id, user_id, host_token, expires_at
		FROM device_auth_codes
		WHERE device_code = ?
	`, req.DeviceCode).Scan(&status, &hostID, &userID, &hostToken, &expiresAt)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "unknown device_code")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if expiresAt <= db.NowMS() && status != "approved" {
		httpx.WriteError(w, http.StatusGone, "code_expired", "device code expired")
		return
	}
	if status == "authorization_pending" {
		httpx.WriteJSON(w, http.StatusAccepted, map[string]any{
			"status": "authorization_pending",
		})
		return
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"status":         "approved",
		"host_id":        hostID,
		"host_token":     hostToken,
		"org_id":         s.store.OrgID,
		"org_public_key": s.store.PubKeyB64,
		"user_id":        userID,
	})
}

func (s *Service) handleCreateRunner(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	var req struct {
		Name   string   `json:"name"`
		Groups []string `json:"groups"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if strings.TrimSpace(req.Name) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "name is required")
		return
	}
	if req.Groups == nil {
		req.Groups = []string{}
	}
	for i, g := range req.Groups {
		req.Groups[i] = strings.ToLower(strings.TrimSpace(g))
		_ = s.ensureGroupExists(r.Context(), req.Groups[i], req.Groups[i])
	}

	runnerID := db.NewID("runner")
	enrollToken := "enr_" + db.RandomToken(24)
	groupsJSON, _ := json.Marshal(req.Groups)

	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO hosts (id, user_id, name, mode, public_key, groups_json, enrollment_token_hash, enrolled, revoked, created_at)
		VALUES (?, '', ?, 'runner', '', ?, ?, 0, 0, ?)
	`, runnerID, req.Name, string(groupsJSON), db.SHA256Hex([]byte(enrollToken)), db.NowMS())
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "runner.create", "runner:"+runnerID, "success", map[string]any{"groups": req.Groups})
	httpx.WriteJSON(w, http.StatusCreated, map[string]any{
		"runner_id":        runnerID,
		"enrollment_token": enrollToken,
	})
}

func (s *Service) handleEnrollRunner(w http.ResponseWriter, r *http.Request) {
	var req struct {
		EnrollmentToken string `json:"enrollment_token"`
		HostPublicKey   string `json:"host_public_key"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if strings.TrimSpace(req.EnrollmentToken) == "" {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_enrollment_token", "enrollment_token is required")
		return
	}

	var runnerID string
	var enrolled int
	err := s.store.DB().QueryRowContext(r.Context(), `
		SELECT id, enrolled
		FROM hosts
		WHERE enrollment_token_hash = ? AND mode = 'runner'
	`, db.SHA256Hex([]byte(req.EnrollmentToken))).Scan(&runnerID, &enrolled)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_enrollment_token", "invalid enrollment token")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if enrolled != 0 {
		httpx.WriteError(w, http.StatusConflict, "already_enrolled", "runner enrollment token already used")
		return
	}

	res, err := s.store.DB().ExecContext(r.Context(), `
		UPDATE hosts SET enrolled = 1, public_key = ? WHERE id = ? AND enrolled = 0
	`, req.HostPublicKey, runnerID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		httpx.WriteError(w, http.StatusConflict, "already_enrolled", "runner enrollment token already used")
		return
	}

	hostTok, err := s.issueHostToken(r.Context(), "", runnerID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "token_error", err.Error())
		return
	}
	_ = s.auditLog.Record(r.Context(), runnerID, "runner.enroll", "runner:"+runnerID, "success", map[string]any{"ts": time.Now().UTC().Unix()})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"runner_id":  runnerID,
		"host_token": hostTok,
	})
}
