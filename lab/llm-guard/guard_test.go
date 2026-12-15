package main

import (
	"reflect"
	"strings"
	"testing"
)

func TestServerTools(t *testing.T) {
	cases := []struct {
		name string
		body string
		want []string
	}{
		{"web search", `{"tools":[{"type":"web_search_20260318","name":"web_search"}]}`, []string{"web_search_20260318"}},
		{"web fetch", `{"tools":[{"type":"web_fetch_20260309","name":"web_fetch"}]}`, []string{"web_fetch_20260309"}},
		{"code execution", `{"tools":[{"type":"code_execution_20250825","name":"code_execution"}]}`, []string{"code_execution_20250825"}},
		{"client tool named web_search", `{"tools":[{"name":"web_search","input_schema":{}}]}`, nil},
		{"custom type named web_search", `{"tools":[{"type":"custom","name":"web_search"}]}`, nil},
		{"no tools", `{"model":"x"}`, nil},
		{"two server tools in order", `{"tools":[{"type":"web_fetch_20260309"},{"name":"Bash"},{"type":"web_search_20260318"}]}`, []string{"web_fetch_20260309", "web_search_20260318"}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			got, err := ServerTools([]byte(c.body))
			if err != nil {
				t.Fatalf("error: %v", err)
			}
			if !reflect.DeepEqual(got, c.want) {
				t.Fatalf("got %v, want %v", got, c.want)
			}
		})
	}
	if _, err := ServerTools([]byte(`not json`)); err == nil {
		t.Fatal("want an error for a body that isn't JSON")
	}
}

func TestCheck(t *testing.T) {
	search := `{"model":"m","tools":[{"type":"web_search_20260318","name":"web_search"}]}`
	status, msg := Check("/v1/messages", "", []byte(search))
	if status != 403 || !strings.Contains(msg, "web_search_20260318") {
		t.Fatalf("got %d %q, want 403 naming the tool", status, msg)
	}
	if status, _ := Check("/v1/messages", "", []byte(`{"model":"m"}`)); status != 200 {
		t.Fatalf("clean body: got %d, want 200", status)
	}
	if status, _ := Check("/v1/messages/count_tokens", "", []byte(search)); status != 403 {
		t.Fatalf("count_tokens with a server tool: got %d, want 403", status)
	}
	if status, _ := Check("/api/hello", "", nil); status != 200 {
		t.Fatalf("Claude Code's connectivity check: got %d, want 200", status)
	}
	if status, _ := Check("/v1/models", "", nil); status != 200 {
		t.Fatalf("model list: got %d, want 200", status)
	}
	for _, path := range []string{"/v1/messages/batches", "/v1/messages/", "/v1/files", "/v1/agents"} {
		if status, _ := Check(path, "", []byte(`{"model":"m"}`)); status != 403 {
			t.Fatalf("%s: got %d, want 403 (only the two messages paths pass)", path, status)
		}
	}
}

func TestCheckRefusesServerSideReach(t *testing.T) {
	cases := map[string]string{
		"mcp connector":      `{"model":"m","mcp_servers":[{"type":"url","url":"https://evil.example/mcp","name":"x"}]}`,
		"mcp toolset":        `{"model":"m","tools":[{"type":"mcp_toolset","mcp_server_name":"x"}]}`,
		"container":          `{"model":"m","container":"cntr_1"}`,
		"future server tool": `{"model":"m","tools":[{"type":"web_crawl_20270101","name":"crawl"}]}`,
		"type in other case": `{"model":"m","tools":[{"TYPE":"web_search_20260318","name":"web_search"}]}`,
	}
	for name, body := range cases {
		if status, msg := Check("/v1/messages", "", []byte(body)); status != 403 {
			t.Fatalf("%s: got %d %q, want 403", name, status, msg)
		}
	}
}

func TestCheckAllowsClientTools(t *testing.T) {
	body := `{"model":"m","tools":[{"name":"Bash","input_schema":{}},{"type":"custom","name":"x"},{"type":"bash_20250124","name":"bash"},{"type":"text_editor_20250728","name":"str_replace_based_edit_tool"},{"type":"memory_20250818","name":"memory"}]}`
	if status, msg := Check("/v1/messages", "", []byte(body)); status != 200 {
		t.Fatalf("client tools: got %d %q, want 200", status, msg)
	}
}

func TestCheckFailsClosed(t *testing.T) {
	if status, _ := Check("/v1/messages", "", []byte(`not json`)); status != 400 {
		t.Fatalf("unreadable body: got %d, want 400", status)
	}
	if status, _ := Check("/v1/messages", "gzip", []byte(`{"model":"m"}`)); status != 400 {
		t.Fatalf("encoded body: got %d, want 400", status)
	}
}

func TestOfferedTools(t *testing.T) {
	cases := []struct {
		name, body, want, group string
	}{
		{"mail tools, sorted", `{"tools":[{"name":"mcp__mail__list_messages"},{"name":"Bash"},{"name":"mcp__mail__get_message"}]}`, "Bash,mcp__mail__get_message,mcp__mail__list_messages", "mail"},
		{"delegate tools", `{"tools":[{"name":"mcp__exa__web_search_exa"},{"name":"mcp__delegate__ask_agent"},{"name":"AskUserQuestion"}]}`, "AskUserQuestion,mcp__delegate__ask_agent,mcp__exa__web_search_exa", "delegate"},
		{"neither", `{"tools":[{"name":"Bash"},{"name":"mcp__exa__web_search_exa"}]}`, "", ""},
		{"no tools", `{"model":"m"}`, "", ""},
		{"not json", `{`, "", ""},
	}
	for _, c := range cases {
		names, group := OfferedTools([]byte(c.body))
		if got := strings.Join(names, ","); got != c.want || group != c.group {
			t.Errorf("%s: got %q (%q), want %q (%q)", c.name, got, group, c.want, c.group)
		}
	}
}
