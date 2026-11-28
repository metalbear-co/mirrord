//! The changes that the layers make to the program's environment.

use itertools::Itertools;

/// Removes the variables that `unset` names from this process's environment, ignoring the case of
/// their names. The names in `unset` are UTF-8, so a variable whose name isn't UTF-8 matches none
/// of them.
///
/// The `LD_PRELOAD` layer calls this in the program. The seccomp layer doesn't change the
/// program's environment, because the program inherits it from the wrapper. So a process that
/// runs the wrapper with an environment that it didn't build itself should call this first.
///
/// # Safety
///
/// No other thread may read or change the environment.
pub unsafe fn unset_variables(unset: &[String]) {
    let unset = unset.iter().map(|name| name.to_lowercase()).collect_vec();
    for (name, _) in std::env::vars_os() {
        if name
            .to_str()
            .is_some_and(|name| unset.contains(&name.to_lowercase()))
        {
            // SAFETY: the caller guarantees that no other thread uses the environment.
            unsafe { std::env::remove_var(name) };
        }
    }
}
