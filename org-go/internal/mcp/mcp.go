package mcp

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"slices"
	"strings"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

// Service implements Section 4: Org MCP Registry, pod-mcp-gateway, and Approval Cards.
type Service struct {
	store      *db.Store
	auditLog   *audit.Logger
	httpClient *http.Client
}

// New creates a new MCP registry & gateway Service.
func New(store *db.Store, auditLog *audit.Logger) *Service {
	return &Service{
		store:    store,
		auditLog: auditLog,
		httpClient: &http.Client{
			Timeout: 30 * time.Second,
		},
	}
}

// Register mounts MCP registry, gateway, and approval routes onto mux (implements server.RouteRegistrar).
func Register(mux *http.ServeMux, authSvc *auth.Service, store *db.Store, auditLog *audit.Logger) {
	New(store, auditLog).RegisterRoutes(mux, authSvc.RequireAuth)
}

// RegisterRoutes mounts the MCP registry, gateway, and approval resolution routes.
func (s *Service) RegisterRoutes(mux *http.ServeMux, requireAuth func(http.HandlerFunc) http.HandlerFunc) {
	mux.HandleFunc("POST /v1/mcp/servers", requireAuth(s.handleCreateServer))
	mux.HandleFunc("GET /v1/mcp/servers", requireAuth(s.handleListServers))
	mux.HandleFunc("POST /v1/mcp/gateway/{server_id}", requireAuth(s.handleGateway))
	mux.HandleFunc("GET /v1/approvals", requireAuth(s.handleListApprovals))
	mux.HandleFunc("POST /v1/approvals/{id}/resolve", requireAuth(s.handleResolveApproval))
}

type upsertServerRequest struct {
	ID                    string            `json:"id"`
	Name                  string            `json:"name"`
	Transport             string            `json:"transport"`
	URL                   string            `json:"url"`
	Command               string            `json:"command"`
	Args                  []string          `json:"args"`
	Scope                 string            `json:"scope"`
	Policy                string            `json:"policy"`
	RequiresApprovalTools []string          `json:"requires_approval_tools"`
	UpstreamHeaders       map[string]string `json:"upstream_headers"`
}

type serverRecord struct {
	db.MCPServerPublic
	UpstreamHeaders map[string]string
}

func (s *Service) handleCreateServer(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot manage MCP servers")
		return
	}

	var req upsertServerRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", err.Error())
		return
	}
	req.ID = strings.TrimSpace(req.ID)
	req.Name = strings.TrimSpace(req.Name)
	req.Transport = strings.TrimSpace(req.Transport)
	req.Scope = strings.TrimSpace(req.Scope)
	req.Policy = strings.TrimSpace(req.Policy)

	if req.ID == "" || req.Name == "" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "id and name are required")
		return
	}
	if req.Transport != "streamable_http" && req.Transport != "stdio" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "transport must be streamable_http or stdio")
		return
	}
	if req.Policy != "required" && req.Policy != "approved" && req.Policy != "denied" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "policy must be required, approved, or denied")
		return
	}
	if req.Scope == "" {
		req.Scope = "org"
	}

	if !canManageScope(p, req.Scope) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "insufficient permissions for scope "+req.Scope)
		return
	}

	if req.Args == nil {
		req.Args = []string{}
	}
	if req.RequiresApprovalTools == nil {
		req.RequiresApprovalTools = []string{}
	}
	if req.UpstreamHeaders == nil {
		req.UpstreamHeaders = map[string]string{}
	}

	argsJSON, err := json.Marshal(req.Args)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "invalid args")
		return
	}
	reqApprovalJSON, err := json.Marshal(req.RequiresApprovalTools)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "invalid requires_approval_tools")
		return
	}
	headersJSON, err := json.Marshal(req.UpstreamHeaders)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "invalid upstream_headers")
		return
	}

	now := db.NowMS()
	_, err = s.store.DB().ExecContext(r.Context(), `
		INSERT INTO mcp_servers (
			id, name, transport, url, command, args_json, scope, policy,
			requires_approval_tools_json, upstream_headers_json, created_by, created_at, updated_at
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(id) DO UPDATE SET
			name = excluded.name,
			transport = excluded.transport,
			url = excluded.url,
			command = excluded.command,
			args_json = excluded.args_json,
			scope = excluded.scope,
			policy = excluded.policy,
			requires_approval_tools_json = excluded.requires_approval_tools_json,
			upstream_headers_json = excluded.upstream_headers_json,
			updated_at = excluded.updated_at
	`, req.ID, req.Name, req.Transport, req.URL, req.Command, string(argsJSON),
		req.Scope, req.Policy, string(reqApprovalJSON), string(headersJSON), p.UserID, now, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_, _ = s.store.BumpPolicyRevision(r.Context())
	_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.server.upsert", "mcp:"+req.ID, "ok", map[string]any{
		"server_id": req.ID,
		"scope":     req.Scope,
		"policy":    req.Policy,
		"transport": req.Transport,
	})

	pub := db.MCPServerPublic{
		ID:                    req.ID,
		Name:                  req.Name,
		Transport:             req.Transport,
		URL:                   req.URL,
		Command:               req.Command,
		Args:                  req.Args,
		Scope:                 req.Scope,
		Policy:                req.Policy,
		RequiresApprovalTools: req.RequiresApprovalTools,
		CreatedBy:             p.UserID,
		CreatedAt:             now,
	}
	httpx.WriteJSON(w, http.StatusCreated, pub)
}

