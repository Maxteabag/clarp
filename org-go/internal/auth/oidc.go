package auth

import (
	"context"
	"crypto"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/subtle"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/big"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

type oidcConfig struct {
	Enabled               bool              `json:"enabled"`
	IssuerURL             string            `json:"issuer_url"`
	ClientID              string            `json:"client_id"`
	ClientSecret          string            `json:"client_secret,omitempty"`
	HasClientSecret       bool              `json:"has_client_secret,omitempty"`
	JWKSURI               string            `json:"jwks_uri"`
	AuthorizationEndpoint string            `json:"authorization_endpoint"`
	TokenEndpoint         string            `json:"token_endpoint"`
	GroupClaim            string            `json:"group_claim"`
	GroupRoleMap          map[string]string `json:"group_role_map"`
}

func (s *Service) loadOIDCConfig(ctx context.Context) (*oidcConfig, error) {
	var cfg oidcConfig
	var enabled int
	var mapJSON string
	err := s.store.DB().QueryRowContext(ctx, `
		SELECT enabled, issuer_url, client_id, client_secret, jwks_uri, authorization_endpoint, token_endpoint, group_claim, group_role_map_json
		FROM oidc_config WHERE id = 1
	`).Scan(&enabled, &cfg.IssuerURL, &cfg.ClientID, &cfg.ClientSecret, &cfg.JWKSURI, &cfg.AuthorizationEndpoint, &cfg.TokenEndpoint, &cfg.GroupClaim, &mapJSON)
	if err != nil {
		return nil, err
	}
	cfg.Enabled = enabled != 0
	if cfg.GroupClaim == "" {
		cfg.GroupClaim = "groups"
	}
	cfg.GroupRoleMap = map[string]string{}
	_ = json.Unmarshal([]byte(mapJSON), &cfg.GroupRoleMap)
	return &cfg, nil
}

func (s *Service) handlePutOIDCConfig(w http.ResponseWriter, r *http.Request) {
	p, _ := FromContext(r.Context())
	var req oidcConfig
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if req.GroupClaim == "" {
		req.GroupClaim = "groups"
	}
	if req.GroupRoleMap == nil {
		req.GroupRoleMap = map[string]string{}
	}
	mapBytes, _ := json.Marshal(req.GroupRoleMap)
	enabled := 0
	if req.Enabled {
		enabled = 1
	}

	// Preserve existing secret if caller omitted client_secret on update.
	secret := req.ClientSecret
	if secret == "" {
		if existing, err := s.loadOIDCConfig(r.Context()); err == nil {
			secret = existing.ClientSecret
		}
	}

	_, err := s.store.DB().ExecContext(r.Context(), `
		UPDATE oidc_config
		SET enabled = ?, issuer_url = ?, client_id = ?, client_secret = ?, jwks_uri = ?, authorization_endpoint = ?, token_endpoint = ?, group_claim = ?, group_role_map_json = ?
		WHERE id = 1
	`, enabled, req.IssuerURL, req.ClientID, secret, req.JWKSURI, req.AuthorizationEndpoint, req.TokenEndpoint, req.GroupClaim, string(mapBytes))
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "oidc.config_update", "oidc_config", "success", map[string]any{"enabled": req.Enabled, "issuer_url": req.IssuerURL})
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"ok": true})
}

func (s *Service) handleGetOIDCConfig(w http.ResponseWriter, r *http.Request) {
	cfg, err := s.loadOIDCConfig(r.Context())
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	cfg.HasClientSecret = cfg.ClientSecret != ""
	cfg.ClientSecret = "" // Always redact client_secret
	httpx.WriteJSON(w, http.StatusOK, cfg)
}

