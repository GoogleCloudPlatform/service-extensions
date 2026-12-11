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
#include <openssl/digest.h>
#include <openssl/hmac.h>
#include <openssl/mem.h>

#include <chrono>
#include <cstdint>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include "absl/status/status.h"
#include "absl/status/statusor.h"
#include "absl/strings/escaping.h"
#include "absl/strings/numbers.h"
#include "absl/strings/str_cat.h"
#include "absl/strings/str_split.h"
#include "absl/strings/strip.h"
#include "google/protobuf/json/json.h"
#include "proxy_wasm_intrinsics.h"
#include "samples/drafting_jwt_token/jwt_token.pb.h"

using serviceextensions::drafting_jwt_token::JwtClaims;
using serviceextensions::drafting_jwt_token::JwtConfig;
using serviceextensions::drafting_jwt_token::JwtHeader;
using serviceextensions::drafting_jwt_token::TokenResponse;
using serviceextensions::drafting_jwt_token::VerifyResponse;

namespace {

// Tolerance applied to "exp" and "nbf" checks so that tokens generated on a
// machine with a slightly different clock are still accepted.
constexpr int64_t kClockSkewSeconds = 60;

constexpr int kDefaultExpirationMinutes = 60;
// Upper bound for token lifetimes (one year).
constexpr int kMaxExpirationMinutes = 365 * 24 * 60;

bool IsValidExpiration(int minutes) {
  return minutes > 0 && minutes <= kMaxExpirationMinutes;
}

int64_t NowSeconds() {
  return std::chrono::duration_cast<std::chrono::seconds>(
             std::chrono::system_clock::now().time_since_epoch())
      .count();
}

// Base64 URL-safe encoding without padding, as used by JWT (RFC 7515).
std::string Base64UrlEncode(std::string_view input) {
  return absl::WebSafeBase64Escape(input);
}

// HMAC-SHA256 of `data` keyed with `key`. Returns an empty string on failure.
std::string HmacSha256(std::string_view key, std::string_view data) {
  unsigned char digest[EVP_MAX_MD_SIZE];
  unsigned int digest_len = 0;
  if (HMAC(EVP_sha256(), key.data(), key.size(),
           reinterpret_cast<const unsigned char*>(data.data()), data.size(),
           digest, &digest_len) == nullptr) {
    return "";
  }
  return std::string(reinterpret_cast<const char*>(digest), digest_len);
}

// Compares in constant time so that response timing does not reveal how many
// leading characters of a forged signature are correct.
bool ConstantTimeEquals(std::string_view a, std::string_view b) {
  return a.size() == b.size() &&
         CRYPTO_memcmp(a.data(), b.data(), a.size()) == 0;
}

// Serializes `message` as compact JSON, keeping proto field names such as
// "expires_in". Fails if a string field is not valid UTF-8.
absl::StatusOr<std::string> ToJson(const google::protobuf::Message& message) {
  google::protobuf::json::PrintOptions options;
  options.preserve_proto_field_names = true;
  std::string json;
  absl::Status status =
      google::protobuf::json::MessageToJsonString(message, &json, options);
  if (!status.ok()) {
    return status;
  }
  return json;
}

}  // namespace

class JWTPluginRootContext : public RootContext {
 public:
  explicit JWTPluginRootContext(uint32_t id, std::string_view root_id)
      : RootContext(id, root_id) {}

  bool onConfigure(size_t config_size) override;

  const JwtConfig& config() const { return config_; }

 private:
  JwtConfig config_;
};

class JWTPluginContext : public Context {
 public:
  explicit JWTPluginContext(uint32_t id, RootContext* root)
      : Context(id, root), root_(static_cast<JWTPluginRootContext*>(root)) {}

  FilterHeadersStatus onRequestHeaders(uint32_t headers,
                                       bool end_of_stream) override;

 private:
  absl::StatusOr<std::string> generateJWT(const std::string& user_id,
                                          int expiration_minutes);
  // Returns "valid" and fills `claims` on success, or an error message.
  std::string verifyJWT(std::string_view token, JwtClaims& claims);
  void sendVerifyResponse(bool valid, std::string_view message);

  const JWTPluginRootContext* root_;
};

