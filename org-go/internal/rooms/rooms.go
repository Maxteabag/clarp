package rooms

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

type sseEvent struct {
	Event string
	Seq   int64
	Data  []byte
}

// Service implements Section 6: Room Chats, SSE Streaming, and Open Room Protocol v1.
type Service struct {
	store    *db.Store
	auditLog *audit.Logger

	msgMu sync.Mutex
	subMu sync.RWMutex
	subs  map[string]map[chan sseEvent]struct{}
}

// New creates a new Rooms & SSE Service.
func New(store *db.Store, auditLog *audit.Logger) *Service {
	return &Service{
		store:    store,
		auditLog: auditLog,
		subs:     make(map[string]map[chan sseEvent]struct{}),
	}
}

// Register mounts Open Room Protocol v1 and peer card routes onto mux (implements server.RouteRegistrar).
func Register(mux *http.ServeMux, authSvc *auth.Service, store *db.Store, auditLog *audit.Logger) {
	New(store, auditLog).RegisterRoutes(mux, authSvc.RequireAuth)
}

// RegisterRoutes mounts the Open Room Protocol v1 endpoints and public peer card endpoint.
func (s *Service) RegisterRoutes(mux *http.ServeMux, requireAuth func(http.HandlerFunc) http.HandlerFunc) {
	mux.HandleFunc("POST /v1/rooms", requireAuth(s.handleCreateRoom))
	mux.HandleFunc("GET /v1/rooms", requireAuth(s.handleListRooms))
	mux.HandleFunc("POST /v1/rooms/{id}/messages", requireAuth(s.handlePostMessage))
	mux.HandleFunc("GET /v1/rooms/{id}/history", requireAuth(s.handleHistory))
	mux.HandleFunc("GET /v1/rooms/{id}/events", requireAuth(s.handleEvents))
	mux.HandleFunc("POST /v1/rooms/{id}/stop", requireAuth(s.handleStopRoom))
	mux.HandleFunc("POST /v1/rooms/{id}/resume", requireAuth(s.handleResumeRoom))
	mux.HandleFunc("GET /v1/peers/{id}/card", s.handlePeerCard)
}

type createRoomRequest struct {
	Name          string   `json:"name"`
	Kind          string   `json:"kind"`
	GroupSlug     string   `json:"group_slug"`
	MemberUserIDs []string `json:"member_user_ids"`
	GuestUserIDs  []string `json:"guest_user_ids"`
	MaxHops       int      `json:"max_hops"`
}

type Room struct {
	RoomID    string `json:"room_id"`
	ID        string `json:"id"`
	Name      string `json:"name"`
	Kind      string `json:"kind"`
	GroupSlug string `json:"group_slug,omitempty"`
	MaxHops   int    `json:"max_hops"`
	Stopped   bool   `json:"stopped"`
	CreatedBy string `json:"created_by"`
	CreatedAt int64  `json:"created_at"`
}

// Message is the server-stamped Open Room Protocol v1 envelope.
type Message struct {
	ID              string   `json:"id"`
	Seq             int64    `json:"seq"`
	RoomID          string   `json:"room_id"`
	Body            string   `json:"body"`
	FromUserID      string   `json:"from_user_id"`
	FromDisplayName string   `json:"from_display_name"`
	FromAgent       string   `json:"from_agent,omitempty"`
	Mentions        []string `json:"mentions"`
	ReplyTo         string   `json:"reply_to,omitempty"`
	HopCount        int      `json:"hop_count"`
	Artifacts       []string `json:"artifacts"`
	TrustTier       string   `json:"trust_tier"`
	TsMS            int64    `json:"ts_ms"`
	OrgSignature    string   `json:"org_signature"`
}

