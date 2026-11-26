//! The environment `mirrord exec` launches the user's process with.
//!
//! Environment variable names are case-sensitive on unix and case-insensitive on Windows, where
//! `Path` and `PATH` are one variable. [`ProcessEnv`] matches names the way the platform does, so
//! `compose_exec_environment` in `main.rs` is the same code on both. [`unset`] is the exception: it
//! ignores the case of names on every platform.

#[cfg(not(windows))]
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
};

#[cfg(windows)]
use mirrord_layer_lib::process::windows::environment::WindowsEnv;

/// A child process environment, keyed by variable name.
#[cfg(windows)]
pub(crate) type ProcessEnv = WindowsEnv;

/// A child process environment, keyed by variable name. Names and values hold any bytes, as
/// they can on Unix.
#[cfg(not(windows))]
pub(crate) type ProcessEnv = HashMap<OsString, OsString>;

/// This process's environment, one entry per variable.
pub(crate) fn inherited() -> ProcessEnv {
    #[cfg(windows)]
    {
        WindowsEnv::inherited()
    }

    #[cfg(not(windows))]
    {
        std::env::vars_os().collect()
    }
}

/// Sets `name` to `value`, replacing the variable under any spelling the platform treats as the
/// same name.
pub(crate) fn set(env: &mut ProcessEnv, name: &str, value: String) {
    #[cfg(windows)]
    {
        env.set(name, value);
    }

    #[cfg(not(windows))]
    {
        env.insert(name.into(), value.into());
    }
}

/// Removes `name`, under any spelling the platform treats as the same name.
pub(crate) fn remove(env: &mut ProcessEnv, name: &str) {
    #[cfg(windows)]
    {
        env.remove(name);
    }

    #[cfg(not(windows))]
    {
        env.remove(OsStr::new(name));
    }
}

/// Removes the variables whose names match `name`, an entry of `feature.env.unset`, ignoring case,
/// as the layer does in the program. So `AWS_PROFILE` also removes `aws_profile`.
pub(crate) fn unset(env: &mut ProcessEnv, name: &str) {
    #[cfg(windows)]
    {
        env.remove(name);
    }

    #[cfg(not(windows))]
    {
        let name = name.to_lowercase();
        env.retain(|key, _| key.to_str().is_none_or(|key| key.to_lowercase() != name));
    }
}

/// The value of `name`, under any spelling the platform treats as the same name.
#[cfg(test)]
pub(crate) fn get<'env>(env: &'env ProcessEnv, name: &str) -> Option<&'env str> {
    #[cfg(windows)]
    {
        env.get(name)
    }

    #[cfg(not(windows))]
    {
        env.get(OsStr::new(name)).and_then(|value| value.to_str())
    }
}

/// An environment holding exactly `entries`.
#[cfg(test)]
pub(crate) fn from_entries<'name>(
    entries: impl IntoIterator<Item = (&'name str, String)>,
) -> ProcessEnv {
    let mut env = ProcessEnv::default();
    for (name, value) in entries {
        set(&mut env, name, value);
    }
    env
}
