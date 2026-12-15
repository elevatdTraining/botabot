package main

import (
	"bufio"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"
)

var gitPath = regexp.MustCompile(`^/([A-Za-z0-9-]+)/([A-Za-z0-9._-]+?)(?:\.git)?/(info/refs|git-upload-pack|git-receive-pack)$`)

const zeroID = "0000000000000000000000000000000000000000"

// who resolves the request's person and their GitHub link for org, answering the sandbox
// itself when either is missing.
func (b *Broker) who(w http.ResponseWriter, r *http.Request, orgName string) (*Owner, *Org, *Link, bool) {
	o, err := b.owner(r)
	if err != nil {
		b.audit(r, nil, "decision", "deny", "reason", err.Error())
		deny(w, http.StatusForbidden, "this request doesn't come from an agent session ("+err.Error()+")")
		return nil, nil, nil, false
	}
	org := b.org(orgName)
	if org == nil {
		b.audit(r, o, "decision", "deny", "reason", "organization not configured", "org", orgName)
		deny(w, http.StatusNotFound, "repository not found")
		return nil, nil, nil, false
	}
	link, err := b.token(r.Context(), o.Creator, org)
	if err != nil {
		reason := "GitHub isn't linked for " + org.Name + ": Botabot will ask the person to link it; try again after they have"
		if errors.Is(err, errNotLinked) {
			b.needs.add(o.Creator, org.Name, o.Session, o.Agent)
		} else {
			reason = "couldn't get the person's GitHub access: " + err.Error()
		}
		b.audit(r, o, "decision", "deny", "reason", reason, "org", org.Name)
		deny(w, http.StatusForbidden, reason)
		return nil, nil, nil, false
	}
	return o, org, link, true
}

func (b *Broker) handleGit(w http.ResponseWriter, r *http.Request) {
	m := gitPath.FindStringSubmatch(r.URL.Path)
	if m == nil {
		b.audit(r, nil, "decision", "deny", "reason", "not a git path")
		deny(w, http.StatusNotFound, "not found")
		return
	}
	orgName, repo, rest := m[1], m[2], m[3]
	service := r.URL.Query().Get("service")
	var op string
	switch {
	case r.Method == "GET" && rest == "info/refs" && service == "git-upload-pack":
		op = "read"
	case r.Method == "GET" && rest == "info/refs" && service == "git-receive-pack":
		op = "push-start"
	case r.Method == "POST" && rest == "git-upload-pack":
		op = "read"
	case r.Method == "POST" && rest == "git-receive-pack":
		op = "push"
	default:
		b.audit(r, nil, "decision", "deny", "reason", "git operation not allowed")
		deny(w, http.StatusForbidden, "that git operation isn't allowed")
		return
	}
	o, org, link, ok := b.who(w, r, orgName)
	if !ok {
		return
	}

	body := io.Reader(r.Body)
	var refs, pushed []string
	if op == "push" {
		var err error
		body, refs, pushed, err = b.checkPush(r, link, org.Name, repo)
		if err != nil {
			b.audit(r, o, "op", op, "org", org.Name, "repo", repo, "refs", refs, "decision", "deny", "reason", err.Error())
			deny(w, http.StatusForbidden, err.Error())
			return
		}
	}

	if op == "push" {
		if !b.confirmed(w, r, o, "git push "+org.Name+"/"+repo, pushSummary(pushed), strings.Join(pushed, "\n")) {
			return
		}
	}

	target := "https://github.com/" + org.Name + "/" + repo + ".git/" + rest
	if r.URL.RawQuery != "" {
		target += "?" + r.URL.RawQuery
	}
	req, _ := http.NewRequestWithContext(r.Context(), r.Method, target, body)
	for _, h := range []string{"Content-Type", "Accept", "Accept-Encoding", "Git-Protocol", "User-Agent"} {
		if v := r.Header.Get(h); v != "" {
			req.Header.Set(h, v)
		}
	}
	if op != "push" && r.Header.Get("Content-Encoding") != "" {
		req.Header.Set("Content-Encoding", r.Header.Get("Content-Encoding"))
	}
	req.Header.Set("Authorization", "Basic "+base64.StdEncoding.EncodeToString([]byte(link.Login+":"+link.AccessToken)))
	resp, err := b.http.Do(req)
	if err != nil {
		b.audit(r, o, "op", op, "org", org.Name, "repo", repo, "decision", "error", "reason", err.Error())
		deny(w, http.StatusBadGateway, "GitHub didn't answer")
		return
	}
	defer resp.Body.Close()
	for _, h := range []string{"Content-Type", "Content-Encoding", "Cache-Control", "Expires", "Pragma"} {
		if v := resp.Header.Get(h); v != "" {
			w.Header().Set(h, v)
		}
	}
	w.WriteHeader(resp.StatusCode)
	n, _ := io.Copy(w, resp.Body)
	b.audit(r, o, "op", op, "org", org.Name, "repo", repo, "refs", refs, "login", link.Login,
		"decision", "allow", "status", resp.StatusCode, "bytes", n)
}

