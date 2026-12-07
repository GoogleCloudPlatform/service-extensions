load("//:plugins.bzl", "proxy_wasm_plugin_cpp", "proxy_wasm_tests")

licenses(["notice"])  # Apache 2

proto_library(
    name = "jwt_token_proto",
    srcs = ["jwt_token.proto"],
)

cc_proto_library(
    name = "jwt_token_cc_proto",
    deps = [":jwt_token_proto"],
)

proxy_wasm_plugin_cpp(
    name = "plugin_cpp.wasm",
    srcs = ["plugin.cc"],
    deps = [
        ":jwt_token_cc_proto",
        "@boringssl//:crypto",
        "@com_google_absl//absl/status",
        "@com_google_absl//absl/status:statusor",
        "@com_google_absl//absl/strings",
        "@com_google_protobuf//:json",
    ],
    linkopts = [
        # BoringSSL crypto assumes -pthread is OK to use:
        # https://github.com/google/boringssl/blob/9ac494a171014fa0f06dbf2b0e08abf1d7ec85aa/BUILD.bazel#L87
        #
        # Using -pthread results in linker errors like:
        # "error: --shared-memory is disallowed by lto.tmp because it was not
        # compiled with 'atomics' or 'bulk-memory' features."
        #
        # Override the -pthread option to avoid the error.
        # Consider moving this to ProxyWasmCppSdk.
        "-sUSE_PTHREADS=0",
    ],
)

proxy_wasm_tests(
    name = "tests",
    config = ":config.data",
    plugins = [
        ":plugin_cpp.wasm",
    ],
    tests = ":tests.textpb",
)
