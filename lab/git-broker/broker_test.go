package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
	"time"

	"google.golang.org/protobuf/encoding/protowire"
)

func pkt(s string) string { return fmt.Sprintf("%04x%s", len(s)+4, s) }

func pushBody(cmds ...string) string {
	var b strings.Builder
	for i, c := range cmds {
		if i == 0 {
			c += "\x00report-status side-band-64k"
		}
		b.WriteString(pkt(c + "\n"))
	}
	b.WriteString("0000PACK-DATA")
	return b.String()
}

func TestCheckPush(t *testing.T) {
	b := &Broker{}
	defaults.Store("elevatdtraining/drpepper", cachedDefault{"main", time.Now()})
	old, nu := strings.Repeat("a", 40), strings.Repeat("b", 40)
	cases := []struct {
		name, body, err string
	}{
		{"new branch", pushBody(zeroID + " " + nu + " refs/heads/feature/groups"), ""},
		{"update branch", pushBody(old + " " + nu + " refs/heads/feature/groups"), ""},
		{"default branch", pushBody(old + " " + nu + " refs/heads/main"), "default branch"},
		{"delete", pushBody(old + " " + zeroID + " refs/heads/feature/groups"), "deleting"},
		{"tag", pushBody(zeroID + " " + nu + " refs/tags/v1"), "only branches"},
		{"second command bad", pushBody(zeroID+" "+nu+" refs/heads/a", old+" "+nu+" refs/heads/main"), "default branch"},
	}
	for _, c := range cases {
		r := httptest.NewRequest("POST", "/elevatdTraining/drpepper.git/git-receive-pack", strings.NewReader(c.body))
		out, _, _, err := b.checkPush(r, &Link{}, "elevatdTraining", "drpepper")
		if c.err == "" {
			if err != nil {
				t.Fatalf("%s: %v", c.name, err)
			}
			sent, _ := io.ReadAll(out)
			if string(sent) != c.body {
				t.Fatalf("%s: body changed in transit", c.name)
			}
		} else if err == nil || !strings.Contains(err.Error(), c.err) {
			t.Fatalf("%s: want %q, got %v", c.name, c.err, err)
		}
	}
}

func TestTokenExpiry(t *testing.T) {
	payload := base64.RawURLEncoding.EncodeToString([]byte(`{"exp":` + fmt.Sprint(time.Now().Add(time.Hour).Unix()) + `}`))
	exp, err := tokenExpiry("x." + payload + ".y")
	if err != nil || time.Until(exp) > 5*time.Minute+time.Second {
		t.Fatalf("cache lifetime not capped: %v %v", exp, err)
	}
	if _, err := tokenExpiry("not-a-jwt"); err == nil {
		t.Fatal("accepted a non-JWT")
	}
}

func TestOwnerLookup(t *testing.T) {
	str := func(b []byte, n protowire.Number, v string) []byte {
		return protowire.AppendString(protowire.AppendTag(b, n, protowire.BytesType), v)
	}
	msg := func(b []byte, n protowire.Number, v []byte) []byte {
		return protowire.AppendBytes(protowire.AppendTag(b, n, protowire.BytesType), v)
	}
	frame := func(m []byte) []byte {
		h := make([]byte, 5)
		binary.BigEndian.PutUint32(h[1:], uint32(len(m)))
		out := append(h, m...)
		trailer := []byte("grpc-status: 0\r\n")
		t := make([]byte, 5)
		t[0] = 0x80
		binary.BigEndian.PutUint32(t[1:], uint32(len(trailer)))
		return append(append(out, t...), trailer...)
	}
	identity := msg(nil, 1, str(str(nil, 1, "kagent"), 2, "coder"))
	identity = str(identity, 2, "s2")
	page1 := msg(nil, 1, str(str(nil, 1, "s1"), 2, "someone-else"))
	page1 = msg(page1, 2, str(nil, 1, "next"))
	enc := base64.RawURLEncoding.EncodeToString
	page2 := msg(nil, 1, str(str(nil, 1, "s2"), 2, enc([]byte("trusted-proxy:https://issuer/v2.0"))+"."+enc([]byte("oid-123"))))

	tokenFile := t.TempDir() + "/token"
	_ = os.WriteFile(tokenFile, []byte("sa-token\n"), 0o600)
	var saw []string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		saw = append(saw, r.URL.Path+" "+r.Header.Get("Authorization"))
		body, _ := io.ReadAll(r.Body)
		switch {
		case strings.HasSuffix(r.URL.Path, "ResolveAgentIdentity"):
			_, _ = w.Write(frame(identity))
		case bytes.Contains(body, []byte("next")):
			_, _ = w.Write(frame(page2))
		default:
			_, _ = w.Write(frame(page1))
		}
	}))
	defer srv.Close()
	b := &Broker{kagentURL: srv.URL, http: srv.Client(), saToken: tokenFile, issuer: "https://issuer/v2.0"}
	o, err := b.getSession(httptest.NewRequest("GET", "/", nil), "actor-tok")
	if err != nil || o.Creator != "oid-123" || o.Agent != "kagent/coder" || o.Session != "s2" {
		t.Fatalf("got %+v %v", o, err)
	}
	if !strings.HasSuffix(saw[0], "Bearer actor-tok") || !strings.HasSuffix(saw[1], "Bearer sa-token") {
		t.Fatalf("wrong credentials: %v", saw)
	}
	// The second lookup of the same session uses the cache.
	n := len(saw)
	if _, err := b.creatorOf(httptest.NewRequest("GET", "/", nil), "s2", "kagent", "coder"); err != nil || len(saw) != n {
		t.Fatalf("creator not cached: %v", err)
	}
}