func (s *Service) handleOIDCStart(w http.ResponseWriter, r *http.Request) {
	cfg, err := s.loadOIDCConfig(r.Context())
	if err != nil || !cfg.Enabled {
		httpx.WriteError(w, http.StatusBadRequest, "oidc_disabled", "OIDC is not enabled")
		return
	}

	var req struct {
		RedirectURI         string `json:"redirect_uri"`
		CodeChallenge       string `json:"code_challenge"`
		CodeChallengeMethod string `json:"code_challenge_method"`
		DeviceName          string `json:"device_name"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if req.RedirectURI == "" || req.CodeChallenge == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "redirect_uri and code_challenge are required")
		return
	}
	if req.CodeChallengeMethod == "" {
		req.CodeChallengeMethod = "S256"
	}
	if req.CodeChallengeMethod != "S256" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_pkce", "only S256 code_challenge_method is supported")
		return
	}
	if req.DeviceName == "" {
		req.DeviceName = "oidc-device"
	}

	state := db.RandomToken(24)
	expiresAt := db.NowMS() + (10 * time.Minute).Milliseconds()
	_, err = s.store.DB().ExecContext(r.Context(), `
		INSERT INTO oidc_states (state, redirect_uri, code_challenge, code_challenge_method, device_name, expires_at, used)
		VALUES (?, ?, ?, ?, ?, ?, 0)
	`, state, req.RedirectURI, req.CodeChallenge, req.CodeChallengeMethod, req.DeviceName, expiresAt)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	authURL, err := url.Parse(cfg.AuthorizationEndpoint)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "invalid_oidc_config", "invalid authorization_endpoint")
		return
	}
	q := authURL.Query()
	q.Set("response_type", "code")
	q.Set("client_id", cfg.ClientID)
	q.Set("redirect_uri", req.RedirectURI)
	q.Set("scope", "openid profile email")
	q.Set("state", state)
	q.Set("code_challenge", req.CodeChallenge)
	q.Set("code_challenge_method", "S256")
	authURL.RawQuery = q.Encode()

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"state":             state,
		"authorization_url": authURL.String(),
	})
}

func (s *Service) handleOIDCCallback(w http.ResponseWriter, r *http.Request) {
	cfg, err := s.loadOIDCConfig(r.Context())
	if err != nil || !cfg.Enabled {
		httpx.WriteError(w, http.StatusBadRequest, "oidc_disabled", "OIDC is not enabled")
		return
	}

	var req struct {
		State        string `json:"state"`
		Code         string `json:"code"`
		CodeVerifier string `json:"code_verifier"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if req.State == "" || req.Code == "" || req.CodeVerifier == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "state, code, and code_verifier are required")
		return
	}

	var redirectURI, codeChallenge, deviceName string
	var expiresAt int64
	var used int
	err = s.store.DB().QueryRowContext(r.Context(), `
		SELECT redirect_uri, code_challenge, device_name, expires_at, used
		FROM oidc_states WHERE state = ?
	`, req.State).Scan(&redirectURI, &codeChallenge, &deviceName, &expiresAt, &used)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_state", "unknown OIDC state")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if used != 0 || expiresAt <= db.NowMS() {
		httpx.WriteError(w, http.StatusUnauthorized, "state_expired", "OIDC state already used or expired")
		return
	}

	// Verify PKCE S256 challenge.
	sum := sha256.Sum256([]byte(req.CodeVerifier))
	computedChallenge := base64.RawURLEncoding.EncodeToString(sum[:])
	if subtle.ConstantTimeCompare([]byte(computedChallenge), []byte(codeChallenge)) != 1 {
		_ = s.auditLog.Record(r.Context(), "", "auth.oidc_callback", "oidc", "denied", map[string]any{"reason": "pkce_mismatch"})
		httpx.WriteError(w, http.StatusUnauthorized, "pkce_mismatch", "code_verifier does not match code_challenge")
		return
	}

	res, err := s.store.DB().ExecContext(r.Context(), `UPDATE oidc_states SET used = 1 WHERE state = ? AND used = 0`, req.State)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		httpx.WriteError(w, http.StatusUnauthorized, "state_reused", "OIDC state already consumed")
		return
	}

	// Exchange authorization code at configured token_endpoint.
	form := url.Values{}
	form.Set("grant_type", "authorization_code")
	form.Set("code", req.Code)
	form.Set("redirect_uri", redirectURI)
	form.Set("client_id", cfg.ClientID)
	form.Set("code_verifier", req.CodeVerifier)
	if cfg.ClientSecret != "" {
		form.Set("client_secret", cfg.ClientSecret)
	}

	tokenReq, err := http.NewRequestWithContext(r.Context(), http.MethodPost, cfg.TokenEndpoint, strings.NewReader(form.Encode()))
	if err != nil {
		httpx.WriteError(w, http.StatusBadGateway, "oidc_token_error", err.Error())
		return
	}
	tokenReq.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	tokenResp, err := s.httpClient.Do(tokenReq)
	if err != nil {
		httpx.WriteError(w, http.StatusBadGateway, "oidc_token_error", err.Error())
		return
	}
	defer tokenResp.Body.Close()
	bodyBytes, _ := io.ReadAll(io.LimitReader(tokenResp.Body, 1<<20))
	if tokenResp.StatusCode < 200 || tokenResp.StatusCode >= 300 {
		httpx.WriteError(w, http.StatusUnauthorized, "oidc_token_exchange_failed", fmt.Sprintf("token endpoint returned %d", tokenResp.StatusCode))
		return
	}

	var tokenPayload struct {
		IDToken     string `json:"id_token"`
		AccessToken string `json:"access_token"`
	}
	if err := json.Unmarshal(bodyBytes, &tokenPayload); err != nil || tokenPayload.IDToken == "" {
		httpx.WriteError(w, http.StatusUnauthorized, "missing_id_token", "token response missing id_token")
		return
	}

	// Verify JWT RS256/ES256 signature against JWKS and validate iss, aud, exp.
	claims, err := s.verifyIDToken(r.Context(), cfg, tokenPayload.IDToken)
	if err != nil {
		_ = s.auditLog.Record(r.Context(), "", "auth.oidc_callback", "oidc", "denied", map[string]any{"reason": err.Error()})
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_id_token", err.Error())
		return
	}

	sub, _ := claims["sub"].(string)
	email, _ := claims["email"].(string)
	if email == "" {
		email = sub
	}
	email = strings.ToLower(strings.TrimSpace(email))
	if email == "" {
		httpx.WriteError(w, http.StatusUnauthorized, "invalid_claims", "id_token missing email/sub")
		return
	}
	displayName, _ := claims["name"].(string)
	if displayName == "" {
		if pref, ok := claims["preferred_username"].(string); ok && pref != "" {
			displayName = pref
		} else {
			displayName = email
		}
	}

	// Extract groups from configured group_claim.
	rawGroups := extractStringSlice(claims[cfg.GroupClaim])
	mappedRole := resolveRoleFromGroups(rawGroups, cfg.GroupRoleMap)

	now := db.NowMS()
	var userID, existingRole string
	err = s.store.DB().QueryRowContext(r.Context(), `SELECT id, role FROM users WHERE email = ?`, email).Scan(&userID, &existingRole)
	if errors.Is(err, sql.ErrNoRows) {
		userID = db.NewID("usr")
		_, err = s.store.DB().ExecContext(r.Context(), `
			INSERT INTO users (id, email, display_name, role, active, external_id, created_at, updated_at)
			VALUES (?, ?, ?, ?, 1, ?, ?, ?)
		`, userID, email, displayName, mappedRole, sub, now, now)
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
	} else if err == nil {
		finalRole := mappedRole
		if existingRole == "org_owner" {
			finalRole = "org_owner"
		}
		_, err = s.store.DB().ExecContext(r.Context(), `
			UPDATE users SET display_name = ?, role = ?, active = 1, external_id = ?, updated_at = ?
			WHERE id = ?
		`, displayName, finalRole, sub, now, userID)
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
	} else {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	// Sync group memberships from IdP group_claim.
	_, _ = s.store.DB().ExecContext(r.Context(), `DELETE FROM group_members WHERE user_id = ?`, userID)
	for _, gName := range rawGroups {
		slug := slugify(gName)
		if slug == "" {
			continue
		}
		_ = s.ensureGroupExists(r.Context(), slug, gName)
		isGA := 0
		if cfg.GroupRoleMap[gName] == "group_admin" || cfg.GroupRoleMap[slug] == "group_admin" {
			isGA = 1
		}
		_, _ = s.store.DB().ExecContext(r.Context(), `
			INSERT OR REPLACE INTO group_members (group_slug, user_id, is_group_admin, created_at)
			VALUES (?, ?, ?, ?)
		`, slug, userID, isGA, now)
	}

	devID, err := s.createDevice(r.Context(), userID, deviceName, "")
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
	_ = s.auditLog.Record(r.Context(), userID, "auth.oidc_login", "user:"+userID, "success", map[string]any{"groups": rawGroups, "device_id": devID})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"user":          u,
		"device_id":     devID,
		"access_token":  accessTok,
		"refresh_token": refreshTok,
	})
}

