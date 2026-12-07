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

// [START serviceextensions_plugin_mcp_translation]
use log::{debug, warn};
use proxy_wasm::traits::*;
use proxy_wasm::types::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

// MCP revision used for the requests sent to the MCP server:
// https://modelcontextprotocol.io/specification/2026-07-28
const MCP_PROTOCOL_VERSION: &str = "2026-07-28";
// Agents call a tool with `POST /tools/{tool_name}` and send the tool
// arguments as a JSON object body.
const TOOLS_PATH_PREFIX: &str = "/tools/";
// Path of the MCP endpoint (Streamable HTTP transport) on the backend.
const MCP_ENDPOINT_PATH: &str = "/mcp";
// Identifies this plugin as the MCP client on every request.
const CLIENT_NAME: &str = "service-extensions-mcp-translation";
const CLIENT_VERSION: &str = "1.0.0";
// W3C trace context headers, copied into `_meta` under the same names.
const TRACE_CONTEXT_HEADERS: [&str; 3] = ["traceparent", "tracestate", "baggage"];
// Agent context headers, moved into `_meta` under custom keys. Replace the
// `com.example` prefix with the reverse DNS name of your organization.
const AGENT_CONTEXT_HEADERS: [(&str, &str); 2] = [
    ("x-conversation-id", "com.example/conversationId"),
    ("x-user-id", "com.example/userId"),
];

proxy_wasm::main! {{
    proxy_wasm::set_log_level(LogLevel::Trace);
    proxy_wasm::set_http_context(|_, _| -> Box<dyn HttpContext> {
        Box::new(MyHttpContext::default())
    });
}}

// JSON-RPC request for the MCP `tools/call` method.
#[derive(Serialize)]
struct CallToolRequest<'a> {
    jsonrpc: &'static str,
    id: String,
    method: &'static str,
    params: CallToolParams<'a>,
}

#[derive(Serialize)]
struct CallToolParams<'a> {
    name: &'a str,
    arguments: Map<String, Value>,
    #[serde(rename = "_meta")]
    meta: Map<String, Value>,
}

// JSON-RPC message from the MCP server: the response to the request, or a
// notification (it has a `method`) sent before the response on an SSE stream.
#[derive(Deserialize)]
struct JsonRpcMessage {
    jsonrpc: String,
    method: Option<Value>,
    result: Option<Value>,
    error: Option<Value>,
}

// Error returned to the agent.
#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: String,
    // JSON-RPC error or `input_required` result from the MCP server, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<Value>,
}

impl ErrorBody {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        ErrorBody {
            error: ErrorDetail {
                code,
                message: message.into(),
                details: None,
            },
        }
    }
}

#[derive(Clone, Copy)]
enum ResponseFormat {
    Json,
    EventStream,
}

#[derive(Default)]
struct MyHttpContext {
    // Tool called by the agent. Set only while the request is translated.
    tool_name: Option<String>,
    // `_meta` of the MCP request, collected from the request headers.
    request_meta: Map<String, Value>,
    // Format of the MCP server response. Set only if it is translated back.
    response_format: Option<ResponseFormat>,
}

impl Context for MyHttpContext {}

