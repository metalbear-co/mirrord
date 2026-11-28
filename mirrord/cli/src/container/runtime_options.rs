//! The parser of the options of the user's `run` or `create` command, and of the options in
//! `container.cli_extra_args`, which go to the sidecar's `create` command. `mirrord container`
//! checks these options under `experimental.seccomp_layer`, where it replaces the image's
//! entrypoint.
//!
//! Docker, Podman and nerdctl parse their options with the same library,
//! [Cobra](https://github.com/spf13/cobra), so one parser serves all three. It follows Cobra's
//! rules:
//!
//! - a long option has its value after `=` or in the next argument;
//! - a group of short options like `-it` ends with the first option that takes a value, and that
//!   option takes the rest of the group or the next argument;
//! - `--` ends the options.
//!
//! The parser treats only the options in `RUNTIME_FLAGS`, in [`RuntimeOptions::parse`], as
//! options without a value, and every other option as an option whose value is the next argument.
//! So the parser never reads the value of an option that it doesn't know as the image. When such an
//! option has no value after all, the parser reads the next argument as its value. If that argument
//! is the image, the parser then reads the program's arguments as options, and may find an option
//! that the user didn't give. If that argument is another option, the parser misses that option. So
//! `RUNTIME_FLAGS` should list every option that takes no value.

use crate::config::ContainerRuntimeCommand;

#[cfg(test)]
mod tests;

/// The user's arguments of a `run` or `create` command, split as the module's docs describe.
pub struct RuntimeOptions<'a> {
    /// The long names of the options, like `entrypoint` for `--entrypoint`. A short option that
    /// isn't in `RUNTIME_SHORT_OPTIONS` is named by its short name, like `x`.
    names: Vec<&'a str>,

    /// The image with the command after it. Empty when the user's arguments name no image.
    image_and_command: &'a [String],
}

impl<'a> RuntimeOptions<'a> {
    /// Whether the options include the one with the long name `name`, like `entrypoint` for
    /// `--entrypoint`.
    pub fn has(&self, name: &str) -> bool {
        self.names.contains(&name)
    }

    /// The command after the image, or [`None`] when the user's arguments name no image. The
    /// container runtime reports a missing image itself.
    pub fn image_command(&self) -> Option<&'a [String]> {
        self.image_and_command
            .split_first()
            .map(|(_, command)| command)
    }

    /// Whether the options select the container's platform: `--platform`, or Podman's `--arch`,
    /// `--os` and `--variant`.
    pub fn selects_platform(&self) -> bool {
        ["platform", "arch", "os", "variant"]
            .into_iter()
            .any(|name| self.has(name))
    }

    /// Parses `runtime_args`, the arguments of a `run` or `create` command, as the module's docs
    /// describe.
    pub fn parse(runtime_args: &'a [String]) -> Self {
        /// The long names of the options that take no value: those of the `run` and `create`
        /// commands of Docker 29, Podman 6.1 and nerdctl 2.4, and the global options of Podman and
        /// nerdctl, which they also accept after the command.
        const RUNTIME_FLAGS: &[&str] = &[
            "debug",
            "debug-full",
            "detach",
            "disable-content-trust",
            "env-host",
            "experimental",
            "help",
            "http-proxy",
            "init",
            "insecure-registry",
            "interactive",
            "kube-hide-dupe",
            "no-healthcheck",
            "no-hostname",
            "no-hosts",
            "noout",
            "oom-kill-disable",
            "passwd",
            "privileged",
            "publish-all",
            "quiet",
            "read-only",
            "read-only-tmpfs",
            "remote",
            "replace",
            "rm",
            "rmi",
            "rootfs",
            "selinux-enabled",
            "sig-proxy",
            "syslog",
            "tls-verify",
            "transient-store",
            "tty",
            "unsetenv-all",
            "use-api-socket",
        ];

        /// The short options of the `run` and `create` commands of Docker, Podman and nerdctl, and
        /// of Podman's global options, with their long names.
        const RUNTIME_SHORT_OPTIONS: &[(char, &str)] = &[
            ('a', "attach"),
            ('c', "cpu-shares"),
            ('d', "detach"),
            ('e', "env"),
            ('h', "hostname"),
            ('i', "interactive"),
            ('l', "label"),
            ('m', "memory"),
            ('P', "publish-all"),
            ('p', "publish"),
            ('q', "quiet"),
            ('r', "remote"),
            ('t', "tty"),
            ('u', "user"),
            ('v', "volume"),
            ('w', "workdir"),
        ];

        let mut names = Vec::new();
        let mut index = 0;
        while let Some(arg) = runtime_args.get(index) {
            if arg == "--" {
                index += 1;
                break;
            }

            if let Some(option) = arg.strip_prefix("--") {
                index += 1;
                let name = match option.split_once('=') {
                    Some((name, _)) => name,
                    None if RUNTIME_FLAGS.contains(&option) => option,
                    None => {
                        index += 1;
                        option
                    }
                };
                names.push(name);
            } else if let Some(group) = arg.strip_prefix('-').filter(|group| !group.is_empty()) {
                index += 1;
                for (position, short) in group.char_indices() {
                    let short_name = &group[position..position + short.len_utf8()];
                    let name = RUNTIME_SHORT_OPTIONS
                        .iter()
                        .find(|(known, _)| *known == short)
                        .map_or(short_name, |(_, name)| *name);
                    names.push(name);

                    // The option takes no value, or its value is the rest of the group, after an
                    // optional `=`, or else the next argument.
                    let rest = &group[position + short.len_utf8()..];
                    if rest.starts_with('=') || !RUNTIME_FLAGS.contains(&name) {
                        if rest.is_empty() {
                            index += 1;
                        }
                        break;
                    }
                }
            } else {
                break;
            }
        }

        RuntimeOptions {
            names,
            image_and_command: runtime_args.get(index..).unwrap_or_default(),
        }
    }
}

impl ContainerRuntimeCommand {
    /// Parses the user's arguments, as the module's docs describe.
    pub fn options(&self) -> RuntimeOptions<'_> {
        match self {
            ContainerRuntimeCommand::Run { runtime_args }
            | ContainerRuntimeCommand::Create { runtime_args } => {
                RuntimeOptions::parse(runtime_args)
            }
        }
    }
}
