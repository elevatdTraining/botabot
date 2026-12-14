package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"

	"google.golang.org/protobuf/encoding/protowire"
)

// Owner is who a sandbox request is for: the kagent session it came from, the person who
// created that session (their Entra object id), and the agent running it.
type Owner struct {
	Session string
	Creator string
	Agent   string
	expires time.Time
}

var errNoActor = errors.New("no session identity on this request")

type ownerCache struct {
	mu sync.Mutex
	m  map[string]*Owner
}

func newOwnerCache() *ownerCache { return &ownerCache{m: map[string]*Owner{}} }

// actorToken is the session token Substrate put on the request, without any Bearer prefix.
func (b *Broker) actorToken(r *http.Request) string {
	raw := strings.TrimSpace(r.Header.Get(b.actorHd))
	return strings.TrimSpace(strings.TrimPrefix(raw, "Bearer "))
}

// owner resolves the session token Substrate put on the request (kagent verifies it).
func (b *Broker) owner(r *http.Request) (*Owner, error) {
	token := b.actorToken(r)
	if token == "" || !strings.Contains(token, ".") {
		return nil, errNoActor
	}
	sum := sha256.Sum256([]byte(token))
	key := hex.EncodeToString(sum[:])
	b.owners.mu.Lock()
	if o, ok := b.owners.m[key]; ok && time.Now().Before(o.expires) {
		b.owners.mu.Unlock()
		return o, nil
	}
	b.owners.mu.Unlock()

	exp, err := tokenExpiry(token)
	if err != nil {
		return nil, err
	}
	o, err := b.getSession(r, token)
	if err != nil {
		return nil, err
	}
	o.expires = exp
	b.owners.mu.Lock()
	for k, v := range b.owners.m { // drop expired entries while we're here
		if time.Now().After(v.expires) {
			delete(b.owners.m, k)
		}
	}
	b.owners.m[key] = o
	b.owners.mu.Unlock()
	return o, nil
}

// tokenExpiry reads (does not verify) the token's `exp`, to bound how long its answer is cached.
func tokenExpiry(token string) (time.Time, error) {
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return time.Time{}, errors.New("session token is not a JWT")
	}
	payload, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return time.Time{}, errors.New("session token payload is not base64url")
	}
	var claims struct {
		Exp int64 `json:"exp"`
	}
	if err := json.Unmarshal(payload, &claims); err != nil || claims.Exp == 0 {
		return time.Time{}, errors.New("session token has no expiry")
	}
	exp := time.Unix(claims.Exp, 0)
	if max := time.Now().Add(5 * time.Minute); exp.After(max) {
		exp = max
	}
	return exp, nil
}

// getSession finds out whose session a token belongs to, in two steps:
//  1. kagent's AgentIdentityService verifies the session token (audience kagent-agent-info, signed
//     by Substrate, bound to a live session) and names the session and agent;
//  2. the session's creator comes from kagent's session list, read as the broker's own service
//     account. Creators never change, so each is looked up once.
func (b *Broker) getSession(r *http.Request, token string) (*Owner, error) {
	reply, err := b.grpcWeb(r, "AgentIdentityService/ResolveAgentIdentity", token, nil)
	if err != nil {
		return nil, fmt.Errorf("kagent didn't accept the session token: %w", err)
	}
	// ResolveAgentIdentityResponse { AgentIdentity agent = 1; string session_id = 2; }
	// AgentIdentity { string namespace = 1; string name = 2; }
	agent := field(reply, 1)
	o := &Owner{Session: string(field(reply, 2))}
	ns, name := string(field(agent, 1)), string(field(agent, 2))
	if o.Session == "" || ns == "" {
		return nil, errors.New("kagent's answer names no session")
	}
	o.Agent = ns + "/" + name
	creator, err := b.creatorOf(r, o.Session, ns, name)
	if err != nil {
		return nil, err
	}
	if o.Creator, err = personFromCreator(creator, b.issuer); err != nil {
		return nil, err
	}
	return o, nil
}

// personFromCreator turns kagent's user id for a session's creator into the Entra object id the
// person signs in to Botabot with. Under trusted-proxy auth kagent stores
// base64url("trusted-proxy:" + issuer) + "." + base64url(oid); only our own Entra issuer counts.
func personFromCreator(creator, issuer string) (string, error) {
	who, id, ok := strings.Cut(creator, ".")
	if !ok {
		return "", errors.New("the session's creator isn't a signed-in person")
	}
	source, err1 := base64.RawURLEncoding.DecodeString(strings.TrimRight(who, "="))
	oid, err2 := base64.RawURLEncoding.DecodeString(strings.TrimRight(id, "="))
	if err1 != nil || err2 != nil || len(oid) == 0 {
		return "", errors.New("the session's creator isn't a signed-in person")
	}
	if string(source) != "trusted-proxy:"+issuer {
		return "", errors.New("the session wasn't created by someone signed in with this organization's Entra ID")
	}
	return string(oid), nil
}

var creators sync.Map // session id -> creator (Entra object id)

