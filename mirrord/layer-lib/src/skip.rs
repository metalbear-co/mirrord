//! The rules that decide which programs the layers skip: the build tools, and the processes that
//! `skip_processes` names. The `LD_PRELOAD` layer doesn't load into a skipped process, and the
//! seccomp layer tells the kernel to execute a skipped process's syscalls.
//!
//! A process has two names that the rules match: the file name of its executable, like
//! `x86_64-linux-gnu-ld.bfd`, and the last part of the name that it was invoked as, its `argv[0]`,
//! like `ld` for `/usr/bin/ld`.

use std::{collections::HashSet, sync::LazyLock};

use mirrord_config::LayerConfig;

#[cfg(test)]
mod tests;

/// Whether either name of a process is a build tool, which means that it is one of the
/// `BUILD_TOOL_PROCESSES` or one of the `skip_extra_build_tools`.
pub fn is_build_tool(
    exec_name: &str,
    invoked_as: &str,
    skip_extra_build_tools: Option<&[String]>,
) -> bool {
    /// The programs that build or debug other programs, which `skip_build_tools` skips.
    static BUILD_TOOL_PROCESSES: LazyLock<HashSet<&str>> = LazyLock::new(|| {
        HashSet::from([
            "as",
            "cc",
            "ld",
            "go",
            "air",
            "asm",
            "cc1",
            "cgo",
            "dlv",
            "gcc",
            "git",
            "link",
            "math",
            "cargo",
            "hpack",
            "rustc",
            "compile",
            "collect2",
            "cargo-watch",
            "debugserver",
            "jspawnhelper",
            "bazel-real",
            "clang",
        ])
    });

    let is_extra = |name: &str| {
        skip_extra_build_tools.is_some_and(|extra| extra.iter().any(|tool| tool == name))
    };

    BUILD_TOOL_PROCESSES.contains(exec_name)
        || BUILD_TOOL_PROCESSES.contains(invoked_as)
        || is_extra(exec_name)
        || is_extra(invoked_as)
}

/// Whether the layer should serve the process with these names, rather than skip it.
///
/// A layer skips a process that starts the program, like the debugger of an IDE, so that only the
/// program runs with mirrord.
fn should_load<S: AsRef<str>>(
    exec_name: &str,
    invoked_as: &str,
    skip_processes: &[S],
    skip_build_tools: bool,
    skip_extra_build_tools: Option<&[String]>,
) -> bool {
    if skip_build_tools && is_build_tool(exec_name, invoked_as, skip_extra_build_tools) {
        return false;
    }

    // The IntelliJ debugger is always skipped, rather than as a build tool, because on macOS the
    // layer loads into build tools to patch the programs that they run for SIP, and the layer
    // broke the debugger (https://github.com/metalbear-co/mirrord/issues/2408).
    if exec_name.ends_with("JetBrains.Debugger.Worker")
        || invoked_as.ends_with("JetBrains.Debugger.Worker")
    {
        return false;
    }

    !skip_processes
        .iter()
        .any(|name| name.as_ref() == exec_name || name.as_ref() == invoked_as)
}

/// Whether the layer should serve the process with these names, by the skip settings of `config`
/// (see [`should_load`]).
pub fn should_load_with(exec_name: &str, invoked_as: &str, config: &LayerConfig) -> bool {
    should_load(
        exec_name,
        invoked_as,
        config.skip_processes.as_deref().unwrap_or(&[]),
        config.skip_build_tools,
        config.skip_extra_build_tools.as_deref(),
    )
}
