//! Pure-Rust inline function hooking and symbol resolution tailored for `mirrord-layer`.
//!
//! Supports Linux (`x86_64`, `aarch64`) and macOS (`x86_64`, `aarch64`).
//! On non-Unix targets this crate compiles as an empty stub.

#![cfg(unix)]
#![warn(clippy::indexing_slicing)]

mod arch;
mod error;
mod memory;
mod os;
mod threads;

use std::{collections::HashSet, ffi::c_void};

use tracing::trace;

pub use crate::{
    error::{Error, Result},
    os::{Module, Process},
};

/// Context passed to a probe callback installed via [`HookManager::attach_probe`] or
/// [`HookManager::probe_export_or_any`].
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

/// RAII inline hook manager owning a process module snapshot and a hooking batch.
///
/// All state lives directly on the manager (no global singleton or mutex), so there are no global
/// locks that could stall across `fork()`. Trampolines stay writable while hooks are staged, and
/// [`Self::commit`] (invoked automatically on [`Drop`]) seals all executable trampoline slabs as
/// `RX` before applying the staged code patches grouped by page.
///
/// Installed hooks are permanent for the lifetime of the process and carry no per-thread
/// invocation state, making them safe across `vfork` / `posix_spawn` and `fork`.
pub struct HookManager {
    process: Process,
    allocator: memory::CodeAllocator,
    pending_patches: Vec<memory::PendingPatch>,
    hooked_targets: HashSet<usize>,
}

impl HookManager {
    /// Creates a new [`HookManager`] and snapshots the currently loaded modules.
    pub fn new() -> Self {
        Self {
            process: Process::current(),
            allocator: memory::CodeAllocator::new(),
            pending_patches: Vec::new(),
            hooked_targets: HashSet::new(),
        }
    }