func (s *Service) handleListServers(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot access MCP catalog")
		return
	}
	servers, err := s.store.ListMCPServersForCaller(r.Context(), p.Role, p.Groups)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"servers":     servers,
		"mcp_servers": servers,
	})
}

type jsonRPCRequest struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params,omitempty"`
}

type toolCallParams struct {
	Name       string         `json:"name"`
	Arguments  map[string]any `json:"arguments"`
	ApprovalID string         `json:"approval_id,omitempty"`
	AgentID    string         `json:"agent_id,omitempty"`
	Meta       struct {
		ApprovalID string `json:"approval_id,omitempty"`
		AgentID    string `json:"agent_id,omitempty"`
	} `json:"_meta,omitempty"`
}

func (s *Service) handleGateway(w http.ResponseWriter, r *http.Request) {
	start := time.Now()
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot invoke MCP gateway")
		return
	}

	serverID := strings.TrimSpace(r.PathValue("server_id"))
	srv, err := s.getServer(r.Context(), serverID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if srv == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "MCP server not found")
		return
	}

	if srv.Policy == "denied" {
		_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.gateway.call", "mcp:"+serverID, "denied", map[string]any{
			"user_id":    p.UserID,
			"server_id":  serverID,
			"decision":   "denied_server",
			"latency_ms": time.Since(start).Milliseconds(),
		})
		httpx.WriteError(w, http.StatusForbidden, "mcp_server_denied", "MCP server is denied by org policy")
		return
	}
	if !canAccessScope(p, srv.Scope) {
		_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.gateway.call", "mcp:"+serverID, "forbidden", map[string]any{
			"user_id":    p.UserID,
			"server_id":  serverID,
			"scope":      srv.Scope,
			"decision":   "forbidden_scope",
			"latency_ms": time.Since(start).Milliseconds(),
		})
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "caller does not have access to scope "+srv.Scope)
		return
	}

	if srv.Transport != "streamable_http" || strings.TrimSpace(srv.URL) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "unsupported_transport", "gateway requires a streamable_http MCP server with url")
		return
	}

	var rpcReq jsonRPCRequest
	if err := httpx.DecodeJSON(r, &rpcReq); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", err.Error())
		return
	}
	if rpcReq.JSONRPC == "" {
		rpcReq.JSONRPC = "2.0"
	}
	rpcID := rpcReq.ID
	if len(bytes.TrimSpace(rpcID)) == 0 {
		rpcID = json.RawMessage("null")
	}

	agentID := strings.TrimSpace(r.Header.Get("X-Pod-Agent-ID"))
	forwardPayload := map[string]any{
		"jsonrpc": rpcReq.JSONRPC,
		"id":      json.RawMessage(rpcID),
		"method":  rpcReq.Method,
	}

	var toolName string
	if rpcReq.Method == "tools/call" {
		var params toolCallParams
		if len(rpcReq.Params) > 0 {
			if err := json.Unmarshal(rpcReq.Params, &params); err != nil {
				httpx.WriteError(w, http.StatusBadRequest, "bad_request", "invalid tools/call params: "+err.Error())
				return
			}
		}
		toolName = strings.TrimSpace(params.Name)
		if toolName == "" {
			httpx.WriteError(w, http.StatusBadRequest, "bad_request", "tools/call requires params.name")
			return
		}
		if params.AgentID != "" {
			agentID = params.AgentID
		} else if params.Meta.AgentID != "" {
			agentID = params.Meta.AgentID
		}
		if params.Arguments == nil {
			params.Arguments = map[string]any{}
		}

		approvalID := strings.TrimSpace(params.ApprovalID)
		if approvalID == "" {
			approvalID = strings.TrimSpace(params.Meta.ApprovalID)
		}
		if approvalID == "" {
			if raw, ok := params.Arguments["approval_id"].(string); ok {
				approvalID = strings.TrimSpace(raw)
			}
		}
		if approvalID == "" {
			approvalID = strings.TrimSpace(r.Header.Get("X-Pod-Approval-ID"))
		}

		if slices.Contains(srv.RequiresApprovalTools, toolName) {
			approved, rejected, pendingExists, err := s.checkApproval(r.Context(), approvalID, serverID, toolName, p)
			if err != nil {
				httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
				return
			}
			if rejected {
				_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.gateway.tools_call", "mcp:"+serverID+"/"+toolName, "rejected", map[string]any{
					"user_id":     p.UserID,
					"agent_id":    agentID,
					"server_id":   serverID,
					"tool_name":   toolName,
					"approval_id": approvalID,
					"decision":    "approval_rejected",
					"latency_ms":  time.Since(start).Milliseconds(),
				})
				httpx.WriteError(w, http.StatusForbidden, "approval_rejected", "approval request was rejected")
				return
			}
			if !approved {
				pendingID := approvalID
				if !pendingExists {
					pendingID, err = s.createApprovalCard(r.Context(), serverID, toolName, params.Arguments, p.UserID, agentID)
					if err != nil {
						httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
						return
					}
				}
				_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.gateway.tools_call", "mcp:"+serverID+"/"+toolName, "approval_required", map[string]any{
					"user_id":     p.UserID,
					"agent_id":    agentID,
					"server_id":   serverID,
					"tool_name":   toolName,
					"approval_id": pendingID,
					"decision":    "approval_required",
					"latency_ms":  time.Since(start).Milliseconds(),
				})
				httpx.WriteJSON(w, http.StatusOK, map[string]any{
					"jsonrpc": "2.0",
					"id":      json.RawMessage(rpcID),
					"result": map[string]any{
						"status":            "approval_required",
						"approval_required": true,
						"approval_id":       pendingID,
						"server_id":         serverID,
						"tool_name":         toolName,
						"isError":           false,
						"content": []map[string]any{
							{
								"type": "text",
								"text": fmt.Sprintf("approval_required: %s", pendingID),
							},
						},
					},
				})
				return
			}
		}

		// Cleanly forward only standard MCP params (name + arguments) to upstream.
		cleanArgs := make(map[string]any, len(params.Arguments))
		for k, v := range params.Arguments {
			if k == "approval_id" {
				continue
			}
			cleanArgs[k] = v
		}
		forwardPayload["params"] = map[string]any{
			"name":      toolName,
			"arguments": cleanArgs,
		}
	} else if len(rpcReq.Params) > 0 {
		forwardPayload["params"] = json.RawMessage(rpcReq.Params)
	}

	rawReq, err := json.Marshal(forwardPayload)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "marshal_error", err.Error())
		return
	}

	upReq, err := http.NewRequestWithContext(r.Context(), http.MethodPost, srv.URL, bytes.NewReader(rawReq))
	if err != nil {
		httpx.WriteError(w, http.StatusBadGateway, "upstream_request_error", err.Error())
		return
	}
	upReq.Header.Set("Content-Type", "application/json")
	upReq.Header.Set("Accept", "application/json")
	// Transparently inject server-side upstream_headers (secrets never leave pod-org-host).
	for k, v := range srv.UpstreamHeaders {
		upReq.Header.Set(k, v)
	}
	upReq.Header.Set("X-Pod-Org-ID", s.store.OrgID)
	upReq.Header.Set("X-Pod-User-ID", p.UserID)

	upResp, err := s.httpClient.Do(upReq)
	if err != nil {
		if rpcReq.Method == "tools/call" {
			_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.gateway.tools_call", "mcp:"+serverID+"/"+toolName, "upstream_error", map[string]any{
				"user_id":    p.UserID,
				"agent_id":   agentID,
				"server_id":  serverID,
				"tool_name":  toolName,
				"decision":   "upstream_error",
				"latency_ms": time.Since(start).Milliseconds(),
			})
		}
		httpx.WriteError(w, http.StatusBadGateway, "upstream_unreachable", err.Error())
		return
	}
	defer upResp.Body.Close()

	respBytes, err := io.ReadAll(io.LimitReader(upResp.Body, 4<<20))
	if err != nil {
		httpx.WriteError(w, http.StatusBadGateway, "upstream_read_error", err.Error())
		return
	}

	latencyMS := time.Since(start).Milliseconds()
	if rpcReq.Method == "tools/call" {
		outcome := "allowed"
		if upResp.StatusCode >= 400 {
			outcome = "upstream_error"
		}
		_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.gateway.tools_call", "mcp:"+serverID+"/"+toolName, outcome, map[string]any{
			"user_id":         p.UserID,
			"agent_id":        agentID,
			"server_id":       serverID,
			"tool_name":       toolName,
			"decision":        outcome,
			"latency_ms":      latencyMS,
			"upstream_status": upResp.StatusCode,
		})
	} else {
		_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.gateway.request", "mcp:"+serverID, "allowed", map[string]any{
			"user_id":         p.UserID,
			"agent_id":        agentID,
			"server_id":       serverID,
			"method":          rpcReq.Method,
			"decision":        "allowed",
			"latency_ms":      latencyMS,
			"upstream_status": upResp.StatusCode,
		})
	}

	ct := upResp.Header.Get("Content-Type")
	if ct == "" {
		ct = "application/json; charset=utf-8"
	}
	w.Header().Set("Content-Type", ct)
	w.WriteHeader(upResp.StatusCode)
	_, _ = w.Write(respBytes)
}

