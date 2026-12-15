package main

import (
	"encoding/json"
	"fmt"
	"sort"
	"strings"
)

// A request may only use tools that run in the sandbox: ones the agent defines itself (no type,
// or "custom"), and Anthropic's client-side tool types, which describe a tool the client runs.
// Every other type is one Anthropic runs on its own side (web search, web fetch, code execution,
// MCP toolsets, whatever comes next), reaching past the sandbox and the gateway, so it's refused.
// Types carry a version suffix (bash_20250124), so match on the prefix.
var clientToolPrefixes = []string{"bash_", "text_editor_", "computer_", "memory_"}

// Request fields that make Anthropic reach out on its own: the MCP connector connects to any URL
// it's given, and a container runs code on Anthropic's side.
var serverSideFields = []string{"mcp_servers", "container"}

func clientTool(typ string) bool {
	if typ == "" || typ == "custom" {
		return true
	}
	for _, p := range clientToolPrefixes {
		if strings.HasPrefix(typ, p) {
			return true
		}
	}
	return false
}

// ServerTools returns everything in the request that would run on Anthropic's side, in order:
// server-side fields by name, then tool types. Keys are matched exactly, as Anthropic reads them
// (Go's own JSON decoding would also accept "TYPE" for "type").
func ServerTools(body []byte) ([]string, error) {
	var req map[string]json.RawMessage
	if err := json.Unmarshal(body, &req); err != nil {
		return nil, err
	}
	var found []string
	for _, f := range serverSideFields {
		if v, ok := req[f]; ok && string(v) != "null" {
			found = append(found, f)
		}
	}
	var tools []map[string]json.RawMessage
	if raw, ok := req["tools"]; ok && string(raw) != "null" {
		if err := json.Unmarshal(raw, &tools); err != nil {
			return nil, err
		}
	}
	for _, t := range tools {
		var typ string
		if raw, ok := t["type"]; ok {
			if err := json.Unmarshal(raw, &typ); err != nil {
				return nil, err
			}
		}
		for k, raw := range t {
			// A type key in another case is a different key to Anthropic, but say what it holds.
			if k != "type" && strings.EqualFold(k, "type") {
				var other string
				_ = json.Unmarshal(raw, &other)
				found = append(found, other)
			}
		}
		if !clientTool(typ) {
			found = append(found, typ)
		}
	}
	return found, nil
}

// Check decides one model request: 200 lets it through. Only the messages endpoints and the model
// list (and Claude Code's connectivity check) pass; the messages bodies are read, and one that can't be read is refused rather than
// passed unchecked. Every other path (batches, files, agents, …) is refused.
func Check(path, contentEncoding string, body []byte) (int, string) {
	switch {
	// Claude Code's connectivity check, and the model list: no body, nothing runs.
	case path == "/api/hello" || path == "/v1/models" || strings.HasPrefix(path, "/v1/models/"):
		return 200, ""
	case path == "/v1/messages" || path == "/v1/messages/count_tokens":
	default:
		return 403, fmt.Sprintf("refused: %s is not allowed through this gateway", path)
	}
	if contentEncoding != "" && contentEncoding != "identity" {
		return 400, "refused: request body could not be checked"
	}
	types, err := ServerTools(body)
	if err != nil {
		return 400, "refused: request body could not be checked"
	}
	if len(types) > 0 {
		return 403, fmt.Sprintf("refused: server-side tools are not allowed through this gateway: %s", strings.Join(types, ", "))
	}
	return 200, ""
}

// MailToolNames returns every tool name a request offers the model, sorted, when it offers one of
// the mail tools (mcp__mail__…); otherwise nil. Only the mail agents (kagent/mail, kagent/mail-probe)
// have those, so the log line it feeds shows exactly which tools a live mail session exposed
// (lab/isolation.sh, mail_no_shell). Names only: never a description, schema or message.
func MailToolNames(body []byte) []string {
	var req struct {
		Tools []struct {
			Name string `json:"name"`
		} `json:"tools"`
	}
	if json.Unmarshal(body, &req) != nil {
		return nil
	}
	names := make([]string, 0, len(req.Tools))
	mail := false
	for _, t := range req.Tools {
		names = append(names, t.Name)
		mail = mail || strings.HasPrefix(t.Name, "mcp__mail__")
	}
	if !mail {
		return nil
	}
	sort.Strings(names)
	return names
}
