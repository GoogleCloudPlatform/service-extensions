// Copyright 2025 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// [START serviceextensions_plugin_drafting_jwt_token]
package main

import (
	"bytes"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"errors"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/proxy-wasm/proxy-wasm-go-sdk/proxywasm"
	"github.com/proxy-wasm/proxy-wasm-go-sdk/proxywasm/types"
)

const (
	// Tolerance applied to "exp" and "nbf" checks so that tokens generated on
	// a machine with a slightly different clock are still accepted.
	clockSkewSeconds = 60

	defaultExpirationMinutes = 60
	// Upper bound for token lifetimes (one year).
	maxExpirationMinutes = 365 * 24 * 60
)

func main() {}
func init() {
	proxywasm.SetVMContext(&vmContext{})
}

type vmContext struct {
	types.DefaultVMContext
}

func (*vmContext) NewPluginContext(contextID uint32) types.PluginContext {
	return &pluginContext{}
}

// entitlements holds the public claims added to a user's tokens.
type entitlements struct {
	Plan        string   `json:"plan"`
	Permissions []string `json:"permissions"`
	Roles       []string `json:"roles"`
}

// config is the plugin configuration, supplied as JSON (see config.data).
type config struct {
	// HMAC-SHA256 signing key.
	SecretKey string `json:"secret_key"`
	// Token lifetime used when the request does not override it.
	DefaultExpirationMinutes int `json:"default_expiration_minutes"`
	// Entitlements keyed by user ID.
	Data map[string]entitlements `json:"data"`
}

// jwtHeader is the JOSE header of the generated tokens.
type jwtHeader struct {
	Alg string `json:"alg"`
	Typ string `json:"typ"`
}

// jwtClaims is the JWT payload with registered and public claims.
type jwtClaims struct {
	Sub         string   `json:"sub,omitempty"`
	Exp         int64    `json:"exp"`
	Nbf         int64    `json:"nbf"`
	Iat         int64    `json:"iat"`
	Plan        string   `json:"plan,omitempty"`
	Permissions []string `json:"permissions,omitempty"`
	Roles       []string `json:"roles,omitempty"`
}

// tokenResponse is the response body of the token generation endpoint.
type tokenResponse struct {
	Token     string `json:"token"`
	ExpiresIn int    `json:"expires_in"`
	TokenType string `json:"token_type"`
}

// verifyResponse is the response body of the token verification endpoint.
type verifyResponse struct {
	Valid   bool   `json:"valid"`
	Message string `json:"message"`
}

type pluginContext struct {
	types.DefaultPluginContext
	config config
}

func isValidExpiration(minutes int) bool {
	return minutes > 0 && minutes <= maxExpirationMinutes
}

func (ctx *pluginContext) OnPluginStart(int) types.OnPluginStartStatus {
	data, err := proxywasm.GetPluginConfiguration()
	if err != nil {
		proxywasm.LogErrorf("Error reading the configuration: %v", err)
		return types.OnPluginStartStatusFailed
	}

	// Typed decoding rejects fields of the wrong type; unknown fields are
	// rejected too so that typos in the configuration are reported.
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&ctx.config); err != nil {
		proxywasm.LogErrorf("Configuration parse error: %v", err)
		return types.OnPluginStartStatusFailed
	}

	if ctx.config.SecretKey == "" {
		proxywasm.LogWarn("No secret_key configured, using default (INSECURE)")
		ctx.config.SecretKey = "default_secret_key_change_me"
	}

	if ctx.config.DefaultExpirationMinutes == 0 {
		ctx.config.DefaultExpirationMinutes = defaultExpirationMinutes
	} else if !isValidExpiration(ctx.config.DefaultExpirationMinutes) {
		proxywasm.LogErrorf("default_expiration_minutes must be between 1 and %d", maxExpirationMinutes)
		return types.OnPluginStartStatusFailed
	}

	proxywasm.LogInfof("Loaded %d entries into entitlements", len(ctx.config.Data))
	return types.OnPluginStartStatusOK
}

func (ctx *pluginContext) NewHttpContext(uint32) types.HttpContext {
	return &httpContext{config: &ctx.config}
}

type httpContext struct {
	types.DefaultHttpContext
	config *config
}

func (ctx *httpContext) OnHttpRequestHeaders(numHeaders int, endOfStream bool) types.Action {
	// Fail closed: every request must carry :path and :method. A missing header
	// reads as "".
	path, _ := proxywasm.GetHttpRequestHeader(":path")
	method, _ := proxywasm.GetHttpRequestHeader(":method")
	if path == "" || method == "" {
		sendTextResponse(400, "Missing :path or :method header")
		return types.ActionPause
	}

	switch {
	case path == "/generate-token" && method == "POST":
		return ctx.handleGenerateToken()
	case path == "/verify-token" && method == "GET":
		return ctx.handleVerifyToken()
	default:
		return ctx.handleProtectedRequest()
	}
}

func (ctx *httpContext) handleGenerateToken() types.Action {
	userID, err := proxywasm.GetHttpRequestHeader("x-user-id")
	if err != nil || userID == "" {
		sendTextResponse(400, "Missing x-user-id header")
		return types.ActionPause
	}
	if !utf8.ValidString(userID) {
		sendTextResponse(400, "Invalid x-user-id header")
		return types.ActionPause
	}

	// Optional expiration override; invalid values fall back to the default.
	expiration := ctx.config.DefaultExpirationMinutes
	if header, err := proxywasm.GetHttpRequestHeader("x-expiration-minutes"); err == nil {
		if minutes, err := strconv.Atoi(header); err == nil && isValidExpiration(minutes) {
			expiration = minutes
		}
	}

	token, err := ctx.generateJWT(userID, expiration)
	if err != nil {
		proxywasm.LogErrorf("Failed to generate JWT: %v", err)
		sendTextResponse(500, "Failed to generate token")
		return types.ActionPause
	}

	sendJSONResponse(200, tokenResponse{
		Token:     token,
		ExpiresIn: expiration * 60,
		TokenType: "Bearer",
	})
	return types.ActionPause
}

