package main

import (
	"crypto/rand"
	"crypto/rsa"
	"encoding/base64"
	"encoding/json"
	"math/big"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/MicahParks/keyfunc/v3"
	"github.com/golang-jwt/jwt/v5"
)

// testVerifier signs with a fresh key and verifies against it: issuer "iss", audience "server",
// people's sign-ins from "botabot-app" or "az-cli".
func testVerifier(t *testing.T) (*EntraVerifier, func(jwt.MapClaims) string) {
	t.Helper()
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	set, _ := json.Marshal(map[string]any{"keys": []map[string]string{{
		"kty": "RSA", "kid": "k1", "alg": "RS256", "use": "sig",
		"n": base64.RawURLEncoding.EncodeToString(key.N.Bytes()),
		"e": base64.RawURLEncoding.EncodeToString(big.NewInt(int64(key.E)).Bytes()),
	}}})
	keys, err := keyfunc.NewJWKSetJSON(set)
	if err != nil {
		t.Fatal(err)
	}
	v, err := newEntraVerifier("iss", "server", "botabot-app, az-cli", keys)
	if err != nil {
		t.Fatal(err)
	}
	sign := func(extra jwt.MapClaims) string {
		c := jwt.MapClaims{"iss": "iss", "aud": "server", "exp": time.Now().Add(time.Hour).Unix(),
			"oid": "oid-a", "roles": []string{"Botabot.User"}}
		for k, val := range extra {
			c[k] = val
		}
		tok := jwt.NewWithClaims(jwt.SigningMethodRS256, c)
		tok.Header["kid"] = "k1"
		s, err := tok.SignedString(key)
		if err != nil {
			t.Fatal(err)
		}
		return s
	}
	return v, sign
}

// An agent identity's on-behalf-of token has the person's oid, the server's audience and their
// role: only the client it was issued to (azp, or appid in a v1 token) tells it apart.
func TestPersonOnlyFromPersonClients(t *testing.T) {
	v, sign := testVerifier(t)
	for name, claims := range map[string]jwt.MapClaims{
		"botabot app (azp)": {"azp": "botabot-app"},
		"azure cli (appid)": {"appid": "az-cli"},
	} {
		r := httptest.NewRequest("GET", "/github/status", nil)
		r.Header.Set("Authorization", "Bearer "+sign(claims))
		if oid, err := v.Person(r); err != nil || oid != "oid-a" {
			t.Errorf("%s: got %q, %v", name, oid, err)
		}
	}
	for name, claims := range map[string]jwt.MapClaims{
		"agent identity": {"azp": "assistant-agent-id"},
		"blueprint (v1)": {"appid": "blueprint-id"},
		"no client":      {},
	} {
		r := httptest.NewRequest("GET", "/github/status", nil)
		r.Header.Set("Authorization", "Bearer "+sign(claims))
		if oid, err := v.Person(r); err == nil {
			t.Errorf("%s accepted as %q", name, oid)
		}
	}
	if _, err := newEntraVerifier("iss", "server", " , ", nil); err == nil {
		t.Error("an empty PERSON_CLIENTS was accepted")
	}
}
