//! The test programs that `layer_test_program` in `mirrord/test-utils/layer_test_program.bzl`
//! builds against each libc, and their paths in the test's runfiles.

use std::path::PathBuf;

/// A build of a test program. The seccomp layer intercepts syscalls rather than library calls, and
/// a program makes its syscalls differently depending on its libc, so a test runs the builds that
/// its program has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    /// The Rust program, linked dynamically against glibc.
    Glibc,

    /// The Rust program, linked statically against musl.
    Musl,

    /// The Go program, built without cgo, so it makes its syscalls without libc.
    Go,
}

/// The path of the given build of the test program `name` of the package `package`, a path under
/// `mirrord/` like `layer-linux/apps/basic`, in the test's runfiles.
pub fn program(package: &str, name: &str, flavor: Flavor) -> PathBuf {
    let path = match flavor {
        Flavor::Glibc => format!("{package}/{name}-glibc"),
        Flavor::Musl => format!("{package}/{name}-musl.out"),
        Flavor::Go => format!("{package}/{name}-go_/{name}-go"),
    };

    mirrord_runfiles::runfile(&path)
}