func TestPersonFromCreator(t *testing.T) {
	enc := base64.RawURLEncoding.EncodeToString
	ours := enc([]byte("trusted-proxy:https://issuer/v2.0")) + "." + enc([]byte("oid-1"))
	if oid, err := personFromCreator(ours, "https://issuer/v2.0"); err != nil || oid != "oid-1" {
		t.Fatalf("got %q %v", oid, err)
	}
	for _, bad := range []string{
		enc([]byte("trusted-proxy:https://elsewhere/v2.0")) + "." + enc([]byte("oid-1")),
		"system:serviceaccount:kagent:something",
		"plain-id",
	} {
		if _, err := personFromCreator(bad, "https://issuer/v2.0"); err == nil {
			t.Fatalf("accepted %q", bad)
		}
	}
}

func TestCallbackGuards(t *testing.T) {
	b := &Broker{links: newLinkTable(), orgs: map[string]*Org{"org": {Name: "org"}}, callback: "https://cb/github/callback"}
	b.links.m["id1"] = &pendingLink{person: "p", org: "org", state: "good", verifier: "v", expires: time.Now().Add(time.Minute)}
	b.links.m["old"] = &pendingLink{person: "p", org: "org", state: "stale", verifier: "v", expires: time.Now().Add(-time.Minute)}
	get := func(q string) int {
		w := httptest.NewRecorder()
		b.handleCallback(w, httptest.NewRequest("GET", "/github/callback?"+q, nil))
		return w.Code
	}
	if c := get("state=forged&code=x"); c != 400 {
		t.Fatalf("unknown state: %d", c)
	}
	if c := get("state=stale&code=x"); c != 400 {
		t.Fatalf("expired link: %d", c)
	}
	// The person declines at GitHub: recorded, and the state can't be used again.
	if c := get("state=good&error=access_denied"); c != 200 || b.links.m["id1"].outcome != "denied" {
		t.Fatalf("declined: %d %q", c, b.links.m["id1"].outcome)
	}
	if c := get("state=good&code=x"); c != 400 {
		t.Fatalf("state reused: %d", c)
	}
}

type roundTrip func(*http.Request) (*http.Response, error)

func (f roundTrip) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

// taintBroker is a Broker whose person is linked, whose session resolves from the cache, and
// whose GitHub calls are recorded instead of sent. check answers the ms-broker taint check.
func taintBroker(t *testing.T, check http.HandlerFunc) (*Broker, *[]string, *[]map[string]string) {
	t.Helper()
	link, _ := json.Marshal(&Link{Person: "p1", Org: "o", Login: "me", AccessToken: "gh-secret", Expires: time.Now().Add(time.Hour)})
	k8s := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{"data": map[string][]byte{"link": link}})
	}))
	t.Cleanup(k8s.Close)
	tokenFile := t.TempDir() + "/token"
	_ = os.WriteFile(tokenFile, []byte("sa"), 0o600)
	var upstream []string
	var asked []map[string]string
	b := &Broker{
		orgs:    map[string]*Org{"o": {Name: "o"}},
		owners:  newOwnerCache(),
		needs:   newNeedTable(),
		log:     slog.New(slog.NewTextHandler(io.Discard, nil)),
		actorHd: "X-Botabot-Actor",
		store:   &Store{ns: "ns", api: k8s.URL, http: k8s.Client(), tokenFile: tokenFile},
		http: &http.Client{Transport: roundTrip(func(r *http.Request) (*http.Response, error) {
			upstream = append(upstream, r.Method+" "+r.URL.Host+r.URL.Path)
			return &http.Response{StatusCode: 200, Body: io.NopCloser(strings.NewReader("ok")), Header: http.Header{}}, nil
		})},
	}
	sum := sha256.Sum256([]byte("a.b.c"))
	b.owners.m[hex.EncodeToString(sum[:])] = &Owner{Session: "s1", Creator: "p1", Agent: "kagent/coder", expires: time.Now().Add(time.Hour)}
	defaults.Store("o/r", cachedDefault{"main", time.Now()})
	if check != nil {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			var in map[string]string
			_ = json.NewDecoder(r.Body).Decode(&in)
			if r.URL.Path != "/taint/check" || r.Method != "POST" {
				t.Errorf("unexpected check call %s %s", r.Method, r.URL.Path)
			}
			asked = append(asked, in)
			check(w, r)
		}))
		t.Cleanup(srv.Close)
		b.taintURL, b.taintHTTP = srv.URL, srv.Client()
	}
	return b, &upstream, &asked
}