func (b *Broker) creatorOf(r *http.Request, session, ns, name string) (string, error) {
	if c, ok := creators.Load(session); ok {
		return c.(string), nil
	}
	sa, err := os.ReadFile(b.saToken)
	if err != nil {
		return "", fmt.Errorf("broker has no kagent credential: %w", err)
	}
	// ListSessionsRequest { bool all_creators = 2; PageRequest page = 3; ResourceReference agent = 6; }
	ref := protowire.AppendString(protowire.AppendTag(nil, 1, protowire.BytesType), ns)
	ref = protowire.AppendString(protowire.AppendTag(ref, 2, protowire.BytesType), name)
	pageToken := ""
	for pages := 0; pages < 50; pages++ {
		page := protowire.AppendVarint(protowire.AppendTag(nil, 1, protowire.VarintType), 100)
		if pageToken != "" {
			page = protowire.AppendString(protowire.AppendTag(page, 2, protowire.BytesType), pageToken)
		}
		req := protowire.AppendVarint(protowire.AppendTag(nil, 2, protowire.VarintType), 1)
		req = protowire.AppendBytes(protowire.AppendTag(req, 3, protowire.BytesType), page)
		req = protowire.AppendBytes(protowire.AppendTag(req, 6, protowire.BytesType), ref)
		reply, err := b.grpcWeb(r, "SessionService/ListSessions", strings.TrimSpace(string(sa)), req)
		if err != nil {
			return "", fmt.Errorf("listing sessions: %w", err)
		}
		// ListSessionsResponse { repeated Session sessions = 1; PageResponse page = 2; }
		// Session { string id = 1; string creator = 2; }
		for _, s := range fields(reply, 1) {
			id, creator := string(field(s, 1)), string(field(s, 2))
			if id != "" && creator != "" {
				creators.Store(id, creator)
			}
		}
		if c, ok := creators.Load(session); ok {
			return c.(string), nil
		}
		if pageToken = string(field(field(reply, 2), 1)); pageToken == "" {
			break
		}
	}
	return "", errors.New("kagent has no creator for this session")
}

// grpcWeb calls kagent.api.v1.<method> over gRPC-Web (HTTP/1.1) and returns the reply message.
func (b *Broker) grpcWeb(r *http.Request, method, token string, msg []byte) ([]byte, error) {
	body := make([]byte, 5, 5+len(msg))
	binary.BigEndian.PutUint32(body[1:], uint32(len(msg)))
	body = append(body, msg...)
	u, _ := url.JoinPath(b.kagentURL, "/api/kagent.api.v1."+method)
	req, _ := http.NewRequestWithContext(r.Context(), http.MethodPost, u, bytes.NewReader(body))
	req.Header.Set("Content-Type", "application/grpc-web+proto")
	req.Header.Set("X-Grpc-Web", "1")
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := b.http.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	data, _ := io.ReadAll(io.LimitReader(resp.Body, 8<<20))
	if resp.StatusCode != 200 {
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	reply, status, message := unframe(data, resp.Header)
	if status != "0" {
		return nil, fmt.Errorf("gRPC %s %s", status, message)
	}
	return reply, nil
}

// fields returns every length-delimited occurrence of field `num` (a repeated field).
func fields(msg []byte, num protowire.Number) [][]byte {
	var out [][]byte
	for len(msg) > 0 {
		n, typ, l := protowire.ConsumeTag(msg)
		if l < 0 {
			return out
		}
		msg = msg[l:]
		l = protowire.ConsumeFieldValue(n, typ, msg)
		if l < 0 {
			return out
		}
		if n == num && typ == protowire.BytesType {
			v, _ := protowire.ConsumeBytes(msg)
			out = append(out, v)
		}
		msg = msg[l:]
	}
	return out
}

// field returns the first length-delimited field `num` of a protobuf message.
func field(msg []byte, num protowire.Number) []byte {
	for len(msg) > 0 {
		n, typ, l := protowire.ConsumeTag(msg)
		if l < 0 {
			return nil
		}
		msg = msg[l:]
		if typ == protowire.BytesType {
			v, l := protowire.ConsumeBytes(msg)
			if l < 0 {
				return nil
			}
			if n == num {
				return v
			}
			msg = msg[l:]
			continue
		}
		l = protowire.ConsumeFieldValue(n, typ, msg)
		if l < 0 {
			return nil
		}
		msg = msg[l:]
	}
	return nil
}

// unframe splits a gRPC-Web reply into its message and status (trailer frame or headers).
func unframe(data []byte, h http.Header) (msg []byte, status, message string) {
	status, message = h.Get("Grpc-Status"), h.Get("Grpc-Message")
	for len(data) >= 5 {
		flag := data[0]
		n := int(binary.BigEndian.Uint32(data[1:5]))
		if len(data) < 5+n {
			break
		}
		frame := data[5 : 5+n]
		if flag&0x80 != 0 {
			for _, line := range strings.Split(string(frame), "\r\n") {
				k, v, ok := strings.Cut(line, ":")
				if !ok {
					continue
				}
				switch strings.ToLower(strings.TrimSpace(k)) {
				case "grpc-status":
					status = strings.TrimSpace(v)
				case "grpc-message":
					message, _ = url.PathUnescape(strings.TrimSpace(v))
				}
			}
		} else {
			msg = frame
		}
		data = data[5+n:]
	}
	if status == "" {
		status = "missing"
	}
	return msg, status, message
}
