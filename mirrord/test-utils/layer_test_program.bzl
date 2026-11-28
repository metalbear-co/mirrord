"""`layer_test_program`, a test program of the layers in each of the builds that its tests run."""

load("@bazel_lib//lib:transitions.bzl", "platform_transition_filegroup")
load("@rules_go//go:def.bzl", "go_binary")
load("//bazel:compatibility.bzl", "LINUX_ONLY")

# A failed check of a program panics, and with `panic=abort`, a panic in any thread ends the
# program, even while the main thread is blocked in the call under test.
PROGRAM_RUSTC_FLAGS = ["-Cpanic=abort"]

# The packages whose tests run the programs.
PROGRAM_VISIBILITY = [
    "//mirrord/layer-linux:__pkg__",
    "//mirrord/layer-tests:__pkg__",
]

def layer_test_program(crate, name, flavors = ["glibc", "musl", "go"]):
    """Builds the test program `name` in each of `flavors`, the builds that its tests run.

    The seccomp layer intercepts syscalls rather than library calls, and a program makes its
    syscalls differently depending on its libc. So a test can run the program in three builds:

    - `glibc`, `<name>-glibc`: the Cargo binary `name` of the package, `src/bin/<name>.rs`, linked
      dynamically against glibc, like most programs on a Linux machine. It's the only build that
      the `LD_PRELOAD` layer can load into.
    - `musl`, `<name>-musl`: the same binary, linked statically against musl.
    - `go`, `<name>-go`: `go/<name>/main.go`, built without cgo, so that it's a static binary that
      makes its syscalls without libc.

    `<name>` is a filegroup of the builds, which a test lists in its `data`.

    Args:
      crate: What `crate_package` returns for the package, whose library holds the code that the
        package's programs share.
      name: The name of the program.
      flavors: The builds that the program's tests run.
    """
    builds = []

    if "glibc" in flavors:
        crate.binary(
            name = name + "-glibc",
            binary_name = name + "-glibc",
            binary = name,
            rustc_flags = PROGRAM_RUSTC_FLAGS,
            target_compatible_with = LINUX_ONLY,
            visibility = PROGRAM_VISIBILITY,
        )
        builds.append(name + "-glibc")

    if "musl" in flavors:
        # A file of its own name, because the tests find each build in the runfiles by its name.
        crate.binary(
            name = name + "-musl.out",
            binary_name = name + "-musl.out",
            binary = name,
            rustc_flags = PROGRAM_RUSTC_FLAGS,
            doc = False,
            tags = ["manual"],
            target_compatible_with = LINUX_ONLY,
        )
        platform_transition_filegroup(
            name = name + "-musl",
            srcs = [":" + name + "-musl.out"],
            target_platform = select({
                "//bazel/platforms:is_linux_aarch64": "//bazel/platforms:aarch64-linux-musl",
                "//bazel/platforms:is_linux_x86_64": "//bazel/platforms:x86_64-linux-musl",
            }),
            target_compatible_with = LINUX_ONLY,
            visibility = PROGRAM_VISIBILITY,
        )
        builds.append(name + "-musl")

    if "go" in flavors:
        go_binary(
            name = name + "-go",
            srcs = ["go/{}/main.go".format(name)],
            pure = "on",
            target_compatible_with = LINUX_ONLY,
            visibility = PROGRAM_VISIBILITY,
        )
        builds.append(name + "-go")

    native.filegroup(
        name = name,
        srcs = [":" + build for build in builds],
        target_compatible_with = LINUX_ONLY,
        visibility = PROGRAM_VISIBILITY,
    )