// checkPush reads a receive-pack request's commands and refuses anything but creating or
// updating ordinary branches other than the default one. It returns the body to send on.
func (b *Broker) checkPush(r *http.Request, link *Link, org, repo string) (io.Reader, []string, []string, error) {
	var in io.Reader = r.Body
	if strings.EqualFold(r.Header.Get("Content-Encoding"), "gzip") {
		zr, err := gzip.NewReader(r.Body)
		if err != nil {
			return nil, nil, nil, errors.New("unreadable push")
		}
		in = zr
	}
	br := bufio.NewReaderSize(in, 64<<10)
	var head bytes.Buffer
	var refs, pushed []string
	def, err := b.defaultBranch(r.Context(), link, org, repo)
	if err != nil {
		return nil, nil, nil, fmt.Errorf("couldn't check the repository: %v", err)
	}
	for {
		var lenHex [4]byte
		if _, err := io.ReadFull(br, lenHex[:]); err != nil {
			return nil, refs, pushed, errors.New("unreadable push")
		}
		head.Write(lenHex[:])
		n, err := strconv.ParseUint(string(lenHex[:]), 16, 16)
		if err != nil {
			return nil, refs, pushed, errors.New("unreadable push")
		}
		if n == 0 { // flush: the commands are over; the pack follows
			break
		}
		if n < 4 || head.Len() > 1<<20 {
			return nil, refs, pushed, errors.New("unreadable push")
		}
		line := make([]byte, n-4)
		if _, err := io.ReadFull(br, line); err != nil {
			return nil, refs, pushed, errors.New("unreadable push")
		}
		head.Write(line)
		cmd, _, _ := strings.Cut(strings.TrimRight(string(line), "\n"), "\x00")
		if strings.HasPrefix(cmd, "shallow ") {
			continue
		}
		if strings.HasPrefix(cmd, "push-cert") {
			return nil, refs, pushed, errors.New("signed pushes aren't supported")
		}
		f := strings.Fields(cmd)
		if len(f) != 3 {
			return nil, refs, pushed, errors.New("unreadable push")
		}
		oldID, newID, ref := f[0], f[1], f[2]
		pushed = append(pushed, ref+" "+newID)
		refs = append(refs, ref+" "+short(oldID)+".."+short(newID))
		branch, isBranch := strings.CutPrefix(ref, "refs/heads/")
		switch {
		case !isBranch:
			return nil, refs, pushed, fmt.Errorf("only branches can be pushed (not %s)", ref)
		case newID == zeroID:
			return nil, refs, pushed, fmt.Errorf("deleting branches isn't allowed (%s)", branch)
		case branch == def:
			return nil, refs, pushed, fmt.Errorf("pushing to the default branch (%s) isn't allowed: push a branch and open a pull request", def)
		}
	}
	return io.MultiReader(bytes.NewReader(head.Bytes()), br), refs, pushed, nil
}

