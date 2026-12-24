//! Pure-Rust inline function hooking and symbol resolution tailored for `mirrord-layer`.
//!
//! Supports Linux (`x86_64`, `aarch64`) and macOS (`x86_64`, `aarch64`).
//! On non-Unix targets this crate compiles as an empty stub.

#![cfg(unix)]
#![warn(clippy::indexing_slicing)]

mod arch;
mod error;
mod manager;
mod memory;
mod os;

use std::{
    collections::HashSet,
    ffi::c_void,
    sync::{LazyLock, Mutex},
};

pub use crate::{
    error::{Error, Result},
    manager::HookManager,
    os::{Module, Process},
};

/// Context passed to a probe callback installed via [`Interceptor::attach_probe`].
///
/// Allows reading and replacing the first six integer/pointer arguments passed to the probed
/// function before the original function executes.
pub struct ProbeContext {
    args: *mut [usize; 6],
}

impl ProbeContext {
    /// Returns the zero-based `n`th argument (0..6).
    pub fn arg(&self, n: u32) -> usize {
        let Ok(idx) = usize::try_from(n) else {
            return 0;
        };
        // SAFETY: `self.args` points to the live stack array allocated by the probe stub for the
        // duration of the `on_hit` callback.
        unsafe { (*self.args).get(idx).copied().unwrap_or(0) }
    }

    /// Replaces the zero-based `n`th argument (0..6) seen by the original function.
    pub fn set_arg(&self, n: u32, value: usize) {
        let Ok(idx) = usize::try_from(n) else {
            return;
        };
        // SAFETY: `self.args` is exclusively owned by this invocation's stack frame during
        // `on_hit`.
        unsafe {
            if let Some(slot) = (*self.args).get_mut(idx) {
                *slot = value;
            }
        }
    }
}

/// C-ABI trampoline invoked by the architecture-specific probe stub.
pub(crate) unsafe extern "C" fn invoke_probe(
    args: *mut [usize; 6],
    on_hit: usize,
    user_data: usize,
) {
    let ctx = ProbeContext { args };
    // SAFETY: `on_hit` was produced by casting a `fn(&ProbeContext, *mut c_void)` pointer.
    let callback: fn(&ProbeContext, *mut c_void) = unsafe { std::mem::transmute(on_hit) };
    callback(&ctx, user_data as *mut c_void);
}

struct InterceptorState {
    hooked_targets: HashSet<usize>,
    allocator: memory::CodeAllocator,
    pending_patches: Vec<memory::PendingPatch>,
}

impl InterceptorState {
    fn commit(&mut self) -> Result<()> {
        // First seal all newly allocated trampoline/relay pages as RX + flush their icache so no
        // target patch can ever jump into a non-executable page.
        self.allocator.seal_all()?;
        if !self.pending_patches.is_empty() {
            let patches = std::mem::take(&mut self.pending_patches);
            memory::apply_patches(&patches)?;
        }
        Ok(())
    }
}

static STATE: LazyLock<Mutex<InterceptorState>> = LazyLock::new(|| {
    Mutex::new(InterceptorState {
        hooked_targets: HashSet::new(),
        allocator: memory::CodeAllocator::new(),
        pending_patches: Vec::new(),
    })
});

/// Inline function hook installer.
///
/// Mirrors the subset of Frida's `Interceptor` API used by `mirrord-layer-core`:
/// - [`Self::begin_transaction`] / [`Self::end_transaction`]
/// - [`Self::replace`] (full replacement returning a callable original trampoline)
/// - [`Self::replace_fast`] (entry-only redirect without requiring an original trampoline)
/// - [`Self::attach_probe`] (stateless pre-entry callback that may inspect/mutate arguments)
///
/// Hooks are permanent for the lifetime of the process and carry no per-thread invocation state,
/// making them safe across `vfork` / `posix_spawn` and `fork`.
pub struct Interceptor {
    in_transaction: bool,
}

impl Interceptor {
    /// Obtains an [`Interceptor`] handle backed by the process-global hook registry.
    pub fn obtain() -> Self {
        Self {
            in_transaction: false,
        }
    }

    /// Starts a hooking transaction.
    ///
    /// Code patches are staged and trampoline pages stay writable until [`Self::end_transaction`],
    /// which seals trampolines as `RX` first and then applies all staged patches grouped by page.
    pub fn begin_transaction(&mut self) {
        self.in_transaction = true;
    }

