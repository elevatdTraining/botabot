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
	if status, _ := Check("/v1/models", "", []byte(`anything`)); status != 200 {
		t.Fatalf("other path: got %d, want 200", status)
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