// confirmed asks ms-broker whether this session may do op now, or must first get the person's
// confirmation (the conversation has taken in mail content). When it may not, or the check can't
// be made, it answers the sandbox itself and returns false. With no TAINT_CHECK_URL the check is off.
//
// summary is the one line the person sees (and part of what the approval is for); full is the whole
// step to read before allowing (pushed refs, a pull request's body), which ms-broker shows whole or
// marks as too long to allow, and includes in the approval too.
func (b *Broker) confirmed(w http.ResponseWriter, r *http.Request, o *Owner, op, summary, full string) bool {
	if b.taintURL == "" {
		return true
	}
	summary = oneLine(summary, 200)
	fail := func(reason string) bool {
		b.audit(r, o, "op", op, "decision", "error", "reason", "taint check: "+reason)
		deny(w, http.StatusServiceUnavailable, "couldn't check whether this needs your confirmation")
		return false
	}
	if rs := []rune(full); len(rs) > fullMax {
		full = string(rs[:fullMax])
	}
	body, _ := json.Marshal(map[string]string{"actor_token": b.actorToken(r), "op": op, "summary": summary, "full": full})
	req, _ := http.NewRequestWithContext(r.Context(), "POST", b.taintURL+"/taint/check", bytes.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	client := b.taintHTTP
	if client == nil {
		client = &http.Client{Timeout: 10 * time.Second}
	}
	resp, err := client.Do(req)
	if err != nil {
		return fail("unreachable")
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fail(fmt.Sprintf("HTTP %d", resp.StatusCode))
	}
	var ans struct {
		Allow   *bool  `json:"allow"`
		Message string `json:"message"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, 64<<10)).Decode(&ans); err != nil || ans.Allow == nil {
		return fail("unreadable answer")
	}
	if *ans.Allow {
		return true
	}
	msg := oneLine(ans.Message, 1000)
	if msg == "" {
		msg = "this needs the person's confirmation first"
	}
	b.audit(r, o, "op", op, "decision", "deny", "reason", "needs confirmation")
	deny(w, http.StatusForbidden, msg)
	return false
}

// oneLine collapses s to a single line of at most max characters.
func oneLine(s string, max int) string {
	s = strings.Join(strings.Fields(s), " ")
	if r := []rune(s); len(r) > max {
		s = string(r[:max])
	}
	return s
}

const summaryMax = 200

// pushSummary names every ref with its full new commit id, so an approval of one push can't
// cover a different push to the same branch. Past summaryMax it keeps the refs that fit and a
// hash of the whole list.
func pushSummary(entries []string) string {
	all := strings.Join(entries, ", ")
	if len(all) <= summaryMax {
		return all
	}
	sum := sha256.Sum256([]byte(all))
	var out []string
	n := 0
	for i := range entries {
		suffix := fmt.Sprintf(" +%d more (%s)", len(entries)-i-1, hex.EncodeToString(sum[:])[:12])
		if len(strings.Join(entries[:i+1], ", "))+len(suffix) > summaryMax {
			break
		}
		n = i + 1
	}
	out = entries[:n]
	return strings.Join(out, ", ") + fmt.Sprintf(" +%d more (%s)", len(entries)-n, hex.EncodeToString(sum[:])[:12])
}

// fullMax bounds what goes to ms-broker as the step in full; ms-broker shows at most 4000
// characters and won't let the person allow a step it had to cut.
const fullMax = 8000

// prSummary is the title with its branches, so two pull requests with one title differ, and the
// first 16 hex of the sha256 of the request sent to GitHub, so an approval covers its body too.
func prSummary(title, head, base string, sent []byte) string {
	sum := sha256.Sum256(sent)
	tail := " (" + oneLine(head, 60) + " -> " + oneLine(base, 60) + ") body sha256:" + hex.EncodeToString(sum[:])[:16]
	return oneLine(title, summaryMax-len(tail)) + tail
}

// prFull is the pull request as the person should read it: title, branches, then the body exactly
// as GitHub gets it.
func prFull(pr map[string]any) string {
	title, _ := pr["title"].(string)
	head, _ := pr["head"].(string)
	base, _ := pr["base"].(string)
	body, _ := pr["body"].(string)
	return "title: " + title + "\n" + head + " -> " + base + "\n\n" + body
}

func short(id string) string {
	if len(id) > 8 {
		return id[:8]
	}
	return id
}

var defaults sync.Map // "org/repo" -> struct{name string; at time.Time}

type cachedDefault struct {
	name string
	at   time.Time
}

func (b *Broker) defaultBranch(ctx context.Context, link *Link, org, repo string) (string, error) {
	key := strings.ToLower(org + "/" + repo)
	if v, ok := defaults.Load(key); ok && time.Since(v.(cachedDefault).at) < 10*time.Minute {
		return v.(cachedDefault).name, nil
	}
	var info struct {
		DefaultBranch string `json:"default_branch"`
	}
	if err := b.githubAPI(ctx, link, "GET", "/repos/"+org+"/"+repo, nil, &info); err != nil {
		return "", err
	}
	if info.DefaultBranch == "" {
		return "", errors.New("no default branch")
	}
	defaults.Store(key, cachedDefault{info.DefaultBranch, time.Now()})
	return info.DefaultBranch, nil
}

func (b *Broker) githubAPI(ctx context.Context, link *Link, method, path string, body io.Reader, out any) error {
	req, _ := http.NewRequestWithContext(ctx, method, "https://api.github.com"+path, body)
	req.Header.Set("Authorization", "Bearer "+link.AccessToken)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	resp, err := b.http.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode >= 300 {
		return fmt.Errorf("GitHub %s %s: HTTP %d", method, path, resp.StatusCode)
	}
	if out == nil {
		return nil
	}
	return json.NewDecoder(resp.Body).Decode(out)
}

// The GitHub API calls agents may make, always as their person: read a repository and its
// pull requests, and open one. Nothing that creates repositories, changes settings, deletes,
// merges, or reaches outside the configured organizations.
var apiAllowed = []struct {
	method string
	re     *regexp.Regexp
	op     string
}{
	{"GET", regexp.MustCompile(`^/api/repos/([A-Za-z0-9-]+)/([A-Za-z0-9._-]+)$`), "repo"},
	{"GET", regexp.MustCompile(`^/api/repos/([A-Za-z0-9-]+)/([A-Za-z0-9._-]+)/pulls$`), "list-prs"},
	{"GET", regexp.MustCompile(`^/api/repos/([A-Za-z0-9-]+)/([A-Za-z0-9._-]+)/pulls/[0-9]+$`), "read-pr"},
	{"POST", regexp.MustCompile(`^/api/repos/([A-Za-z0-9-]+)/([A-Za-z0-9._-]+)/pulls$`), "open-pr"},
}

func (b *Broker) handleAPI(w http.ResponseWriter, r *http.Request) {
	var op, orgName, repo string
	for _, a := range apiAllowed {
		if m := a.re.FindStringSubmatch(r.URL.Path); m != nil && r.Method == a.method {
			op, orgName, repo = a.op, m[1], m[2]
			break
		}
	}
	if op == "" {
		b.audit(r, nil, "decision", "deny", "reason", "API call not allowed")
		deny(w, http.StatusForbidden, "that GitHub API call isn't allowed")
		return
	}
	o, org, link, ok := b.who(w, r, orgName)
	if !ok {
		return
	}
	var body io.Reader
	var detail []any
	if op == "open-pr" {
		var pr map[string]any
		if err := json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&pr); err != nil {
			deny(w, http.StatusBadRequest, "the pull request isn't valid JSON")
			return
		}
		head, _ := pr["head"].(string)
		if owner, _, cross := strings.Cut(head, ":"); cross && !strings.EqualFold(owner, org.Name) {
			b.audit(r, o, "op", op, "org", org.Name, "repo", repo, "decision", "deny", "reason", "cross-repository head")
			deny(w, http.StatusForbidden, "a pull request's branch must be in the same repository")
			return
		}
		// Traceable to the conversation, without crediting the agent.
		text, _ := pr["body"].(string)
		pr["body"] = strings.TrimSpace(text) + "\n\nAgent-Session: " + o.Session
		detail = []any{"head", head, "base", pr["base"], "title", pr["title"]}
		title, _ := pr["title"].(string)
		base, _ := pr["base"].(string)
		// The approval is for exactly this request: the summary ends with a digest of the JSON
		// GitHub gets (body included), and the person reads the body under "Show full".
		buf, _ := json.Marshal(pr)
		if !b.confirmed(w, r, o, "pull request "+org.Name+"/"+repo, prSummary(title, head, base, buf), prFull(pr)) {
			return
		}
		body = bytes.NewReader(buf)
	}
	path := strings.TrimPrefix(r.URL.Path, "/api")
	if r.URL.RawQuery != "" {
		path += "?" + r.URL.RawQuery
	}
	req, _ := http.NewRequestWithContext(r.Context(), r.Method, "https://api.github.com"+path, body)
	req.Header.Set("Authorization", "Bearer "+link.AccessToken)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := b.http.Do(req)
	if err != nil {
		deny(w, http.StatusBadGateway, "GitHub didn't answer")
		return
	}
	defer resp.Body.Close()
	w.Header().Set("Content-Type", resp.Header.Get("Content-Type"))
	w.WriteHeader(resp.StatusCode)
	_, _ = io.Copy(w, io.LimitReader(resp.Body, 16<<20))
	b.audit(r, o, append([]any{"op", op, "org", org.Name, "repo", repo, "login", link.Login,
		"decision", "allow", "status", resp.StatusCode}, detail...)...)
}

// handleWhoami tells the agent whose behalf it's working on: the git author to use (the
// person's own name and GitHub noreply address) and the session to cite. No credentials.
func (b *Broker) handleWhoami(w http.ResponseWriter, r *http.Request) {
	o, err := b.owner(r)
	if err != nil {
		deny(w, http.StatusForbidden, "this request doesn't come from an agent session ("+err.Error()+")")
		return
	}
	type orgInfo struct {
		Org    string `json:"org"`
		Linked bool   `json:"linked"`
		Login  string `json:"login,omitempty"`
		Name   string `json:"name,omitempty"`
		Email  string `json:"email,omitempty"`
	}
	out := []orgInfo{}
	var author *Link
	for _, org := range b.orgs {
		info := orgInfo{Org: org.Name}
		if l, err := b.store.Get(r.Context(), o.Creator, org.Name); err == nil {
			info.Linked, info.Login, info.Name, info.Email = true, l.Login, l.Name, l.Email()
			author = l
		}
		out = append(out, info)
	}
	reply := map[string]any{"session": o.Session, "agent": o.Agent, "orgs": out,
		"trailer": "Agent-Session: " + o.Session}
	if author != nil {
		reply["git_config"] = []string{
			fmt.Sprintf("git config --global user.name %q", author.Name),
			fmt.Sprintf("git config --global user.email %q", author.Email()),
		}
	} else {
		reply["message"] = "The person hasn't linked GitHub in Botabot yet; git and pull requests are unavailable until they do."
	}
	b.audit(r, o, "op", "whoami", "decision", "allow")
	writeJSON(w, 200, reply)
}