type approvalCard struct {
	ID             string         `json:"id"`
	ApprovalID     string         `json:"approval_id"`
	ServerID       string         `json:"server_id"`
	ToolName       string         `json:"tool_name"`
	Arguments      map[string]any `json:"arguments"`
	RequestedBy    string         `json:"requested_by"`
	AgentID        string         `json:"agent_id,omitempty"`
	Status         string         `json:"status"`
	ResolvedBy     string         `json:"resolved_by,omitempty"`
	ResolutionNote string         `json:"resolution_note,omitempty"`
	CreatedAt      int64          `json:"created_at"`
	ResolvedAt     int64          `json:"resolved_at,omitempty"`
}

func (s *Service) handleListApprovals(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot view approvals")
		return
	}

	rows, err := s.store.DB().QueryContext(r.Context(), `
		SELECT a.id, a.server_id, a.tool_name, a.arguments_json, a.requested_by, a.agent_id,
		       a.status, a.resolved_by, a.resolution_note, a.created_at, a.resolved_at, m.scope
		FROM approvals a
		JOIN mcp_servers m ON m.id = a.server_id
		ORDER BY a.created_at DESC
	`)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	defer rows.Close()

	out := make([]approvalCard, 0)
	for rows.Next() {
		var c approvalCard
		var argsJSON, scope string
		if err := rows.Scan(&c.ID, &c.ServerID, &c.ToolName, &argsJSON, &c.RequestedBy, &c.AgentID,
			&c.Status, &c.ResolvedBy, &c.ResolutionNote, &c.CreatedAt, &c.ResolvedAt, &scope); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		c.ApprovalID = c.ID
		_ = json.Unmarshal([]byte(argsJSON), &c.Arguments)
		if c.RequestedBy == p.UserID || canManageScope(p, scope) {
			out = append(out, c)
		}
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"approvals": out})
}

