package policy

import (
	"database/sql"
	"encoding/json"
	"errors"
	"net/http"
	"slices"
	"sort"
	"strings"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

// Rule is a mandatory org or group policy rule.
type Rule struct {
	ID          string `json:"id"`
	Text        string `json:"text"`
	Enforcement string `json:"enforcement"` // approval_required | deny | instruction
	GroupSlug   string `json:"group_slug,omitempty"`
}

// SkillItem is a versioned skill entry returned in skill lists and signed bundles.
type SkillItem struct {
	ID      string `json:"id"`
	Name    string `json:"name"`
	Version string `json:"version"`
	Scope   string `json:"scope"`
	Content string `json:"content"`
	SHA256  string `json:"sha256"`
}

// BundlePayload is the unsigned policy & skill bundle payload that gets canonically signed.
type BundlePayload struct {
	OrgID                   string               `json:"org_id"`
	Revision                int64                `json:"revision"`
	IssuedAt                int64                `json:"issued_at"`
	UserID                  string               `json:"user_id"`
	Groups                  []string             `json:"groups"`
	EffectiveClassification string               `json:"effective_classification"`
	RequireLocalSTT         bool                 `json:"require_local_stt"`
	OrgRules                []Rule               `json:"org_rules"`
	GroupRules              []Rule               `json:"group_rules"`
	DeniedTools             []string             `json:"denied_tools"`
	DeniedDomains           []string             `json:"denied_domains"`
	Skills                  []SkillItem          `json:"skills"`
	MCPServers              []db.MCPServerPublic `json:"mcp_servers"`
}

// SignedBundle is the wire response for GET /v1/bundle.
type SignedBundle struct {
	BundlePayload
	Signature string `json:"signature"`
}

// Handler serves Section 3 policy, skill, and signed bundle routes.
type Handler struct {
	store    *db.Store
	auditLog *audit.Logger
}

// New creates a new policy Handler.
func New(store *db.Store, auditLog *audit.Logger) *Handler {
	return &Handler{store: store, auditLog: auditLog}
}

// RegisterRoutes mounts policy, skill, and bundle endpoints.
func (h *Handler) RegisterRoutes(mux *http.ServeMux, authSvc *auth.Service) {
	mux.HandleFunc("PUT /v1/policies/org", authSvc.RequireOrgAdmin(h.handlePutOrgPolicy))
	mux.HandleFunc("PUT /v1/groups/{slug}/policy", authSvc.RequireAuth(h.handlePutGroupPolicy))
	mux.HandleFunc("POST /v1/skills", authSvc.RequireAuth(h.handlePublishSkill))
	mux.HandleFunc("GET /v1/skills", authSvc.RequireAuth(h.handleListSkills))
	mux.HandleFunc("GET /v1/bundle", authSvc.RequireAuth(h.handleGetBundle))
}

func classificationRank(c string) int {
	switch c {
	case "public":
		return 0
	case "internal":
		return 1
	case "confidential_local":
		return 2
	default:
		return -1
	}
}

func stricterClassification(a, b string) string {
	if classificationRank(b) > classificationRank(a) {
		return b
	}
	if classificationRank(a) < 0 {
		return "internal"
	}
	return a
}

func validEnforcement(e string) bool {
	switch e {
	case "approval_required", "deny", "instruction":
		return true
	default:
		return false
	}
}

func (h *Handler) handlePutOrgPolicy(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	var req struct {
		Rules              []Rule   `json:"rules"`
		DeniedTools        []string `json:"denied_tools"`
		DeniedDomains      []string `json:"denied_domains"`
		DataClassification string   `json:"data_classification"`
		RequireLocalSTT    bool     `json:"require_local_stt"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if req.DataClassification == "" {
		req.DataClassification = "internal"
	}
	if classificationRank(req.DataClassification) < 0 {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_classification", "data_classification must be public, internal, or confidential_local")
		return
	}
	if req.Rules == nil {
		req.Rules = []Rule{}
	}
	for _, rule := range req.Rules {
		if rule.ID == "" || !validEnforcement(rule.Enforcement) {
			httpx.WriteError(w, http.StatusBadRequest, "invalid_rule", "each rule must have id and enforcement in {approval_required, deny, instruction}")
			return
		}
	}
	if req.DeniedTools == nil {
		req.DeniedTools = []string{}
	}
	if req.DeniedDomains == nil {
		req.DeniedDomains = []string{}
	}

	rulesJSON, _ := json.Marshal(req.Rules)
	toolsJSON, _ := json.Marshal(req.DeniedTools)
	domainsJSON, _ := json.Marshal(req.DeniedDomains)
	reqSTT := 0
	if req.RequireLocalSTT {
		reqSTT = 1
	}
	now := db.NowMS()

	_, err := h.store.DB().ExecContext(r.Context(), `
		UPDATE org_policies
		SET rules_json = ?, denied_tools_json = ?, denied_domains_json = ?, data_classification = ?, require_local_stt = ?, revision = revision + 1, updated_at = ?
		WHERE id = 1
	`, string(rulesJSON), string(toolsJSON), string(domainsJSON), req.DataClassification, reqSTT, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	var rev int64
	_ = h.store.DB().QueryRowContext(r.Context(), `SELECT revision FROM org_policies WHERE id = 1`).Scan(&rev)
	_ = h.auditLog.Record(r.Context(), p.UserID, "policy.org_update", "policy:org", "success", map[string]any{"revision": rev, "data_classification": req.DataClassification})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":                  true,
		"revision":            rev,
		"data_classification": req.DataClassification,
		"require_local_stt":   req.RequireLocalSTT,
	})
}

func (h *Handler) handlePutGroupPolicy(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	slug := strings.ToLower(strings.TrimSpace(r.PathValue("slug")))
	if slug == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "group slug is required")
		return
	}
	if !p.CanAdminGroup(slug) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "insufficient permissions to update policy for group "+slug)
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
		Rules              []Rule   `json:"rules"`
		Skills             []string `json:"skills"`
		DeniedTools        []string `json:"denied_tools"`
		DeniedDomains      []string `json:"denied_domains"`
		DataClassification string   `json:"data_classification"`
		RequireLocalSTT    bool     `json:"require_local_stt"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}

	// Enforce invariant: group policy cannot weaken org data_classification!
	var orgClassification string
	_ = h.store.DB().QueryRowContext(r.Context(), `SELECT data_classification FROM org_policies WHERE id = 1`).Scan(&orgClassification)
	if req.DataClassification != "" {
		if classificationRank(req.DataClassification) < 0 {
			httpx.WriteError(w, http.StatusBadRequest, "invalid_classification", "invalid data_classification")
			return
		}
		if classificationRank(req.DataClassification) < classificationRank(orgClassification) {
			httpx.WriteError(w, http.StatusBadRequest, "classification_weakening", "group policy cannot weaken org data_classification")
			return
		}
	}

	if req.Rules == nil {
		req.Rules = []Rule{}
	}
	for i := range req.Rules {
		if req.Rules[i].ID == "" || !validEnforcement(req.Rules[i].Enforcement) {
			httpx.WriteError(w, http.StatusBadRequest, "invalid_rule", "each rule must have id and valid enforcement")
			return
		}
		req.Rules[i].GroupSlug = slug
	}
	if req.Skills == nil {
		req.Skills = []string{}
	}
	if req.DeniedTools == nil {
		req.DeniedTools = []string{}
	}
	if req.DeniedDomains == nil {
		req.DeniedDomains = []string{}
	}

	rulesJSON, _ := json.Marshal(req.Rules)
	skillsJSON, _ := json.Marshal(req.Skills)
	toolsJSON, _ := json.Marshal(req.DeniedTools)
	domainsJSON, _ := json.Marshal(req.DeniedDomains)
	reqSTT := 0
	if req.RequireLocalSTT {
		reqSTT = 1
	}
	now := db.NowMS()

	_, err := h.store.DB().ExecContext(r.Context(), `
		INSERT INTO group_policies (group_slug, rules_json, skills_json, denied_tools_json, denied_domains_json, data_classification, require_local_stt, updated_at)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(group_slug) DO UPDATE SET
			rules_json = excluded.rules_json,
			skills_json = excluded.skills_json,
			denied_tools_json = excluded.denied_tools_json,
			denied_domains_json = excluded.denied_domains_json,
			data_classification = excluded.data_classification,
			require_local_stt = excluded.require_local_stt,
			updated_at = excluded.updated_at
	`, slug, string(rulesJSON), string(skillsJSON), string(toolsJSON), string(domainsJSON), req.DataClassification, reqSTT, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	rev, _ := h.store.BumpPolicyRevision(r.Context())
	_ = h.auditLog.Record(r.Context(), p.UserID, "policy.group_update", "group:"+slug, "success", map[string]any{"revision": rev})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":         true,
		"group_slug": slug,
		"revision":   rev,
	})
}

