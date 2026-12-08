package server

import (
	"net/http"

	"github.com/Maxteabag/pod/org-go/internal/artifacts"
	"github.com/Maxteabag/pod/org-go/internal/audit"
	"github.com/Maxteabag/pod/org-go/internal/auth"
	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/httpx"
	"github.com/Maxteabag/pod/org-go/internal/policy"
	"github.com/Maxteabag/pod/org-go/internal/rbac"
)

// RouteRegistrar is implemented by feature packages (mcp, rooms, agents) to mount their routes.
type RouteRegistrar func(mux *http.ServeMux, authSvc *auth.Service, store *db.Store, auditLog *audit.Logger)

// App holds all wired HTTP handlers and services for pod-org-host.
type App struct {
	Store     *db.Store
	Audit     *audit.Logger
	Auth      *auth.Service
	RBAC      *rbac.Handler
	Policy    *policy.Handler
	Artifacts *artifacts.Handler
	Mux       *http.ServeMux
}

// New constructs the pod-org-host HTTP router and registers core routes plus any extra feature registrars.
func New(store *db.Store, extra ...RouteRegistrar) *App {
	auditLog := audit.New(store)
	authSvc := auth.New(store, auditLog)
	rbacHandler := rbac.New(store, auditLog)
	policyHandler := policy.New(store, auditLog)
	artifactsHandler := artifacts.New(store, auditLog)

	mux := http.NewServeMux()
	app := &App{
		Store:     store,
		Audit:     auditLog,
		Auth:      authSvc,
		RBAC:      rbacHandler,
		Policy:    policyHandler,
		Artifacts: artifactsHandler,
		Mux:       mux,
	}

	mux.HandleFunc("GET /healthz", app.handleHealthz)
	authSvc.RegisterRoutes(mux)
	rbacHandler.RegisterRoutes(mux, authSvc)
	policyHandler.RegisterRoutes(mux, authSvc)
	artifactsHandler.RegisterRoutes(mux, authSvc)
	auditLog.RegisterRoutes(mux, authSvc.RequireOrgAdmin)

	for _, reg := range extra {
		if reg != nil {
			reg(mux, authSvc, store, auditLog)
		}
	}

	return app
}

// Handler returns the root http.Handler for the server.
func (a *App) Handler() http.Handler {
	return a.Mux
}

func (a *App) handleHealthz(w http.ResponseWriter, r *http.Request) {
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":         true,
		"org_id":     a.Store.OrgID,
		"org_name":   a.Store.OrgName,
		"public_key": a.Store.PubKeyB64,
		"version":    "1",
	})
}