type jwk struct {
	Kty string `json:"kty"`
	Kid string `json:"kid"`
	Alg string `json:"alg"`
	Use string `json:"use"`
	// RSA
	N string `json:"n"`
	E string `json:"e"`
	// EC
	Crv string `json:"crv"`
	X   string `json:"x"`
	Y   string `json:"y"`
}

type jwksDoc struct {
	Keys []jwk `json:"keys"`
}

func (s *Service) verifyIDToken(ctx context.Context, cfg *oidcConfig, rawJWT string) (map[string]any, error) {
	parts := strings.Split(rawJWT, ".")
	if len(parts) != 3 {
		return nil, errors.New("malformed jwt")
	}

	headerBytes, err := base64.RawURLEncoding.DecodeString(parts[0])
	if err != nil {
		return nil, fmt.Errorf("decode jwt header: %w", err)
	}
	var header struct {
		Alg string `json:"alg"`
		Kid string `json:"kid"`
	}
	if err := json.Unmarshal(headerBytes, &header); err != nil {
		return nil, fmt.Errorf("parse jwt header: %w", err)
	}
	if header.Alg != "RS256" && header.Alg != "ES256" {
		return nil, fmt.Errorf("unsupported jwt alg %q", header.Alg)
	}

	payloadBytes, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return nil, fmt.Errorf("decode jwt payload: %w", err)
	}
	sigBytes, err := base64.RawURLEncoding.DecodeString(parts[2])
	if err != nil {
		return nil, fmt.Errorf("decode jwt signature: %w", err)
	}

	jwksReq, err := http.NewRequestWithContext(ctx, http.MethodGet, cfg.JWKSURI, nil)
	if err != nil {
		return nil, fmt.Errorf("build jwks request: %w", err)
	}
	jwksResp, err := s.httpClient.Do(jwksReq)
	if err != nil {
		return nil, fmt.Errorf("fetch jwks: %w", err)
	}
	defer jwksResp.Body.Close()
	if jwksResp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("jwks endpoint returned %d", jwksResp.StatusCode)
	}
	var doc jwksDoc
	if err := json.NewDecoder(io.LimitReader(jwksResp.Body, 1<<20)).Decode(&doc); err != nil {
		return nil, fmt.Errorf("decode jwks: %w", err)
	}

	signingInput := []byte(parts[0] + "." + parts[1])
	digest := sha256.Sum256(signingInput)

	verified := false
	for _, k := range doc.Keys {
		if header.Kid != "" && k.Kid != "" && k.Kid != header.Kid {
			continue
		}
		switch header.Alg {
		case "RS256":
			if k.Kty != "RSA" {
				continue
			}
			pub, err := parseRSAPublicKey(k)
			if err != nil {
				continue
			}
			if rsa.VerifyPKCS1v15(pub, crypto.SHA256, digest[:], sigBytes) == nil {
				verified = true
			}
		case "ES256":
			if k.Kty != "EC" {
				continue
			}
			pub, err := parseECDSAPublicKey(k)
			if err != nil {
				continue
			}
			if len(sigBytes) == 64 {
				rInt := new(big.Int).SetBytes(sigBytes[:32])
				sInt := new(big.Int).SetBytes(sigBytes[32:])
				if ecdsa.Verify(pub, digest[:], rInt, sInt) {
					verified = true
				}
			}
		}
		if verified {
			break
		}
	}
	if !verified {
		return nil, errors.New("jwt signature verification failed")
	}

	var claims map[string]any
	if err := json.Unmarshal(payloadBytes, &claims); err != nil {
		return nil, fmt.Errorf("parse jwt claims: %w", err)
	}

	// Verify iss
	iss, _ := claims["iss"].(string)
	if cfg.IssuerURL != "" && iss != cfg.IssuerURL {
		return nil, fmt.Errorf("issuer mismatch: got %q want %q", iss, cfg.IssuerURL)
	}

	// Verify aud (string or []string)
	if cfg.ClientID != "" && !audMatches(claims["aud"], cfg.ClientID) {
		return nil, errors.New("audience mismatch")
	}

	// Verify exp
	expFloat, ok := claims["exp"].(float64)
	if !ok || int64(expFloat) <= time.Now().UTC().Unix() {
		return nil, errors.New("id_token expired")
	}

	return claims, nil
}