func (h *Handler) handlePublishSkill(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot publish skills")
		return
	}

	var req struct {
		Name    string `json:"name"`
		Version string `json:"version"`
		Scope   string `json:"scope"`
		Content string `json:"content"`
		SHA256  string `json:"sha256"`
	}
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_json", err.Error())
		return
	}
	if strings.TrimSpace(req.Name) == "" || strings.TrimSpace(req.Version) == "" || strings.TrimSpace(req.Scope) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_request", "name, version, and scope are required")
		return
	}

	// Enforce RBAC on scope.
	if req.Scope == "org" {
		if !p.IsOrgAdmin() {
			httpx.WriteError(w, http.StatusForbidden, "forbidden", "only org_owner or org_admin can publish org-scoped skills")
			return
		}
	} else if strings.HasPrefix(req.Scope, "group:") {
		slug := strings.TrimPrefix(req.Scope, "group:")
		if !p.CanAdminGroup(slug) {
			httpx.WriteError(w, http.StatusForbidden, "forbidden", "insufficient permissions for scope "+req.Scope)
			return
		}
	} else {
		httpx.WriteError(w, http.StatusBadRequest, "invalid_scope", "scope must be 'org' or 'group:<slug>'")
		return
	}

	// Verify SHA-256 matches content strictly.
	actualSHA := db.SHA256Hex([]byte(req.Content))
	if !strings.EqualFold(strings.TrimSpace(req.SHA256), actualSHA) {
		httpx.WriteError(w, http.StatusBadRequest, "sha256_mismatch", "provided sha256 does not match content digest")
		return
	}

	skillID := db.NewID("skl")
	now := db.NowMS()
	_, err := h.store.DB().ExecContext(r.Context(), `
		INSERT INTO skills (id, name, version, scope, content, sha256, created_by, created_at)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(name, version, scope) DO UPDATE SET
			content = excluded.content,
			sha256 = excluded.sha256,
			created_by = excluded.created_by,
			created_at = excluded.created_at
	`, skillID, req.Name, req.Version, req.Scope, req.Content, actualSHA, p.UserID, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	rev, _ := h.store.BumpPolicyRevision(r.Context())
	_ = h.auditLog.Record(r.Context(), p.UserID, "skill.publish", "skill:"+req.Name+"@"+req.Version, "success", map[string]any{"scope": req.Scope, "sha256": actualSHA})

	httpx.WriteJSON(w, http.StatusCreated, map[string]any{
		"skill_id": skillID,
		"name":     req.Name,
		"version":  req.Version,
		"scope":    req.Scope,
		"sha256":   actualSHA,
		"revision": rev,
	})
}

