// Copyright 2026 Google LLC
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
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use log::{error, info, warn};
use proxy_wasm::traits::*;
use proxy_wasm::types::*;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::UNIX_EPOCH;

type HmacSha256 = Hmac<Sha256>;

// Tolerance applied to "exp" and "nbf" checks so that tokens generated on a
// machine with a slightly different clock are still accepted.
const CLOCK_SKEW_SECONDS: i64 = 60;

const DEFAULT_EXPIRATION_MINUTES: i64 = 60;
// Upper bound for token lifetimes (one year).
const MAX_EXPIRATION_MINUTES: i64 = 365 * 24 * 60;

const DEFAULT_SECRET_KEY: &str = "default_secret_key_change_me";

// Base64url encoding of the JOSE header {"alg":"HS256","typ":"JWT"}.
const ENCODED_JWT_HEADER: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";

proxy_wasm::main! {{
    proxy_wasm::set_log_level(LogLevel::Info);
    proxy_wasm::set_root_context(|_| -> Box<dyn RootContext> {
        Box::new(JwtRootContext { state: None })
    });
}}

// Public claims added to a user's tokens.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Entitlements {
    plan: String,
    permissions: Vec<String>,
    roles: Vec<String>,
}

// Plugin configuration, supplied as JSON (see config.data).
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    // HMAC-SHA256 signing key.
    secret_key: String,
    // Token lifetime used when the request does not override it.
    default_expiration_minutes: i64,
    // Entitlements keyed by user ID.
    data: HashMap<String, Entitlements>,
}

// JWT payload with registered and public claims. Claims this plugin does not
// issue are ignored when a token is parsed.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Claims {
    #[serde(skip_serializing_if = "String::is_empty")]
    sub: String,
    exp: i64,
    nbf: i64,
    iat: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    plan: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    permissions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    roles: Vec<String>,
}

// Response body of the token generation endpoint.
#[derive(Serialize)]
struct TokenResponse {
    token: String,
    expires_in: i64,
    token_type: &'static str,
}

// Response body of the token verification endpoint.
#[derive(Serialize)]
struct VerifyResponse {
    valid: bool,
    message: &'static str,
}

fn is_valid_expiration(minutes: i64) -> bool {
    minutes > 0 && minutes <= MAX_EXPIRATION_MINUTES
}

// State shared by all requests, built once in on_configure.
struct State {
    config: Config,
    // HMAC-SHA256 keyed with the secret key; cloned for every signature.
    mac: HmacSha256,
}

struct JwtRootContext {
    state: Option<Rc<State>>,
}

impl Context for JwtRootContext {}

impl RootContext for JwtRootContext {
    fn on_configure(&mut self, _: usize) -> bool {
        // Typed parsing rejects fields of the wrong type; unknown fields are
        // rejected too so that typos in the configuration are reported.
        let data = self.get_plugin_configuration().unwrap_or_default();
        let mut config: Config = match serde_json::from_slice(&data) {
            Ok(config) => config,
            Err(e) => {
                error!("Configuration parse error: {}", e);
                return false;
            }
        };

        if config.secret_key.is_empty() {
            warn!("No secret_key configured, using default (INSECURE)");
            config.secret_key = DEFAULT_SECRET_KEY.to_string();
        }

        if config.default_expiration_minutes == 0 {
            config.default_expiration_minutes = DEFAULT_EXPIRATION_MINUTES;
        } else if !is_valid_expiration(config.default_expiration_minutes) {
            error!(
                "default_expiration_minutes must be between 1 and {}",
                MAX_EXPIRATION_MINUTES
            );
            return false;
        }

        let mac = match HmacSha256::new_from_slice(config.secret_key.as_bytes()) {
            Ok(mac) => mac,
            Err(e) => {
                error!("Invalid secret_key: {}", e);
                return false;
            }
        };

        info!("Loaded {} entries into entitlements", config.data.len());
        self.state = Some(Rc::new(State { config, mac }));
        true
    }

    fn create_http_context(&self, _: u32) -> Option<Box<dyn HttpContext>> {
        let state = Rc::clone(self.state.as_ref()?);
        Some(Box::new(JwtHttpContext { state }))
    }

    fn get_type(&self) -> Option<ContextType> {
        Some(ContextType::HttpContext)
    }
}

struct JwtHttpContext {
    state: Rc<State>,
}

impl Context for JwtHttpContext {}

// Headers are read as bytes: the string getters of the SDK panic on values
// that are not valid UTF-8.
impl HttpContext for JwtHttpContext {
    fn on_http_request_headers(&mut self, _: usize, _: bool) -> Action {
        // Fail closed: every request must carry :path and :method.
        let path = self
            .get_http_request_header_bytes(":path")
            .unwrap_or_default();
        let method = self
            .get_http_request_header_bytes(":method")
            .unwrap_or_default();
        if path.is_empty() || method.is_empty() {
            self.send_text_response(400, "Missing :path or :method header");
            return Action::Pause;
        }

        match (path.as_slice(), method.as_slice()) {
            (b"/generate-token", b"POST") => self.handle_generate_token(),
            (b"/verify-token", b"GET") => self.handle_verify_token(),
            _ => self.handle_protected_request(),
        }
    }
}

