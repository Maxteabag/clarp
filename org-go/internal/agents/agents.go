package agents

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"regexp"
	"strings"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

type dlpRule struct {
	name        string
	replacement string
	re          *regexp.Regexp
}

var dlpRules = []dlpRule{
	{
		name:        "private_key",
		replacement: "[REDACTED:PRIVATE_KEY]",
		re:          regexp.MustCompile(`(?s)-{5}BEGIN [A-Z0-9 ]*PRIVATE KEY-{5}.*?-{5}END [A-Z0-9 ]*PRIVATE KEY-{5}`),
	},
	{
		name:        "bearer_token",
		replacement: "Bearer [REDACTED:TOKEN]",
		re:          regexp.MustCompile(`(?i)\bBearer\s+[A-Za-z0-9._\-+/=]{8,}`),
	},
	{
		name:        "aws_access_key",
		replacement: "[REDACTED:AWS_KEY]",
		re:          regexp.MustCompile(`\bAKIA[0-9A-Z]{16}\b`),
	},
	{
		name:        "github_pat",
		replacement: "[REDACTED:GITHUB_TOKEN]",
		re:          regexp.MustCompile(`\bghp_[A-Za-z0-9]{10,}\b`),
	},
	{
		name:        "github_oauth",
		replacement: "[REDACTED:GITHUB_TOKEN]",
		re:          regexp.MustCompile(`\bgho_[A-Za-z0-9]{10,}\b`),
	},
	{
		name:        "slack_bot_token",
		replacement: "[REDACTED:SLACK_TOKEN]",
		re:          regexp.MustCompile(`\bxoxb-[A-Za-z0-9\-]{10,}\b`),
	},
	{
		name:        "api_secret_key",
		replacement: "[REDACTED:API_KEY]",
		re:          regexp.MustCompile(`\bsk-[A-Za-z0-9_\-]{8,}\b`),
	},
	{
		name:        "linux_home_path",
		replacement: "[REDACTED:LOCAL_PATH]",
		re:          regexp.MustCompile(`/home/[A-Za-z0-9._-]+(?:/[^\s"'<>|)]*)?`),
	},
	{
		name:        "macos_home_path",
		replacement: "[REDACTED:LOCAL_PATH]",
		re:          regexp.MustCompile(`/Users/[A-Za-z0-9._-]+(?:/[^\s"'<>|)]*)?`),
	},
}

// ScrubText redacts all sensitive secrets and local user paths from input and returns
// the scrubbed text along with the total number of matches redacted.
func ScrubText(input string) (string, int) {
	out := input
	total := 0
	for _, rule := range dlpRules {
		matches := rule.re.FindAllStringIndex(out, -1)
		if len(matches) > 0 {
			total += len(matches)
			out = rule.re.ReplaceAllString(out, rule.replacement)
		}
	}
	return out, total
}

// FormatAttributedPrompt formats a multi-user human-attributed prompt ([<display_name>]: <body>).
func FormatAttributedPrompt(displayName, body string) string {
	var b strings.Builder
	for _, r := range displayName {
		if r < 32 || r == 127 || r == '[' || r == ']' {
			continue
		}
		b.WriteRune(r)
	}
	clean := strings.TrimSpace(b.String())
	if clean == "" {
		clean = "Unknown User"
	}
	return fmt.Sprintf("[%s]: %s", clean, body)
}

// Service implements Section 7: Shared Org Agents & Graduate-to-Org Transfer with DLP Scrubbing.
type Service struct {
	store    *db.Store
	auditLog *audit.Logger
}

// New creates a new Shared Org Agents Service.
func New(store *db.Store, auditLog *audit.Logger) *Service {
	return &Service{
		store:    store,
		auditLog: auditLog,
	}
}

// Register mounts shared org agent transfer, list, and turn routes onto mux (implements server.RouteRegistrar).
func Register(mux *http.ServeMux, authSvc *auth.Service, store *db.Store, auditLog *audit.Logger) {
	New(store, auditLog).RegisterRoutes(mux, authSvc.RequireAuth)
}

// RegisterRoutes mounts the shared org agent transfer, list, and multi-user turn routes.
func (s *Service) RegisterRoutes(mux *http.ServeMux, requireAuth func(http.HandlerFunc) http.HandlerFunc) {
	mux.HandleFunc("POST /v1/agents/transfer", requireAuth(s.handleTransfer))
	mux.HandleFunc("GET /v1/agents", requireAuth(s.handleList))
	mux.HandleFunc("POST /v1/agents/{id}/turns", requireAuth(s.handlePostTurn))
}

type transcriptEntry struct {
	Role string `json:"role"`
	Text string `json:"text"`
}

