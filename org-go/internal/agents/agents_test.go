package agents_test

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/Maxteabag/pod/org-go/internal/agents"
	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
)

func setupAgentsTest(t *testing.T) (*db.Store, *audit.Logger, *http.ServeMux) {
	t.Helper()
	store, err := db.Open(t.TempDir(), "Acme Org")
	if err != nil {
		t.Fatalf("db.Open: %v", err)
	}
	t.Cleanup(func() { _ = store.Close() })

	auditLog := audit.New(store)
	svc := agents.New(store, auditLog)
	mux := http.NewServeMux()
	passAuth := func(next http.HandlerFunc) http.HandlerFunc {
		return func(w http.ResponseWriter, r *http.Request) {
			if _, ok := auth.FromContext(r.Context()); !ok {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			next(w, r)
		}
	}
	svc.RegisterRoutes(mux, passAuth)
	return store, auditLog, mux
}

func doAgentReq(t *testing.T, mux *http.ServeMux, p *auth.Principal, method, path string, body any) *httptest.ResponseRecorder {
	t.Helper()
	var buf bytes.Buffer
	if body != nil {
		_ = json.NewEncoder(&buf).Encode(body)
	}
	req := httptest.NewRequest(method, path, &buf)
	req.Header.Set("Content-Type", "application/json")
	if p != nil {
		req = req.WithContext(auth.WithPrincipal(req.Context(), p))
	}
	rr := httptest.NewRecorder()
	mux.ServeHTTP(rr, req)
	return rr
}

func TestAgentTransferDLPScrubbingACLAndMultiUserTurns(t *testing.T) {
	store, auditLog, mux := setupAgentsTest(t)

	salesPeter := &auth.Principal{UserID: "usr_peter", DisplayName: "Peter", Role: "member", Groups: []string{"sales"}}
	salesSara := &auth.Principal{UserID: "usr_sara", DisplayName: "Sara", Role: "member", Groups: []string{"sales"}}
	engAlice := &auth.Principal{UserID: "usr_alice", DisplayName: "Alice", Role: "member", Groups: []string{"engineering"}}
	guest := &auth.Principal{UserID: "usr_guest", DisplayName: "Guest", Role: "external_guest"}

	pemBegin := "-----" + "BEGIN RSA PRIVATE KEY" + "-----"
	pemEnd := "-----" + "END RSA PRIVATE KEY" + "-----"

	// 1. Transfer agent with every required DLP secret & local path pattern embedded
	rr := doAgentReq(t, mux, salesPeter, http.MethodPost, "/v1/agents/transfer", map[string]any{
		"name":       "Sales RFP Helper",
		"group_slug": "sales",
		"mode":       "scrubbed_history",
		"summary":    "Uses key sk-proj1234567890 and config at /home/peter/.env",
		"skills":     []string{"sales-rfp"},
		"artifacts":  []string{"/Users/peter/Desktop/pricing.xlsx"},
		"transcript": []map[string]any{
			{"role": "user", "text": "GH tokens ghp_abcdefghij123456 and gho_zyxwvutsrq9876"},
			{"role": "assistant", "text": "Slack xoxb-1234567890-abcdef AWS AKIAIOSFODNN7EXAMPLE Auth Bearer eyJhbGciOiJIUzI1NiJ9.payload"},
			{"role": "user", "text": pemBegin + "\nMIIEowIBAAKCAQE\n" + pemEnd},
		},
	})
	if rr.Code != http.StatusCreated {
		t.Fatalf("expected 201 transfer, got %d: %s", rr.Code, rr.Body.String())
	}

	var created agents.OrgAgent
	if err := json.Unmarshal(rr.Body.Bytes(), &created); err != nil {
		t.Fatalf("unmarshal transfer response: %v", err)
	}
	if created.AgentID == "" {
		t.Fatalf("missing agent_id in response")
	}
	if created.RedactionsCount != 9 {
		t.Fatalf("expected 9 DLP redactions, got %d (fields: %v)", created.RedactionsCount, created.RedactedFields)
	}
	if len(created.RedactedFields) < 5 {
		t.Fatalf("expected redacted_fields to list all touched fields, got %v", created.RedactedFields)
	}

	// Verify ZERO raw secrets remain in HTTP response OR persisted SQLite row
	var dbSummary, dbArtifacts, dbTranscript string
	if err := store.DB().QueryRow(`SELECT summary, artifacts_json, transcript_json FROM org_agents WHERE id = ?`, created.AgentID).
		Scan(&dbSummary, &dbArtifacts, &dbTranscript); err != nil {
		t.Fatalf("query persisted org_agent: %v", err)
	}
	combined := rr.Body.String() + "\n" + dbSummary + "\n" + dbArtifacts + "\n" + dbTranscript
	for _, secret := range []string{
		"sk-proj1234567890",
		"/home/peter/.env",
		"/Users/peter/Desktop/pricing.xlsx",
		"ghp_abcdefghij123456",
		"gho_zyxwvutsrq9876",
		"xoxb-1234567890-abcdef",
		"AKIAIOSFODNN7EXAMPLE",
		"eyJhbGciOiJIUzI1NiJ9.payload",
		"MIIEowIBAAKCAQE",
	} {
		if strings.Contains(combined, secret) {
			t.Fatalf("DLP scrubber failed to redact %q", secret)
		}
	}

	// 2. Group ACL on GET /v1/agents
	rr = doAgentReq(t, mux, salesSara, http.MethodGet, "/v1/agents?group_slug=sales", nil)
	if rr.Code != http.StatusOK || !strings.Contains(rr.Body.String(), created.AgentID) {
		t.Fatalf("sales member should see sales agent, got %d: %s", rr.Code, rr.Body.String())
	}
	rr = doAgentReq(t, mux, engAlice, http.MethodGet, "/v1/agents?group_slug=sales", nil)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for engineering member listing sales agents, got %d", rr.Code)
	}
	rr = doAgentReq(t, mux, guest, http.MethodGet, "/v1/agents", nil)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for guest listing agents, got %d", rr.Code)
	}

	// 3. Multi-user human attribution on POST /v1/agents/:id/turns
	rr = doAgentReq(t, mux, salesPeter, http.MethodPost, "/v1/agents/"+created.AgentID+"/turns", map[string]any{
		"body": "Draft Q4 renewal email",
	})
	if rr.Code != http.StatusCreated {
		t.Fatalf("expected 201 for Peter turn, got %d: %s", rr.Code, rr.Body.String())
	}
	var turn1 struct {
		TurnID           string `json:"turn_id"`
		FromUserID       string `json:"from_user_id"`
		FromDisplayName  string `json:"from_display_name"`
		AttributedPrompt string `json:"attributed_prompt"`
	}
	_ = json.Unmarshal(rr.Body.Bytes(), &turn1)
	if turn1.TurnID == "" || turn1.FromUserID != "usr_peter" || turn1.AttributedPrompt != "[Peter]: Draft Q4 renewal email" {
		t.Fatalf("unexpected turn1 attribution: %+v", turn1)
	}

	rr = doAgentReq(t, mux, salesSara, http.MethodPost, "/v1/agents/"+created.AgentID+"/turns", map[string]any{
		"body": "Add 10% enterprise discount",
	})
	if rr.Code != http.StatusCreated {
		t.Fatalf("expected 201 for Sara turn, got %d: %s", rr.Code, rr.Body.String())
	}
	var turn2 struct {
		AttributedPrompt string `json:"attributed_prompt"`
	}
	_ = json.Unmarshal(rr.Body.Bytes(), &turn2)
	if turn2.AttributedPrompt != "[Sara]: Add 10% enterprise discount" {
		t.Fatalf("unexpected turn2 attribution: %+v", turn2)
	}

	// 4. Cross-group turn posting rejected (403)
	rr = doAgentReq(t, mux, engAlice, http.MethodPost, "/v1/agents/"+created.AgentID+"/turns", map[string]any{
		"body": "Unauthorized turn",
	})
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for engineering member posting to sales agent, got %d", rr.Code)
	}

	// 5. Audit log hash chain intact
	ok, checked, reason, err := auditLog.Verify(context.Background())
	if err != nil || !ok || checked < 3 {
		t.Fatalf("audit verify failed: ok=%v checked=%d reason=%q err=%v", ok, checked, reason, err)
	}
}
