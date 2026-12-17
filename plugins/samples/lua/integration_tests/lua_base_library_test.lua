local function test_base_library_common(phase)
  run_test("base library on " .. phase .. " evaluates arithmetic", function()
    local x = 5
    local y = 10
    assert(x + y == 15)
  end)

  run_test("table library on " .. phase .. " inserts elements", function()
    local my_table = {}
    table.insert(my_table, "first")
    table.insert(my_table, "second")
    assert(#my_table == 2)
  end)

  run_test("string library on " .. phase .. " finds substring", function()
    local s = "hello world"
    assert(string.find(s, "world") ~= nil)
  end)

  run_test("math library on " .. phase .. " computes sqrt", function()
    local result = math.sqrt(16)
    assert(result == 4)
  end)

  run_test("dofile on " .. phase .. " is blocked", function()
    local ok = pcall(function() dofile("fake.lua") end)
    assert(not ok)
  end)

  run_test("io library on " .. phase .. " is isolated", function()
    local ok = pcall(function() io.open("fake.txt") end)
    assert(not ok)
  end)

  run_test("os library on " .. phase .. " is isolated", function()
    local ok = pcall(function() os.execute("echo test") end)
    assert(not ok)
  end)

  run_test("loop iteration on " .. phase .. " evaluates modulo", function()
    local counter = 0
    for i = 1, 10 do
      if i % 2 == 0 then counter = counter + 1 end
    end
    assert(counter == 5)
  end)

  run_test("string library on " .. phase .. " aborts on rep overflow", function()
    local ok = pcall(function() string.rep("x", 1024 ^ 3) end)
    assert(not ok)
  end)
end

function envoy_on_request(request_handle)
  test_base_library_common("request")
end

function envoy_on_response(response_handle)
  test_base_library_common("response")
end
