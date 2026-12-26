use std::{ptr::null_mut, sync::LazyLock};

#[cfg(target_os = "linux")]
use frida_gum::interceptor::{InterceptorOptions, InterceptorScenario};
use frida_gum::{
    Gum, Module, NativePointer, Process,
    interceptor::{Interceptor, InvocationContext, ProbeListener},
};
use mirrord_layer_lib::error::{LayerError, Result};
use tracing::trace;

static GUM: LazyLock<Gum> = LazyLock::new(Gum::obtain);

enum ProbedCallInner<'a> {
    Frida(InvocationContext<'a>),
    Native(&'a mirrord_hook::ProbeContext),
}

/// A call intercepted by [`HookManager::probe_export_or_any`], before the original function runs.
pub struct ProbedCall<'a>(ProbedCallInner<'a>);

impl ProbedCall<'_> {
    /// The zero-based `n`th argument, as passed in its register or stack slot.
    pub fn arg(&self, n: u32) -> usize {
        match &self.0 {
            ProbedCallInner::Frida(ctx) => ctx.arg(n),
            ProbedCallInner::Native(ctx) => ctx.arg(n),
        }
    }

    /// Replaces the `n`th argument the original function is called with.
    pub fn set_arg(&self, n: u32, value: usize) {
        match &self.0 {
            ProbedCallInner::Frida(ctx) => ctx.set_arg(n, value),
            ProbedCallInner::Native(ctx) => ctx.set_arg(n, value),
        }
    }
}

