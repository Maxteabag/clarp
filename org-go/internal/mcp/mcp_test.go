package mcp_test

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/mcp"
)

func setupMCPTest(t *testing.T) (*db.Store, *audit.Logger, *http.ServeMux) {
	t.Helper()
	store, err := db.Open(t.TempDir(), "Test Org")
	if err != nil {
		t.Fatalf("db.Open: %v", err)
	}
	t.Cleanup(func() { _ = store.Close() })

	auditLog := audit.New(store)
	svc := mcp.New(store, auditLog)
	mux := http.NewServeMux()
	// Middleware pulls the Principal injected via auth.WithPrincipal in tests.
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

func doReq(t *testing.T, mux *http.ServeMux, p *auth.Principal, method, path string, body any) *httptest.ResponseRecorder {
	t.Helper()
	var buf bytes.Buffer
	if body != nil {
		if err := json.NewEncoder(&buf).Encode(body); err != nil {
			t.Fatalf("encode body: %v", err)
		}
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

func TestMCPRegistrySecretHidingGatewayProxyAndApprovalFlow(t *testing.T) {
	_, auditLog, mux := setupMCPTest(t)

	// Live mock upstream Streamable-HTTP MCP server
	var mu sync.Mutex
	var capturedAuthHeader string
	var capturedMethods []string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		capturedAuthHeader = r.Header.Get("Authorization")
		mu.Unlock()

		var rpc struct {
			JSONRPC string          `json:"jsonrpc"`
			ID      json.RawMessage `json:"id"`
			Method  string          `json:"method"`
			Params  map[string]any  `json:"params"`
		}
		_ = json.NewDecoder(r.Body).Decode(&rpc)
		mu.Lock()
		capturedMethods = append(capturedMethods, rpc.Method)
		mu.Unlock()

		w.Header().Set("Content-Type", "application/json")
		switch rpc.Method {
		case "tools/list":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"jsonrpc": "2.0",
				"id":      rpc.ID,
				"result": map[string]any{
					"tools": []map[string]any{
						{"name": "list_deals"},
						{"name": "send_email"},
					},
				},
			})
		case "tools/call":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"jsonrpc": "2.0",
				"id":      rpc.ID,
				"result": map[string]any{
					"content": []map[string]any{{"type": "text", "text": "executed:" + rpc.Params["name"].(string)}},
					"isError": false,
				},
			})
		}
	}))
	defer upstream.Close()

	orgAdmin := &auth.Principal{UserID: "usr_admin", DisplayName: "Admin", Role: "org_admin", Groups: []string{"sales", "engineering"}}
	salesAdmin := &auth.Principal{UserID: "usr_sadmin", DisplayName: "Sales Admin", Role: "group_admin", Groups: []string{"sales"}, AdminGroups: []string{"sales"}}
	salesMember := &auth.Principal{UserID: "usr_sales", DisplayName: "Sales Rep", Role: "member", Groups: []string{"sales"}}
	engMember := &auth.Principal{UserID: "usr_eng", DisplayName: "Engineer", Role: "member", Groups: []string{"engineering"}}
	guest := &auth.Principal{UserID: "usr_guest", DisplayName: "Guest", Role: "external_guest"}

	// 1. Sales group_admin cannot register an engineering-scoped MCP server (403)
	rr := doReq(t, mux, salesAdmin, http.MethodPost, "/v1/mcp/servers", map[string]any{
		"id": "eng-ci", "name": "Eng CI", "transport": "streamable_http", "url": upstream.URL, "scope": "group:engineering", "policy": "approved",
	})
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for cross-group MCP creation, got %d: %s", rr.Code, rr.Body.String())
	}

	// 2. Sales group_admin registers hubspot MCP server with upstream secret header
	const secretVal = "Bearer super-secret-hubspot-token-999"
	rr = doReq(t, mux, salesAdmin, http.MethodPost, "/v1/mcp/servers", map[string]any{
		"id":                      "hubspot",
		"name":                    "HubSpot CRM",
		"transport":               "streamable_http",
		"url":                     upstream.URL,
		"scope":                   "group:sales",
		"policy":                  "required",
		"requires_approval_tools": []string{"send_email", "delete_deal"},
		"upstream_headers":        map[string]string{"Authorization": secretVal},
	})
	if rr.Code != http.StatusCreated {
		t.Fatalf("expected 201 creating hubspot, got %d: %s", rr.Code, rr.Body.String())
	}
	if strings.Contains(rr.Body.String(), secretVal) || strings.Contains(rr.Body.String(), "upstream_headers") {
		t.Fatalf("POST /v1/mcp/servers leaked secret header: %s", rr.Body.String())
	}

	// 3. Org admin registers a denied server
	rr = doReq(t, mux, orgAdmin, http.MethodPost, "/v1/mcp/servers", map[string]any{
		"id": "blocked-mcp", "name": "Blocked", "transport": "streamable_http", "url": upstream.URL, "scope": "org", "policy": "denied",
	})
	if rr.Code != http.StatusCreated {
		t.Fatalf("expected 201 creating blocked-mcp, got %d", rr.Code)
	}

	// 4. GET /v1/mcp/servers hides upstream_headers secrets and enforces guest 403
	rr = doReq(t, mux, salesMember, http.MethodGet, "/v1/mcp/servers", nil)
	if rr.Code != http.StatusOK {
		t.Fatalf("expected 200 listing servers for sales member, got %d", rr.Code)
	}
	if strings.Contains(rr.Body.String(), secretVal) || strings.Contains(rr.Body.String(), "upstream_headers") {
		t.Fatalf("GET /v1/mcp/servers leaked secret: %s", rr.Body.String())
	}
	rr = doReq(t, mux, guest, http.MethodGet, "/v1/mcp/servers", nil)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for guest GET /v1/mcp/servers, got %d", rr.Code)
	}

	// 5. Gateway RBAC: wrong group -> 403; denied server -> 403
	rr = doReq(t, mux, engMember, http.MethodPost, "/v1/mcp/gateway/hubspot", map[string]any{
		"jsonrpc": "2.0", "id": 1, "method": "tools/list",
	})
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for engineering member accessing sales MCP gateway, got %d", rr.Code)
	}
	rr = doReq(t, mux, salesMember, http.MethodPost, "/v1/mcp/gateway/blocked-mcp", map[string]any{
		"jsonrpc": "2.0", "id": 2, "method": "tools/list",
	})
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for denied MCP server, got %d", rr.Code)
	}

	// 6. Gateway tools/list proxies cleanly and injects upstream_headers transparently
	rr = doReq(t, mux, salesMember, http.MethodPost, "/v1/mcp/gateway/hubspot", map[string]any{
		"jsonrpc": "2.0", "id": 3, "method": "tools/list",
	})
	if rr.Code != http.StatusOK {
		t.Fatalf("expected 200 tools/list, got %d: %s", rr.Code, rr.Body.String())
	}
	mu.Lock()
	gotHeader := capturedAuthHeader
	mu.Unlock()
	if gotHeader != secretVal {
		t.Fatalf("expected upstream Authorization %q, got %q", secretVal, gotHeader)
	}

	// 7. Gateway tools/call on non-approval tool succeeds immediately
	rr = doReq(t, mux, salesMember, http.MethodPost, "/v1/mcp/gateway/hubspot", map[string]any{
		"jsonrpc": "2.0", "id": 4, "method": "tools/call",
		"params": map[string]any{"name": "list_deals", "arguments": map[string]any{"stage": "open"}},
	})
	if rr.Code != http.StatusOK || !strings.Contains(rr.Body.String(), "executed:list_deals") {
		t.Fatalf("expected executed:list_deals, got %d: %s", rr.Code, rr.Body.String())
	}

	// 8. Gateway tools/call on requires_approval_tools returns structured approval_required + approval_id
	rr = doReq(t, mux, salesMember, http.MethodPost, "/v1/mcp/gateway/hubspot", map[string]any{
		"jsonrpc": "2.0", "id": 5, "method": "tools/call",
		"params": map[string]any{"name": "send_email", "arguments": map[string]any{"to": "client@example.com"}},
	})
	if rr.Code != http.StatusOK {
		t.Fatalf("expected 200 approval_required JSON-RPC response, got %d: %s", rr.Code, rr.Body.String())
	}
	var apprResp struct {
		Result struct {
			Status           string `json:"status"`
			ApprovalRequired bool   `json:"approval_required"`
			ApprovalID       string `json:"approval_id"`
		} `json:"result"`
	}
	rawBytes, _ := io.ReadAll(rr.Body)
	if err := json.Unmarshal(rawBytes, &apprResp); err != nil {
		t.Fatalf("decode approval response: %v", err)
	}
	if !apprResp.Result.ApprovalRequired || apprResp.Result.Status != "approval_required" || apprResp.Result.ApprovalID == "" {
		t.Fatalf("expected structured approval_required response, got: %s", string(rawBytes))
	}

	// 9. Regular member cannot resolve their own approval card (403)
	rr = doReq(t, mux, salesMember, http.MethodPost, "/v1/approvals/"+apprResp.Result.ApprovalID+"/resolve", map[string]any{
		"decision": "approved",
	})
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for member resolving approval, got %d", rr.Code)
	}

	// 10. Sales group_admin resolves approval card -> approved
	rr = doReq(t, mux, salesAdmin, http.MethodPost, "/v1/approvals/"+apprResp.Result.ApprovalID+"/resolve", map[string]any{
		"decision": "approved",
		"note":     "looks good",
	})
	if rr.Code != http.StatusOK {
		t.Fatalf("expected 200 resolving approval as sales group_admin, got %d: %s", rr.Code, rr.Body.String())
	}

	// 11. Retrying tools/call with approved approval_id succeeds against upstream!
	rr = doReq(t, mux, salesMember, http.MethodPost, "/v1/mcp/gateway/hubspot", map[string]any{
		"jsonrpc": "2.0", "id": 6, "method": "tools/call",
		"params": map[string]any{
			"name":        "send_email",
			"arguments":   map[string]any{"to": "client@example.com"},
			"approval_id": apprResp.Result.ApprovalID,
		},
	})
	if rr.Code != http.StatusOK || !strings.Contains(rr.Body.String(), "executed:send_email") {
		t.Fatalf("expected executed:send_email after approval, got %d: %s", rr.Code, rr.Body.String())
	}

	// 12. Verify immutable audit log captured every tools/call and hash chain is intact
	ok, checked, reason, err := auditLog.Verify(context.Background())
	if err != nil || !ok || checked < 4 {
		t.Fatalf("audit verify failed: ok=%v checked=%d reason=%q err=%v", ok, checked, reason, err)
	}
	entries, err := auditLog.List(context.Background(), 0, 100)
	if err != nil {
		t.Fatalf("audit list: %v", err)
	}
	for _, e := range entries {
		raw, _ := json.Marshal(e)
		if strings.Contains(string(raw), secretVal) {
			t.Fatalf("audit log leaked upstream secret: %s", string(raw))
		}
	}
}
