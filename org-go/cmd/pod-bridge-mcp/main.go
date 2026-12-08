package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"strconv"
	"strings"
	"time"
)

const (
	serverName      = "pod-bridge-mcp"
	serverVersion   = "1.0.0"
	protocolVersion = "2024-11-05"
)

type rpcRequest struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params,omitempty"`
}

type rpcError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
}

type rpcResponse struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id"`
	Result  any             `json:"result,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}

type toolDefinition struct {
	Name        string         `json:"name"`
	Description string         `json:"description"`
	InputSchema map[string]any `json:"inputSchema"`
}

type toolCallParams struct {
	Name      string         `json:"name"`
	Arguments map[string]any `json:"arguments"`
}

type toolContent struct {
	Type string `json:"type"`
	Text string `json:"text"`
}

type toolCallResult struct {
	Content []toolContent `json:"content"`
	IsError bool          `json:"isError"`
}

// BridgeServer bridges MCP stdio JSON-RPC 2.0 requests to a pod-org-host HTTP API.
type BridgeServer struct {
	BaseURL    string
	Token      string
	HTTPClient *http.Client
}

func NewBridgeServer(baseURL, token string, client *http.Client) *BridgeServer {
	if client == nil {
		client = &http.Client{Timeout: 30 * time.Second}
	}
	return &BridgeServer{
		BaseURL:    strings.TrimRight(strings.TrimSpace(baseURL), "/"),
		Token:      strings.TrimSpace(token),
		HTTPClient: client,
	}
}

func (s *BridgeServer) toolDefinitions() []toolDefinition {
	return []toolDefinition{
		{
			Name:        "room_list",
			Description: "List rooms accessible to the authenticated org member on pod-org-host.",
			InputSchema: map[string]any{
				"type":       "object",
				"properties": map[string]any{},
			},
		},
		{
			Name:        "room_read",
			Description: "Read paginated messages from a room on pod-org-host.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"room_id":   map[string]any{"type": "string", "description": "Target room ID"},
					"after_seq": map[string]any{"type": "integer", "description": "Return messages with seq > after_seq"},
					"limit":     map[string]any{"type": "integer", "description": "Maximum number of messages to return"},
				},
				"required": []string{"room_id"},
			},
		},
		{
			Name:        "room_send",
			Description: "Send an attributed message to a room on pod-org-host.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"room_id":    map[string]any{"type": "string", "description": "Target room ID"},
					"body":       map[string]any{"type": "string", "description": "Message text"},
					"from_agent": map[string]any{"type": "string", "description": "Optional agent identifier"},
					"mentions":   map[string]any{"type": "array", "items": map[string]any{"type": "string"}},
					"reply_to":   map[string]any{"type": "string"},
					"hop_count":  map[string]any{"type": "integer"},
					"artifacts":  map[string]any{"type": "array", "items": map[string]any{"type": "string"}},
				},
				"required": []string{"room_id", "body"},
			},
		},
		{
			Name:        "artifact_search",
			Description: "List or search shared org/group artifacts visible to the caller.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"scope": map[string]any{"type": "string", "description": "Filter by scope (private, org, group:<slug>)"},
					"q":     map[string]any{"type": "string", "description": "Search query"},
				},
			},
		},
		{
			Name:        "artifact_publish",
			Description: "Publish a shared artifact to pod-org-host.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"title":          map[string]any{"type": "string"},
					"summary":        map[string]any{"type": "string"},
					"content_type":   map[string]any{"type": "string"},
					"content":        map[string]any{"type": "string"},
					"scope":          map[string]any{"type": "string"},
					"source_room_id": map[string]any{"type": "string"},
					"source_agent":   map[string]any{"type": "string"},
				},
				"required": []string{"title", "content_type", "content", "scope"},
			},
		},
	}
}

func (s *BridgeServer) Serve(ctx context.Context, r io.Reader, w io.Writer) error {
	scanner := bufio.NewScanner(r)
	buf := make([]byte, 0, 64*1024)
	scanner.Buffer(buf, 4*1024*1024)
	enc := json.NewEncoder(w)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var req rpcRequest
		if err := json.Unmarshal([]byte(line), &req); err != nil {
			resp := rpcResponse{
				JSONRPC: "2.0",
				ID:      json.RawMessage("null"),
				Error:   &rpcError{Code: -32700, Message: "parse error: " + err.Error()},
			}
			if err := enc.Encode(resp); err != nil {
				return err
			}
			continue
		}
		resp := s.handleRequest(ctx, req)
		if resp == nil {
			continue
		}
		if err := enc.Encode(resp); err != nil {
			return err
		}
	}
	return scanner.Err()
}

func (s *BridgeServer) handleRequest(ctx context.Context, req rpcRequest) *rpcResponse {
	// Notifications have no id and expect no reply.
	isNotification := len(bytes.TrimSpace(req.ID)) == 0
	if isNotification && strings.HasPrefix(req.Method, "notifications/") {
		return nil
	}

	id := req.ID
	if len(bytes.TrimSpace(id)) == 0 {
		id = json.RawMessage("null")
	}

	switch req.Method {
	case "initialize":
		return &rpcResponse{
			JSONRPC: "2.0",
			ID:      id,
			Result: map[string]any{
				"protocolVersion": protocolVersion,
				"capabilities": map[string]any{
					"tools": map[string]any{},
				},
				"serverInfo": map[string]any{
					"name":    serverName,
					"version": serverVersion,
				},
			},
		}
	case "ping":
		return &rpcResponse{
			JSONRPC: "2.0",
			ID:      id,
			Result:  map[string]any{},
		}
	case "tools/list":
		return &rpcResponse{
			JSONRPC: "2.0",
			ID:      id,
			Result: map[string]any{
				"tools": s.toolDefinitions(),
			},
		}
	case "tools/call":
		var params toolCallParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return &rpcResponse{
				JSONRPC: "2.0",
				ID:      id,
				Error:   &rpcError{Code: -32602, Message: "invalid params: " + err.Error()},
			}
		}
		if params.Arguments == nil {
			params.Arguments = map[string]any{}
		}
		res, rpcErr := s.callTool(ctx, params.Name, params.Arguments)
		if rpcErr != nil {
			return &rpcResponse{JSONRPC: "2.0", ID: id, Error: rpcErr}
		}
		return &rpcResponse{JSONRPC: "2.0", ID: id, Result: res}
	default:
		if isNotification {
			return nil
		}
		return &rpcResponse{
			JSONRPC: "2.0",
			ID:      id,
			Error:   &rpcError{Code: -32601, Message: "method not found: " + req.Method},
		}
	}
}

func (s *BridgeServer) callTool(ctx context.Context, name string, args map[string]any) (*toolCallResult, *rpcError) {
	if s.BaseURL == "" {
		return &toolCallResult{
			Content: []toolContent{{Type: "text", Text: "POD_ORG_URL is not configured"}},
			IsError: true,
		}, nil
	}

	switch name {
	case "room_list":
		return s.doJSON(ctx, http.MethodGet, "/v1/rooms", nil), nil

	case "room_read":
		roomID := strArg(args, "room_id")
		if roomID == "" {
			return nil, &rpcError{Code: -32602, Message: "room_id is required"}
		}
		q := url.Values{}
		if v, ok := intArg(args, "after_seq"); ok {
			q.Set("after_seq", strconv.FormatInt(v, 10))
		} else {
			q.Set("after_seq", "0")
		}
		if v, ok := intArg(args, "limit"); ok && v > 0 {
			q.Set("limit", strconv.FormatInt(v, 10))
		} else {
			q.Set("limit", "50")
		}
		path := fmt.Sprintf("/v1/rooms/%s/history?%s", url.PathEscape(roomID), q.Encode())
		return s.doJSON(ctx, http.MethodGet, path, nil), nil

	case "room_send":
		roomID := strArg(args, "room_id")
		bodyText := strArg(args, "body")
		if roomID == "" || bodyText == "" {
			return nil, &rpcError{Code: -32602, Message: "room_id and body are required"}
		}
		payload := map[string]any{
			"body": bodyText,
		}
		if v := strArg(args, "from_agent"); v != "" {
			payload["from_agent"] = v
		}
		if v := strSliceArg(args, "mentions"); len(v) > 0 {
			payload["mentions"] = v
		}
		if v := strArg(args, "reply_to"); v != "" {
			payload["reply_to"] = v
		}
		if v, ok := intArg(args, "hop_count"); ok {
			payload["hop_count"] = v
		}
		if v := strSliceArg(args, "artifacts"); len(v) > 0 {
			payload["artifacts"] = v
		}
		path := fmt.Sprintf("/v1/rooms/%s/messages", url.PathEscape(roomID))
		return s.doJSON(ctx, http.MethodPost, path, payload), nil

	case "artifact_search":
		q := url.Values{}
		if v := strArg(args, "scope"); v != "" {
			q.Set("scope", v)
		}
		if v := strArg(args, "q"); v != "" {
			q.Set("q", v)
		}
		path := "/v1/artifacts"
		if encoded := q.Encode(); encoded != "" {
			path += "?" + encoded
		}
		return s.doJSON(ctx, http.MethodGet, path, nil), nil

	case "artifact_publish":
		title := strArg(args, "title")
		contentType := strArg(args, "content_type")
		content := strArg(args, "content")
		scope := strArg(args, "scope")
		if title == "" || contentType == "" || scope == "" {
			return nil, &rpcError{Code: -32602, Message: "title, content_type, and scope are required"}
		}
		payload := map[string]any{
			"title":        title,
			"summary":      strArg(args, "summary"),
			"content_type": contentType,
			"content":      content,
			"scope":        scope,
		}
		if v := strArg(args, "source_room_id"); v != "" {
			payload["source_room_id"] = v
		}
		if v := strArg(args, "source_agent"); v != "" {
			payload["source_agent"] = v
		}
		return s.doJSON(ctx, http.MethodPost, "/v1/artifacts", payload), nil

	default:
		return nil, &rpcError{Code: -32602, Message: "unknown tool: " + name}
	}
}

func (s *BridgeServer) doJSON(ctx context.Context, method, path string, body any) *toolCallResult {
	var bodyReader io.Reader
	if body != nil {
		raw, err := json.Marshal(body)
		if err != nil {
			return &toolCallResult{
				Content: []toolContent{{Type: "text", Text: "marshal error: " + err.Error()}},
				IsError: true,
			}
		}
		bodyReader = bytes.NewReader(raw)
	}
	req, err := http.NewRequestWithContext(ctx, method, s.BaseURL+path, bodyReader)
	if err != nil {
		return &toolCallResult{
			Content: []toolContent{{Type: "text", Text: "request error: " + err.Error()}},
			IsError: true,
		}
	}
	req.Header.Set("Accept", "application/json")
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if s.Token != "" {
		req.Header.Set("Authorization", "Bearer "+s.Token)
	}
	resp, err := s.HTTPClient.Do(req)
	if err != nil {
		return &toolCallResult{
			Content: []toolContent{{Type: "text", Text: "http error: " + err.Error()}},
			IsError: true,
		}
	}
	defer resp.Body.Close()

	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, 4*1024*1024))
	if err != nil {
		return &toolCallResult{
			Content: []toolContent{{Type: "text", Text: "read error: " + err.Error()}},
			IsError: true,
		}
	}
	text := strings.TrimSpace(string(respBytes))
	if resp.StatusCode >= 200 && resp.StatusCode < 300 {
		return &toolCallResult{
			Content: []toolContent{{Type: "text", Text: text}},
			IsError: false,
		}
	}
	return &toolCallResult{
		Content: []toolContent{{Type: "text", Text: fmt.Sprintf("HTTP %d: %s", resp.StatusCode, text)}},
		IsError: true,
	}
}

func strArg(args map[string]any, key string) string {
	v, ok := args[key]
	if !ok || v == nil {
		return ""
	}
	s, _ := v.(string)
	return s
}

func intArg(args map[string]any, key string) (int64, bool) {
	v, ok := args[key]
	if !ok || v == nil {
		return 0, false
	}
	switch n := v.(type) {
	case float64:
		return int64(n), true
	case int64:
		return n, true
	case int:
		return int64(n), true
	case json.Number:
		i, err := n.Int64()
		return i, err == nil
	default:
		return 0, false
	}
}

func strSliceArg(args map[string]any, key string) []string {
	v, ok := args[key]
	if !ok || v == nil {
		return nil
	}
	raw, ok := v.([]any)
	if !ok {
		return nil
	}
	out := make([]string, 0, len(raw))
	for _, item := range raw {
		if s, ok := item.(string); ok {
			out = append(out, s)
		}
	}
	return out
}

func main() {
	var (
		showVersion bool
		orgURL      string
		orgToken    string
	)
	flag.BoolVar(&showVersion, "version", false, "Print version and exit")
	flag.StringVar(&orgURL, "url", os.Getenv("POD_ORG_URL"), "pod-org-host base URL")
	flag.StringVar(&orgToken, "token", os.Getenv("POD_ORG_TOKEN"), "Bearer token for pod-org-host")
	flag.Parse()

	if showVersion {
		fmt.Printf("%s %s\n", serverName, serverVersion)
		return
	}

	srv := NewBridgeServer(orgURL, orgToken, nil)
	if err := srv.Serve(context.Background(), os.Stdin, os.Stdout); err != nil && !errors.Is(err, io.EOF) {
		fmt.Fprintf(os.Stderr, "%s: %v\n", serverName, err)
		os.Exit(1)
	}
}