func serve(b *Broker, method, path, body string) *httptest.ResponseRecorder {
	r := httptest.NewRequest(method, path, strings.NewReader(body))
	r.Header.Set("X-Botabot-Actor", "Bearer a.b.c")
	w := httptest.NewRecorder()
	if strings.HasPrefix(path, "/api/") {
		b.handleAPI(w, r)
	} else {
		b.handleGit(w, r)
	}
	return w
}

func reply(allow bool, msg string) http.HandlerFunc {
	return func(w http.ResponseWriter, _ *http.Request) {
		writeJSON(w, 200, map[string]any{"allow": allow, "message": msg})
	}
}

func TestPushAsksTaintCheck(t *testing.T) {
	b, upstream, asked := taintBroker(t, reply(false, "Ask the person first."))
	push := pushBody(zeroID + " " + strings.Repeat("b", 40) + " refs/heads/feature/x")
	w := serve(b, "POST", "/o/r.git/git-receive-pack", push)
	if w.Code != 403 || !strings.Contains(w.Body.String(), "Ask the person first.") {
		t.Fatalf("got %d %q", w.Code, w.Body.String())
	}
	if len(*asked) != 1 || (*asked)[0]["op"] != "git push o/r" || (*asked)[0]["actor_token"] != "a.b.c" ||
		(*asked)[0]["summary"] != "refs/heads/feature/x "+strings.Repeat("b", 40) {
		t.Fatalf("asked %v", *asked)
	}
	if len(*upstream) != 0 {
		t.Fatalf("refused push reached GitHub: %v", *upstream)
	}
	// Allowed: goes through.
	b, upstream, _ = taintBroker(t, reply(true, ""))
	if w := serve(b, "POST", "/o/r.git/git-receive-pack", push); w.Code != 200 || len(*upstream) != 1 {
		t.Fatalf("allowed push: %d %v", w.Code, *upstream)
	}
}

func TestPullRequestAsksTaintCheck(t *testing.T) {
	b, upstream, asked := taintBroker(t, reply(false, "Hold on."))
	w := serve(b, "POST", "/api/repos/o/r/pulls", `{"title":"Add groups\nsecond line","head":"feature/x","base":"main","body":"b"}`)
	if w.Code != 403 || !strings.Contains(w.Body.String(), "Hold on.") {
		t.Fatalf("got %d %q", w.Code, w.Body.String())
	}
	if len(*asked) != 1 || (*asked)[0]["op"] != "pull request o/r" || !strings.HasPrefix((*asked)[0]["summary"], "Add groups second line (feature/x -> main) body sha256:") {
		t.Fatalf("asked %v", *asked)
	}
	if len(*upstream) != 0 {
		t.Fatalf("refused PR reached GitHub: %v", *upstream)
	}
	// Allowed: the upstream request still carries the whole body.
	var sent string
	b, _, _ = taintBroker(t, reply(true, ""))
	b.http = &http.Client{Transport: roundTrip(func(r *http.Request) (*http.Response, error) {
		raw, _ := io.ReadAll(r.Body)
		sent = string(raw)
		return &http.Response{StatusCode: 201, Body: io.NopCloser(strings.NewReader("{}")), Header: http.Header{}}, nil
	})}
	if w := serve(b, "POST", "/api/repos/o/r/pulls", `{"title":"t","head":"f","base":"main","body":"keep me"}`); w.Code != 201 || !strings.Contains(sent, "keep me") {
		t.Fatalf("allowed PR: %d %q", w.Code, sent)
	}
}

func TestReadsDontAsk(t *testing.T) {
	b, upstream, asked := taintBroker(t, reply(false, "no"))
	for _, c := range [][2]string{
		{"GET", "/o/r.git/info/refs?service=git-upload-pack"},
		{"POST", "/o/r.git/git-upload-pack"},
		{"GET", "/o/r.git/info/refs?service=git-receive-pack"},
		{"GET", "/api/repos/o/r"},
		{"GET", "/api/repos/o/r/pulls"},
	} {
		if w := serve(b, c[0], c[1], ""); w.Code != 200 {
			t.Fatalf("%v: %d %q", c, w.Code, w.Body.String())
		}
	}
	if len(*asked) != 0 || len(*upstream) != 5 {
		t.Fatalf("asked %v, upstream %v", *asked, *upstream)
	}
}