func (ctx *httpContext) handleVerifyToken() types.Action {
	authorization, err := proxywasm.GetHttpRequestHeader("authorization")
	if err != nil || authorization == "" {
		sendTextResponse(401, "Missing Authorization header")
		return types.ActionPause
	}

	token, found := strings.CutPrefix(authorization, "Bearer ")
	if !found {
		sendTextResponse(401, "Invalid Authorization format")
		return types.ActionPause
	}

	if _, err := ctx.verifyJWT(token); err != nil {
		sendJSONResponse(401, verifyResponse{Valid: false, Message: err.Error()})
		return types.ActionPause
	}
	sendJSONResponse(200, verifyResponse{Valid: true, Message: "Token is valid"})
	return types.ActionPause
}

// handleProtectedRequest validates the Bearer token of any other request, if
// present, and forwards the user claims to the backend.
func (ctx *httpContext) handleProtectedRequest() types.Action {
	authorization, err := proxywasm.GetHttpRequestHeader("authorization")
	if err != nil {
		return types.ActionContinue
	}
	token, found := strings.CutPrefix(authorization, "Bearer ")
	if !found {
		return types.ActionContinue
	}

	claims, err := ctx.verifyJWT(token)
	if err != nil {
		sendTextResponse(401, "Unauthorized: "+err.Error())
		return types.ActionPause
	}

	if claims.Sub != "" {
		if err := proxywasm.AddHttpRequestHeader("x-jwt-user", claims.Sub); err != nil {
			proxywasm.LogErrorf("Failed to add x-jwt-user header: %v", err)
		}
	}
	if claims.Plan != "" {
		if err := proxywasm.AddHttpRequestHeader("x-jwt-plan", claims.Plan); err != nil {
			proxywasm.LogErrorf("Failed to add x-jwt-plan header: %v", err)
		}
	}
	return types.ActionContinue
}

func (ctx *httpContext) generateJWT(userID string, expirationMinutes int) (string, error) {
	now := time.Now().Unix()

	// Registered claims.
	claims := jwtClaims{
		Sub: userID,
		Exp: now + int64(expirationMinutes)*60,
		Nbf: now,
		Iat: now,
	}

	// Public claims from the user's entitlements; unknown users get the free
	// tier.
	if userEntitlements, found := ctx.config.Data[userID]; found {
		claims.Plan = userEntitlements.Plan
		claims.Permissions = userEntitlements.Permissions
		claims.Roles = userEntitlements.Roles
	} else {
		claims.Plan = "free"
	}

	headerJSON, err := json.Marshal(jwtHeader{Alg: "HS256", Typ: "JWT"})
	if err != nil {
		return "", err
	}
	claimsJSON, err := json.Marshal(claims)
	if err != nil {
		return "", err
	}

	// Sign "<header>.<payload>" and append the signature.
	signingInput := base64.RawURLEncoding.EncodeToString(headerJSON) + "." +
		base64.RawURLEncoding.EncodeToString(claimsJSON)
	signature := hmacSHA256(ctx.config.SecretKey, signingInput)
	return signingInput + "." + base64.RawURLEncoding.EncodeToString(signature), nil
}

// verifyJWT checks the signature and time claims of the token and returns its
// claims. The error message is safe to return to the client.
func (ctx *httpContext) verifyJWT(token string) (*jwtClaims, error) {
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return nil, errors.New("Invalid token format")
	}

	signingInput := parts[0] + "." + parts[1]
	expectedSignature := base64.RawURLEncoding.EncodeToString(
		hmacSHA256(ctx.config.SecretKey, signingInput))
	if !hmac.Equal([]byte(parts[2]), []byte(expectedSignature)) {
		return nil, errors.New("Invalid signature")
	}

	// Claims this plugin does not issue are ignored.
	payload, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return nil, errors.New("Invalid token encoding")
	}
	var claims jwtClaims
	if err := json.Unmarshal(payload, &claims); err != nil {
		return nil, errors.New("Invalid token payload")
	}

	now := time.Now().Unix()
	if claims.Exp < now-clockSkewSeconds {
		return nil, errors.New("Token expired")
	}
	if claims.Nbf > now+clockSkewSeconds {
		return nil, errors.New("Token not yet valid")
	}
	return &claims, nil
}

func hmacSHA256(key, data string) []byte {
	mac := hmac.New(sha256.New, []byte(key))
	mac.Write([]byte(data))
	return mac.Sum(nil)
}

func sendJSONResponse(statusCode uint32, data any) {
	body, err := json.Marshal(data)
	if err != nil {
		proxywasm.LogErrorf("Failed to marshal response: %v", err)
		sendTextResponse(500, "Internal server error")
		return
	}
	if err := proxywasm.SendHttpResponse(statusCode, [][2]string{
		{"content-type", "application/json"},
	}, body, -1); err != nil {
		proxywasm.LogErrorf("Failed to send response: %v", err)
	}
}

func sendTextResponse(statusCode uint32, message string) {
	if err := proxywasm.SendHttpResponse(statusCode, nil, []byte(message), -1); err != nil {
		proxywasm.LogErrorf("Failed to send response: %v", err)
	}
}

// [END serviceextensions_plugin_drafting_jwt_token]