impl JwtHttpContext {
    fn handle_generate_token(&self) -> Action {
        let user_id = match self.get_http_request_header_bytes("x-user-id") {
            Some(user_id) if !user_id.is_empty() => user_id,
            _ => {
                self.send_text_response(400, "Missing x-user-id header");
                return Action::Pause;
            }
        };
        let user_id = match String::from_utf8(user_id) {
            Ok(user_id) => user_id,
            Err(_) => {
                self.send_text_response(400, "Invalid x-user-id header");
                return Action::Pause;
            }
        };

        // Optional expiration override; invalid values fall back to the default.
        let expiration = self
            .get_http_request_header_bytes("x-expiration-minutes")
            .and_then(|value| std::str::from_utf8(&value).ok()?.parse().ok())
            .filter(|minutes| is_valid_expiration(*minutes))
            .unwrap_or(self.state.config.default_expiration_minutes);

        match self.generate_jwt(user_id, expiration) {
            Ok(token) => self.send_json_response(
                200,
                &TokenResponse {
                    token,
                    expires_in: expiration * 60,
                    token_type: "Bearer",
                },
            ),
            Err(e) => {
                error!("Failed to generate JWT: {}", e);
                self.send_text_response(500, "Failed to generate token");
            }
        }
        Action::Pause
    }

    fn handle_verify_token(&self) -> Action {
        let authorization = match self.get_http_request_header_bytes("authorization") {
            Some(authorization) if !authorization.is_empty() => authorization,
            _ => {
                self.send_text_response(401, "Missing Authorization header");
                return Action::Pause;
            }
        };
        let Some(token) = authorization.strip_prefix(b"Bearer ") else {
            self.send_text_response(401, "Invalid Authorization format");
            return Action::Pause;
        };

        let response = match self.verify_jwt(token) {
            Ok(_) => VerifyResponse {
                valid: true,
                message: "Token is valid",
            },
            Err(message) => VerifyResponse {
                valid: false,
                message,
            },
        };
        self.send_json_response(if response.valid { 200 } else { 401 }, &response);
        Action::Pause
    }

    // Validates the Bearer token of any other request, if present, and
    // forwards the user claims to the backend.
    fn handle_protected_request(&self) -> Action {
        let Some(authorization) = self.get_http_request_header_bytes("authorization") else {
            return Action::Continue;
        };
        let Some(token) = authorization.strip_prefix(b"Bearer ") else {
            return Action::Continue;
        };

        let claims = match self.verify_jwt(token) {
            Ok(claims) => claims,
            Err(message) => {
                self.send_text_response(401, &format!("Unauthorized: {}", message));
                return Action::Pause;
            }
        };

        if !claims.sub.is_empty() {
            self.add_http_request_header("x-jwt-user", &claims.sub);
        }
        if !claims.plan.is_empty() {
            self.add_http_request_header("x-jwt-plan", &claims.plan);
        }
        Action::Continue
    }

    fn generate_jwt(&self, user_id: String, expiration_minutes: i64) -> serde_json::Result<String> {
        let now = self.now_seconds();

        // Public claims from the user's entitlements; unknown users get the free
        // tier.
        let (plan, permissions, roles) = match self.state.config.data.get(&user_id) {
            Some(entitlements) => (
                entitlements.plan.clone(),
                entitlements.permissions.clone(),
                entitlements.roles.clone(),
            ),
            None => ("free".to_string(), Vec::new(), Vec::new()),
        };
        let claims = Claims {
            sub: user_id,
            exp: now + expiration_minutes * 60,
            nbf: now,
            iat: now,
            plan,
            permissions,
            roles,
        };
        let claims_json = serde_json::to_vec(&claims)?;

        // Sign "<header>.<payload>" and append the signature.
        let mut token = format!("{}.", ENCODED_JWT_HEADER);
        URL_SAFE_NO_PAD.encode_string(claims_json, &mut token);
        let mut mac = self.state.mac.clone();
        mac.update(token.as_bytes());
        token.push('.');
        URL_SAFE_NO_PAD.encode_string(mac.finalize().into_bytes(), &mut token);
        Ok(token)
    }

    // Checks the signature and time claims of the token and returns its
    // claims. The error message is safe to return to the client.
    fn verify_jwt(&self, token: &[u8]) -> Result<Claims, &'static str> {
        let mut parts = token.split(|&byte| byte == b'.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("Invalid token format");
        };

        // verify_slice() compares in constant time so that response timing does
        // not reveal how many leading bytes of a forged signature are correct.
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| "Invalid signature")?;
        let mut mac = self.state.mac.clone();
        mac.update(&token[..header.len() + 1 + payload.len()]);
        mac.verify_slice(&signature)
            .map_err(|_| "Invalid signature")?;

        let payload = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| "Invalid token encoding")?;
        let claims: Claims =
            serde_json::from_slice(&payload).map_err(|_| "Invalid token payload")?;

        let now = self.now_seconds();
        if claims.exp < now - CLOCK_SKEW_SECONDS {
            return Err("Token expired");
        }
        if claims.nbf > now + CLOCK_SKEW_SECONDS {
            return Err("Token not yet valid");
        }
        Ok(claims)
    }

    fn now_seconds(&self) -> i64 {
        self.get_current_time()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    fn send_json_response<T: Serialize>(&self, status_code: u32, body: &T) {
        match serde_json::to_vec(body) {
            Ok(body) => self.send_http_response(
                status_code,
                vec![("content-type", "application/json")],
                Some(&body),
            ),
            Err(e) => {
                error!("Failed to serialize response: {}", e);
                self.send_text_response(500, "Internal server error");
            }
        }
    }

    fn send_text_response(&self, status_code: u32, message: &str) {
        self.send_http_response(status_code, vec![], Some(message.as_bytes()));
    }
}
// [END serviceextensions_plugin_drafting_jwt_token]
