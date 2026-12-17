# MCP Translation Plugin

This plugin lets an AI agent call the tools of a [Model Context Protocol](https://modelcontextprotocol.io) (MCP) server through the load balancer without implementing MCP itself. The agent sends `POST /tools/{tool_name}` with the tool arguments as a JSON object. The plugin translates the call into an MCP `tools/call` request for the [Streamable HTTP transport](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http) of the [2026-07-28 MCP specification](https://modelcontextprotocol.io/specification/2026-07-28), and translates the MCP response back into the tool result. Use this plugin when agents need to reach MCP-compliant tools behind an Application Load Balancer: `Agent -> Load Balancer (plugin) -> MCP server`. It operates during the **request headers**, **request body**, **response headers**, and **response body** processing phases.

## How It Works

1. **Request headers** (`on_http_request_headers`):
   - Only `POST /tools/{tool_name}` requests are translated. All other requests, such as MCP clients that call the MCP endpoint directly, pass through unchanged.
   - The plugin rejects the request with an immediate error if the tool name is invalid, the `Content-Type` is not `application/json`, or the request has no body (see [Error Responses](#error-responses)).
   - It rewrites `:path` to the MCP endpoint (`/mcp`) and adds the request headers that Streamable HTTP requires: `Accept: application/json, text/event-stream`, `MCP-Protocol-Version: 2026-07-28`, `Mcp-Method: tools/call`, and `Mcp-Name: {tool_name}`. Because the body is replaced, it sets `Content-Type: application/json` and removes `Content-Length`. It also sets `Accept-Encoding: identity`, because a compressed response could not be parsed.
   - It builds the `_meta` object of the MCP request. The required `io.modelcontextprotocol/protocolVersion` and `io.modelcontextprotocol/clientCapabilities` fields are always present, plus `io.modelcontextprotocol/clientInfo`. W3C trace context headers (`traceparent`, `tracestate`, `baggage`) are copied into `_meta` under the same names. The agent context headers `x-conversation-id` and `x-user-id` are moved into `_meta` as `com.example/conversationId` and `com.example/userId`, and removed from the request.

2. **Request body** (`on_http_request_body`): the plugin buffers the body until the end of the stream, parses it as a JSON object, and replaces it with the JSON-RPC request:

   ```json
   {
     "jsonrpc": "2.0",
     "id": "4f0f5f6e-7c55-4a5e-9a6f-1d1f2b3c4d5e",
     "method": "tools/call",
     "params": {
       "name": "get_weather",
       "arguments": { "location": "Seattle, WA" },
       "_meta": {
         "com.example/conversationId": "conv-123",
         "io.modelcontextprotocol/clientCapabilities": {},
         "io.modelcontextprotocol/clientInfo": {
           "name": "service-extensions-mcp-translation",
           "version": "1.0.0"
         },
         "io.modelcontextprotocol/protocolVersion": "2026-07-28",
         "traceparent": "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01"
       }
     }
   }
   ```

3. **Response headers** (`on_http_response_headers`): if the MCP server answers with `application/json` or `text/event-stream`, the plugin sets `Content-Type: application/json` and removes `Content-Length`. Other responses, such as a plain-text authorization challenge, pass through unchanged.

4. **Response body** (`on_http_response_body`): the plugin buffers the body until the end of the stream. For an SSE stream, it takes the JSON-RPC response and skips the notifications sent before it, such as progress updates. A JSON body that is not a JSON-RPC message, such as an OAuth error, passes through unchanged. For a JSON-RPC response, the plugin returns the `result` object to the agent without the protocol-level `resultType` field:

   ```json
   {
     "content": [{ "text": "Sunny, 22C", "type": "text" }],
     "isError": false
   }
   ```

   Tool execution errors (`isError: true`) are results too, so they are returned the same way and the model can correct its call.

## Error Responses

Every error has the form `{"error": {"code": "...", "message": "..."}}`. For `MCP_PROTOCOL_ERROR`, `details` contains the JSON-RPC error from the MCP server, and for `MCP_INPUT_REQUIRED` it contains the `input_required` result.

| Code | HTTP status | Cause |
|---|---|---|
| `MCP_INVALID_TOOL_NAME` | 400 | The tool name is not 1 to 128 characters from `A-Z`, `a-z`, `0-9`, `_`, `-`, and `.`. |
| `MCP_UNSUPPORTED_MEDIA_TYPE` | 415 | The request `Content-Type` is not `application/json`. |
| `MCP_EMPTY_REQUEST_BODY` | 400 | The request has no body. |
| `MCP_REQUEST_PARSE_ERROR` | 400 | The request body is not valid JSON. |
| `MCP_INVALID_ARGUMENTS` | 400 | The request body is not a JSON object. |
| `MCP_PROTOCOL_ERROR` | Sent by the MCP server | The MCP server returned a JSON-RPC error, for example an unknown tool or an unsupported protocol version. |
| `MCP_INPUT_REQUIRED` | Sent by the MCP server | The MCP server returned an `input_required` result, which asks the client to retry the request. This plugin does not retry requests. |
| `MCP_INVALID_RESPONSE` | Sent by the MCP server | The JSON-RPC response has no `result` object, or the result has an unknown `resultType`. |
| `MCP_RESPONSE_PARSE_ERROR` | Sent by the MCP server | The SSE stream has no JSON-RPC response. |

Errors for the request are immediate responses from the plugin and include the `x-mcp-filter-error: true` header. Errors for the response replace the response body and keep the status code from the MCP server, because a plugin cannot send an immediate response from the response body callback.

## Implementation Notes

- **Stateless MCP**: the 2026-07-28 revision has no `initialize` handshake and no `Mcp-Session-Id`. Every request carries its protocol version and client capabilities in `_meta`, so each agent call becomes one self-contained MCP request. The MCP server must support this revision: servers that only implement the session-based revisions (2025-11-25 and earlier) reject these requests.
- **Header mirroring**: Streamable HTTP requires `Mcp-Method` and `Mcp-Name` headers that match the JSON-RPC body, so that intermediaries can route without parsing it. Plugins can only change request headers in the request headers callback, before the body is available. This is why the agent passes the tool name in the path.
- **No client capabilities**: the plugin declares empty `clientCapabilities`, so MCP servers do not request elicitation, sampling, or roots. A server can still return an `input_required` result that asks for a retry with its `requestState`, which the plugin returns to the agent as an error.
- **Buffering**: request and response bodies are buffered until the end of the stream, because they are parsed as a whole. Each body mutation is limited to 128 KiB, and a plugin has limited memory for each stream, so this plugin suits small JSON payloads.
- **Untrusted context**: `x-conversation-id` and `x-user-id` are supplied by the agent and are not verified. MCP servers must not use them for authorization. Other headers, such as `Authorization`, pass through unchanged.
- **Limitations**: only `tools/call` is supported. Tool parameters that the server marks with `x-mcp-header` are not mirrored into `Mcp-Param-{Name}` headers, because their values are only available in the body. Other request headers pass through, so an agent that calls such a tool must send these headers itself. Otherwise, the MCP server rejects the call with a `HeaderMismatch` (`-32020`) error.

## Configuration

No configuration required. The following constants in `plugin.rs` can be adjusted for a deployment:

- `TOOLS_PATH_PREFIX`: path prefix of agent tool calls (`/tools/`).
- `MCP_ENDPOINT_PATH`: path of the MCP endpoint on the backend (`/mcp`).
- `AGENT_CONTEXT_HEADERS`: agent headers moved into `_meta`. Replace the `com.example` prefix with the reverse DNS name of your organization.
- `CLIENT_NAME` and `CLIENT_VERSION`: client identity sent in `io.modelcontextprotocol/clientInfo`.

## Build

Build the plugin for Rust from the `plugins/` directory:

```bash
# Rust
bazelisk build //samples/mcp_translation:plugin_rust.wasm
```

**Note**: Only Rust implementation is available for this plugin.

## Test

Run the unit tests defined in `tests.textpb`:

```bash
# Using Docker (recommended)
docker run -it -v $(pwd):/mnt \
    us-docker.pkg.dev/service-extensions-samples/plugins/wasm-tester:main \
    --proto /mnt/samples/mcp_translation/tests.textpb \
    --plugin /mnt/bazel-bin/samples/mcp_translation/plugin_rust.wasm

# Using Bazel
bazelisk test --test_output=all //samples/mcp_translation:tests
```

## Expected Behavior

Derived from [`tests.textpb`](tests.textpb):

| Scenario | Description |
|---|---|
| **ToolCallIsTranslatedToMcpRequest** | Translates a tool call into a `tools/call` request with the Streamable HTTP headers, identity encoding, trace context, and agent context in `_meta`. |
| **ToolCallWithoutContextHeaders** | Builds `_meta` with only the protocol fields, accepts and normalizes `Content-Type` parameters, and ignores the query string. |
| **McpClientRequestPassesThrough** | Leaves requests to the MCP endpoint and their responses unchanged. |
| **NonPostToolRequestPassesThrough** | Leaves non-`POST` requests to `/tools/` unchanged. |
| **InvalidToolNameIsRejected** | Rejects a tool name with characters outside the allowed set with a 400 response. |
| **NonJsonRequestIsRejected** | Rejects a non-JSON request with a 415 response. |
| **EmptyRequestBodyIsRejected** | Rejects an empty request body with `MCP_EMPTY_REQUEST_BODY`. |
| **InvalidJsonRequestBodyIsRejected** | Rejects a request body that is not valid JSON with `MCP_REQUEST_PARSE_ERROR`. |
| **NonObjectArgumentsAreRejected** | Rejects tool arguments that are not a JSON object with `MCP_INVALID_ARGUMENTS`. |
| **JsonResultIsReturnedToAgent** | Returns the result of a JSON response without `resultType`. |
| **EventStreamResultIsReturnedToAgent** | Returns the result of an SSE response, skipping comments and notifications, joining multi-line data, and accepting a final event without a trailing empty line. |
| **ResultWithoutResultTypeIsComplete** | Treats a result without `resultType`, from an earlier protocol revision, as complete. |
| **ProtocolErrorIsReturnedToAgent** | Returns a JSON-RPC error as `MCP_PROTOCOL_ERROR` with the original error in `details`. |
| **InputRequiredResultIsRejected** | Returns an `input_required` result as `MCP_INPUT_REQUIRED` with the result in `details`. |
| **UnknownResultTypeIsRejected** | Returns a result with an unknown `resultType` as `MCP_INVALID_RESPONSE`. |
| **ResponseWithoutResultIsRejected** | Returns a JSON-RPC response without `result` or `error` as `MCP_INVALID_RESPONSE`. |
| **EventStreamWithoutResponseIsRejected** | Returns an SSE stream that only has notifications as `MCP_RESPONSE_PARSE_ERROR`. |
| **NonJsonRpcResponsePassesThrough** | Leaves a JSON body that is not JSON-RPC, such as an OAuth error, unchanged. |
| **NonJsonResponsePassesThrough** | Leaves a non-JSON response, such as a plain-text authorization challenge, unchanged. |

The plugin tester cannot check immediate responses sent from the request body callback, so **EmptyRequestBodyIsRejected**, **InvalidJsonRequestBodyIsRejected**, and **NonObjectArgumentsAreRejected** check the rejection log. The format of the immediate error response is checked by **InvalidToolNameIsRejected** and **NonJsonRequestIsRejected**, which use the same code in the request headers callback.

## Available Languages

- [x] [Rust](plugin.rs)
- [ ] C++ (not available)
- [ ] Go (not available)