    /// Ends a hooking transaction, finalizing trampolines and applying all staged patches.
    pub fn end_transaction(&mut self) {
        if !self.in_transaction {
            return;
        }
        self.in_transaction = false;
        let Ok(mut state) = STATE.lock() else {
            return;
        };
        if let Err(err) = state.commit() {
            tracing::warn!(?err, "failed to commit native hook transaction");
        }
    }

    /// Replaces `target` with `replacement`, returning a callable pointer to the original function
    /// trampoline.
    ///
    /// Fails with [`Error::AlreadyReplaced`] if `target` (or the resolved thunk destination) was
    /// already hooked.
    pub fn replace(
        &mut self,
        target: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<*mut c_void> {
        let mut state = STATE.lock().map_err(|_| Error::LockPoisoned)?;
        let res = self.stage_replace(&mut state, target as usize, replacement as usize, true)?;
        if !self.in_transaction {
            state.commit()?;
        }
        Ok(res as *mut c_void)
    }

    /// Replaces `target` with `replacement` without requiring a callable original trampoline.
    ///
    /// Used for Go runtime syscall hooks where the original function is never called.
    pub fn replace_fast(
        &mut self,
        target: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<*mut c_void> {
        let mut state = STATE.lock().map_err(|_| Error::LockPoisoned)?;
        let res = self.stage_replace(&mut state, target as usize, replacement as usize, false)?;
        if !self.in_transaction {
            state.commit()?;
        }
        Ok(res as *mut c_void)
    }

    /// Attaches a stateless pre-entry probe to `target`.
    ///
    /// `on_hit` runs before `target` with access to its integer/pointer arguments and then
    /// transfers control directly to the original function trampoline without keeping any
    /// per-thread state.
    pub fn attach_probe(&mut self, target: *mut c_void, on_hit: fn(&ProbeContext)) -> Result<()> {
        fn plain(ctx: &ProbeContext, data: *mut c_void) {
            // SAFETY: `data` was produced by casting a `fn(&ProbeContext)` pointer.
            let cb: fn(&ProbeContext) = unsafe { std::mem::transmute(data) };
            cb(ctx);
        }
        self.attach_probe_with_data(target, plain, on_hit as *mut c_void)
    }

    /// Attaches a stateless pre-entry probe to `target`, passing `user_data` to `on_hit`.
    pub fn attach_probe_with_data(
        &mut self,
        target: *mut c_void,
        on_hit: fn(&ProbeContext, *mut c_void),
        user_data: *mut c_void,
    ) -> Result<()> {
        let mut state = STATE.lock().map_err(|_| Error::LockPoisoned)?;
        let target_addr = target as usize;
        if target_addr == 0 {
            return Err(Error::NullTarget);
        }

        let resolved = arch::resolve_target(target_addr);
        if state.hooked_targets.contains(&resolved) || state.hooked_targets.contains(&target_addr) {
            return Err(Error::AlreadyReplaced(resolved));
        }

        let patch =
            arch::prepare_probe(&mut state.allocator, resolved, on_hit, user_data as usize)?;
        if state.hooked_targets.contains(&patch.addr) {
            return Err(Error::AlreadyReplaced(patch.addr));
        }
        let patch_addr = patch.addr;
        state.pending_patches.push(patch);
        state.hooked_targets.insert(target_addr);
        state.hooked_targets.insert(resolved);
        state.hooked_targets.insert(patch_addr);

        if !self.in_transaction {
            state.commit()?;
        }
        Ok(())
    }

    fn stage_replace(
        &self,
        state: &mut InterceptorState,
        target_addr: usize,
        replacement_addr: usize,
        build_trampoline: bool,
    ) -> Result<usize> {
        if target_addr == 0 || replacement_addr == 0 {
            return Err(Error::NullTarget);
        }

        let resolved = arch::resolve_target(target_addr);
        if state.hooked_targets.contains(&resolved) || state.hooked_targets.contains(&target_addr) {
            return Err(Error::AlreadyReplaced(resolved));
        }

        let (original, patch) = arch::prepare_replace(
            &mut state.allocator,
            resolved,
            replacement_addr,
            build_trampoline,
        )?;
        if state.hooked_targets.contains(&patch.addr) {
            return Err(Error::AlreadyReplaced(patch.addr));
        }
        let patch_addr = patch.addr;
        state.pending_patches.push(patch);
        state.hooked_targets.insert(target_addr);
        state.hooked_targets.insert(resolved);
        state.hooked_targets.insert(patch_addr);
        Ok(original)
    }
}

impl Drop for Interceptor {
    fn drop(&mut self) {
        self.end_transaction();
    }
}
