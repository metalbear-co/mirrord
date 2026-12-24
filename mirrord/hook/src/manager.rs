use std::ffi::c_void;

use tracing::trace;

use crate::{
    Interceptor, Module, ProbeContext, Process,
    error::{Error, Result},
};

/// High-level RAII hook manager that owns a process module snapshot and an [`Interceptor`]
/// transaction.
///
/// Opens a hooking transaction on [`Self::new`] and commits all staged hooks (sealing executable
/// trampolines first, then applying page-grouped code patches) when dropped.
pub struct HookManager {
    interceptor: Interceptor,
    process: Process,
}

impl HookManager {
    /// Creates a new [`HookManager`], starts a hooking transaction, and snapshots loaded modules.
    pub fn new() -> Self {
        let mut interceptor = Interceptor::obtain();
        interceptor.begin_transaction();
        let process = Process::current();
        Self {
            interceptor,
            process,
        }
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
        for module in self.process.modules() {
            let module_name = module.name();
            if !module_name.starts_with(prefix) {
                continue;
            }

            if let Some(function) = module.find_export_by_name(symbol) {
                trace!("found {symbol:?} in {module_name:?}, hooking (native)");
                match self.interceptor.replace(function, detour) {
                    Ok(original) => return Ok(original),
                    Err(err) => {
                        trace!("native hook {symbol:?} in {module_name:?} failed: {err:?}");
                    }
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
                .interceptor
                .replace(func, detour)
                .or_else(|_| self.hook_any_lib_export(symbol, detour, None)),
            None => self.hook_any_lib_export(symbol, detour, None),
        }
    }

    /// Attaches a stateless pre-entry probe to the exported `symbol`, trying the global export
    /// first and falling back to `lib*` modules.
    pub fn probe_export_or_any(&mut self, symbol: &str, on_hit: fn(&ProbeContext)) -> Result<()> {
        fn plain_trampoline(ctx: &ProbeContext, data: *mut c_void) {
            // SAFETY: `data` was produced by casting a `fn(&ProbeContext)` pointer.
            let cb: fn(&ProbeContext) = unsafe { std::mem::transmute(data) };
            cb(ctx);
        }
        self.probe_export_or_any_with_data(symbol, plain_trampoline, on_hit as *mut c_void)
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
                .interceptor
                .attach_probe_with_data(function, on_hit, user_data)
                .is_ok()
        {
            trace!("probed {symbol:?} (native)");
            return Ok(());
        }

        for module in self.process.modules() {
            let module_name = module.name();
            if !module_name.starts_with("lib") {
                continue;
            }

            if let Some(function) = module.find_export_by_name(symbol) {
                trace!("found {symbol:?} in {module_name:?}, probing (native)");
                match self
                    .interceptor
                    .attach_probe_with_data(function, on_hit, user_data)
                {
                    Ok(()) => {
                        trace!("probed {symbol:?} (native)");
                        return Ok(());
                    }
                    Err(err) => {
                        trace!("native probe {symbol:?} in {module_name:?} failed: {err:?}");
                    }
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

        self.interceptor.replace_fast(function, detour)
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

        self.interceptor.replace_fast(function, detour)
    }
}

impl Default for HookManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HookManager {
    fn drop(&mut self) {
        self.interceptor.end_transaction();
    }
}