bool JWTPluginRootContext::onConfigure(size_t config_size) {
  auto configuration_data =
      getBufferBytes(WasmBufferType::PluginConfiguration, 0, config_size);

  // The proto schema rejects fields of the wrong type and unknown fields.
  JwtConfig config;
  absl::Status status = google::protobuf::json::JsonStringToMessage(
      configuration_data->view(), &config);
  if (!status.ok()) {
    LOG_ERROR(absl::StrCat("Configuration parse error: ", status.message()));
    return false;
  }

  if (config.secret_key().empty()) {
    LOG_WARN("No secret_key configured, using default (INSECURE)");
    config.set_secret_key("default_secret_key_change_me");
  }

  if (config.default_expiration_minutes() == 0) {
    config.set_default_expiration_minutes(kDefaultExpirationMinutes);
  } else if (!IsValidExpiration(config.default_expiration_minutes())) {
    LOG_ERROR(absl::StrCat("default_expiration_minutes must be between 1 and ",
                           kMaxExpirationMinutes));
    return false;
  }

  config_ = std::move(config);
  LOG_INFO(absl::StrCat("Loaded ", config_.data_size(),
                        " entries into entitlements"));
  return true;
}

absl::StatusOr<std::string> JWTPluginContext::generateJWT(
    const std::string& user_id, int expiration_minutes) {
  const JwtConfig& config = root_->config();
  const int64_t now_seconds = NowSeconds();

  JwtHeader header;
  header.set_alg("HS256");
  header.set_typ("JWT");

  // Registered claims.
  JwtClaims claims;
  claims.set_sub(user_id);
  claims.set_exp(
      static_cast<uint32_t>(now_seconds + int64_t{expiration_minutes} * 60));
  claims.set_nbf(static_cast<uint32_t>(now_seconds));
  claims.set_iat(static_cast<uint32_t>(now_seconds));

  // Public claims from the user's entitlements; unknown users get the free
  // tier.
  auto it = config.data().find(user_id);
  if (it != config.data().end()) {
    claims.set_plan(it->second.plan());
    *claims.mutable_permissions() = it->second.permissions();
    *claims.mutable_roles() = it->second.roles();
  } else {
    claims.set_plan("free");
  }

  absl::StatusOr<std::string> header_json = ToJson(header);
  if (!header_json.ok()) {
    return header_json.status();
  }
  absl::StatusOr<std::string> claims_json = ToJson(claims);
  if (!claims_json.ok()) {
    return claims_json.status();
  }

  // Sign "<header>.<payload>" and append the signature.
  std::string signing_input = absl::StrCat(
      Base64UrlEncode(*header_json), ".", Base64UrlEncode(*claims_json));
  std::string signature = HmacSha256(config.secret_key(), signing_input);
  if (signature.empty()) {
    return absl::InternalError("HMAC computation failed");
  }
  return absl::StrCat(signing_input, ".", Base64UrlEncode(signature));
}

std::string JWTPluginContext::verifyJWT(std::string_view token,
                                        JwtClaims& claims) {
  std::vector<std::string_view> parts = absl::StrSplit(token, '.');
  if (parts.size() != 3) {
    return "Invalid token format";
  }

  // Verify signature.
  std::string signing_input = absl::StrCat(parts[0], ".", parts[1]);
  std::string expected_signature =
      HmacSha256(root_->config().secret_key(), signing_input);
  if (expected_signature.empty() ||
      !ConstantTimeEquals(parts[2], Base64UrlEncode(expected_signature))) {
    return "Invalid signature";
  }

  // Decode and parse payload. Claims this plugin does not issue are ignored.
  std::string payload;
  if (!absl::WebSafeBase64Unescape(parts[1], &payload)) {
    return "Invalid token encoding";
  }
  google::protobuf::json::ParseOptions options;
  options.ignore_unknown_fields = true;
  if (!google::protobuf::json::JsonStringToMessage(payload, &claims, options)
           .ok()) {
    return "Invalid token payload";
  }

  const int64_t now_seconds = NowSeconds();
  if (int64_t{claims.exp()} < now_seconds - kClockSkewSeconds) {
    return "Token expired";
  }
  if (int64_t{claims.nbf()} > now_seconds + kClockSkewSeconds) {
    return "Token not yet valid";
  }
  return "valid";
}