impl HttpContext for MyHttpContext {
    fn on_http_request_headers(&mut self, _: usize, end_of_stream: bool) -> Action {
        // Only agent tool calls are translated. Other traffic, such as MCP
        // clients that call the MCP endpoint directly, passes through.
        let path = self.get_http_request_header(":path").unwrap_or_default();
        let is_post = self.get_http_request_header(":method").as_deref() == Some("POST");
        let tool_path = match path.strip_prefix(TOOLS_PATH_PREFIX) {
            Some(tool_path) if is_post => tool_path,
            _ => return Action::Continue,
        };
        let tool_name = tool_path.split('?').next().unwrap_or_default();
        if !is_valid_tool_name(tool_name) {
            return self.send_error(
                400,
                ErrorBody::new(
                    "MCP_INVALID_TOOL_NAME",
                    "Tool name must be 1 to 128 characters from A-Z, a-z, 0-9, '_', '-' and '.'",
                ),
            );
        }
        let content_type = self.get_http_request_header("content-type");
        if !has_media_type(content_type.as_deref(), "application/json") {
            return self.send_error(
                415,
                ErrorBody::new(
                    "MCP_UNSUPPORTED_MEDIA_TYPE",
                    "Tool arguments must be sent as application/json",
                ),
            );
        }
        if end_of_stream {
            return self.send_error(400, empty_body_error());
        }

        // Every MCP request carries the protocol version and the client
        // capabilities, because the protocol keeps no session state.
        let mut meta = Map::new();
        meta.insert(
            "io.modelcontextprotocol/protocolVersion".to_string(),
            Value::from(MCP_PROTOCOL_VERSION),
        );
        // This plugin cannot answer elicitation, sampling or roots requests.
        meta.insert(
            "io.modelcontextprotocol/clientCapabilities".to_string(),
            Value::Object(Map::new()),
        );
        let mut client_info = Map::new();
        client_info.insert("name".to_string(), Value::from(CLIENT_NAME));
        client_info.insert("version".to_string(), Value::from(CLIENT_VERSION));
        meta.insert(
            "io.modelcontextprotocol/clientInfo".to_string(),
            Value::Object(client_info),
        );
        for header in TRACE_CONTEXT_HEADERS {
            if let Some(value) = self.get_http_request_header(header) {
                meta.insert(header.to_string(), Value::from(value));
            }
        }
        for (header, meta_key) in AGENT_CONTEXT_HEADERS {
            if let Some(value) = self.get_http_request_header(header) {
                meta.insert(meta_key.to_string(), Value::from(value));
                self.set_http_request_header(header, None);
            }
        }

        // Streamable HTTP mirrors the JSON-RPC method and tool name into
        // headers, so that intermediaries can route without parsing the body.
        // Headers can only be changed in this callback, which is why the tool
        // name comes from the path and not from the body.
        self.set_http_request_header(":path", Some(MCP_ENDPOINT_PATH));
        self.set_http_request_header("accept", Some("application/json, text/event-stream"));
        self.set_http_request_header("mcp-protocol-version", Some(MCP_PROTOCOL_VERSION));
        self.set_http_request_header("mcp-method", Some("tools/call"));
        self.set_http_request_header("mcp-name", Some(tool_name));
        // The body is replaced with a JSON-RPC request, so its original type
        // and length no longer apply.
        self.set_http_request_header("content-type", Some("application/json"));
        self.set_http_request_header("content-length", None);
        // The response is parsed, so it must not be compressed.
        self.set_http_request_header("accept-encoding", Some("identity"));

        self.tool_name = Some(tool_name.to_string());
        self.request_meta = meta;
        Action::Continue
    }

    fn on_http_request_body(&mut self, body_size: usize, end_of_stream: bool) -> Action {
        let Some(tool_name) = self.tool_name.as_deref() else {
            return Action::Continue;
        };
        if !end_of_stream {
            // Buffer the body until it is complete, then parse it as a whole.
            return Action::Pause;
        }
        if body_size == 0 {
            return self.send_error(400, empty_body_error());
        }
        let body = self.get_http_request_body(0, body_size).unwrap_or_default();
        let arguments = match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(arguments)) => arguments,
            Ok(_) => {
                return self.send_error(
                    400,
                    ErrorBody::new(
                        "MCP_INVALID_ARGUMENTS",
                        "Tool arguments must be a JSON object",
                    ),
                )
            }
            Err(e) => {
                return self.send_error(
                    400,
                    ErrorBody::new(
                        "MCP_REQUEST_PARSE_ERROR",
                        format!("Request body is not valid JSON: {}", e),
                    ),
                )
            }
        };
        let request = CallToolRequest {
            jsonrpc: "2.0",
            id: Uuid::new_v4().to_string(),
            method: "tools/call",
            params: CallToolParams {
                name: tool_name,
                arguments,
                meta: std::mem::take(&mut self.request_meta),
            },
        };
        self.set_http_request_body(0, body_size, &to_json(&request));
        debug!("Sent tools/call request for tool {}", tool_name);
        Action::Continue
    }

    fn on_http_response_headers(&mut self, _: usize, _: bool) -> Action {
        if self.tool_name.is_none() {
            return Action::Continue;
        }
        let content_type = self.get_http_response_header("content-type");
        self.response_format = if has_media_type(content_type.as_deref(), "application/json") {
            Some(ResponseFormat::Json)
        } else if has_media_type(content_type.as_deref(), "text/event-stream") {
            Some(ResponseFormat::EventStream)
        } else {
            // For example an authorization challenge from the MCP server.
            None
        };
        if self.response_format.is_some() {
            // The agent always receives a single JSON object.
            self.set_http_response_header("content-type", Some("application/json"));
            self.set_http_response_header("content-length", None);
        }
        Action::Continue
    }

    fn on_http_response_body(&mut self, body_size: usize, end_of_stream: bool) -> Action {
        let Some(format) = self.response_format else {
            return Action::Continue;
        };
        if !end_of_stream {
            // Buffer the body until it is complete, then parse it as a whole.
            return Action::Pause;
        }
        let body = self
            .get_http_response_body(0, body_size)
            .unwrap_or_default();
        let response = match format {
            ResponseFormat::Json => match parse_json_rpc(&body) {
                Some(response) => Ok(response),
                // Not JSON-RPC, for example an OAuth error from the MCP
                // server: the agent receives it unchanged.
                None => return Action::Continue,
            },
            ResponseFormat::EventStream => find_event_stream_response(&body).ok_or_else(|| {
                ErrorBody::new(
                    "MCP_RESPONSE_PARSE_ERROR",
                    "MCP server stream has no JSON-RPC response",
                )
            }),
        };
        // An immediate response is not possible here, because the response
        // may already be streaming to the agent. Errors are returned in the
        // body instead, with the status code sent by the MCP server.
        let agent_body = match response.and_then(translate_response) {
            Ok(result) => to_json(&result),
            Err(error) => {
                warn!(
                    "Returning {} to the agent: {}",
                    error.error.code, error.error.message
                );
                to_json(&error)
            }
        };
        self.set_http_response_body(0, body_size, &agent_body);
        Action::Continue
    }
}

