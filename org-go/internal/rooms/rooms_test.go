package rooms_test

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/rooms"
)

func seedRoomUsersAndGroups(t *testing.T, store *db.Store) {
	t.Helper()
	now := db.NowMS()
	stmts := []string{
		fmt.Sprintf(`INSERT INTO groups (slug, name, data_classification, created_at) VALUES ('engineering', 'Engineering', 'internal', %d)`, now),
		fmt.Sprintf(`INSERT INTO groups (slug, name, data_classification, created_at) VALUES ('sales', 'Sales', 'internal', %d)`, now),
		fmt.Sprintf(`INSERT INTO users (id, email, display_name, role, active, created_at, updated_at) VALUES ('usr_eng', 'eng@acme.test', 'Alice Eng', 'member', 1, %d, %d)`, now, now),
		fmt.Sprintf(`INSERT INTO users (id, email, display_name, role, active, created_at, updated_at) VALUES ('usr_sales', 'sales@acme.test', 'Bob Sales', 'member', 1, %d, %d)`, now, now),
		fmt.Sprintf(`INSERT INTO users (id, email, display_name, role, active, created_at, updated_at) VALUES ('usr_guest', 'guest@partner.test', 'Partner Guest', 'external_guest', 1, %d, %d)`, now, now),
		fmt.Sprintf(`INSERT INTO group_members (group_slug, user_id, is_group_admin, created_at) VALUES ('engineering', 'usr_eng', 0, %d)`, now),
		fmt.Sprintf(`INSERT INTO group_members (group_slug, user_id, is_group_admin, created_at) VALUES ('sales', 'usr_sales', 0, %d)`, now),
	}
	for _, stmt := range stmts {
		if _, err := store.DB().Exec(stmt); err != nil {
			t.Fatalf("seed SQL failed (%s): %v", stmt, err)
		}
	}
}

func setupRoomsServer(t *testing.T) (*db.Store, *httptest.Server, map[string]*auth.Principal) {
	t.Helper()
	store, err := db.Open(t.TempDir(), "Acme Org")
	if err != nil {
		t.Fatalf("db.Open: %v", err)
	}
	t.Cleanup(func() { _ = store.Close() })
	seedRoomUsersAndGroups(t, store)

	principals := map[string]*auth.Principal{
		"tok_eng":   {UserID: "usr_eng", DisplayName: "Alice Eng", Role: "member", Groups: []string{"engineering"}},
		"tok_sales": {UserID: "usr_sales", DisplayName: "Bob Sales", Role: "member", Groups: []string{"sales"}},
		"tok_guest": {UserID: "usr_guest", DisplayName: "Partner Guest", Role: "external_guest"},
	}

	auditLog := audit.New(store)
	svc := rooms.New(store, auditLog)
	mux := http.NewServeMux()
	requireAuth := func(next http.HandlerFunc) http.HandlerFunc {
		return func(w http.ResponseWriter, r *http.Request) {
			h := strings.TrimPrefix(r.Header.Get("Authorization"), "Bearer ")
			p, ok := principals[h]
			if !ok {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			next(w, r.WithContext(auth.WithPrincipal(r.Context(), p)))
		}
	}
	svc.RegisterRoutes(mux, requireAuth)
	ts := httptest.NewServer(mux)
	t.Cleanup(ts.Close)
	return store, ts, principals
}

func httpJSON(t *testing.T, client *http.Client, token, method, url string, body any) (*http.Response, []byte) {
	t.Helper()
	var buf bytes.Buffer
	if body != nil {
		_ = json.NewEncoder(&buf).Encode(body)
	}
	req, err := http.NewRequest(method, url, &buf)
	if err != nil {
		t.Fatalf("new req: %v", err)
	}
	req.Header.Set("Content-Type", "application/json")
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatalf("do req: %v", err)
	}
	defer resp.Body.Close()
	var out bytes.Buffer
	_, _ = out.ReadFrom(resp.Body)
	return resp, out.Bytes()
}

