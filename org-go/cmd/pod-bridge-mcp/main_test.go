package main

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestBridgeMCPStdioDispatch(t *testing.T) {
	var seenAuth []string
	mock := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenAuth = append(seenAuth, r.Header.Get("Authorization"))
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/v1/rooms":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"rooms": []map[string]any{{"room_id": "room_1", "name": "eng-backend"}},
			})
		case r.Method == http.MethodGet && r.URL.Path == "/v1/rooms/room_1/history":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"room_id":   "room_1",
				"after_seq": r.URL.Query().Get("after_seq"),
				"limit":     r.URL.Query().Get("limit"),
				"messages":  []map[string]any{{"seq": 1, "body": "hello team"}},
			})
		case r.Method == http.MethodPost && r.URL.Path == "/v1/rooms/room_1/messages":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"id":      "msg_2",
				"seq":     2,
				"room_id": "room_1",
				"body":    body["body"],
			})
		case r.Method == http.MethodGet && r.URL.Path == "/v1/artifacts":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"scope": r.URL.Query().Get("scope"),
				"q":     r.URL.Query().Get("q"),
				"artifacts": []map[string]any{
					{"artifact_id": "art_1", "title": "Q4 Plan"},
				},
			})
		case r.Method == http.MethodPost && r.URL.Path == "/v1/artifacts":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"artifact_id": "art_2",
				"title":       body["title"],
				"scope":       body["scope"],
			})
		default:
			w.WriteHeader(http.StatusNotFound)
			_ = json.NewEncoder(w).Encode(map[string]any{"error": "not_found"})
		}
	}))
	defer mock.Close()

	requests := []string{
		`{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}`,
		`{"jsonrpc":"2.0","method":"notifications/initialized"}`,
		`{"jsonrpc":"2.0","id":2,"method":"tools/list"}`,
		`{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"room_list","arguments":{}}}`,
		`{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"room_read","arguments":{"room_id":"room_1","after_seq":0,"limit":25}}}`,
		`{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"room_send","arguments":{"room_id":"room_1","body":"ship it","from_agent":"coder","mentions":["@reviewer"]}}}`,
		`{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"artifact_search","arguments":{"scope":"group:engineering","q":"Q4"}}}`,
		`{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"artifact_publish","arguments":{"title":"Spec","summary":"v1","content_type":"text/markdown","content":"# Hello","scope":"group:engineering"}}}`,
		`{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"unknown_tool","arguments":{}}}`,
	}

	var out bytes.Buffer
	srv := NewBridgeServer(mock.URL, "tok-secret-123", mock.Client())
	if err := srv.Serve(context.Background(), strings.NewReader(strings.Join(requests, "\n")+"\n"), &out); err != nil {
		t.Fatalf("Serve failed: %v", err)
	}

	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 8 {
		t.Fatalf("expected 8 JSON-RPC responses (notification skipped), got %d:\n%s", len(lines), out.String())
	}

	// Verify initialize
	var initResp struct {
		Result struct {
			ProtocolVersion string `json:"protocolVersion"`
			ServerInfo      struct {
				Name string `json:"name"`
			} `json:"serverInfo"`
		} `json:"result"`
	}
	if err := json.Unmarshal([]byte(lines[0]), &initResp); err != nil {
		t.Fatalf("unmarshal initialize: %v", err)
	}
	if initResp.Result.ServerInfo.Name != serverName {
		t.Fatalf("unexpected server name: %q", initResp.Result.ServerInfo.Name)
	}

	// Verify tools/list exposes all 5 required tools
	var listResp struct {
		Result struct {
			Tools []toolDefinition `json:"tools"`
		} `json:"result"`
	}
	if err := json.Unmarshal([]byte(lines[1]), &listResp); err != nil {
		t.Fatalf("unmarshal tools/list: %v", err)
	}
	if len(listResp.Result.Tools) != 5 {
		t.Fatalf("expected 5 tools, got %d", len(listResp.Result.Tools))
	}

	// Verify tool calls 3..7 all succeeded with isError=false
	expectedSubstrings := []string{
		"eng-backend",
		"hello team",
		"ship it",
		"Q4 Plan",
		"art_2",
	}
	for i, want := range expectedSubstrings {
		var callResp struct {
			Result toolCallResult `json:"result"`
			Error  *rpcError      `json:"error"`
		}
		if err := json.Unmarshal([]byte(lines[2+i]), &callResp); err != nil {
			t.Fatalf("unmarshal call %d: %v", i, err)
		}
		if callResp.Error != nil {
			t.Fatalf("unexpected rpc error on call %d: %+v", i, callResp.Error)
		}
		if callResp.Result.IsError {
			t.Fatalf("expected isError=false on call %d, got: %+v", i, callResp.Result)
		}
		if len(callResp.Result.Content) == 0 || !strings.Contains(callResp.Result.Content[0].Text, want) {
			t.Fatalf("call %d output missing %q: %+v", i, want, callResp.Result.Content)
		}
	}

	// Verify unknown tool returned JSON-RPC error
	var errResp rpcResponse
	if err := json.Unmarshal([]byte(lines[7]), &errResp); err != nil {
		t.Fatalf("unmarshal error response: %v", err)
	}
	if errResp.Error == nil || errResp.Error.Code != -32602 {
		t.Fatalf("expected -32602 error for unknown tool, got %+v", errResp)
	}

	// Verify Bearer token was sent on all 5 HTTP requests
	if len(seenAuth) != 5 {
		t.Fatalf("expected 5 HTTP calls, got %d", len(seenAuth))
	}
	for _, h := range seenAuth {
		if h != "Bearer tok-secret-123" {
			t.Fatalf("unexpected Authorization header: %q", h)
		}
	}
}
