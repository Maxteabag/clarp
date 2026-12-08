package audit

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"strconv"
	"sync"

	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
)

const genesisHash = "0000000000000000000000000000000000000000000000000000000000000000"

// Entry is a single immutable hash-chained audit record.
type Entry struct {
	Seq         int64          `json:"seq"`
	TsMS        int64          `json:"ts_ms"`
	ActorUserID string         `json:"actor_user_id"`
	Action      string         `json:"action"`
	Resource    string         `json:"resource"`
	Outcome     string         `json:"outcome"`
	Details     map[string]any `json:"details,omitempty"`
	PrevHash    string         `json:"prev_hash"`
	EntryHash   string         `json:"entry_hash"`
}

// Logger appends SHA-256 hash-chained records to the audit_log table.
type Logger struct {
	store *db.Store
	mu    sync.Mutex
}

// New creates a new audit Logger backed by store.
func New(store *db.Store) *Logger {
	return &Logger{store: store}
}

// Record appends an immutable audit record to the hash chain.
// Callers must pass metadata only — never raw secrets or tokens.
func (l *Logger) Record(ctx context.Context, actorUserID, action, resource, outcome string, details map[string]any) error {
	l.mu.Lock()
	defer l.mu.Unlock()

	if details == nil {
		details = map[string]any{}
	}
	detailsBytes, err := json.Marshal(details)
	if err != nil {
		detailsBytes = []byte("{}")
	}
	detailsJSON := string(detailsBytes)

	var lastSeq int64
	var prevHash string
	row := l.store.DB().QueryRowContext(ctx, `SELECT seq, entry_hash FROM audit_log ORDER BY seq DESC LIMIT 1`)
	if err := row.Scan(&lastSeq, &prevHash); err != nil {
		lastSeq = 0
		prevHash = genesisHash
	}

	seq := lastSeq + 1
	tsMS := db.NowMS()
	entryHash := computeHash(seq, tsMS, actorUserID, action, resource, outcome, detailsJSON, prevHash)

	_, err = l.store.DB().ExecContext(ctx, `
		INSERT INTO audit_log (seq, ts_ms, actor_user_id, action, resource, outcome, details_json, prev_hash, entry_hash)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
	`, seq, tsMS, actorUserID, action, resource, outcome, detailsJSON, prevHash, entryHash)
	return err
}

func computeHash(seq, tsMS int64, actorUserID, action, resource, outcome, detailsJSON, prevHash string) string {
	canonical := fmt.Sprintf("%d|%d|%s|%s|%s|%s|%s|%s",
		seq, tsMS, actorUserID, action, resource, outcome, detailsJSON, prevHash)
	return db.SHA256Hex([]byte(canonical))
}

// List returns audit entries with ts_ms >= sinceMS up to limit.
func (l *Logger) List(ctx context.Context, sinceMS int64, limit int) ([]Entry, error) {
	if limit <= 0 || limit > 1000 {
		limit = 100
	}
	rows, err := l.store.DB().QueryContext(ctx, `
		SELECT seq, ts_ms, actor_user_id, action, resource, outcome, details_json, prev_hash, entry_hash
		FROM audit_log
		WHERE ts_ms >= ?
		ORDER BY seq ASC
		LIMIT ?
	`, sinceMS, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	entries := make([]Entry, 0)
	for rows.Next() {
		var e Entry
		var detailsJSON string
		if err := rows.Scan(&e.Seq, &e.TsMS, &e.ActorUserID, &e.Action, &e.Resource, &e.Outcome, &detailsJSON, &e.PrevHash, &e.EntryHash); err != nil {
			return nil, err
		}
		if detailsJSON != "" && detailsJSON != "{}" {
			_ = json.Unmarshal([]byte(detailsJSON), &e.Details)
		}
		entries = append(entries, e)
	}
	return entries, rows.Err()
}

// Verify checks the entire audit_log SHA-256 hash chain for integrity.
func (l *Logger) Verify(ctx context.Context) (ok bool, checked int, reason string, err error) {
	l.mu.Lock()
	defer l.mu.Unlock()

	rows, err := l.store.DB().QueryContext(ctx, `
		SELECT seq, ts_ms, actor_user_id, action, resource, outcome, details_json, prev_hash, entry_hash
		FROM audit_log
		ORDER BY seq ASC
	`)
	if err != nil {
		return false, 0, "", err
	}
	defer rows.Close()

	expectedPrev := genesisHash
	for rows.Next() {
		var seq, tsMS int64
		var actor, action, resource, outcome, detailsJSON, prevHash, entryHash string
		if err := rows.Scan(&seq, &tsMS, &actor, &action, &resource, &outcome, &detailsJSON, &prevHash, &entryHash); err != nil {
			return false, checked, "", err
		}
		if prevHash != expectedPrev {
			return false, checked, fmt.Sprintf("prev_hash mismatch at seq %d", seq), nil
		}
		expected := computeHash(seq, tsMS, actor, action, resource, outcome, detailsJSON, prevHash)
		if entryHash != expected {
			return false, checked, fmt.Sprintf("entry_hash mismatch at seq %d", seq), nil
		}
		expectedPrev = entryHash
		checked++
	}
	if err := rows.Err(); err != nil {
		return false, checked, "", err
	}
	return true, checked, "", nil
}

// RegisterRoutes registers audit endpoints protected by requireOrgAdmin middleware.
func (l *Logger) RegisterRoutes(mux *http.ServeMux, requireOrgAdmin func(http.HandlerFunc) http.HandlerFunc) {
	mux.HandleFunc("GET /v1/audit", requireOrgAdmin(l.handleList))
	mux.HandleFunc("GET /v1/audit/verify", requireOrgAdmin(l.handleVerify))
}

func (l *Logger) handleList(w http.ResponseWriter, r *http.Request) {
	sinceMS := int64(0)
	if v := r.URL.Query().Get("since_ms"); v != "" {
		if parsed, err := strconv.ParseInt(v, 10, 64); err == nil {
			sinceMS = parsed
		}
	}
	limit := 100
	if v := r.URL.Query().Get("limit"); v != "" {
		if parsed, err := strconv.Atoi(v); err == nil && parsed > 0 {
			limit = parsed
		}
	}
	entries, err := l.List(r.Context(), sinceMS, limit)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "audit_list_failed", err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"entries": entries,
		"records": entries,
	})
}

func (l *Logger) handleVerify(w http.ResponseWriter, r *http.Request) {
	ok, checked, reason, err := l.Verify(r.Context())
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, "audit_verify_failed", err.Error())
		return
	}
	resp := map[string]any{
		"ok":      ok,
		"checked": checked,
	}
	if !ok {
		resp["reason"] = reason
		httpx.WriteJSON(w, http.StatusConflict, resp)
		return
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}