func parseRSAPublicKey(k jwk) (*rsa.PublicKey, error) {
	nBytes, err := base64.RawURLEncoding.DecodeString(k.N)
	if err != nil {
		return nil, err
	}
	eBytes, err := base64.RawURLEncoding.DecodeString(k.E)
	if err != nil {
		return nil, err
	}
	eInt := new(big.Int).SetBytes(eBytes)
	if !eInt.IsInt64() {
		return nil, errors.New("invalid rsa exponent")
	}
	return &rsa.PublicKey{
		N: new(big.Int).SetBytes(nBytes),
		E: int(eInt.Int64()),
	}, nil
}

func parseECDSAPublicKey(k jwk) (*ecdsa.PublicKey, error) {
	if k.Crv != "" && k.Crv != "P-256" {
		return nil, fmt.Errorf("unsupported curve %q", k.Crv)
	}
	xBytes, err := base64.RawURLEncoding.DecodeString(k.X)
	if err != nil {
		return nil, err
	}
	yBytes, err := base64.RawURLEncoding.DecodeString(k.Y)
	if err != nil {
		return nil, err
	}
	return &ecdsa.PublicKey{
		Curve: elliptic.P256(),
		X:     new(big.Int).SetBytes(xBytes),
		Y:     new(big.Int).SetBytes(yBytes),
	}, nil
}

