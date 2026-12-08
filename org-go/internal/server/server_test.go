package server_test

import (
	"bytes"
	"crypto"
	"crypto/ecdsa"
	"crypto/ed25519"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/server"
)

type testEnv struct {
	t      *testing.T
	dir    string
	store  *db.Store
	app    *server.App
	srv    *httptest.Server
	client *http.Client
}

func newTestEnv(t *testing.T, bootstrapToken string) *testEnv {
	t.Helper()
	dir := t.TempDir()
	store, err := db.Open(dir, "Acme Org")
	if err != nil {
		t.Fatalf("db.Open: %v", err)
	}
	if _, _, err := store.EnsureBootstrapToken(bootstrapToken); err != nil {
		t.Fatalf("EnsureBootstrapToken: %v", err)
	}
	app := server.New(store)
	srv := httptest.NewServer(app.Handler())
	t.Cleanup(func() {
		srv.Close()
		_ = store.Close()
	})
	return &testEnv{
		t:      t,
		dir:    dir,
		store:  store,
		app:    app,
		srv:    srv,
		client: srv.Client(),
	}
}

func (e *testEnv) do(method, path, bearer string, body any, headers map[string]string) (*http.Response, []byte) {
	e.t.Helper()
	var rdr io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			e.t.Fatalf("marshal body: %v", err)
		}
		rdr = bytes.NewReader(b)
	}
	req, err := http.NewRequest(method, e.srv.URL+path, rdr)
	if err != nil {
		e.t.Fatalf("NewRequest: %v", err)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if bearer != "" {
		req.Header.Set("Authorization", "Bearer "+bearer)
	}
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	resp, err := e.client.Do(req)
	if err != nil {
		e.t.Fatalf("%s %s failed: %v", method, path, err)
	}
	defer resp.Body.Close()
	raw, _ := io.ReadAll(resp.Body)
	return resp, raw
}

func decodeMap(t *testing.T, raw []byte) map[string]any {
	t.Helper()
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil {
		t.Fatalf("unmarshal json (%s): %v", string(raw), err)
	}
	return m
}

func (e *testEnv) bootstrapOwner(tok string) (userID, deviceID, accessTok, refreshTok string) {
	e.t.Helper()
	resp, raw := e.do("POST", "/v1/auth/bootstrap", "", map[string]any{
		"bootstrap_token": tok,
		"display_name":    "Peter Owner",
		"email":           "owner@acme.test",
		"device_name":     "owner-laptop",
	}, nil)
	if resp.StatusCode != http.StatusOK {
		e.t.Fatalf("bootstrap expected 200, got %d: %s", resp.StatusCode, string(raw))
	}
	m := decodeMap(e.t, raw)
	user := m["user"].(map[string]any)
	return user["id"].(string), m["device_id"].(string), m["access_token"].(string), m["refresh_token"].(string)
}