type resolveApprovalRequest struct {
	Decision string `json:"decision"`
	Status   string `json:"status"`
	Approved *bool  `json:"approved"`
	Note     string `json:"note"`
}

func (s *Service) handleResolveApproval(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot resolve approvals")
		return
	}

	approvalID := strings.TrimSpace(r.PathValue("id"))
	var serverID, toolName, scope, currentStatus string
	err := s.store.DB().QueryRowContext(r.Context(), `
		SELECT a.server_id, a.tool_name, a.status, m.scope
		FROM approvals a
		JOIN mcp_servers m ON m.id = a.server_id
		WHERE a.id = ?
	`, approvalID).Scan(&serverID, &toolName, &currentStatus, &scope)
	if errors.Is(err, sql.ErrNoRows) {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "approval card not found")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	if !canManageScope(p, scope) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "group_admin or org_admin required to resolve approval")
		return
	}

	var req resolveApprovalRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", err.Error())
		return
	}

	newStatus := parseResolutionStatus(req)
	if newStatus == "" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "decision must be approved or rejected")
		return
	}

	now := db.NowMS()
	_, err = s.store.DB().ExecContext(r.Context(), `
		UPDATE approvals
		SET status = ?, resolved_by = ?, resolution_note = ?, resolved_at = ?
		WHERE id = ?
	`, newStatus, p.UserID, req.Note, now, approvalID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "mcp.approval.resolve", "approval:"+approvalID, newStatus, map[string]any{
		"approval_id": approvalID,
		"server_id":   serverID,
		"tool_name":   toolName,
		"status":      newStatus,
	})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":          true,
		"id":          approvalID,
		"approval_id": approvalID,
		"server_id":   serverID,
		"tool_name":   toolName,
		"status":      newStatus,
		"resolved_by": p.UserID,
		"resolved_at": now,
	})
}