func (s *Service) handleCreateRoom(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot create rooms")
		return
	}

	var req createRoomRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", err.Error())
		return
	}
	req.Name = strings.TrimSpace(req.Name)
	req.Kind = strings.TrimSpace(req.Kind)
	req.GroupSlug = strings.TrimSpace(req.GroupSlug)
	if req.Name == "" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "name is required")
		return
	}
	if req.Kind == "" {
		req.Kind = "group"
	}
	if req.Kind != "group" && req.Kind != "dm" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "kind must be group or dm")
		return
	}
	if req.MaxHops <= 0 {
		req.MaxHops = 2
	}
	if req.Kind == "group" && req.GroupSlug != "" && !p.IsOrgAdmin() && !p.InGroup(req.GroupSlug) {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "must belong to group "+req.GroupSlug)
		return
	}

	roomID := db.NewID("room")
	now := db.NowMS()
	_, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO rooms (id, name, kind, group_slug, max_hops, stopped, created_by, created_at)
		VALUES (?, ?, ?, ?, ?, 0, ?, ?)
	`, roomID, req.Name, req.Kind, req.GroupSlug, req.MaxHops, p.UserID, now)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	// Add creator + explicit members + explicit guests to room_members when user rows exist.
	s.addMemberIfUserExists(r.Context(), roomID, p.UserID, false)
	for _, uid := range req.MemberUserIDs {
		uid = strings.TrimSpace(uid)
		if uid != "" {
			s.addMemberIfUserExists(r.Context(), roomID, uid, false)
		}
	}
	for _, uid := range req.GuestUserIDs {
		uid = strings.TrimSpace(uid)
		if uid != "" {
			s.addMemberIfUserExists(r.Context(), roomID, uid, true)
		}
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "room.create", "room:"+roomID, "ok", map[string]any{
		"room_id":    roomID,
		"kind":       req.Kind,
		"group_slug": req.GroupSlug,
		"max_hops":   req.MaxHops,
	})

	httpx.WriteJSON(w, http.StatusCreated, Room{
		RoomID:    roomID,
		ID:        roomID,
		Name:      req.Name,
		Kind:      req.Kind,
		GroupSlug: req.GroupSlug,
		MaxHops:   req.MaxHops,
		Stopped:   false,
		CreatedBy: p.UserID,
		CreatedAt: now,
	})
}

func (s *Service) addMemberIfUserExists(ctx context.Context, roomID, userID string, isGuest bool) {
	u, err := s.store.GetUserByID(ctx, userID)
	if err != nil || u == nil {
		return
	}
	guestInt := 0
	if isGuest || u.Role == "external_guest" {
		guestInt = 1
	}
	_, _ = s.store.DB().ExecContext(ctx, `
		INSERT INTO room_members (room_id, user_id, is_guest)
		VALUES (?, ?, ?)
		ON CONFLICT(room_id, user_id) DO UPDATE SET is_guest = excluded.is_guest
	`, roomID, userID, guestInt)
}

func (s *Service) handleListRooms(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	rows, err := s.store.DB().QueryContext(r.Context(), `
		SELECT id, name, kind, group_slug, max_hops, stopped, created_by, created_at
		FROM rooms
		ORDER BY created_at ASC
	`)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	defer rows.Close()

	all := make([]Room, 0)
	for rows.Next() {
		var rm Room
		var stopped int
		if err := rows.Scan(&rm.ID, &rm.Name, &rm.Kind, &rm.GroupSlug, &rm.MaxHops, &stopped, &rm.CreatedBy, &rm.CreatedAt); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		rm.RoomID = rm.ID
		rm.Stopped = stopped != 0
		all = append(all, rm)
	}
	if err := rows.Err(); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	visible := make([]Room, 0, len(all))
	for _, rm := range all {
		allowed, err := s.store.UserHasRoomAccess(r.Context(), p.UserID, p.Role, rm.ID)
		if err == nil && allowed {
			visible = append(visible, rm)
		}
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"rooms": visible})
}

type postMessageRequest struct {
	Body      string   `json:"body"`
	FromAgent string   `json:"from_agent"`
	Mentions  []string `json:"mentions"`
	ReplyTo   string   `json:"reply_to"`
	HopCount  int      `json:"hop_count"`
	Artifacts []string `json:"artifacts"`
}

func (s *Service) handlePostMessage(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	roomID := strings.TrimSpace(r.PathValue("id"))
	rm, err := s.getRoom(r.Context(), roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if rm == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "room not found")
		return
	}

	allowed, err := s.store.UserHasRoomAccess(r.Context(), p.UserID, p.Role, roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if !allowed {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "no access to room")
		return
	}

	var req postMessageRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", err.Error())
		return
	}
	if strings.TrimSpace(req.Body) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "body is required")
		return
	}
	if req.HopCount < 0 {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "hop_count cannot be negative")
		return
	}

	// Circuit breakers: stopped room OR hop_count > max_hops -> 409 Conflict.
	if rm.Stopped {
		httpx.WriteError(w, http.StatusConflict, "room_stopped", "room is halted by human stop")
		return
	}
	if req.HopCount > rm.MaxHops {
		httpx.WriteError(w, http.StatusConflict, "hop_limit_exceeded", fmt.Sprintf("hop_count %d exceeds max_hops %d", req.HopCount, rm.MaxHops))
		return
	}

	if req.Mentions == nil {
		req.Mentions = []string{}
	}
	if req.Artifacts == nil {
		req.Artifacts = []string{}
	}

	trustTier := "internal"
	if p.IsGuest() || s.isRoomGuest(r.Context(), roomID, p.UserID) {
		trustTier = "external_peer"
	}

	mentionsJSON, _ := json.Marshal(req.Mentions)
	artifactsJSON, _ := json.Marshal(req.Artifacts)

	msg := Message{
		ID:              db.NewID("msg"),
		RoomID:          roomID,
		Body:            req.Body,
		FromUserID:      p.UserID,
		FromDisplayName: p.DisplayName,
		FromAgent:       req.FromAgent,
		Mentions:        req.Mentions,
		ReplyTo:         req.ReplyTo,
		HopCount:        req.HopCount,
		Artifacts:       req.Artifacts,
		TrustTier:       trustTier,
		TsMS:            db.NowMS(),
	}

	s.msgMu.Lock()
	res, err := s.store.DB().ExecContext(r.Context(), `
		INSERT INTO room_messages (
			id, room_id, body, from_user_id, from_display_name, from_agent,
			mentions_json, reply_to, hop_count, artifacts_json, trust_tier, ts_ms, org_signature
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '')
	`, msg.ID, msg.RoomID, msg.Body, msg.FromUserID, msg.FromDisplayName, msg.FromAgent,
		string(mentionsJSON), msg.ReplyTo, msg.HopCount, string(artifactsJSON), msg.TrustTier, msg.TsMS)
	if err != nil {
		s.msgMu.Unlock()
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	seq, err := res.LastInsertId()
	if err != nil {
		s.msgMu.Unlock()
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	msg.Seq = seq
	msg.OrgSignature = s.signMessage(&msg)
	_, err = s.store.DB().ExecContext(r.Context(), `UPDATE room_messages SET org_signature = ? WHERE seq = ?`, msg.OrgSignature, msg.Seq)
	s.msgMu.Unlock()
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	data, _ := json.Marshal(msg)
	s.broadcast(roomID, sseEvent{
		Event: "message",
		Seq:   msg.Seq,
		Data:  data,
	})

	httpx.WriteJSON(w, http.StatusCreated, msg)
}

// CanonicalMessagePayload builds the deterministic JSON payload covered by Ed25519 org_signature.
func CanonicalMessagePayload(msg *Message) []byte {
	payload, _ := json.Marshal(map[string]any{
		"id":                msg.ID,
		"seq":               msg.Seq,
		"room_id":           msg.RoomID,
		"body":              msg.Body,
		"from_user_id":      msg.FromUserID,
		"from_display_name": msg.FromDisplayName,
		"from_agent":        msg.FromAgent,
		"hop_count":         msg.HopCount,
		"trust_tier":        msg.TrustTier,
		"ts_ms":             msg.TsMS,
	})
	return payload
}

func (s *Service) signMessage(msg *Message) string {
	return s.store.Sign(CanonicalMessagePayload(msg))
}

func (s *Service) handleHistory(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	roomID := strings.TrimSpace(r.PathValue("id"))
	rm, err := s.getRoom(r.Context(), roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if rm == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "room not found")
		return
	}
	allowed, err := s.store.UserHasRoomAccess(r.Context(), p.UserID, p.Role, roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if !allowed {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "no access to room")
		return
	}

	afterSeq := int64(0)
	if v := r.URL.Query().Get("after_seq"); v != "" {
		if parsed, err := strconv.ParseInt(v, 10, 64); err == nil && parsed >= 0 {
			afterSeq = parsed
		}
	}
	limit := 50
	if v := r.URL.Query().Get("limit"); v != "" {
		if parsed, err := strconv.Atoi(v); err == nil && parsed > 0 {
			limit = parsed
		}
	}
	if limit > 500 {
		limit = 500
	}

	msgs, err := s.queryMessagesAfter(r.Context(), roomID, afterSeq, limit)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"room_id":  roomID,
		"messages": msgs,
	})
}

func (s *Service) handleEvents(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	roomID := strings.TrimSpace(r.PathValue("id"))
	rm, err := s.getRoom(r.Context(), roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if rm == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "room not found")
		return
	}
	allowed, err := s.store.UserHasRoomAccess(r.Context(), p.UserID, p.Role, roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if !allowed {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "no access to room")
		return
	}

	flusher, ok := w.(http.Flusher)
	if !ok {
		httpx.WriteError(w, http.StatusInternalServerError, "streaming_unsupported", "response writer does not support streaming")
		return
	}

	lastSeq := int64(0)
	if raw := strings.TrimSpace(r.Header.Get("Last-Event-ID")); raw != "" {
		if parsed, err := strconv.ParseInt(raw, 10, 64); err == nil && parsed >= 0 {
			lastSeq = parsed
		}
	} else if raw := strings.TrimSpace(r.URL.Query().Get("after_seq")); raw != "" {
		if parsed, err := strconv.ParseInt(raw, 10, 64); err == nil && parsed >= 0 {
			lastSeq = parsed
		}
	}

	// Subscribe before querying catch-up so no message is lost between DB read and live stream.
	ch := s.subscribe(roomID)
	defer s.unsubscribe(roomID, ch)

	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("Connection", "keep-alive")
	w.Header().Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)
	flusher.Flush()

	highestSent := lastSeq
	catchup, err := s.queryMessagesAfter(r.Context(), roomID, lastSeq, 500)
	if err == nil {
		for _, m := range catchup {
			data, _ := json.Marshal(m)
			writeSSE(w, "message", m.Seq, data)
			if m.Seq > highestSent {
				highestSent = m.Seq
			}
		}
		flusher.Flush()
	}

	ticker := time.NewTicker(25 * time.Second)
	defer ticker.Stop()

	for {
		select {
		case <-r.Context().Done():
			return
		case ev := <-ch:
			if ev.Event == "message" && ev.Seq <= highestSent {
				continue
			}
			writeSSE(w, ev.Event, ev.Seq, ev.Data)
			if ev.Event == "message" && ev.Seq > highestSent {
				highestSent = ev.Seq
			}
			flusher.Flush()
		case <-ticker.C:
			_, _ = fmt.Fprint(w, ": ping\n\n")
			flusher.Flush()
		}
	}
}

func writeSSE(w http.ResponseWriter, eventName string, seq int64, data []byte) {
	_, _ = fmt.Fprintf(w, "id: %d\nevent: %s\ndata: %s\n\n", seq, eventName, string(data))
}

func (s *Service) handleStopRoom(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot stop rooms")
		return
	}
	roomID := strings.TrimSpace(r.PathValue("id"))
	rm, err := s.getRoom(r.Context(), roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if rm == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "room not found")
		return
	}
	allowed, err := s.store.UserHasRoomAccess(r.Context(), p.UserID, p.Role, roomID)
	if err != nil || !allowed {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "no access to room")
		return
	}

	if _, err := s.store.DB().ExecContext(r.Context(), `UPDATE rooms SET stopped = 1 WHERE id = ?`, roomID); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	latestSeq := s.latestRoomSeq(r.Context(), roomID)
	now := db.NowMS()
	_ = s.auditLog.Record(r.Context(), p.UserID, "room.stop", "room:"+roomID, "ok", map[string]any{
		"room_id": roomID,
	})

	payload, _ := json.Marshal(map[string]any{
		"room_id":    roomID,
		"stopped":    true,
		"stopped_by": p.UserID,
		"ts_ms":      now,
	})
	s.broadcast(roomID, sseEvent{
		Event: "room-stopped",
		Seq:   latestSeq,
		Data:  payload,
	})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":      true,
		"room_id": roomID,
		"stopped": true,
	})
}

func (s *Service) handleResumeRoom(w http.ResponseWriter, r *http.Request) {
	p, ok := auth.FromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "unauthorized", "missing principal")
		return
	}
	if p.IsGuest() {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "external guests cannot resume rooms")
		return
	}
	roomID := strings.TrimSpace(r.PathValue("id"))
	rm, err := s.getRoom(r.Context(), roomID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}
	if rm == nil {
		httpx.WriteError(w, http.StatusNotFound, "not_found", "room not found")
		return
	}
	allowed, err := s.store.UserHasRoomAccess(r.Context(), p.UserID, p.Role, roomID)
	if err != nil || !allowed {
		httpx.WriteError(w, http.StatusForbidden, "forbidden", "no access to room")
		return
	}

	if _, err := s.store.DB().ExecContext(r.Context(), `UPDATE rooms SET stopped = 0 WHERE id = ?`, roomID); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
		return
	}

	_ = s.auditLog.Record(r.Context(), p.UserID, "room.resume", "room:"+roomID, "ok", map[string]any{
		"room_id": roomID,
	})

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":      true,
		"room_id": roomID,
		"stopped": false,
	})
}

func (s *Service) handlePeerCard(w http.ResponseWriter, r *http.Request) {
	peerID := strings.TrimSpace(r.PathValue("id"))
	if peerID == "" {
		httpx.WriteError(w, http.StatusBadRequest, "bad_request", "peer id is required")
		return
	}

	// Serve org card for "self", org_id, org_name, or any known enrolled host ID.
	isSelf := peerID == "self" || peerID == "default" || peerID == s.store.OrgID || strings.EqualFold(peerID, s.store.OrgName)
	hostPubKey := ""
	hostName := ""
	if !isSelf {
		var name, pk string
		var revoked int
		err := s.store.DB().QueryRowContext(r.Context(), `SELECT name, public_key, revoked FROM hosts WHERE id = ?`, peerID).
			Scan(&name, &pk, &revoked)
		if errors.Is(err, sql.ErrNoRows) || revoked != 0 {
			httpx.WriteError(w, http.StatusNotFound, "not_found", "peer card not found")
			return
		}
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, "db_error", err.Error())
			return
		}
		hostName = name
		hostPubKey = pk
	}

	card := map[string]any{
		"peer_id":          peerID,
		"org_id":           s.store.OrgID,
		"org_name":         s.store.OrgName,
		"public_key":       s.store.PubKeyB64,
		"protocol_version": "1",
		"capabilities": []string{
			"open_room_protocol_v1",
			"sse_events",
			"ed25519_signed_envelopes",
			"mcp_gateway",
			"shared_artifacts",
		},
	}
	if hostName != "" {
		card["host_name"] = hostName
	}
	if hostPubKey != "" {
		card["host_public_key"] = hostPubKey
	}
	httpx.WriteJSON(w, http.StatusOK, card)
}

func (s *Service) getRoom(ctx context.Context, roomID string) (*Room, error) {
	var rm Room
	var stopped int
	err := s.store.DB().QueryRowContext(ctx, `
		SELECT id, name, kind, group_slug, max_hops, stopped, created_by, created_at
		FROM rooms WHERE id = ?
	`, roomID).Scan(&rm.ID, &rm.Name, &rm.Kind, &rm.GroupSlug, &rm.MaxHops, &stopped, &rm.CreatedBy, &rm.CreatedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	rm.RoomID = rm.ID
	rm.Stopped = stopped != 0
	return &rm, nil
}

func (s *Service) isRoomGuest(ctx context.Context, roomID, userID string) bool {
	var isGuest int
	err := s.store.DB().QueryRowContext(ctx, `SELECT is_guest FROM room_members WHERE room_id = ? AND user_id = ?`, roomID, userID).Scan(&isGuest)
	return err == nil && isGuest != 0
}

func (s *Service) latestRoomSeq(ctx context.Context, roomID string) int64 {
	var seq sql.NullInt64
	_ = s.store.DB().QueryRowContext(ctx, `SELECT MAX(seq) FROM room_messages WHERE room_id = ?`, roomID).Scan(&seq)
	if seq.Valid {
		return seq.Int64
	}
	return 0
}

func (s *Service) queryMessagesAfter(ctx context.Context, roomID string, afterSeq int64, limit int) ([]Message, error) {
	rows, err := s.store.DB().QueryContext(ctx, `
		SELECT seq, id, room_id, body, from_user_id, from_display_name, from_agent,
		       mentions_json, reply_to, hop_count, artifacts_json, trust_tier, ts_ms, org_signature
		FROM room_messages
		WHERE room_id = ? AND seq > ?
		ORDER BY seq ASC
		LIMIT ?
	`, roomID, afterSeq, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	out := make([]Message, 0)
	for rows.Next() {
		var m Message
		var mentionsJSON, artifactsJSON string
		if err := rows.Scan(&m.Seq, &m.ID, &m.RoomID, &m.Body, &m.FromUserID, &m.FromDisplayName,
			&m.FromAgent, &mentionsJSON, &m.ReplyTo, &m.HopCount, &artifactsJSON, &m.TrustTier, &m.TsMS, &m.OrgSignature); err != nil {
			return nil, err
		}
		_ = json.Unmarshal([]byte(mentionsJSON), &m.Mentions)
		_ = json.Unmarshal([]byte(artifactsJSON), &m.Artifacts)
		if m.Mentions == nil {
			m.Mentions = []string{}
		}
		if m.Artifacts == nil {
			m.Artifacts = []string{}
		}
		out = append(out, m)
	}
	return out, rows.Err()
}

func (s *Service) subscribe(roomID string) chan sseEvent {
	ch := make(chan sseEvent, 64)
	s.subMu.Lock()
	defer s.subMu.Unlock()
	if s.subs[roomID] == nil {
		s.subs[roomID] = make(map[chan sseEvent]struct{})
	}
	s.subs[roomID][ch] = struct{}{}
	return ch
}

func (s *Service) unsubscribe(roomID string, ch chan sseEvent) {
	s.subMu.Lock()
	defer s.subMu.Unlock()
	if roomSubs, ok := s.subs[roomID]; ok {
		delete(roomSubs, ch)
		if len(roomSubs) == 0 {
			delete(s.subs, roomID)
		}
	}
}

func (s *Service) broadcast(roomID string, ev sseEvent) {
	s.subMu.RLock()
	defer s.subMu.RUnlock()
	for ch := range s.subs[roomID] {
		select {
		case ch <- ev:
		default:
		}
	}
}