void JWTPluginContext::sendVerifyResponse(bool valid,
                                          std::string_view message) {
  VerifyResponse response;
  response.set_valid(valid);
  response.set_message(message);
  // Messages are fixed ASCII strings, so serialization cannot fail.
  sendLocalResponse(valid ? 200 : 401, "", ToJson(response).value_or(""),
                    {{"content-type", "application/json"}});
}

FilterHeadersStatus JWTPluginContext::onRequestHeaders(uint32_t headers,
                                                       bool end_of_stream) {
  auto path = getRequestHeader(":path");
  auto method = getRequestHeader(":method");
  // Fail closed: every request must carry :path and :method.
  if (!path || path->view().empty() || !method || method->view().empty()) {
    sendLocalResponse(400, "", "Missing :path or :method header", {});
    return FilterHeadersStatus::StopIteration;
  }

  // Token generation endpoint.
  if (path->view() == "/generate-token" && method->view() == "POST") {
    auto user_id_header = getRequestHeader("x-user-id");
    if (!user_id_header || user_id_header->view().empty()) {
      sendLocalResponse(400, "", "Missing x-user-id header", {});
      return FilterHeadersStatus::StopIteration;
    }

    // Optional expiration override; invalid values fall back to the default.
    int expiration = root_->config().default_expiration_minutes();
    auto exp_header = getRequestHeader("x-expiration-minutes");
    int parsed = 0;
    if (exp_header && absl::SimpleAtoi(exp_header->view(), &parsed) &&
        IsValidExpiration(parsed)) {
      expiration = parsed;
    }

    absl::StatusOr<std::string> jwt =
        generateJWT(std::string(user_id_header->view()), expiration);
    if (!jwt.ok()) {
      if (absl::IsInternal(jwt.status())) {
        sendLocalResponse(500, "", "Failed to generate token", {});
      } else {
        sendLocalResponse(400, "", "Invalid x-user-id header", {});
      }
      return FilterHeadersStatus::StopIteration;
    }

    TokenResponse response;
    response.set_token(*std::move(jwt));
    response.set_expires_in(expiration * 60);
    response.set_token_type("Bearer");
    // The token is ASCII, so serialization cannot fail.
    sendLocalResponse(200, "", ToJson(response).value_or(""),
                      {{"content-type", "application/json"}});
    return FilterHeadersStatus::StopIteration;
  }

  // Token verification endpoint.
  if (path->view() == "/verify-token" && method->view() == "GET") {
    auto auth_header = getRequestHeader("authorization");
    if (!auth_header || auth_header->view().empty()) {
      sendLocalResponse(401, "", "Missing Authorization header", {});
      return FilterHeadersStatus::StopIteration;
    }

    std::string_view token = auth_header->view();
    if (!absl::ConsumePrefix(&token, "Bearer ")) {
      sendLocalResponse(401, "", "Invalid Authorization format", {});
      return FilterHeadersStatus::StopIteration;
    }

    JwtClaims claims;
    std::string verification_result = verifyJWT(token, claims);
    if (verification_result == "valid") {
      sendVerifyResponse(true, "Token is valid");
    } else {
      sendVerifyResponse(false, verification_result);
    }
    return FilterHeadersStatus::StopIteration;
  }

  // For other requests, validate token if present.
  auto auth_header = getRequestHeader("authorization");
  if (auth_header) {
    std::string_view token = auth_header->view();
    if (absl::ConsumePrefix(&token, "Bearer ")) {
      JwtClaims claims;
      std::string verification_result = verifyJWT(token, claims);
      if (verification_result != "valid") {
        sendLocalResponse(
            401, "", absl::StrCat("Unauthorized: ", verification_result), {});
        return FilterHeadersStatus::StopIteration;
      }

      // Token is valid: forward user info to the backend.
      if (!claims.sub().empty()) {
        addRequestHeader("x-jwt-user", claims.sub());
      }
      if (!claims.plan().empty()) {
        addRequestHeader("x-jwt-plan", claims.plan());
      }
    }
  }

  return FilterHeadersStatus::Continue;
}

static RegisterContextFactory register_JWTPlugin(
    CONTEXT_FACTORY(JWTPluginContext), ROOT_FACTORY(JWTPluginRootContext));
// [END serviceextensions_plugin_drafting_jwt_token]
