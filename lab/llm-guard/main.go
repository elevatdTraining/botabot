// llm-guard: agentgateway's external authorization for the `llm` gateway. agentgateway forwards
// each model request (path, headers, body) here before sending it to Anthropic; a 200 lets it
// through, anything else is refused with this service's answer. It refuses requests that declare
// Anthropic's server-side tools (web search, web fetch, code execution), which would run outside
// the sandbox and the gateway, and requests whose body it can't read. See guard.go and
// lab/cluster/llm-guard.yaml.
package main

import (
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"os"
	"strings"
)

// Anthropic's own request limit is 32 MB; agentgateway refuses anything over forwardBody.maxSize.
const maxBody = 33 << 20

func handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(http.StatusOK) })
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(io.LimitReader(r.Body, maxBody))
		status, msg := 400, "refused: request body could not be checked"
		if err == nil {
			status, msg = Check(r.URL.Path, r.Header.Get("Content-Encoding"), body)
		}
		if status == http.StatusOK {
			if r.URL.Path == "/v1/messages" {
				if names, group := OfferedTools(body); names != nil {
					slog.Info(group+" tools offered", "tools", strings.Join(names, ","), "client", r.Header.Get("X-Forwarded-For"))
				}
			}
			w.WriteHeader(http.StatusOK)
			return
		}
		slog.Warn("refused", "path", r.URL.Path, "status", status, "reason", msg,
			"client", r.Header.Get("X-Forwarded-For"), "remote", r.RemoteAddr)
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(status)
		kind := "permission_error"
		if status == http.StatusBadRequest {
			kind = "invalid_request_error"
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"type":  "error",
			"error": map[string]string{"type": kind, "message": msg},
		})
	})
	return mux
}

func main() {
	slog.SetDefault(slog.New(slog.NewJSONHandler(os.Stdout, nil)))
	addr := ":8080"
	slog.Info("llm-guard listening", "addr", addr)
	if err := http.ListenAndServe(addr, handler()); err != nil {
		slog.Error("server", "err", err)
		os.Exit(1)
	}
}