type transferRequest struct {
	Name       string            `json:"name"`
	GroupSlug  string            `json:"group_slug"`
	Mode       string            `json:"mode"`
	Summary    string            `json:"summary"`
	Skills     []string          `json:"skills"`
	Artifacts  []string          `json:"artifacts"`
	Transcript []transcriptEntry `json:"transcript"`
}

type OrgAgent struct {
	AgentID         string            `json:"agent_id"`
	ID              string            `json:"id"`
	Name            string            `json:"name"`
	GroupSlug       string            `json:"group_slug"`
	Mode            string            `json:"mode"`
	Summary         string            `json:"summary"`
	Skills          []string          `json:"skills"`
	Artifacts       []string          `json:"artifacts"`
	Transcript      []transcriptEntry `json:"transcript,omitempty"`
	RedactionsCount int               `json:"redactions_count"`
	RedactedFields  []string          `json:"redacted_fields"`
	CreatedBy       string            `json:"created_by"`
	CreatedAt       int64             `json:"created_at"`
}

func (s *Service) handleTransfer(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot transfer agents")
		return
	}

	var req transferRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", err.Error())
		return
	}
	req.Name = strings.TrimSpace(req.Name)
	req.GroupSlug = strings.TrimSpace(req.GroupSlug)
	req.Mode = strings.TrimSpace(req.Mode)
	if req.Name == "" || req.GroupSlug == "" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "name and group_slug are required")
		return
	}
	if req.Mode == "" {
		req.Mode = "clean_handoff"
	}
	if req.Mode != "clean_handoff" && req.Mode != "scrubbed_history" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "mode must be clean_handoff or scrubbed_history")
		return
	}
	if !p.IsOrgAdmin() && !p.InGroup(req.GroupSlug) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "must belong to group "+req.GroupSlug)
		return
	}

	totalRedactions := 0
	redactedFields := make([]string, 0)

	scrubbedName, n := ScrubText(req.Name)
	if n > 0 {
		totalRedactions += n
		redactedFields = append(redactedFields, "name")
	}

	scrubbedSummary, n := ScrubText(req.Summary)
	if n > 0 {
		totalRedactions += n
		redactedFields = append(redactedFields, "summary")
	}

	scrubbedSkills := make([]string, len(req.Skills))
	for i, sk := range req.Skills {
		clean, count := ScrubText(sk)
		scrubbedSkills[i] = clean
		if count > 0 {
			totalRedactions += count
			redactedFields = append(redactedFields, fmt.Sprintf("skills[%d]", i))
		}
	}

	scrubbedArtifacts := make([]string, len(req.Artifacts))
	for i, art := range req.Artifacts {
		clean, count := ScrubText(art)
		scrubbedArtifacts[i] = clean
		if count > 0 {
			totalRedactions += count
			redactedFields = append(redactedFields, fmt.Sprintf("artifacts[%d]", i))
		}
	}

	scrubbedTranscript := make([]transcriptEntry, 0, len(req.Transcript))
	for i, entry := range req.Transcript {
		cleanText, count := ScrubText(entry.Text)
		if count > 0 {
			totalRedactions += count
			redactedFields = append(redactedFields, fmt.Sprintf("transcript[%d].text", i))
		}
		if req.Mode == "scrubbed_history" {
			scrubbedTranscript = append(scrubbedTranscript, transcriptEntry{
				Role: entry.Role,
				Text: cleanText,
			})
		}
	}

	skillsJSON, _ := json.Marshal(scrubbedSkills)
	artifactsJSON, _ := json.Marshal(scrubbedArtifacts)
	transcriptJSON, _ := json.Marshal(scrubbedTranscript)
	redactedFieldsJSON, _ := json.Marshal(redactedFields)

	agentID := db.NewID("agt")
	now := db.NowMS()
	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO org_agents (
			id, name, group_slug, mode, summary, skills_json, artifacts_json,
			transcript_json, redactions_count, redacted_fields_json, created_by, created_at
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	`, agentID, scrubbedName, req.GroupSlug, req.Mode, scrubbedSummary,
		string(skillsJSON), string(artifactsJSON), string(transcriptJSON),
		totalRedactions, string(redactedFieldsJSON), p.UserID, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "agent.transfer", "agent:"+agentID, "ok", map[string]any{
		"agent_id":         agentID,
		"group_slug":       req.GroupSlug,
		"mode":             req.Mode,
		"redactions_count": totalRedactions,
		"redacted_fields":  redactedFields,
	})

	httpx.WriteJSON(w, http.StatusCreated, OrgAgent{
		AgentID:         agentID,
		ID:              agentID,
		Name:            scrubbedName,
		GroupSlug:       req.GroupSlug,
		Mode:            req.Mode,
		Summary:         scrubbedSummary,
		Skills:          scrubbedSkills,
		Artifacts:       scrubbedArtifacts,
		Transcript:      scrubbedTranscript,
		RedactionsCount: totalRedactions,
		RedactedFields:  redactedFields,
		CreatedBy:       p.UserID,
		CreatedAt:       now,
	})
}

func (s *Service) handleList(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot list org agents")
		return
	}

	groupFilter := strings.TrimSpace(r.URL.Query().Get("group_slug"))
	if groupFilter != "" && !p.IsOrgAdmin() && !p.InGroup(groupFilter) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "no access to group "+groupFilter)
		return
	}

	var rows *sql.Rows
	var err error
	if groupFilter != "" {
		rows, err = s.store.DB().QueryContext(r.Context(), `
			SELECT id, name, group_slug, mode, summary, skills_json, artifacts_json,
			       transcript_json, redactions_count, redacted_fields_json, created_by, created_at
			FROM org_agents
			WHERE group_slug = ?
			ORDER BY created_at DESC
		`, groupFilter)
	} else {
		rows, err = s.store.DB().QueryContext(r.Context(), `
			SELECT id, name, group_slug, mode, summary, skills_json, artifacts_json,
			       transcript_json, redactions_count, redacted_fields_json, created_by, created_at
			FROM org_agents
			ORDER BY created_at DESC
		`)
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	defer rows.Close()

	out := make([]OrgAgent, 0)
	for rows.Next() {
		var a OrgAgent
		var skillsJSON, artifactsJSON, transcriptJSON, redactedJSON string
		if err := rows.Scan(&a.ID, &a.Name, &a.GroupSlug, &a.Mode, &a.Summary,
			&skillsJSON, &artifactsJSON, &transcriptJSON,
			&a.RedactionsCount, &redactedJSON, &a.CreatedBy, &a.CreatedAt); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		if !p.IsOrgAdmin() && !p.InGroup(a.GroupSlug) {
			continue
		}
		a.AgentID = a.ID
		_ = json.Unmarshal([]byte(skillsJSON), &a.Skills)
		_ = json.Unmarshal([]byte(artifactsJSON), &a.Artifacts)
		_ = json.Unmarshal([]byte(transcriptJSON), &a.Transcript)
		_ = json.Unmarshal([]byte(redactedJSON), &a.RedactedFields)
		if a.Skills == nil {
			a.Skills = []string{}
		}
		if a.Artifacts == nil {
			a.Artifacts = []string{}
		}
		if a.RedactedFields == nil {
			a.RedactedFields = []string{}
		}
		out = append(out, a)
	}
	if err := rows.Err(); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"agents": out})
}

type postTurnRequest struct {
	Body   string `json:"body"`
	Prompt string `json:"prompt"`
	Text   string `json:"text"`
}

func (s *Service) handlePostTurn(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot message shared org agents")
		return
	}

	agentID := strings.TrimSpace(r.PathValue("id"))
	var groupSlug string
	err := s.store.DB().QueryRowContext(r.Context(), `SELECT group_slug FROM org_agents WHERE id = ?`, agentID).Scan(&groupSlug)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "shared agent not found")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if !p.IsOrgAdmin() && !p.InGroup(groupSlug) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "no access to group "+groupSlug)
		return
	}

	var req postTurnRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", err.Error())
		return
	}
	body := req.Body
	if body == "" {
		body = req.Prompt
	}
	if body == "" {
		body = req.Text
	}
	if strings.TrimSpace(body) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "body is required")
		return
	}

	turnID := db.NewID("turn")
	attributed := FormatAttributedPrompt(p.DisplayName, body)
	now := db.NowMS()
	_, err = s.store.DB().ExecContext(r.Context(), `
		INSERT INTO agent_turns (id, agent_id, from_user_id, from_display_name, body, attributed_prompt, created_at)
		VALUES (?, ?, ?, ?, ?, ?, ?)
	`, turnID, agentID, p.UserID, p.DisplayName, body, attributed, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "agent.turn.create", "agent:"+agentID, "ok", map[string]any{
		"turn_id":    turnID,
		"agent_id":   agentID,
		"group_slug": groupSlug,
	})

	httpx.WriteJSON(w, http.StatusCreated, map[string]any{
		"turn_id":           turnID,
		"agent_id":          agentID,
		"from_user_id":      p.UserID,
		"from_display_name": p.DisplayName,
		"body":              body,
		"attributed_prompt": attributed,
		"created_at":        now,
	})
}