/// Listener [`HookManager::probe_export_or_any`] attaches when using Frida.
struct FridaProbe(fn(&ProbedCall<'_>));

impl ProbeListener for FridaProbe {
    fn on_hit(&mut self, context: InvocationContext) {
        (self.0)(&ProbedCall(ProbedCallInner::Frida(context)))
    }
}

fn native_probe_bridge(ctx: &mirrord_hook::ProbeContext, data: *mut libc::c_void) {
    // SAFETY: `data` was produced by casting a `fn(&ProbedCall<'_>)` pointer.
    let cb: fn(&ProbedCall<'_>) = unsafe { std::mem::transmute(data) };
    cb(&ProbedCall(ProbedCallInner::Native(ctx)));
}

enum HookBackend<'a> {
    Frida {
        interceptor: Interceptor,
        modules: Vec<Module>,
        // process is needed for Linux build and having different struct between OS feels overkill
        #[allow(dead_code)]
        process: Process<'a>,
        committed: bool,
    },
    Native(mirrord_hook::HookManager),
}

/// Struct for managing hooks using either Frida or `mirrord-hook` (selected at runtime).
pub struct HookManager<'a> {
    backend: HookBackend<'a>,
}

impl<'a> HookManager<'a> {
    /// Creates a [`HookManager`] backed by `mirrord-hook` when `use_native` is `true`, or Frida
    /// otherwise.
    pub fn new(use_native: bool) -> Self {
        if use_native {
            trace!("initializing HookManager with native mirrord-hook backend");
            Self {
                backend: HookBackend::Native(mirrord_hook::HookManager::new()),
            }
        } else {
            trace!("initializing HookManager with Frida backend");
            let mut interceptor = Interceptor::obtain(&GUM);
            interceptor.begin_transaction();
            let process = Process::obtain(&GUM);
            let modules = process.enumerate_modules();
            Self {
                backend: HookBackend::Frida {
                    interceptor,
                    modules,
                    process,
                    committed: false,
                },
            }
        }
    }

    /// Commits all staged hooks (sealing trampoline memory and applying inline patches for the
    /// native backend, or ending the transaction for Frida).
    pub fn commit(&mut self) -> Result<()> {
        match &mut self.backend {
            HookBackend::Native(native) => native.commit().map_err(Into::into),
            HookBackend::Frida {
                interceptor,
                committed,
                ..
            } => {
                if !*committed {
                    interceptor.end_transaction();
                    *committed = true;
                }
                Ok(())
            }
        }
    }

    /// Hook the first function exported from a lib that is in modules and is hooked successfully
    pub fn hook_any_lib_export(
        &mut self,
        symbol: &str,
        detour: *mut libc::c_void,
        filter: Option<&str>,
    ) -> Result<NativePointer> {
        match &mut self.backend {
            HookBackend::Native(native) => native
                .hook_any_lib_export(symbol, detour, filter)
                .map(NativePointer)
                .map_err(Into::into),
            HookBackend::Frida {
                interceptor,
                modules,
                ..
            } => {
                for module in modules {
                    // In this case we only want libs, no "main binaries"
                    let module_name = module.name();
                    if !module_name.starts_with(filter.unwrap_or("lib")) {
                        continue;
                    }

                    if let Some(function) = module.find_export_by_name(symbol) {
                        trace!("found {symbol:?} in {module_name:?}, hooking");
                        match interceptor.replace(
                            function,
                            NativePointer(detour),
                            NativePointer(null_mut()),
                        ) {
                            Ok(original) => return Ok(original),
                            Err(err) => {
                                trace!("hook {symbol:?} in {module_name:?} failed with err {err:?}")
                            }
                        }
                    }
                }
                Err(LayerError::NoExportName(symbol.to_owned()))
            }
        }
    }

    /// Runs `on_hit` at the entry of the exported `symbol`, then lets the original function run,
    /// for functions that may never return to the caller.
    pub fn probe_export_or_any(&mut self, symbol: &str, on_hit: fn(&ProbedCall<'_>)) -> Result<()> {
        match &mut self.backend {
            HookBackend::Native(native) => native
                .probe_export_or_any_with_data(symbol, native_probe_bridge, on_hit as *mut _)
                .map_err(Into::into),
            HookBackend::Frida {
                interceptor,
                modules,
                ..
            } => {
                // frida keeps a pointer to the listener for as long as the probe is attached,
                // which is for the rest of the process.
                let probe = Box::leak(Box::new(FridaProbe(on_hit)));

                if let Some(function) = Module::find_global_export_by_name(symbol)
                    && let Ok(listener) = interceptor.attach_instruction(function, probe)
                {
                    // Frida does not keep its own reference to the listener while the probe is
                    // attached.
                    std::mem::forget(listener);
                    trace!("probed {symbol:?}");
                    return Ok(());
                }

                for module in modules {
                    let module_name = module.name();
                    if !module_name.starts_with("lib") {
                        continue;
                    }

                    if let Some(function) = module.find_export_by_name(symbol) {
                        trace!("found {symbol:?} in {module_name:?}, probing");
                        match interceptor.attach_instruction(function, probe) {
                            Ok(listener) => {
                                // Frida does not keep its own reference to the listener while the
                                // probe is attached.
                                std::mem::forget(listener);
                                trace!("probed {symbol:?}");
                                return Ok(());
                            }
                            Err(err) => {
                                trace!(
                                    "probe {symbol:?} in {module_name:?} failed with err {err:?}"
                                )
                            }
                        }
                    }
                }
                Err(LayerError::NoExportName(symbol.to_owned()))
            }
        }
    }

    /// Hook an exported symbol, suitable for most libc use cases.
    /// If it fails to hook the first one found, it will try to hook each matching export
    /// until it succeeds.
    pub fn hook_export_or_any(
        &mut self,
        symbol: &str,
        detour: *mut libc::c_void,
    ) -> Result<NativePointer> {
        match &mut self.backend {
            HookBackend::Native(native) => native
                .hook_export_or_any(symbol, detour)
                .map(NativePointer)
                .map_err(Into::into),
            HookBackend::Frida { interceptor, .. } => {
                // First try to hook the default exported one, if it fails, fallback to first lib
                // that provides it.
                let function = Module::find_global_export_by_name(symbol);
                match function {
                    Some(func) => interceptor
                        .replace(func, NativePointer(detour), NativePointer(null_mut()))
                        .map_err(LayerError::from)
                        .or_else(|_| self.hook_any_lib_export(symbol, detour, None)),
                    None => self.hook_any_lib_export(symbol, detour, None),
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    /// Hook a symbol in the first module (main module, binary)
    pub fn hook_symbol_main_module(
        &mut self,
        symbol: &str,
        detour: *mut libc::c_void,
    ) -> Result<NativePointer> {
        match &mut self.backend {
            HookBackend::Native(native) => native
                .hook_symbol_main_module(symbol, detour)
                .map(NativePointer)
                .map_err(Into::into),
            HookBackend::Frida {
                interceptor,
                process,
                ..
            } => {
                let function = process
                    .main_module()
                    .find_symbol_by_name(symbol)
                    .ok_or_else(|| LayerError::NoSymbolName(symbol.to_owned()))?;

                Self::frida_replace_go_function(interceptor, function, detour)
            }
        }
    }

    /// Replaces a Go function via Frida. Uses `replace_fast` since we don't use the original
    /// function.
    #[cfg(target_os = "linux")]
    fn frida_replace_go_function(
        interceptor: &mut Interceptor,
        function: NativePointer,
        detour: *mut libc::c_void,
    ) -> Result<NativePointer> {
        // On x86-64, frida's long jump overwrites Go's `Syscall6` past its `syscall` instruction.
        // Frida refuses that by default, because a thread that returns from the syscall would run
        // the overwritten bytes. The main binary is hooked before the Go runtime starts, so no
        // thread is there yet. A library is hooked right after `dlopen`, when a thread of its
        // runtime could be, but without the hook mirrord would miss the library's syscalls.
        let scenario = if cfg!(target_arch = "x86_64") {
            InterceptorScenario::Offline
        } else {
            InterceptorScenario::Default
        };

        interceptor
            .replace_fast_with_options(
                function,
                NativePointer(detour),
                InterceptorOptions::default().with_scenario(scenario),
            )
            .map_err(Into::into)
    }

    /// Resolve symbol in main module
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn resolve_symbol_main_module(&self, symbol: &str) -> Option<NativePointer> {
        match &self.backend {
            HookBackend::Native(native) => {
                native.resolve_symbol_main_module(symbol).map(NativePointer)
            }
            HookBackend::Frida { process, .. } => process.main_module().find_symbol_by_name(symbol),
        }
    }

    /// Resolve symbol in the given module
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn resolve_symbol_in_module(
        &self,
        module_name: &str,
        symbol: &str,
    ) -> Option<NativePointer> {
        match &self.backend {
            HookBackend::Native(native) => native
                .resolve_symbol_in_module(module_name, symbol)
                .map(NativePointer),
            HookBackend::Frida { modules, .. } => {
                let Some(module) = modules.iter().find(|m| m.name() == module_name) else {
                    trace!(module_name, "Module not found");
                    return None;
                };
                module.find_symbol_by_name(symbol)
            }
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn hook_symbol_in_module(
        &mut self,
        module: &str,
        symbol: &str,
        detour: *mut libc::c_void,
    ) -> Result<NativePointer> {
        match &mut self.backend {
            HookBackend::Native(native) => native
                .hook_symbol_in_module(module, symbol, detour)
                .map(NativePointer)
                .map_err(Into::into),
            HookBackend::Frida {
                interceptor,
                modules,
                ..
            } => {
                let Some(module) = modules.iter().find(|m| m.name() == module) else {
                    return Err(LayerError::NoModuleName(module.to_owned()));
                };

                let function = module
                    .find_symbol_by_name(symbol)
                    .ok_or_else(|| LayerError::NoSymbolName(symbol.to_owned()))?;

                Self::frida_replace_go_function(interceptor, function, detour)
            }
        }
    }
}

impl<'a> Default for HookManager<'a> {
    fn default() -> Self {
        Self::new(false)
    }
}

impl<'a> Drop for HookManager<'a> {
    fn drop(&mut self) {
        if let HookBackend::Frida {
            interceptor,
            committed,
            ..
        } = &mut self.backend
            && !*committed
        {
            interceptor.end_transaction();
            *committed = true;
        }
        // `HookBackend::Native(mirrord_hook::HookManager)` commits on its own `Drop`.
    }
}
