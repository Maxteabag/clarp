package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	"github.com/Maxteabag/pod/org-go/internal/db"
	"github.com/Maxteabag/pod/org-go/internal/server"
)

const binaryVersion = "pod-org-host 1.0.0"

func main() {
	if len(os.Args) >= 2 && (os.Args[1] == "--version" || os.Args[1] == "-version" || os.Args[1] == "version") {
		fmt.Println(binaryVersion)
		os.Exit(0)
	}

	if len(os.Args) < 2 || os.Args[1] != "serve" {
		fmt.Fprintf(os.Stderr, "Usage:\n  pod-org-host --version\n  pod-org-host serve --data <DIR> --listen <HOST:PORT> [--org-name <NAME>] [--bootstrap-token <TOKEN>]\n")
		os.Exit(2)
	}

	fs := flag.NewFlagSet("serve", flag.ExitOnError)
	dataDir := fs.String("data", "./org-data", "Data directory for org.db and org.key")
	listenAddr := fs.String("listen", "127.0.0.1:8787", "HTTP listen address (HOST:PORT)")
	orgName := fs.String("org-name", "", "Organization display name")
	bootstrapToken := fs.String("bootstrap-token", "", "Deterministic bootstrap owner token (first boot only)")
	_ = fs.Parse(os.Args[2:])

	store, err := db.Open(*dataDir, *orgName)
	if err != nil {
		log.Fatalf("open store: %v", err)
	}
	defer store.Close()

	tok, needsBootstrap, err := store.EnsureBootstrapToken(*bootstrapToken)
	if err != nil {
		log.Fatalf("ensure bootstrap token: %v", err)
	}
	if needsBootstrap {
		fmt.Printf("BOOTSTRAP_TOKEN=%s\n", tok)
		log.Printf("pod-org-host initial bootstrap token (first owner only): %s", tok)
	}

	app := server.New(store)
	httpSrv := &http.Server{
		Addr:              *listenAddr,
		Handler:           app.Handler(),
		ReadHeaderTimeout: 15 * time.Second,
	}

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	go func() {
		<-ctx.Done()
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = httpSrv.Shutdown(shutdownCtx)
	}()

	log.Printf("pod-org-host listening on %s (org_id=%s org_name=%q)", *listenAddr, store.OrgID, store.OrgName)
	if err := httpSrv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
		log.Fatalf("http server error: %v", err)
	}
}
