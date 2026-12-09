package main

import (
	"encoding/json"
	"fmt"
	"strings"
)

// Anthropic runs these tools on its own side: web search and web fetch reach the internet, and
// code execution runs code, all outside the sandbox and the gateway. Their `type` carries a
// version suffix (web_search_20260318), so match on the prefix. A tool the agent defines itself
// has no type (or "custom") and runs in the sandbox, whatever its name.
var serverToolPrefixes = []string{"web_search_", "web_fetch_", "code_execution_"}

// ServerTools returns the type of every Anthropic server-side tool the request declares, in order.
func ServerTools(body []byte) ([]string, error) {
	var req struct {
		Tools []struct {
			Type string `json:"type"`
		} `json:"tools"`
	}
	if err := json.Unmarshal(body, &req); err != nil {
		return nil, err
	}
	var found []string
	for _, t := range req.Tools {
		for _, p := range serverToolPrefixes {
			if strings.HasPrefix(t.Type, p) {
				found = append(found, t.Type)
				break
			}
		}
	}
	return found, nil
}

// Check decides one model request: 200 lets it through. Requests to the messages endpoints are
// read; one that can't be read is refused rather than passed unchecked.
func Check(path, contentEncoding string, body []byte) (int, string) {
	if path != "/v1/messages" && path != "/v1/messages/count_tokens" {
		return 200, ""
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