    /// Seals newly allocated trampoline pages as `RX` (flushing icache) and applies all staged
    /// inline code patches grouped by page.
    ///
    /// If patching any page group fails, remaining independent groups are still attempted and the
    /// unapplied patches remain queued in `pending_patches` so the error is never silently dropped.
    pub fn commit(&mut self) -> Result<()> {
        self.allocator.seal_all()?;
        if !self.pending_patches.is_empty() {
            match memory::apply_patches(&self.pending_patches) {
                Ok(()) => self.pending_patches.clear(),
                Err((err, failed_patches)) => {
                    self.pending_patches = failed_patches;
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Replaces `target` with `replacement`, returning a callable pointer to the original function
    /// trampoline.
    ///
    /// Fails with [`Error::AlreadyReplaced`] if `target` (or its resolved thunk destination) was
    /// already staged in this manager.
    pub fn replace(
        &mut self,
        target: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<*mut c_void> {
        self.stage_replace(target as usize, replacement as usize, true)
            .map(|ptr| ptr as *mut c_void)
    }

    /// Replaces `target` with `replacement` without building an original trampoline.
    ///
    /// Used for Go runtime syscall hooks where the original function is never called.
    pub fn replace_fast(
        &mut self,
        target: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<*mut c_void> {
        self.stage_replace(target as usize, replacement as usize, false)
            .map(|ptr| ptr as *mut c_void)
    }

    /// Attaches a stateless pre-entry probe to `target`.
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
        let target_addr = arch::strip_code_pointer(target as usize);
        if target_addr == 0 {
            return Err(Error::NullTarget);
        }

        let resolved = arch::resolve_target(target_addr);
        if self.hooked_targets.contains(&resolved) || self.hooked_targets.contains(&target_addr) {
            return Err(Error::AlreadyReplaced(resolved));
        }

        let patch = arch::prepare_probe(&mut self.allocator, resolved, on_hit, user_data as usize)?;
        if self.hooked_targets.contains(&patch.addr) {
            return Err(Error::AlreadyReplaced(patch.addr));
        }
        let patch_addr = patch.addr;
        self.pending_patches.push(patch);
        self.hooked_targets.insert(target_addr);
        self.hooked_targets.insert(resolved);
        self.hooked_targets.insert(patch_addr);
        Ok(())
    }

    /// Hooks the first exported `symbol` in a loaded library whose name starts with `filter`
    /// (defaulting to `"lib"`) that succeeds.
    pub fn hook_any_lib_export(
        &mut self,
        symbol: &str,
        detour: *mut c_void,
        filter: Option<&str>,
    ) -> Result<*mut c_void> {
        let prefix = filter.unwrap_or("lib");
        let candidates: Vec<(String, *mut c_void)> = self
            .process
            .modules()
            .iter()
            .filter(|m| m.name().starts_with(prefix))
            .filter_map(|m| {
                m.find_export_by_name(symbol)
                    .map(|ptr| (m.name().to_owned(), ptr))
            })
            .collect();

        for (module_name, function) in candidates {
            trace!("found {symbol:?} in {module_name:?}, hooking (native)");
            match self.replace(function, detour) {
                Ok(original) => return Ok(original),
                Err(err) => {
                    trace!("native hook {symbol:?} in {module_name:?} failed: {err:?}");
                }
            }
        }
        Err(Error::NoExportName(symbol.to_owned()))
    }

    /// Hooks an exported `symbol`, trying the default global export first and falling back to
    /// [`Self::hook_any_lib_export`] if lookup or patching fails.
    pub fn hook_export_or_any(&mut self, symbol: &str, detour: *mut c_void) -> Result<*mut c_void> {
        match Module::find_global_export_by_name(symbol) {
            Some(func) => self
                .replace(func, detour)
                .or_else(|_| self.hook_any_lib_export(symbol, detour, None)),
            None => self.hook_any_lib_export(symbol, detour, None),
        }
    }

    /// Attaches a stateless pre-entry probe to the exported `symbol`, trying the global export
    /// first and falling back to `lib*` modules.
    pub fn probe_export_or_any(&mut self, symbol: &str, on_hit: fn(&ProbeContext)) -> Result<()> {
        fn plain(ctx: &ProbeContext, data: *mut c_void) {
            // SAFETY: `data` was produced by casting a `fn(&ProbeContext)` pointer.
            let cb: fn(&ProbeContext) = unsafe { std::mem::transmute(data) };
            cb(ctx);
        }
        self.probe_export_or_any_with_data(symbol, plain, on_hit as *mut c_void)
    }

    /// Same as [`Self::probe_export_or_any`], forwarding an opaque `user_data` pointer to
    /// `on_hit` on every hit.
    pub fn probe_export_or_any_with_data(
        &mut self,
        symbol: &str,
        on_hit: fn(&ProbeContext, *mut c_void),
        user_data: *mut c_void,
    ) -> Result<()> {
        if let Some(function) = Module::find_global_export_by_name(symbol)
            && self
                .attach_probe_with_data(function, on_hit, user_data)
                .is_ok()
        {
            trace!("probed {symbol:?} (native)");
            return Ok(());
        }

        let candidates: Vec<(String, *mut c_void)> = self
            .process
            .modules()
            .iter()
            .filter(|m| m.name().starts_with("lib"))
            .filter_map(|m| {
                m.find_export_by_name(symbol)
                    .map(|ptr| (m.name().to_owned(), ptr))
            })
            .collect();

        for (module_name, function) in candidates {
            trace!("found {symbol:?} in {module_name:?}, probing (native)");
            match self.attach_probe_with_data(function, on_hit, user_data) {
                Ok(()) => {
                    trace!("probed {symbol:?} (native)");
                    return Ok(());
                }
                Err(err) => {
                    trace!("native probe {symbol:?} in {module_name:?} failed: {err:?}");
                }
            }
        }
        Err(Error::NoExportName(symbol.to_owned()))
    }

    /// Hooks a symbol (including non-exported ELF `.symtab` symbols) in the main executable using
    /// `replace_fast` (no original trampoline).
    #[cfg(target_os = "linux")]
    pub fn hook_symbol_main_module(
        &mut self,
        symbol: &str,
        detour: *mut c_void,
    ) -> Result<*mut c_void> {
        let function = self
            .process
            .main_module()
            .and_then(|m| m.find_symbol_by_name(symbol))
            .ok_or_else(|| Error::NoSymbolName(symbol.to_owned()))?;

        self.replace_fast(function, detour)
    }

    /// Resolves a symbol (including non-exported ELF `.symtab` symbols) in the main executable.
    #[cfg(target_os = "linux")]
    pub fn resolve_symbol_main_module(&self, symbol: &str) -> Option<*mut c_void> {
        self.process
            .main_module()
            .and_then(|m| m.find_symbol_by_name(symbol))
    }

    /// Resolves a symbol (including non-exported ELF `.symtab` symbols) in the named module.
    #[cfg(target_os = "linux")]
    pub fn resolve_symbol_in_module(&self, module_name: &str, symbol: &str) -> Option<*mut c_void> {
        let Some(module) = self
            .process
            .modules()
            .iter()
            .find(|m| m.name() == module_name)
        else {
            trace!(module_name, "Module not found");
            return None;
        };
        module.find_symbol_by_name(symbol)
    }

    /// Hooks a symbol (including non-exported ELF `.symtab` symbols) in the named module using
    /// `replace_fast` (no original trampoline).
    #[cfg(target_os = "linux")]
    pub fn hook_symbol_in_module(
        &mut self,
        module_name: &str,
        symbol: &str,
        detour: *mut c_void,
    ) -> Result<*mut c_void> {
        let Some(module) = self
            .process
            .modules()
            .iter()
            .find(|m| m.name() == module_name)
        else {
            return Err(Error::NoModuleName(module_name.to_owned()));
        };

        let function = module
            .find_symbol_by_name(symbol)
            .ok_or_else(|| Error::NoSymbolName(symbol.to_owned()))?;

        self.replace_fast(function, detour)
    }

    fn stage_replace(
        &mut self,
        target_addr: usize,
        replacement_addr: usize,
        build_trampoline: bool,
    ) -> Result<usize> {
        let target_addr = arch::strip_code_pointer(target_addr);
        let replacement_addr = arch::strip_code_pointer(replacement_addr);
        if target_addr == 0 || replacement_addr == 0 {
            return Err(Error::NullTarget);
        }

        let resolved = arch::resolve_target(target_addr);
        if self.hooked_targets.contains(&resolved) || self.hooked_targets.contains(&target_addr) {
            return Err(Error::AlreadyReplaced(resolved));
        }

        let (original, patch) = arch::prepare_replace(
            &mut self.allocator,
            resolved,
            replacement_addr,
            build_trampoline,
        )?;
        if self.hooked_targets.contains(&patch.addr) {
            return Err(Error::AlreadyReplaced(patch.addr));
        }
        let patch_addr = patch.addr;
        self.pending_patches.push(patch);
        self.hooked_targets.insert(target_addr);
        self.hooked_targets.insert(resolved);
        self.hooked_targets.insert(patch_addr);
        Ok(if original != 0 {
            arch::sign_code_pointer(original)
        } else {
            0
        })
    }
}

impl Default for HookManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HookManager {
    fn drop(&mut self) {
        if let Err(err) = self.commit() {
            tracing::error!(?err, "failed to commit native hook batch on Drop");
        }
    }
}