func audMatches(aud any, clientID string) bool {
	switch v := aud.(type) {
	case string:
		return v == clientID
	case []any:
		for _, item := range v {
			if s, ok := item.(string); ok && s == clientID {
				return true
			}
		}
	}
	return false
}

func extractStringSlice(v any) []string {
	out := make([]string, 0)
	switch arr := v.(type) {
	case []any:
		for _, item := range arr {
			if s, ok := item.(string); ok && strings.TrimSpace(s) != "" {
				out = append(out, strings.TrimSpace(s))
			}
		}
	case []string:
		for _, s := range arr {
			if strings.TrimSpace(s) != "" {
				out = append(out, strings.TrimSpace(s))
			}
		}
	case string:
		if strings.TrimSpace(arr) != "" {
			out = append(out, strings.TrimSpace(arr))
		}
	}
	return out
}

func roleWeight(role string) int {
	switch role {
	case "org_owner":
		return 5
	case "org_admin":
		return 4
	case "group_admin":
		return 3
	case "member":
		return 2
	case "external_guest":
		return 1
	default:
		return 0
	}
}

func resolveRoleFromGroups(groups []string, roleMap map[string]string) string {
	best := "member"
	bestW := 0
	for _, g := range groups {
		if r, ok := roleMap[g]; ok && validRole(r) {
			if w := roleWeight(r); w > bestW {
				best = r
				bestW = w
			}
		} else if r, ok := roleMap[slugify(g)]; ok && validRole(r) {
			if w := roleWeight(r); w > bestW {
				best = r
				bestW = w
			}
		}
	}
	return best
}

func slugify(name string) string {
	s := strings.ToLower(strings.TrimSpace(name))
	var b strings.Builder
	prevDash := false
	for _, r := range s {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') {
			b.WriteRune(r)
			prevDash = false
		} else if r == '-' || r == '_' || r == ' ' {
			if !prevDash && b.Len() > 0 {
				b.WriteByte('-')
				prevDash = true
			}
		}
	}
	return strings.Trim(b.String(), "-")
}
