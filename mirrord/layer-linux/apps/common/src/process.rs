//! The child processes that the programs fork, and the executions of a program by itself.

use std::{env, io, os::unix::process::CommandExt, process::Command};

use nix::{
    sys::wait::{WaitStatus, waitpid},
    unistd::{ForkResult, Pid, fork},
};

/// A child process that the program forked.
pub struct Child(Pid);

impl Child {
    /// Forks a child that runs `body`, and exits with the code that `body` returns.
    ///
    /// # Safety
    ///
    /// The program must have a single thread, because the child runs `body`, which may allocate or
    /// take locks that another thread held at the fork.
    pub unsafe fn fork(body: impl FnOnce() -> i32) -> nix::Result<Self> {
        // SAFETY: the caller guarantees that the program has a single thread, so the child may run
        // any code.
        match unsafe { fork() }? {
            ForkResult::Child => {
                let code = body();
                // The child ends with `_exit`, so that it doesn't run the handlers that the parent
                // registered to run at exit.
                // SAFETY: `_exit` ends the process right away.
                unsafe { libc::_exit(code) }
            }
            ForkResult::Parent { child } => Ok(Self(child)),
        }
    }

    /// The pid of the child.
    pub fn pid(&self) -> Pid {
        self.0
    }

    /// Waits until the child ends, and returns how it ended.
    pub fn wait(self) -> nix::Result<WaitStatus> {
        waitpid(self.0, None)
    }
}

/// Executes this program again, with `argv0` as its `argv[0]` and then `args`, and returns why the
/// execution failed.
#[allow(
    clippy::disallowed_methods,
    reason = "Linux-only, the Windows lookup in `mirrord_command::resolve_command` never applies"
)]
pub fn exec_self(argv0: &str, args: &[&str]) -> io::Error {
    match env::current_exe() {
        Ok(program) => Command::new(program).arg0(argv0).args(args).exec(),
        Err(error) => error,
    }
}