func parseResolutionStatus(req resolveApprovalRequest) string {
	raw := strings.ToLower(strings.TrimSpace(req.Decision))
	if raw == "" {
		raw = strings.ToLower(strings.TrimSpace(req.Status))
	}
	switch raw {
	case "approve", "approved", "allow", "allowed":
		return "approved"
	case "reject", "rejected", "deny", "denied":
		return "rejected"
	}
	if req.Approved != nil {
		if *req.Approved {
			return "approved"
		}
		return "rejected"
	}
	return ""
}

func (s *Service) getServer(ctx context.Context, serverID string) (*serverRecord, error) {
	var rec serverRecord
	var argsJSON, reqJSON, headersJSON string
	err := s.store.DB().QueryRowContext(ctx, `
		SELECT id, name, transport, url, command, args_json, scope, policy,
		       requires_approval_tools_json, upstream_headers_json, created_by, created_at
		FROM mcp_servers WHERE id = ?
	`, serverID).Scan(
		&rec.ID, &rec.Name, &rec.Transport, &rec.URL, &rec.Command, &argsJSON,
		&rec.Scope, &rec.Policy, &reqJSON, &headersJSON, &rec.CreatedBy, &rec.CreatedAt,
	)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	_ = json.Unmarshal([]byte(argsJSON), &rec.Args)
	_ = json.Unmarshal([]byte(reqJSON), &rec.RequiresApprovalTools)
	_ = json.Unmarshal([]byte(headersJSON), &rec.UpstreamHeaders)
	if rec.RequiresApprovalTools == nil {
		rec.RequiresApprovalTools = []string{}
	}
	if rec.UpstreamHeaders == nil {
		rec.UpstreamHeaders = map[string]string{}
	}
	return &rec, nil
}

func (s *Service) checkApproval(ctx context.Context, approvalID, serverID, toolName string, p *auth.Principal) (approved bool, rejected bool, pendingExists bool, err error) {
	if approvalID == "" {
		return false, false, false, nil
	}
	var status, requestedBy string
	err = s.store.DB().QueryRowContext(ctx, `
		SELECT status, requested_by FROM approvals
		WHERE id = ? AND server_id = ? AND tool_name = ?
	`, approvalID, serverID, toolName).Scan(&status, &requestedBy)
	if errors.Is(err, sql.ErrNoRows) {
		return false, false, false, nil
	}
	if err != nil {
		return false, false, false, err
	}
	if requestedBy != p.UserID && !p.IsOrgAdmin() {
		return false, true, false, nil
	}
	switch status {
	case "approved":
		return true, false, false, nil
	case "rejected":
		return false, true, false, nil
	default:
		return false, false, true, nil
	}
}

func (s *Service) createApprovalCard(ctx context.Context, serverID, toolName string, args map[string]any, userID, agentID string) (string, error) {
	id := db.NewID("appr")
	argsBytes, _ := json.Marshal(args)
	_, err := s.store.DB().ExecContext(ctx, `
		INSERT INTO approvals (id, server_id, tool_name, arguments_json, requested_by, agent_id, status, created_at)
		VALUES (?, ?, ?, ?, ?, ?, 'pending', ?)
	`, id, serverID, toolName, string(argsBytes), userID, agentID, db.NowMS())
	return id, err
}

func canManageScope(p *auth.Principal, scope string) bool {
	if p == nil || p.IsGuest() {
		return false
	}
	if p.IsOrgAdmin() {
		return true
	}
	if strings.HasPrefix(scope, "group:") {
		slug := strings.TrimPrefix(scope, "group:")
		return slug != "" && p.CanAdminGroup(slug)
	}
	return false
}

func canAccessScope(p *auth.Principal, scope string) bool {
	if p == nil || p.IsGuest() {
		return false
	}
	if scope == "org" || p.IsOrgAdmin() {
		return true
	}
	if strings.HasPrefix(scope, "group:") {
		slug := strings.TrimPrefix(scope, "group:")
		return p.InGroup(slug) || p.CanAdminGroup(slug)
	}
	return false
}