func (h *Handler) handleListSkills(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot list skills")
		return
	}
	skills, err := h.visibleSkills(r, p)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"skills": skills})
}

func (h *Handler) visibleSkills(r *http.Request, p *auth.Principal) ([]SkillItem, error) {
	rows, err := h.store.DB().QueryContext(r.Context(), `
		SELECT id, name, version, scope, content, sha256
		FROM skills
		ORDER BY scope ASC, name ASC, version ASC
	`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	out := make([]SkillItem, 0)
	for rows.Next() {
		var s SkillItem
		if err := rows.Scan(&s.ID, &s.Name, &s.Version, &s.Scope, &s.Content, &s.SHA256); err != nil {
			return nil, err
		}
		if s.Scope == "org" || p.IsOrgAdmin() {
			out = append(out, s)
			continue
		}
		if strings.HasPrefix(s.Scope, "group:") {
			slug := strings.TrimPrefix(s.Scope, "group:")
			if slices.Contains(p.Groups, slug) {
				out = append(out, s)
			}
		}
	}
	return out, rows.Err()
}

func (h *Handler) handleGetBundle(w http.ResponseWriter, r *http.Request) {
	p, _ := auth.FromContext(r.Context())
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external_guest cannot fetch org policy bundle")
		return
	}

	var orgRulesJSON, orgToolsJSON, orgDomainsJSON, orgClass string
	var orgReqSTT int
	var revision int64
	err := h.store.DB().QueryRowContext(r.Context(), `
		SELECT rules_json, denied_tools_json, denied_domains_json, data_classification, require_local_stt, revision
		FROM org_policies WHERE id = 1
	`).Scan(&orgRulesJSON, &orgToolsJSON, &orgDomainsJSON, &orgClass, &orgReqSTT, &revision)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	orgRules := make([]Rule, 0)
	_ = json.Unmarshal([]byte(orgRulesJSON), &orgRules)
	var orgTools, orgDomains []string
	_ = json.Unmarshal([]byte(orgToolsJSON), &orgTools)
	_ = json.Unmarshal([]byte(orgDomainsJSON), &orgDomains)

	deniedToolSet := map[string]struct{}{}
	for _, t := range orgTools {
		deniedToolSet[t] = struct{}{}
	}
	deniedDomainSet := map[string]struct{}{}
	for _, d := range orgDomains {
		deniedDomainSet[d] = struct{}{}
	}

	effectiveClass := orgClass
	requireLocalSTT := orgReqSTT != 0

	groups := append([]string(nil), p.Groups...)
	sort.Strings(groups)
	if groups == nil {
		groups = []string{}
	}

	groupRules := make([]Rule, 0)
	for _, slug := range groups {
		var gClass string
		if err := h.store.DB().QueryRowContext(r.Context(), `SELECT data_classification FROM groups WHERE slug = ?`, slug).Scan(&gClass); err == nil {
			effectiveClass = stricterClassification(effectiveClass, gClass)
		}

		var gpRulesJSON, gpToolsJSON, gpDomainsJSON, gpClass string
		var gpSTT int
		err := h.store.DB().QueryRowContext(r.Context(), `
			SELECT rules_json, denied_tools_json, denied_domains_json, data_classification, require_local_stt
			FROM group_policies WHERE group_slug = ?
		`, slug).Scan(&gpRulesJSON, &gpToolsJSON, &gpDomainsJSON, &gpClass, &gpSTT)
		if errors.Is(err, sql.ErrNoRows) {
			continue
		}
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		if gpClass != "" {
			effectiveClass = stricterClassification(effectiveClass, gpClass)
		}
		if gpSTT != 0 {
			requireLocalSTT = true
		}
		var gr []Rule
		_ = json.Unmarshal([]byte(gpRulesJSON), &gr)
		groupRules = append(groupRules, gr...)

		var gt, gd []string
		_ = json.Unmarshal([]byte(gpToolsJSON), &gt)
		_ = json.Unmarshal([]byte(gpDomainsJSON), &gd)
		for _, t := range gt {
			deniedToolSet[t] = struct{}{}
		}
		for _, d := range gd {
			deniedDomainSet[d] = struct{}{}
		}
	}

	// Confidential local classification always requires local STT.
	if effectiveClass == "confidential_local" {
		requireLocalSTT = true
	}

	deniedTools := mapKeysSorted(deniedToolSet)
	deniedDomains := mapKeysSorted(deniedDomainSet)

	skills, err := h.visibleSkills(r, p)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	mcpServers, err := h.store.ListMCPServersForCaller(r.Context(), p.Role, groups)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	// Build stable ETag (excluding issued_at so identical state hits 304 Not Modified).
	stablePayload := BundlePayload{
		OrgID:                   h.store.OrgID,
		Revision:                revision,
		IssuedAt:                0,
		UserID:                  p.UserID,
		Groups:                  groups,
		EffectiveClassification: effectiveClass,
		RequireLocalSTT:         requireLocalSTT,
		OrgRules:                orgRules,
		GroupRules:              groupRules,
		DeniedTools:             deniedTools,
		DeniedDomains:           deniedDomains,
		Skills:                  skills,
		MCPServers:              mcpServers,
	}
	stableCanonical, err := db.CanonicalJSON(stablePayload)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "marshal_error", err.Error())
		return
	}
	etag := `"bundle-` + db.SHA256Hex(stableCanonical)[:24] + `"`
	w.Header().Set("ETag", etag)

	if inm := strings.TrimSpace(r.Header.Get("If-None-Match")); inm != "" && (inm == etag || inm == strings.Trim(etag, `"`)) {
		w.WriteHeader(http.StatusNotModified)
		return
	}

	payload := stablePayload
	payload.IssuedAt = db.NowMS()
	canonical, err := db.CanonicalJSON(payload)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "marshal_error", err.Error())
		return
	}
	sig := h.store.Sign(canonical)

	httpx.WriteJSON(w, http.StatusOK, SignedBundle{
		BundlePayload: payload,
		Signature:     sig,
	})
}

func mapKeysSorted(m map[string]struct{}) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}