func (e *testEnv) inviteAndJoin(adminTok, email, displayName, role string, groups, roomIDs []string) (userID, deviceID, accessTok, refreshTok string) {
	e.t.Helper()
	resp, raw := e.do("POST", "/v1/invites", adminTok, map[string]any{
		"email":        email,
		"display_name": displayName,
		"role":         role,
		"groups":       groups,
		"room_ids":     roomIDs,
		"ttl_seconds":  3600,
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		e.t.Fatalf("create invite expected 201, got %d: %s", resp.StatusCode, string(raw))
	}
	inv := decodeMap(e.t, raw)
	code := inv["code"].(string)
	if !strings.HasPrefix(inv["join_url"].(string), "pod://org-join?") {
		e.t.Fatalf("unexpected join_url: %v", inv["join_url"])
	}

	resp, raw = e.do("POST", "/v1/auth/join", "", map[string]any{
		"code":        code,
		"device_name": email + "-laptop",
	}, nil)
	if resp.StatusCode != http.StatusOK {
		e.t.Fatalf("join expected 200, got %d: %s", resp.StatusCode, string(raw))
	}
	jm := decodeMap(e.t, raw)
	user := jm["user"].(map[string]any)
	return user["id"].(string), jm["device_id"].(string), jm["access_token"].(string), jm["refresh_token"].(string)
}

func TestSection1_HealthzAndPersistence(t *testing.T) {
	env := newTestEnv(t, "boot-secret-1")

	// Check org.key file mode is 0600
	info, err := os.Stat(filepath.Join(env.dir, "org.key"))
	if err != nil {
		t.Fatalf("stat org.key: %v", err)
	}
	if perm := info.Mode().Perm(); perm != 0o600 {
		t.Fatalf("org.key mode = %o, want 0600", perm)
	}

	// Check WAL mode and foreign_keys=ON
	var journalMode string
	if err := env.store.DB().QueryRow(`PRAGMA journal_mode;`).Scan(&journalMode); err != nil {
		t.Fatalf("pragma journal_mode: %v", err)
	}
	if !strings.EqualFold(journalMode, "wal") {
		t.Fatalf("journal_mode = %q, want wal", journalMode)
	}
	var fk int
	if err := env.store.DB().QueryRow(`PRAGMA foreign_keys;`).Scan(&fk); err != nil || fk != 1 {
		t.Fatalf("foreign_keys = %d (err=%v), want 1", fk, err)
	}

	resp, raw := env.do("GET", "/healthz", "", nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("/healthz status = %d: %s", resp.StatusCode, string(raw))
	}
	m := decodeMap(t, raw)
	if m["ok"] != true || m["org_name"] != "Acme Org" || m["version"] != "1" {
		t.Fatalf("unexpected /healthz body: %s", string(raw))
	}
	pubB64, _ := m["public_key"].(string)
	pubBytes, err := base64.StdEncoding.DecodeString(pubB64)
	if err != nil || len(pubBytes) != ed25519.PublicKeySize {
		t.Fatalf("invalid public_key in /healthz: %q", pubB64)
	}

	// Reopening store must preserve org_id and keypair
	orgID := m["org_id"].(string)
	store2, err := db.Open(env.dir, "")
	if err != nil {
		t.Fatalf("reopen store: %v", err)
	}
	defer store2.Close()
	if store2.OrgID != orgID || store2.PubKeyB64 != pubB64 {
		t.Fatalf("reopened store mismatch: got (%s, %s) want (%s, %s)", store2.OrgID, store2.PubKeyB64, orgID, pubB64)
	}
}

func TestSection2_Tier1AuthLifecycle(t *testing.T) {
	env := newTestEnv(t, "boot-secret-tier1")

	// Bad bootstrap token -> 401
	resp, _ := env.do("POST", "/v1/auth/bootstrap", "", map[string]any{
		"bootstrap_token": "wrong",
		"display_name":    "Owner",
		"email":           "owner@acme.test",
	}, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("bad bootstrap status = %d, want 401", resp.StatusCode)
	}

	// Valid bootstrap -> 200
	ownerID, _, ownerTok, ownerRefresh := env.bootstrapOwner("boot-secret-tier1")

	// Second bootstrap -> 409 already_bootstrapped
	resp, _ = env.do("POST", "/v1/auth/bootstrap", "", map[string]any{
		"bootstrap_token": "boot-secret-tier1",
		"display_name":    "Owner2",
		"email":           "owner2@acme.test",
	}, nil)
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("second bootstrap status = %d, want 409", resp.StatusCode)
	}

	// Single-use invite + replay 409 + expired 410
	resp, raw := env.do("POST", "/v1/invites", ownerTok, map[string]any{
		"email":        "alice@acme.test",
		"display_name": "Alice",
		"role":         "member",
		"groups":       []string{"engineering"},
		"ttl_seconds":  3600,
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("invite create = %d: %s", resp.StatusCode, string(raw))
	}
	invCode := decodeMap(t, raw)["code"].(string)

	resp, raw = env.do("POST", "/v1/auth/join", "", map[string]any{"code": invCode, "device_name": "alice-mac"}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("join = %d: %s", resp.StatusCode, string(raw))
	}
	aliceJoin := decodeMap(t, raw)
	aliceDev := aliceJoin["device_id"].(string)
	aliceTok := aliceJoin["access_token"].(string)

	// Replay invite -> 409
	resp, _ = env.do("POST", "/v1/auth/join", "", map[string]any{"code": invCode, "device_name": "replay"}, nil)
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("invite replay = %d, want 409", resp.StatusCode)
	}

	// Expired invite -> 410
	resp, raw = env.do("POST", "/v1/invites", ownerTok, map[string]any{
		"email":       "expired@acme.test",
		"role":        "member",
		"ttl_seconds": -5,
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("expired invite create = %d", resp.StatusCode)
	}
	expCode := decodeMap(t, raw)["code"].(string)
	resp, _ = env.do("POST", "/v1/auth/join", "", map[string]any{"code": expCode, "device_name": "late"}, nil)
	if resp.StatusCode != http.StatusGone {
		t.Fatalf("expired invite join = %d, want 410", resp.StatusCode)
	}

	// Member cannot create invite -> 403
	resp, _ = env.do("POST", "/v1/invites", aliceTok, map[string]any{"email": "x@acme.test", "role": "member"}, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("member invite = %d, want 403", resp.StatusCode)
	}

	// Refresh rotation + reuse rejection
	resp, raw = env.do("POST", "/v1/auth/refresh", "", map[string]any{"refresh_token": ownerRefresh}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("refresh = %d: %s", resp.StatusCode, string(raw))
	}
	refreshed := decodeMap(t, raw)
	ownerTok2 := refreshed["access_token"].(string)
	ownerRefresh2 := refreshed["refresh_token"].(string)
	if ownerTok2 == ownerTok || ownerRefresh2 == ownerRefresh {
		t.Fatalf("expected rotated tokens")
	}

	// Reusing old refresh token -> 401
	resp, _ = env.do("POST", "/v1/auth/refresh", "", map[string]any{"refresh_token": ownerRefresh}, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("reused refresh = %d, want 401", resp.StatusCode)
	}

	// Re-bootstrap not needed; Alice's device is active, then revoke -> immediate 401
	resp, _ = env.do("GET", "/v1/me", aliceTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("alice /v1/me before revoke = %d, want 200", resp.StatusCode)
	}
	resp, _ = env.do("DELETE", "/v1/devices/"+aliceDev, aliceTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("revoke device = %d, want 200", resp.StatusCode)
	}
	resp, _ = env.do("GET", "/v1/me", aliceTok, nil, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("alice /v1/me AFTER revoke = %d, want 401", resp.StatusCode)
	}

	// Create fresh admin user for Device Code flow & Runner enrollment
	// (Note: owner's device tokens were revoked on refresh reuse above, proving reuse defense!)
	// Verify ownerTok2 was indeed revoked on refresh reuse!
	resp, _ = env.do("GET", "/v1/me", ownerTok2, nil, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected owner device tokens revoked after refresh reuse, got %d", resp.StatusCode)
	}

	// Use fresh env for Device Code flow & Runner enrollment
	env2 := newTestEnv(t, "boot-dc")
	ownerID, _, ownerTok, _ = env2.bootstrapOwner("boot-dc")

	// Device Code Flow
	resp, raw = env2.do("POST", "/v1/auth/device/start", "", map[string]any{
		"host_name": "peter-laptop",
		"mode":      "personal",
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("device start = %d: %s", resp.StatusCode, string(raw))
	}
	dc := decodeMap(t, raw)
	deviceCode := dc["device_code"].(string)
	userCode := dc["user_code"].(string)

	// Poll before approve -> 202
	resp, raw = env2.do("POST", "/v1/auth/device/poll", "", map[string]any{"device_code": deviceCode}, nil)
	if resp.StatusCode != http.StatusAccepted || decodeMap(t, raw)["status"] != "authorization_pending" {
		t.Fatalf("poll before approve = %d: %s", resp.StatusCode, string(raw))
	}

	// Approve
	resp, raw = env2.do("POST", "/v1/auth/device/approve", ownerTok, map[string]any{"user_code": userCode}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("device approve = %d: %s", resp.StatusCode, string(raw))
	}

	// Poll after approve -> 200
	resp, raw = env2.do("POST", "/v1/auth/device/poll", "", map[string]any{"device_code": deviceCode}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("poll after approve = %d: %s", resp.StatusCode, string(raw))
	}
	approved := decodeMap(t, raw)
	if approved["status"] != "approved" || approved["user_id"] != ownerID || approved["host_token"] == "" {
		t.Fatalf("unexpected approved poll: %s", string(raw))
	}
	hostTok := approved["host_token"].(string)
	resp, _ = env2.do("GET", "/v1/bundle", hostTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("host token GET /v1/bundle = %d, want 200", resp.StatusCode)
	}

	// Shared Org Runner Enrollment (single-use)
	resp, raw = env2.do("POST", "/v1/runners", ownerTok, map[string]any{
		"name":   "eng-runner-1",
		"groups": []string{"engineering"},
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create runner = %d: %s", resp.StatusCode, string(raw))
	}
	enrTok := decodeMap(t, raw)["enrollment_token"].(string)

	resp, raw = env2.do("POST", "/v1/runners/enroll", "", map[string]any{
		"enrollment_token": enrTok,
		"host_public_key":  "runner-pub",
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("runner enroll = %d: %s", resp.StatusCode, string(raw))
	}
	runnerHostTok := decodeMap(t, raw)["host_token"].(string)

	// Replay enrollment token -> 409
	resp, _ = env2.do("POST", "/v1/runners/enroll", "", map[string]any{"enrollment_token": enrTok}, nil)
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("runner re-enroll = %d, want 409", resp.StatusCode)
	}

	// Runner token can fetch /v1/bundle
	resp, _ = env2.do("GET", "/v1/bundle", runnerHostTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("runner /v1/bundle = %d, want 200", resp.StatusCode)
	}
}

func signRS256JWT(t *testing.T, priv *rsa.PrivateKey, kid string, claims map[string]any) string {
	t.Helper()
	hdr, _ := json.Marshal(map[string]any{"alg": "RS256", "typ": "JWT", "kid": kid})
	pay, _ := json.Marshal(claims)
	input := base64.RawURLEncoding.EncodeToString(hdr) + "." + base64.RawURLEncoding.EncodeToString(pay)
	sum := sha256.Sum256([]byte(input))
	sig, err := rsa.SignPKCS1v15(rand.Reader, priv, crypto.SHA256, sum[:])
	if err != nil {
		t.Fatalf("rsa sign: %v", err)
	}
	return input + "." + base64.RawURLEncoding.EncodeToString(sig)
}

func signES256JWT(t *testing.T, priv *ecdsa.PrivateKey, kid string, claims map[string]any) string {
	t.Helper()
	hdr, _ := json.Marshal(map[string]any{"alg": "ES256", "typ": "JWT", "kid": kid})
	pay, _ := json.Marshal(claims)
	input := base64.RawURLEncoding.EncodeToString(hdr) + "." + base64.RawURLEncoding.EncodeToString(pay)
	sum := sha256.Sum256([]byte(input))
	r, s, err := ecdsa.Sign(rand.Reader, priv, sum[:])
	if err != nil {
		t.Fatalf("ecdsa sign: %v", err)
	}
	sig := make([]byte, 64)
	r.FillBytes(sig[:32])
	s.FillBytes(sig[32:])
	return input + "." + base64.RawURLEncoding.EncodeToString(sig)
}

func TestSection2_Tier2OIDCAndSCIM(t *testing.T) {
	env := newTestEnv(t, "boot-t2")
	_, _, ownerTok, _ := env.bootstrapOwner("boot-t2")

	// Start real local mock OIDC IdP supporting RS256 and ES256 JWKS
	rsaKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("rsa.GenerateKey: %v", err)
	}
	ecKey, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatalf("ecdsa.GenerateKey: %v", err)
	}

	var idpURL string
	idpMux := http.NewServeMux()
	idpMux.HandleFunc("GET /jwks", func(w http.ResponseWriter, r *http.Request) {
		eBytes := make([]byte, 4)
		eVal := rsaKey.PublicKey.E
		eBytes[0] = byte(eVal >> 24)
		eBytes[1] = byte(eVal >> 16)
		eBytes[2] = byte(eVal >> 8)
		eBytes[3] = byte(eVal)
		for len(eBytes) > 1 && eBytes[0] == 0 {
			eBytes = eBytes[1:]
		}
		xBytes := make([]byte, 32)
		yBytes := make([]byte, 32)
		ecKey.PublicKey.X.FillBytes(xBytes)
		ecKey.PublicKey.Y.FillBytes(yBytes)

		_ = json.NewEncoder(w).Encode(map[string]any{
			"keys": []map[string]any{
				{
					"kty": "RSA",
					"kid": "rsa-1",
					"alg": "RS256",
					"use": "sig",
					"n":   base64.RawURLEncoding.EncodeToString(rsaKey.PublicKey.N.Bytes()),
					"e":   base64.RawURLEncoding.EncodeToString(eBytes),
				},
				{
					"kty": "EC",
					"kid": "ec-1",
					"alg": "ES256",
					"use": "sig",
					"crv": "P-256",
					"x":   base64.RawURLEncoding.EncodeToString(xBytes),
					"y":   base64.RawURLEncoding.EncodeToString(yBytes),
				},
			},
		})
	})
	idpMux.HandleFunc("POST /token", func(w http.ResponseWriter, r *http.Request) {
		_ = r.ParseForm()
		code := r.FormValue("code")
		var idToken string
		now := time.Now().UTC().Unix()
		switch code {
		case "code-rs256":
			idToken = signRS256JWT(t, rsaKey, "rsa-1", map[string]any{
				"iss":    idpURL,
				"sub":    "oidc-sub-1",
				"aud":    "pod-client",
				"exp":    now + 600,
				"email":  "sara@acme.test",
				"name":   "Sara Platform",
				"groups": []string{"Sales", "Platform-Admins"},
			})
		case "code-es256":
			idToken = signES256JWT(t, ecKey, "ec-1", map[string]any{
				"iss":    idpURL,
				"sub":    "oidc-sub-2",
				"aud":    []string{"pod-client", "other"},
				"exp":    now + 600,
				"email":  "bob@acme.test",
				"name":   "Bob Sales",
				"groups": []string{"Sales"},
			})
		case "code-expired":
			idToken = signRS256JWT(t, rsaKey, "rsa-1", map[string]any{
				"iss":   idpURL,
				"sub":   "oidc-sub-3",
				"aud":   "pod-client",
				"exp":   now - 60,
				"email": "old@acme.test",
			})
		default:
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"id_token": idToken, "access_token": "idp-at"})
	})
	idpSrv := httptest.NewServer(idpMux)
	defer idpSrv.Close()
	idpURL = idpSrv.URL

	// Configure OIDC (owner only)
	resp, raw := env.do("PUT", "/v1/auth/oidc/config", ownerTok, map[string]any{
		"enabled":                true,
		"issuer_url":             idpURL,
		"client_id":              "pod-client",
		"client_secret":          "super-secret-value",
		"jwks_uri":               idpURL + "/jwks",
		"authorization_endpoint": idpURL + "/authorize",
		"token_endpoint":         idpURL + "/token",
		"group_claim":            "groups",
		"group_role_map": map[string]string{
			"Sales":           "member",
			"Platform-Admins": "org_admin",
		},
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("put oidc config = %d: %s", resp.StatusCode, string(raw))
	}

	// GET config must redact client_secret
	resp, raw = env.do("GET", "/v1/auth/oidc/config", ownerTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("get oidc config = %d", resp.StatusCode)
	}
	if strings.Contains(string(raw), "super-secret-value") {
		t.Fatalf("OIDC config leaked client_secret: %s", string(raw))
	}

	// PKCE start + callback (RS256)
	verifier := "my-super-high-entropy-pkce-verifier-1234567890"
	sum := sha256.Sum256([]byte(verifier))
	challenge := base64.RawURLEncoding.EncodeToString(sum[:])

	resp, raw = env.do("POST", "/v1/auth/oidc/start", "", map[string]any{
		"redirect_uri":          "pod://callback",
		"code_challenge":        challenge,
		"code_challenge_method": "S256",
		"device_name":           "sara-mac",
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("oidc start = %d: %s", resp.StatusCode, string(raw))
	}
	state1 := decodeMap(t, raw)["state"].(string)

	// Wrong verifier -> 401
	resp, _ = env.do("POST", "/v1/auth/oidc/callback", "", map[string]any{
		"state":         state1,
		"code":          "code-rs256",
		"code_verifier": "wrong-verifier",
	}, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("wrong pkce verifier = %d, want 401", resp.StatusCode)
	}

	// Correct verifier + RS256 -> 200 + auto-provisioned org_admin & groups
	resp, raw = env.do("POST", "/v1/auth/oidc/callback", "", map[string]any{
		"state":         state1,
		"code":          "code-rs256",
		"code_verifier": verifier,
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("oidc callback RS256 = %d: %s", resp.StatusCode, string(raw))
	}
	saraTok := decodeMap(t, raw)["access_token"].(string)

	resp, raw = env.do("GET", "/v1/me", saraTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("sara /v1/me = %d", resp.StatusCode)
	}
	saraMe := decodeMap(t, raw)
	if saraMe["role"] != "org_admin" {
		t.Fatalf("sara role = %v, want org_admin", saraMe["role"])
	}
	var saraGroups []string
	for _, g := range saraMe["groups"].([]any) {
		saraGroups = append(saraGroups, g.(string))
	}
	if !slices.Contains(saraGroups, "sales") || !slices.Contains(saraGroups, "platform-admins") {
		t.Fatalf("sara groups = %v, want sales & platform-admins", saraGroups)
	}

	// ES256 callback test
	resp, raw = env.do("POST", "/v1/auth/oidc/start", "", map[string]any{
		"redirect_uri":          "pod://callback",
		"code_challenge":        challenge,
		"code_challenge_method": "S256",
	}, nil)
	state2 := decodeMap(t, raw)["state"].(string)
	resp, raw = env.do("POST", "/v1/auth/oidc/callback", "", map[string]any{
		"state":         state2,
		"code":          "code-es256",
		"code_verifier": verifier,
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("oidc callback ES256 = %d: %s", resp.StatusCode, string(raw))
	}

	// Expired ID token rejected -> 401
	resp, raw = env.do("POST", "/v1/auth/oidc/start", "", map[string]any{
		"redirect_uri":          "pod://callback",
		"code_challenge":        challenge,
		"code_challenge_method": "S256",
	}, nil)
	state3 := decodeMap(t, raw)["state"].(string)
	resp, _ = env.do("POST", "/v1/auth/oidc/callback", "", map[string]any{
		"state":         state3,
		"code":          "code-expired",
		"code_verifier": verifier,
	}, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expired id_token = %d, want 401", resp.StatusCode)
	}

	// SCIM 2.0 Provisioning + Immediate Token Revocation on active:false
	resp, raw = env.do("POST", "/v1/auth/scim/token", ownerTok, nil, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create scim token = %d: %s", resp.StatusCode, string(raw))
	}
	scimTok := decodeMap(t, raw)["token"].(string)

	// Create SCIM user
	resp, raw = env.do("POST", "/scim/v2/Users", scimTok, map[string]any{
		"userName":    "carol@acme.test",
		"displayName": "Carol SCIM",
		"active":      true,
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("scim create user = %d: %s", resp.StatusCode, string(raw))
	}
	carolID := decodeMap(t, raw)["id"].(string)

	// List SCIM users
	resp, raw = env.do("GET", "/scim/v2/Users", scimTok, nil, nil)
	if resp.StatusCode != http.StatusOK || int(decodeMap(t, raw)["totalResults"].(float64)) < 4 {
		t.Fatalf("scim list users = %d: %s", resp.StatusCode, string(raw))
	}

	// Give Carol an active device token + personal host token via invite join + device flow
	_, _, carolAccessTok, _ := env.inviteAndJoin(ownerTok, "carol@acme.test", "Carol SCIM", "member", nil, nil)

	resp, raw = env.do("POST", "/v1/auth/device/start", "", map[string]any{"host_name": "carol-host"}, nil)
	dc := decodeMap(t, raw)
	_, _ = env.do("POST", "/v1/auth/device/approve", carolAccessTok, map[string]any{"user_code": dc["user_code"]}, nil)
	resp, raw = env.do("POST", "/v1/auth/device/poll", "", map[string]any{"device_code": dc["device_code"]}, nil)
	carolHostTok := decodeMap(t, raw)["host_token"].(string)

	// SCIM Groups create & patch membership
	resp, raw = env.do("POST", "/scim/v2/Groups", scimTok, map[string]any{
		"displayName": "Finance",
		"members":     []map[string]string{{"value": carolID}},
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("scim create group = %d: %s", resp.StatusCode, string(raw))
	}
	resp, raw = env.do("GET", "/v1/me", carolAccessTok, nil, nil)
	if !strings.Contains(string(raw), "finance") {
		t.Fatalf("expected carol in finance group: %s", string(raw))
	}

	// Remove Carol via SCIM PATCH Group
	resp, _ = env.do("PATCH", "/scim/v2/Groups/finance", scimTok, map[string]any{
		"Operations": []map[string]any{
			{"op": "remove", "path": "members", "value": []map[string]string{{"value": carolID}}},
		},
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("scim patch group = %d", resp.StatusCode)
	}
	resp, raw = env.do("GET", "/v1/me", carolAccessTok, nil, nil)
	if strings.Contains(string(raw), "finance") {
		t.Fatalf("expected carol removed from finance group: %s", string(raw))
	}

	// Deactivate Carol via SCIM PATCH User -> IMMEDIATE revocation of device & host tokens!
	resp, raw = env.do("PATCH", "/scim/v2/Users/"+carolID, scimTok, map[string]any{
		"Operations": []map[string]any{
			{"op": "replace", "path": "active", "value": false},
		},
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("scim deactivate user = %d: %s", resp.StatusCode, string(raw))
	}

	resp, _ = env.do("GET", "/v1/me", carolAccessTok, nil, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("carol device token AFTER SCIM active:false = %d, want 401", resp.StatusCode)
	}
	resp, _ = env.do("GET", "/v1/bundle", carolHostTok, nil, nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("carol host token AFTER SCIM active:false = %d, want 401", resp.StatusCode)
	}
}

func TestSection3_5_8_RBACPolicyBundleArtifactsAudit(t *testing.T) {
	env := newTestEnv(t, "boot-s358")
	_, _, ownerTok, _ := env.bootstrapOwner("boot-s358")

	// Create groups: sales (internal) and engineering (confidential_local)
	resp, raw := env.do("POST", "/v1/groups", ownerTok, map[string]any{
		"slug":                "sales",
		"name":                "Sales",
		"data_classification": "internal",
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create sales group = %d: %s", resp.StatusCode, string(raw))
	}
	resp, raw = env.do("POST", "/v1/groups", ownerTok, map[string]any{
		"slug":                "engineering",
		"name":                "Engineering",
		"data_classification": "confidential_local",
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create eng group = %d: %s", resp.StatusCode, string(raw))
	}

	// Provision all roles
	_, _, salesAdminTok, _ := env.inviteAndJoin(ownerTok, "sales-head@acme.test", "Sales Head", "group_admin", []string{"sales"}, nil)
	engMemberID, _, engMemberTok, _ := env.inviteAndJoin(ownerTok, "eng@acme.test", "Eng Member", "member", []string{"engineering"}, nil)
	_, _, guestTok, _ := env.inviteAndJoin(ownerTok, "guest@external.test", "External Guest", "external_guest", nil, nil)

	// RBAC negative matrix
	// 1. sales group_admin CANNOT mutate engineering policy or members or org policy (403)
	resp, _ = env.do("PUT", "/v1/policies/org", salesAdminTok, map[string]any{"data_classification": "internal"}, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("group_admin org policy = %d, want 403", resp.StatusCode)
	}
	resp, _ = env.do("PUT", "/v1/groups/engineering/policy", salesAdminTok, map[string]any{"rules": []any{}}, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("sales group_admin eng policy = %d, want 403", resp.StatusCode)
	}
	resp, _ = env.do("POST", "/v1/groups/engineering/members", salesAdminTok, map[string]any{"user_id": engMemberID, "is_group_admin": false}, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("sales group_admin eng members = %d, want 403", resp.StatusCode)
	}
	// 2. member CANNOT publish policy or skills (403)
	resp, _ = env.do("PUT", "/v1/groups/engineering/policy", engMemberTok, map[string]any{"rules": []any{}}, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("member group policy = %d, want 403", resp.StatusCode)
	}
	// 3. external_guest CANNOT list directory, groups, skills, bundle (403)
	for _, ep := range []string{"/v1/users", "/v1/groups", "/v1/skills", "/v1/bundle", "/v1/audit", "/v1/audit/verify"} {
		resp, _ = env.do("GET", ep, guestTok, nil, nil)
		if resp.StatusCode != http.StatusForbidden {
			t.Fatalf("external_guest GET %s = %d, want 403", ep, resp.StatusCode)
		}
	}

	// Org policy update
	resp, raw = env.do("PUT", "/v1/policies/org", ownerTok, map[string]any{
		"rules": []map[string]any{
			{"id": "no-external-email", "text": "Approval required before external email", "enforcement": "approval_required"},
		},
		"denied_tools":        []string{"shell_raw"},
		"denied_domains":      []string{"pastebin.com"},
		"data_classification": "internal",
		"require_local_stt":   false,
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("put org policy = %d: %s", resp.StatusCode, string(raw))
	}

	// sales group_admin CAN update sales policy, but CANNOT weaken org classification ("public" < "internal")
	resp, _ = env.do("PUT", "/v1/groups/sales/policy", salesAdminTok, map[string]any{
		"data_classification": "public",
	}, nil)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("weakening classification = %d, want 400", resp.StatusCode)
	}
	resp, raw = env.do("PUT", "/v1/groups/sales/policy", salesAdminTok, map[string]any{
		"rules": []map[string]any{
			{"id": "sales-crm", "text": "Log deals in CRM", "enforcement": "instruction"},
		},
		"skills": []string{"sales-rfp"},
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("sales group_admin update sales policy = %d: %s", resp.StatusCode, string(raw))
	}

	// Skills: SHA-256 mismatch rejected (400), valid accepted (201)
	skillContent := "# Sales RFP Skill\nAlways include pricing disclaimer."
	resp, _ = env.do("POST", "/v1/skills", salesAdminTok, map[string]any{
		"name":    "sales-rfp",
		"version": "1.0.0",
		"scope":   "group:sales",
		"content": skillContent,
		"sha256":  "0000000000000000000000000000000000000000000000000000000000000000",
	}, nil)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("bad sha256 skill = %d, want 400", resp.StatusCode)
	}
	resp, raw = env.do("POST", "/v1/skills", salesAdminTok, map[string]any{
		"name":    "sales-rfp",
		"version": "1.0.0",
		"scope":   "group:sales",
		"content": skillContent,
		"sha256":  db.SHA256Hex([]byte(skillContent)),
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("valid skill publish = %d: %s", resp.StatusCode, string(raw))
	}

	// GET /v1/bundle for engineering member: verify Ed25519 signature, confidential_local, require_local_stt, ETag/304
	resp, raw = env.do("GET", "/v1/bundle", engMemberTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("get bundle = %d: %s", resp.StatusCode, string(raw))
	}
	etag := resp.Header.Get("ETag")
	if etag == "" {
		t.Fatalf("missing ETag header on /v1/bundle")
	}

	// Verify Ed25519 signature independently using /healthz public_key!
	_, healthRaw := env.do("GET", "/healthz", "", nil, nil)
	pubB64 := decodeMap(t, healthRaw)["public_key"].(string)
	pubBytes, _ := base64.StdEncoding.DecodeString(pubB64)

	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var bundleMap map[string]any
	if err := dec.Decode(&bundleMap); err != nil {
		t.Fatalf("decode bundle: %v", err)
	}
	sigB64 := bundleMap["signature"].(string)
	delete(bundleMap, "signature")
	canonical, err := json.Marshal(bundleMap)
	if err != nil {
		t.Fatalf("canonical marshal: %v", err)
	}
	sigBytes, _ := base64.StdEncoding.DecodeString(sigB64)
	if !ed25519.Verify(ed25519.PublicKey(pubBytes), canonical, sigBytes) {
		t.Fatalf("Ed25519 bundle signature verification FAILED")
	}
	if bundleMap["effective_classification"] != "confidential_local" {
		t.Fatalf("effective_classification = %v, want confidential_local", bundleMap["effective_classification"])
	}
	if bundleMap["require_local_stt"] != true {
		t.Fatalf("require_local_stt = %v, want true", bundleMap["require_local_stt"])
	}

	// If-None-Match -> 304 Not Modified
	resp, _ = env.do("GET", "/v1/bundle", engMemberTok, nil, map[string]string{"If-None-Match": etag})
	if resp.StatusCode != http.StatusNotModified {
		t.Fatalf("bundle If-None-Match = %d, want 304", resp.StatusCode)
	}

	// Section 5: Shared Artifacts Library ACL isolation & search
	resp, raw = env.do("POST", "/v1/artifacts", salesAdminTok, map[string]any{
		"title":        "Q4 Sales Pipeline",
		"summary":      "Confidential pipeline numbers",
		"content_type": "text/markdown",
		"content":      "# Pipeline\n$10M ARR",
		"scope":        "group:sales",
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create sales artifact = %d: %s", resp.StatusCode, string(raw))
	}
	salesArtID := decodeMap(t, raw)["artifact_id"].(string)

	resp, raw = env.do("POST", "/v1/artifacts", ownerTok, map[string]any{
		"title":        "Company Handbook",
		"summary":      "All-hands engineering and sales handbook",
		"content_type": "text/markdown",
		"content":      "Welcome to Acme",
		"scope":        "org",
	}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create org artifact = %d", resp.StatusCode)
	}
	orgArtID := decodeMap(t, raw)["artifact_id"].(string)

	// Engineering member CANNOT see group:sales artifact in list or GET (403)
	resp, raw = env.do("GET", "/v1/artifacts?q=Pipeline", engMemberTok, nil, nil)
	if resp.StatusCode != http.StatusOK || len(decodeMap(t, raw)["artifacts"].([]any)) != 0 {
		t.Fatalf("eng member should not see sales artifact: %s", string(raw))
	}
	resp, _ = env.do("GET", "/v1/artifacts/"+salesArtID, engMemberTok, nil, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("eng member GET sales artifact = %d, want 403", resp.StatusCode)
	}
	// Engineering member CAN search and read org artifact
	resp, raw = env.do("GET", "/v1/artifacts?scope=org&q=Handbook", engMemberTok, nil, nil)
	if resp.StatusCode != http.StatusOK || len(decodeMap(t, raw)["artifacts"].([]any)) != 1 {
		t.Fatalf("eng member search org artifact failed: %s", string(raw))
	}
	// External guest CANNOT see org artifact (403)
	resp, _ = env.do("GET", "/v1/artifacts/"+orgArtID, guestTok, nil, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("external_guest GET org artifact = %d, want 403", resp.StatusCode)
	}

	// Section 8: Immutable Audit Log & SHA-256 Hash Chain Verification
	resp, _ = env.do("GET", "/v1/audit", engMemberTok, nil, nil)
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("member GET /v1/audit = %d, want 403", resp.StatusCode)
	}
	resp, raw = env.do("GET", "/v1/audit?since_ms=0&limit=100", ownerTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("owner GET /v1/audit = %d: %s", resp.StatusCode, string(raw))
	}
	entries := decodeMap(t, raw)["entries"].([]any)
	if len(entries) < 5 {
		t.Fatalf("expected >= 5 audit entries, got %d", len(entries))
	}
	resp, raw = env.do("GET", "/v1/audit/verify", ownerTok, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /v1/audit/verify = %d: %s", resp.StatusCode, string(raw))
	}
	verifyRes := decodeMap(t, raw)
	if verifyRes["ok"] != true || int(verifyRes["checked"].(float64)) != len(entries) {
		t.Fatalf("unexpected verify result: %s", string(raw))
	}

	// Tamper with audit_log and verify tamper detection triggers
	if _, err := env.store.DB().Exec(`UPDATE audit_log SET action = 'tampered' WHERE seq = 1`); err != nil {
		t.Fatalf("tamper audit_log: %v", err)
	}
	resp, raw = env.do("GET", "/v1/audit/verify", ownerTok, nil, nil)
	if decodeMap(t, raw)["ok"] != false {
		t.Fatalf("expected audit verify ok=false after tamper, got: %s", string(raw))
	}
}
