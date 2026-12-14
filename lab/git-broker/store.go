package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"strings"
	"sync"
	"time"
)

// Link is one person's GitHub user access token for one organization's App.
type Link struct {
	Person         string    `json:"person"` // Entra object id
	Org            string    `json:"org"`
	Login          string    `json:"login"`
	GitHubID       int64     `json:"github_id"`
	Name           string    `json:"name"`
	AccessToken    string    `json:"access_token"`
	RefreshToken   string    `json:"refresh_token"`
	Expires        time.Time `json:"expires"`
	RefreshExpires time.Time `json:"refresh_expires"`
}

// Email is GitHub's private noreply address for the account: commits link to the person
// without publishing their real address.
func (l *Link) Email() string {
	return fmt.Sprintf("%d+%s@users.noreply.github.com", l.GitHubID, l.Login)
}

// Store keeps links as Secrets in the broker's own namespace (its service account can touch
// nothing else). One Secret per person and organization, named by a hash of both.
type Store struct {
	ns, api, token string
	tokenFile      string // the service account token; empty means the in-cluster path
	http           *http.Client
	mu             sync.Mutex // serializes refreshes and writes
}

func NewStore(ns string) (*Store, error) {
	const sa = "/var/run/secrets/kubernetes.io/serviceaccount/"
	if ns == "" {
		b, err := os.ReadFile(sa + "namespace")
		if err != nil {
			return nil, err
		}
		ns = strings.TrimSpace(string(b))
	}
	ca, err := os.ReadFile(sa + "ca.crt")
	if err != nil {
		return nil, err
	}
	pool := x509.NewCertPool()
	pool.AppendCertsFromPEM(ca)
	host, port := os.Getenv("KUBERNETES_SERVICE_HOST"), os.Getenv("KUBERNETES_SERVICE_PORT")
	return &Store{
		ns:   ns,
		api:  "https://" + host + ":" + port,
		http: &http.Client{Timeout: 15 * time.Second, Transport: &http.Transport{TLSClientConfig: &tls.Config{RootCAs: pool}}},
	}, nil
}

func secretName(person, org string) string {
	sum := sha256.Sum256([]byte(person + "\x00" + strings.ToLower(org)))
	return "github-link-" + hex.EncodeToString(sum[:12])
}

var errNotLinked = errors.New("not linked")

func (s *Store) do(ctx context.Context, method, path string, body any) (*http.Response, error) {
	file := s.tokenFile
	if file == "" {
		file = "/var/run/secrets/kubernetes.io/serviceaccount/token" // rotated by kubelet
	}
	token, err := os.ReadFile(file)
	if err != nil {
		return nil, err
	}
	var rd io.Reader
	if body != nil {
		b, _ := json.Marshal(body)
		rd = bytes.NewReader(b)
	}
	req, _ := http.NewRequestWithContext(ctx, method, s.api+path, rd)
	req.Header.Set("Authorization", "Bearer "+strings.TrimSpace(string(token)))
	req.Header.Set("Content-Type", "application/json")
	return s.http.Do(req)
}

func (s *Store) Get(ctx context.Context, person, org string) (*Link, error) {
	resp, err := s.do(ctx, "GET", fmt.Sprintf("/api/v1/namespaces/%s/secrets/%s", s.ns, secretName(person, org)), nil)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode == 404 {
		return nil, errNotLinked
	}
	if resp.StatusCode != 200 {
		return nil, fmt.Errorf("reading link: HTTP %d", resp.StatusCode)
	}
	var sec struct {
		Data map[string][]byte `json:"data"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&sec); err != nil {
		return nil, err
	}
	var l Link
	if err := json.Unmarshal(sec.Data["link"], &l); err != nil {
		return nil, err
	}
	if l.Person != person {
		return nil, errors.New("link belongs to someone else")
	}
	return &l, nil
}

func (s *Store) Put(ctx context.Context, l *Link) error {
	data, _ := json.Marshal(l)
	name := secretName(l.Person, l.Org)
	sec := map[string]any{
		"apiVersion": "v1", "kind": "Secret",
		"metadata": map[string]any{
			"name": name, "namespace": s.ns,
			"labels": map[string]string{"app.kubernetes.io/managed-by": "git-broker", "git-broker/org": strings.ToLower(l.Org)},
		},
		"type": "Opaque",
		"data": map[string][]byte{"link": data},
	}
	resp, err := s.do(ctx, "PUT", fmt.Sprintf("/api/v1/namespaces/%s/secrets/%s", s.ns, name), sec)
	if err != nil {
		return err
	}
	resp.Body.Close()
	if resp.StatusCode == 404 {
		resp, err = s.do(ctx, "POST", fmt.Sprintf("/api/v1/namespaces/%s/secrets", s.ns), sec)
		if err != nil {
			return err
		}
		resp.Body.Close()
	}
	if resp.StatusCode >= 300 {
		return fmt.Errorf("saving link: HTTP %d", resp.StatusCode)
	}
	return nil
}

func (s *Store) Delete(ctx context.Context, person, org string) error {
	resp, err := s.do(ctx, "DELETE", fmt.Sprintf("/api/v1/namespaces/%s/secrets/%s", s.ns, secretName(person, org)), nil)
	if err != nil {
		return err
	}
	resp.Body.Close()
	if resp.StatusCode >= 300 && resp.StatusCode != 404 {
		return fmt.Errorf("deleting link: HTTP %d", resp.StatusCode)
	}
	return nil
}
