// git-broker lets coding agents use git and GitHub as the person they work for, never as
// themselves, without ever holding that person's credentials.
//
// The rule it enforces: an agent never acts beyond what its person could do, never takes credit
// as itself, and reaches GitHub only through this controlled, logged path.
//
//   - Sandboxes reach it only through agentgateway's `git` gateway. Substrate's egress adds the
//     calling session's signed token (audience kagent-agent-info) in X-Botabot-Actor, outside the
//     sandbox. kagent's AgentIdentityService verifies it and names the session; the session's
//     creator comes from kagent's session list, read as the broker's own service account.
//   - It then calls GitHub with that person's own GitHub user token (a GitHub App user access
//     token), so GitHub enforces exactly what the person may do. Unlinked people get nothing:
//     there is no fallback to the App's own identity.
//   - People link GitHub from Botabot (Entra sign-in, through the `kagent` gateway): the broker
//     runs GitHub's device flow itself, so the token goes from GitHub straight here.
//   - Writes are narrowed further: pushes only update or create branches, never the default
//     branch, tags, or deletions; the API allows only reading a repository and its pull
//     requests, and opening one. Every request is logged with person, session and agent.
package main

import (
	"context"
	"encoding/json"
	"log/slog"
	"net/http"
	"os"
	"strings"
	"time"
)

type Broker struct {
	kagentURL string
	// Configured organizations by lowercase name: each has its own GitHub App.
	orgs    map[string]*Org
	store   *Store
	owners  *ownerCache
	entra   *EntraVerifier
	links   *linkTable
	needs   *needTable
	http    *http.Client
	log     *slog.Logger
	actorHd string
	saToken string // the broker's own kagent credential (audience kagent-invocation)
	issuer  string // Entra issuer: sessions count only if their creator signed in with it
	// Where GitHub sends the browser after sign-in (registered as the App's callback URL).
	callback string
	// ms-broker's confirmation check for pushes and pull requests; empty disables it.
	taintURL  string
	taintHTTP *http.Client
}

type Org struct {
	Name         string // canonical case, e.g. elevatdTraining
	ClientID     string
	ClientSecret string
}

func main() {
	log := slog.New(slog.NewJSONHandler(os.Stdout, nil))
	b := &Broker{
		kagentURL: env("KAGENT_URL", "http://kagent-controller.kagent.svc.cluster.local:8083"),
		orgs:      loadOrgs(env("APPS_DIR", "/etc/git-broker/apps"), log),
		owners:    newOwnerCache(),
		links:     newLinkTable(),
		needs:     newNeedTable(),
		http:      &http.Client{Timeout: 5 * time.Minute},
		log:       log,
		actorHd:   env("ACTOR_HEADER", "X-Botabot-Actor"),
		saToken:   env("KAGENT_TOKEN_FILE", "/var/run/secrets/kagent/token"),
		issuer:    os.Getenv("ENTRA_ISSUER"),
		callback:  os.Getenv("CALLBACK_URL"),
		taintURL:  strings.TrimRight(os.Getenv("TAINT_CHECK_URL"), "/"),
		taintHTTP: &http.Client{Timeout: 10 * time.Second},
	}
	store, err := NewStore(env("STORE_NAMESPACE", ""))
	if err != nil {
		log.Error("token store", "error", err)
		os.Exit(1)
	}
	b.store = store
	b.entra, err = NewEntraVerifier(context.Background(), os.Getenv("ENTRA_ISSUER"), os.Getenv("ENTRA_JWKS_URI"), os.Getenv("ENTRA_AUDIENCE"), os.Getenv("PERSON_CLIENTS"))
	if err != nil {
		log.Error("entra verifier", "error", err)
		os.Exit(1)
	}

	mux := http.NewServeMux()
	// Person-facing, through the Entra-protected kagent gateway.
	mux.HandleFunc("GET /github/status", b.handleStatus)
	mux.HandleFunc("POST /github/link/{org}", b.handleLinkStart)
	mux.HandleFunc("POST /github/link/{org}/web", b.handleLinkWeb)
	mux.HandleFunc("POST /github/link/{org}/poll", b.handleLinkPoll)
	// GitHub's redirect: no Entra token (a browser redirect has none); guarded by single-use state.
	mux.HandleFunc("GET /github/callback", b.handleCallback)
	mux.HandleFunc("POST /github/unlink/{org}", b.handleUnlink)
	// Sandbox-facing, through the git gateway.
	mux.HandleFunc("GET /whoami", b.handleWhoami)
	mux.HandleFunc("/api/", b.handleAPI)
	mux.HandleFunc("/", b.handleGit)
	mux.HandleFunc("GET /healthz", func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(204) })

	names := make([]string, 0, len(b.orgs))
	for _, o := range b.orgs {
		names = append(names, o.Name)
	}
	log.Info("git-broker listening", "addr", ":8080", "orgs", names)
	srv := &http.Server{Addr: ":8080", Handler: mux, ReadHeaderTimeout: 10 * time.Second}
	if err := srv.ListenAndServe(); err != nil {
		log.Error("serve", "error", err)
		os.Exit(1)
	}
}

func env(k, def string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return def
}

// loadOrgs reads one folder per organization: <dir>/<org>/{client-id,client-secret}.
func loadOrgs(dir string, log *slog.Logger) map[string]*Org {
	orgs := map[string]*Org{}
	entries, err := os.ReadDir(dir)
	if err != nil {
		log.Warn("no GitHub Apps configured", "dir", dir, "error", err)
		return orgs
	}
	for _, e := range entries {
		if !e.IsDir() || strings.HasPrefix(e.Name(), ".") {
			continue
		}
		read := func(f string) string {
			b, _ := os.ReadFile(dir + "/" + e.Name() + "/" + f)
			return strings.TrimSpace(string(b))
		}
		o := &Org{Name: e.Name(), ClientID: read("client-id"), ClientSecret: read("client-secret")}
		if o.ClientID == "" || o.ClientSecret == "" {
			log.Warn("GitHub App incomplete; organization disabled", "org", o.Name)
			continue
		}
		orgs[strings.ToLower(o.Name)] = o
	}
	return orgs
}

func (b *Broker) org(name string) *Org { return b.orgs[strings.ToLower(name)] }

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

// deny answers in a way git shows the person: plain text, one line.
func deny(w http.ResponseWriter, status int, msg string) {
	w.Header().Set("Content-Type", "text/plain; charset=utf-8")
	w.WriteHeader(status)
	_, _ = w.Write([]byte("git-broker: " + msg + "\n"))
}

// audit records one decision: every sandbox request ends in exactly one audit line.
func (b *Broker) audit(r *http.Request, o *Owner, fields ...any) {
	base := []any{"audit", true, "method", r.Method, "path", r.URL.Path}
	if o != nil {
		base = append(base, "person", o.Creator, "session", o.Session, "agent", o.Agent)
	}
	b.log.Info("request", append(base, fields...)...)
}