func TestCheckDownRefuses(t *testing.T) {
	push := pushBody(zeroID + " " + strings.Repeat("b", 40) + " refs/heads/feature/x")
	pr := `{"title":"t","head":"f","base":"main"}`
	for name, h := range map[string]http.HandlerFunc{
		"500":     func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(500) },
		"garbage": func(w http.ResponseWriter, _ *http.Request) { _, _ = w.Write([]byte("nope")) },
	} {
		b, upstream, _ := taintBroker(t, h)
		for _, c := range [][3]string{{"POST", "/o/r.git/git-receive-pack", push}, {"POST", "/api/repos/o/r/pulls", pr}} {
			w := serve(b, c[0], c[1], c[2])
			if w.Code != 503 || !strings.Contains(w.Body.String(), "couldn't check whether this needs your confirmation") {
				t.Fatalf("%s %s: %d %q", name, c[1], w.Code, w.Body.String())
			}
		}
		if len(*upstream) != 0 {
			t.Fatalf("%s: reached GitHub: %v", name, *upstream)
		}
	}
	// Unreachable.
	b, upstream, _ := taintBroker(t, reply(true, ""))
	b.taintURL = "http://127.0.0.1:1"
	if w := serve(b, "POST", "/o/r.git/git-receive-pack", push); w.Code != 503 || len(*upstream) != 0 {
		t.Fatalf("unreachable: %d", w.Code)
	}
}

func TestCheckDisabledWhenUnset(t *testing.T) {
	b, upstream, _ := taintBroker(t, nil)
	push := pushBody(zeroID + " " + strings.Repeat("b", 40) + " refs/heads/feature/x")
	if w := serve(b, "POST", "/o/r.git/git-receive-pack", push); w.Code != 200 || len(*upstream) != 1 {
		t.Fatalf("got %d", w.Code)
	}
}

func TestPushSummaryCapped(t *testing.T) {
	var entries []string
	for i := 0; i < 10; i++ {
		entries = append(entries, fmt.Sprintf("refs/heads/branch-%d %s", i, strings.Repeat("c", 40)))
	}
	s := pushSummary(entries)
	other := append([]string{}, entries...)
	other[9] = strings.Replace(other[9], "c", "d", 1)
	if len(s) > 200 || !strings.Contains(s, "more (") || s == pushSummary(other) {
		t.Fatalf("summary %d %q", len(s), s)
	}
	if long := prSummary(strings.Repeat("x", 500), "f", "main", []byte("{}")); len(long) > 200 || !strings.Contains(long, "(f -> main) body sha256:") {
		t.Fatalf("pr summary %q", long)
	}
}

// The person's approval of a pull request covers its body too: two requests that differ only in
// the body are two approvals, the digest in the summary is of exactly what GitHub gets, and the
// body is there to read ("full").
func TestPullRequestApprovalCoversTheBody(t *testing.T) {
	b, _, asked := taintBroker(t, reply(false, "Hold on."))
	for _, body := range []string{"Fixes the groups page.", "Fixes the groups page.\n\nsecret mail contents"} {
		pr, _ := json.Marshal(map[string]string{"title": "Add groups", "head": "feature/x", "base": "main", "body": body})
		serve(b, "POST", "/api/repos/o/r/pulls", string(pr))
	}
	if len(*asked) != 2 || (*asked)[0]["summary"] == (*asked)[1]["summary"] {
		t.Fatalf("one approval would cover both bodies: %v", *asked)
	}
	full := (*asked)[1]["full"]
	for _, want := range []string{"Add groups", "feature/x -> main", "secret mail contents", "Agent-Session: s1"} {
		if !strings.Contains(full, want) {
			t.Fatalf("full %q lacks %q", full, want)
		}
	}
	// The digest is of the request GitHub gets.
	var sent []byte
	b, _, asked = taintBroker(t, reply(true, ""))
	b.http = &http.Client{Transport: roundTrip(func(r *http.Request) (*http.Response, error) {
		sent, _ = io.ReadAll(r.Body)
		return &http.Response{StatusCode: 201, Body: io.NopCloser(strings.NewReader("{}")), Header: http.Header{}}, nil
	})}
	serve(b, "POST", "/api/repos/o/r/pulls", `{"title":"t","head":"f","base":"main","body":"x"}`)
	sum := sha256.Sum256(sent)
	if len(*asked) != 1 || !strings.HasSuffix((*asked)[0]["summary"], "body sha256:"+hex.EncodeToString(sum[:])[:16]) {
		t.Fatalf("summary %v, sent %q", *asked, sent)
	}
}
