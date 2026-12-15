package main

import (
	"context"
	"errors"
	"net/http"
	"slices"
	"strings"

	"github.com/MicahParks/keyfunc/v3"
	"github.com/golang-jwt/jwt/v5"
)

// EntraVerifier checks the person's Entra access token on the linking endpoints. The kagent
// gateway already checks it; the broker checks again because it holds people's GitHub tokens.
// Only a token issued to one of the person's own clients (PERSON_CLIENTS: the Botabot app, and
// Azure CLI for the lab's scripts) counts: an agent identity's on-behalf-of token carries the
// person's oid, the server API's audience and their role too, and must never act as them.
type EntraVerifier struct {
	issuer, audience string
	clients          []string
	keys             keyfunc.Keyfunc
}

func NewEntraVerifier(ctx context.Context, issuer, jwksURI, audience, clients string) (*EntraVerifier, error) {
	if issuer == "" || jwksURI == "" || audience == "" {
		return nil, errors.New("ENTRA_ISSUER, ENTRA_JWKS_URI and ENTRA_AUDIENCE are required")
	}
	keys, err := keyfunc.NewDefaultCtx(ctx, []string{jwksURI})
	if err != nil {
		return nil, err
	}
	return newEntraVerifier(issuer, audience, clients, keys)
}

func newEntraVerifier(issuer, audience, clients string, keys keyfunc.Keyfunc) (*EntraVerifier, error) {
	var list []string
	for _, c := range strings.Split(clients, ",") {
		if c = strings.TrimSpace(c); c != "" {
			list = append(list, c)
		}
	}
	if len(list) == 0 {
		return nil, errors.New("PERSON_CLIENTS is required: the appIds a person's own sign-in comes from")
	}
	return &EntraVerifier{issuer: issuer, audience: audience, clients: list, keys: keys}, nil
}

// Person returns the caller's Entra object id, if their token is valid and carries a Botabot role.
func (v *EntraVerifier) Person(r *http.Request) (string, error) {
	raw, ok := strings.CutPrefix(r.Header.Get("Authorization"), "Bearer ")
	if !ok || raw == "" {
		return "", errors.New("sign in to Botabot first")
	}
	var claims struct {
		jwt.RegisteredClaims
		OID   string   `json:"oid"`
		Roles []string `json:"roles"`
		AZP   string   `json:"azp"`
		AppID string   `json:"appid"`
	}
	_, err := jwt.ParseWithClaims(raw, &claims, v.keys.Keyfunc,
		jwt.WithIssuer(v.issuer), jwt.WithAudience(v.audience), jwt.WithExpirationRequired(),
		jwt.WithValidMethods([]string{"RS256"}))
	if err != nil {
		return "", errors.New("your sign-in isn't valid here: " + err.Error())
	}
	if claims.OID == "" {
		return "", errors.New("your sign-in has no object id")
	}
	client := claims.AZP
	if client == "" {
		client = claims.AppID
	}
	if client == "" || !slices.Contains(v.clients, client) {
		return "", errors.New("only your own Botabot sign-in can do this, not an agent's token")
	}
	if !slices.Contains(claims.Roles, "Botabot.User") && !slices.Contains(claims.Roles, "Botabot.Admin") {
		return "", errors.New("your account has no Botabot role")
	}
	return claims.OID, nil
}
