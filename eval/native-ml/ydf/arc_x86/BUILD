load("@bazel_tools//tools/cpp:unix_cc_toolchain_config.bzl", "cc_toolchain_config")
package(default_visibility = ["//visibility:public"])
P = "/usr/bin/x86_64-linux-gnu-"
platform(name = "linux_x86_64", constraint_values = ["@platforms//os:linux", "@platforms//cpu:x86_64"])
filegroup(name = "empty")
cc_toolchain_config(
    name = "cfg", cpu = "k8", compiler = "gcc", toolchain_identifier = "x86", host_system_name = "local",
    target_system_name = "x86_64-linux-gnu", target_libc = "glibc", abi_version = "local", abi_libc_version = "local",
    cxx_builtin_include_directories = ["/usr/lib/gcc-cross/x86_64-linux-gnu", "/usr/x86_64-linux-gnu/include", "/usr/include"],
    tool_paths = {"ar": P + "ar", "cpp": P + "cpp", "gcc": P + "gcc", "gcov": P + "gcov", "ld": P + "ld", "nm": P + "nm",
                  "objcopy": P + "objcopy", "objdump": P + "objdump", "strip": P + "strip", "dwp": "/bin/false", "llvm-cov": "/bin/false", "llvm-profdata": "/bin/false"},
    compile_flags = ["-fstack-protector", "-U_FORTIFY_SOURCE", "-fPIC"], opt_compile_flags = ["-O2", "-DNDEBUG", "-ffunction-sections", "-fdata-sections"],
    cxx_flags = ["-std=c++17"], link_flags = ["-lstdc++", "-lm"], supports_start_end_lib = False,
)
cc_toolchain(name = "cc", all_files = ":empty", ar_files = ":empty", as_files = ":empty", compiler_files = ":empty", dwp_files = ":empty",
    linker_files = ":empty", objcopy_files = ":empty", strip_files = ":empty", supports_param_files = 1, toolchain_config = ":cfg", toolchain_identifier = "x86")
toolchain(name = "tc", exec_compatible_with = ["@platforms//os:linux", "@platforms//cpu:aarch64"],
    target_compatible_with = ["@platforms//os:linux", "@platforms//cpu:x86_64"], toolchain = ":cc", toolchain_type = "@bazel_tools//tools/cpp:toolchain_type")
