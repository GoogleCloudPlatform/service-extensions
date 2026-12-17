local function test_body_chunks_common(handle, phase, expected_body, expected_chunks)
  run_test("bodyChunks on " .. phase .. " iterates over all chunks", function()
    local chunk_num = 0
    local all_chunks = ""
    for chunk in handle:bodyChunks() do
      local len = chunk:length()
      chunk_num = chunk_num + 1
      all_chunks = all_chunks .. chunk:getBytes(0, len)
    end
    assert(all_chunks == expected_body)
    assert(chunk_num == expected_chunks)
  end)
end

function envoy_on_request(request_handle)
  test_body_chunks_common(request_handle, "request", "Chunk 1Chunk 2Chunk 3", 3)
end

function envoy_on_response(response_handle)
  test_body_chunks_common(response_handle, "response", "Resp 1Resp 2Resp 3", 3)
end