type parsedSSE struct {
	ID    string
	Event string
	Data  string
}

func readOneSSE(t *testing.T, br *bufio.Reader) parsedSSE {
	t.Helper()
	var ev parsedSSE
	for {
		line, err := br.ReadString('\n')
		if err != nil {
			t.Fatalf("read SSE line: %v", err)
		}
		line = strings.TrimRight(line, "\r\n")
		if line == "" {
			if ev.Event != "" || ev.Data != "" {
				return ev
			}
			continue
		}
		if strings.HasPrefix(line, ":") {
			continue
		}
		if k, v, ok := strings.Cut(line, ":"); ok {
			v = strings.TrimSpace(v)
			switch k {
			case "id":
				ev.ID = v
			case "event":
				ev.Event = v
			case "data":
				ev.Data = v
			}
		}
	}
}

func TestRoomsSSELastEventIDMaxHopsStopResumeAndACL(t *testing.T) {
	store, ts, _ := setupRoomsServer(t)
	client := ts.Client()

	// 1. Create engineering room with max_hops=2 and explicit guest
	resp, raw := httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms", map[string]any{
		"name":           "eng-backend",
		"kind":           "group",
		"group_slug":     "engineering",
		"guest_user_ids": []string{"usr_guest"},
		"max_hops":       2,
	})
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create room expected 201, got %d: %s", resp.StatusCode, string(raw))
	}
	var created struct {
		RoomID string `json:"room_id"`
	}
	_ = json.Unmarshal(raw, &created)
	roomID := created.RoomID

	// 2. ACL rejection: Bob from sales cannot read history, events, or post
	resp, _ = httpJSON(t, client, "tok_sales", http.MethodGet, ts.URL+"/v1/rooms/"+roomID+"/history", nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for sales member reading eng room history, got %d", resp.StatusCode)
	}
	resp, _ = httpJSON(t, client, "tok_sales", http.MethodGet, ts.URL+"/v1/rooms/"+roomID+"/events", nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for sales member subscribing to eng room events, got %d", resp.StatusCode)
	}

	// 3. Post message 1 (internal) & verify Ed25519 signature + trust_tier=internal
	resp, raw = httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/messages", map[string]any{
		"body":      "Hello backend team",
		"hop_count": 0,
	})
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("post msg 1 expected 201, got %d: %s", resp.StatusCode, string(raw))
	}
	var msg1 rooms.Message
	_ = json.Unmarshal(raw, &msg1)
	if msg1.TrustTier != "internal" || msg1.FromDisplayName != "Alice Eng" {
		t.Fatalf("unexpected msg1 metadata: %+v", msg1)
	}
	if !store.Verify(rooms.CanonicalMessagePayload(&msg1), msg1.OrgSignature) {
		t.Fatalf("msg1 Ed25519 org_signature failed verification")
	}

	// 4. Guest posts message 2 -> trust_tier must be external_peer
	resp, raw = httpJSON(t, client, "tok_guest", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/messages", map[string]any{
		"body":      "External partner update",
		"hop_count": 1,
	})
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("guest post expected 201, got %d: %s", resp.StatusCode, string(raw))
	}
	var msg2 rooms.Message
	_ = json.Unmarshal(raw, &msg2)
	if msg2.TrustTier != "external_peer" {
		t.Fatalf("expected guest trust_tier=external_peer, got %q", msg2.TrustTier)
	}

	// 5. Circuit breaker: hop_count=3 > max_hops=2 -> 409 hop_limit_exceeded
	resp, raw = httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/messages", map[string]any{
		"body":      "Looping message",
		"hop_count": 3,
	})
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(raw), "hop_limit_exceeded") {
		t.Fatalf("expected 409 hop_limit_exceeded, got %d: %s", resp.StatusCode, string(raw))
	}

	// 6. SSE with Last-Event-ID = msg1.Seq -> must catch up msg2, then receive live msg3 and room-stopped
	sseCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	sseReq, err := http.NewRequestWithContext(sseCtx, http.MethodGet, ts.URL+"/v1/rooms/"+roomID+"/events", nil)
	if err != nil {
		t.Fatalf("new sse req: %v", err)
	}
	sseReq.Header.Set("Authorization", "Bearer tok_eng")
	sseReq.Header.Set("Last-Event-ID", fmt.Sprintf("%d", msg1.Seq))
	sseResp, err := client.Do(sseReq)
	if err != nil {
		t.Fatalf("open sse: %v", err)
	}
	defer sseResp.Body.Close()
	if !strings.HasPrefix(sseResp.Header.Get("Content-Type"), "text/event-stream") {
		t.Fatalf("expected text/event-stream, got %q", sseResp.Header.Get("Content-Type"))
	}

	br := bufio.NewReader(sseResp.Body)
	evCatchup := readOneSSE(t, br)
	if evCatchup.Event != "message" || evCatchup.ID != fmt.Sprintf("%d", msg2.Seq) || !strings.Contains(evCatchup.Data, "External partner update") {
		t.Fatalf("unexpected Last-Event-ID catchup event: %+v", evCatchup)
	}

	// Post live message 3 and verify live SSE delivery
	resp, raw = httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/messages", map[string]any{
		"body":      "Live message 3",
		"hop_count": 0,
	})
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("post msg 3 failed: %d %s", resp.StatusCode, string(raw))
	}
	var msg3 rooms.Message
	_ = json.Unmarshal(raw, &msg3)

	evLive := readOneSSE(t, br)
	if evLive.Event != "message" || evLive.ID != fmt.Sprintf("%d", msg3.Seq) || !strings.Contains(evLive.Data, "Live message 3") {
		t.Fatalf("unexpected live SSE event: %+v", evLive)
	}

	// 7. Emergency /stop broadcasts room-stopped SSE event and blocks posting with 409 room_stopped
	resp, raw = httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/stop", nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("stop room failed: %d %s", resp.StatusCode, string(raw))
	}
	evStopped := readOneSSE(t, br)
	if evStopped.Event != "room-stopped" || !strings.Contains(evStopped.Data, `"stopped":true`) {
		t.Fatalf("expected room-stopped SSE event, got: %+v", evStopped)
	}
	cancel()

	resp, raw = httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/messages", map[string]any{
		"body": "Should fail while stopped",
	})
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(raw), "room_stopped") {
		t.Fatalf("expected 409 room_stopped, got %d: %s", resp.StatusCode, string(raw))
	}

	// 8. /resume re-enables posting
	resp, raw = httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/resume", nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("resume failed: %d %s", resp.StatusCode, string(raw))
	}
	resp, raw = httpJSON(t, client, "tok_eng", http.MethodPost, ts.URL+"/v1/rooms/"+roomID+"/messages", map[string]any{
		"body": "Back online",
	})
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("expected 201 after resume, got %d: %s", resp.StatusCode, string(raw))
	}

	// 9. History pagination check
	resp, raw = httpJSON(t, client, "tok_eng", http.MethodGet, fmt.Sprintf("%s/v1/rooms/%s/history?after_seq=%d&limit=50", ts.URL, roomID, msg1.Seq), nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("history expected 200, got %d", resp.StatusCode)
	}
	var hist struct {
		Messages []rooms.Message `json:"messages"`
	}
	_ = json.Unmarshal(raw, &hist)
	if len(hist.Messages) != 3 {
		t.Fatalf("expected 3 messages after msg1.Seq, got %d", len(hist.Messages))
	}

	// 10. Public peer card endpoint (no auth required)
	resp, raw = httpJSON(t, client, "", http.MethodGet, ts.URL+"/v1/peers/self/card", nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("peer card expected 200, got %d: %s", resp.StatusCode, string(raw))
	}
	var card map[string]any
	_ = json.Unmarshal(raw, &card)
	if card["org_id"] != store.OrgID || card["public_key"] != store.PubKeyB64 || card["protocol_version"] != "1" {
		t.Fatalf("unexpected peer card: %+v", card)
	}
}