impl MyHttpContext {
    // Rejects the agent request with an immediate JSON error response.
    fn send_error(&mut self, status_code: u32, error: ErrorBody) -> Action {
        warn!(
            "Rejecting tool call with {}: {}",
            error.error.code, error.error.message
        );
        // The response is generated here, so it must not be translated.
        self.tool_name = None;
        self.send_http_response(
            status_code,
            vec![
                ("content-type", "application/json"),
                ("x-mcp-filter-error", "true"),
            ],
            Some(&to_json(&error)),
        );
        Action::Pause
    }
}

fn empty_body_error() -> ErrorBody {
    ErrorBody::new(
        "MCP_EMPTY_REQUEST_BODY",
        "Tool arguments must be sent as a JSON object body",
    )
}

// Tool names SHOULD only use these characters, which also makes them safe to
// send in the `Mcp-Name` header without Base64 encoding.
fn is_valid_tool_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

// Compares the media type of a Content-Type value, ignoring parameters such
// as `charset`.
fn has_media_type(content_type: Option<&str>, media_type: &str) -> bool {
    content_type.map_or(false, |value| {
        value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case(media_type)
    })
}

// Parses a JSON-RPC 2.0 message. Returns None for other JSON, such as an
// OAuth error.
fn parse_json_rpc(data: &[u8]) -> Option<JsonRpcMessage> {
    serde_json::from_slice::<JsonRpcMessage>(data)
        .ok()
        .filter(|message| message.jsonrpc == "2.0")
}

// Translates the JSON-RPC response of the MCP server into the body returned
// to the agent: the tool result, or an error.
fn translate_response(response: JsonRpcMessage) -> Result<Map<String, Value>, ErrorBody> {
    if let Some(error) = response.error {
        let mut body = ErrorBody::new("MCP_PROTOCOL_ERROR", "MCP server returned an error");
        body.error.details = Some(error);
        return Err(body);
    }
    let Some(Value::Object(mut result)) = response.result else {
        return Err(ErrorBody::new(
            "MCP_INVALID_RESPONSE",
            "MCP response has no result object",
        ));
    };
    // Tool execution errors (`isError: true`) are results too: they are
    // returned to the agent so that the model can correct the call.
    match result.remove("resultType") {
        // Servers on revisions before 2026-07-28 do not send resultType.
        None => Ok(result),
        Some(Value::String(result_type)) if result_type == "complete" => Ok(result),
        // The plugin declares no client capabilities, so the server can only
        // ask for a retry of the request with its `requestState`. The plugin
        // does not retry requests, so the result is returned as an error.
        Some(result_type @ Value::String(_)) if result_type == "input_required" => {
            result.insert("resultType".to_string(), result_type);
            let mut body = ErrorBody::new(
                "MCP_INPUT_REQUIRED",
                "MCP server returned an input_required result, which this plugin does not support",
            );
            body.error.details = Some(Value::Object(result));
            Err(body)
        }
        Some(_) => Err(ErrorBody::new(
            "MCP_INVALID_RESPONSE",
            "MCP result has an unsupported resultType",
        )),
    }
}

// Returns the JSON-RPC response from a Server-Sent Events stream, skipping the
// notifications, such as progress updates, that the server can send before it.
fn find_event_stream_response(body: &[u8]) -> Option<JsonRpcMessage> {
    let mut data = String::new();
    // An empty line ends an event. The final empty line also ends an event
    // that is not followed by one before the stream closes.
    for line in String::from_utf8_lossy(body)
        .lines()
        .chain(std::iter::once(""))
    {
        if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        } else if line.is_empty() && !data.is_empty() {
            match parse_json_rpc(data.as_bytes()) {
                Some(message) if message.method.is_none() => return Some(message),
                _ => data.clear(),
            }
        }
    }
    None
}

// Serializing these types cannot fail: all map keys are strings.
fn to_json<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}
// [END serviceextensions_plugin_mcp_translation]
