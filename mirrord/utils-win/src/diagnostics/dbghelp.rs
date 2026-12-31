//! `dbghelp`, loaded from System32 at run time rather than imported.
//!
//! An import would load `dbghelp`, and run its `DllMain`, whenever the layer loads. That `DllMain`
//! calls `GetTempPath2W`, which never returns in some processes (see [`temp_path_query_spins`]),
//! so the layer's load would spin there, holding the loader lock. Loading it here instead lets
//! such a process run, without a minidump of its own; the monitor still dumps it from outside.

use std::sync::OnceLock;

use winapi::{
    shared::winerror::ERROR_MOD_NOT_FOUND,
    um::{errhandlingapi::SetLastError, libloaderapi::GetProcAddress},
};
use windows_sys::Win32::{
    Foundation::{BOOL, FALSE, HANDLE},
    System::Diagnostics::Debug::{
        MINIDUMP_CALLBACK_INFORMATION, MINIDUMP_EXCEPTION_INFORMATION, MINIDUMP_TYPE,
        MINIDUMP_USER_STREAM_INFORMATION,
    },
};

use crate::process::{load_system_library, temp_path_query_spins};

/// `MiniDumpWriteDump`'s signature, as `dbghelp` exports it.
type MiniDumpWriteDumpFn = unsafe extern "system" fn(
    HANDLE,
    u32,
    HANDLE,
    MINIDUMP_TYPE,
    *const MINIDUMP_EXCEPTION_INFORMATION,
    *const MINIDUMP_USER_STREAM_INFORMATION,
    *const MINIDUMP_CALLBACK_INFORMATION,
) -> BOOL;

/// `MiniDumpWriteDump`, once [`load`] has run: `None` when this process can't use `dbghelp`.
static MINI_DUMP_WRITE_DUMP: OnceLock<Option<MiniDumpWriteDumpFn>> = OnceLock::new();

/// Loads `dbghelp` and resolves `MiniDumpWriteDump`, once per process.
///
/// The crash handler calls it before it arms, so the in-process dump never loads `dbghelp` from
/// the handler itself.
///
/// # Returns
///
/// `MiniDumpWriteDump`, or `None` when this process can't use `dbghelp`.
pub(crate) fn load() -> Option<MiniDumpWriteDumpFn> {
    *MINI_DUMP_WRITE_DUMP.get_or_init(|| {
        if temp_path_query_spins() {
            tracing::warn!(
                "the temp directory variable is over MAX_PATH in a process with long paths, where \
                 loading dbghelp never returns, so this process writes no minidump of its own"
            );
            return None;
        }

        let module = load_system_library("dbghelp.dll")?;
        let address = unsafe { GetProcAddress(module, c"MiniDumpWriteDump".as_ptr()) };
        (!address.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut _, MiniDumpWriteDumpFn>(address) })
    })
}

/// `dbghelp`'s `MiniDumpWriteDump`, which [`load`]s it first.
///
/// Fails with `ERROR_MOD_NOT_FOUND` when this process can't use `dbghelp`. Named and typed as the
/// Windows function, so callers read as they would with the import.
#[allow(non_snake_case)]
pub(crate) unsafe fn MiniDumpWriteDump(
    process: HANDLE,
    process_id: u32,
    file: HANDLE,
    dump_type: MINIDUMP_TYPE,
    exception: *const MINIDUMP_EXCEPTION_INFORMATION,
    user_stream: *const MINIDUMP_USER_STREAM_INFORMATION,
    callback: *const MINIDUMP_CALLBACK_INFORMATION,
) -> BOOL {
    match load() {
        Some(mini_dump_write_dump) => unsafe {
            mini_dump_write_dump(
                process,
                process_id,
                file,
                dump_type,
                exception,
                user_stream,
                callback,
            )
        },
        None => {
            unsafe { SetLastError(ERROR_MOD_NOT_FOUND) };
            FALSE
        }
    }
}
