//! The hidden `mirrord vendor-scan` helper.
//!
//! The crash monitor starts one per session and sends it the NT paths of the modules loaded in
//! the session's processes. For each, it answers with the `CompanyName` of the file's version
//! resource, which names most security products. The monitor matches and records the vendors
//! (`mirrord_utils_win::diagnostics::monitor::vendor_scan`).
//!
//! These reads used to run inside the app, in the layer. Some EDR possibly crashed an app there,
//! on these exact calls, so they run in this throwaway process instead: if it crashes, the scan
//! costs one log line. This file is the only place mirrord calls the version APIs, and the layer
//! never links it. See #5500.

use std::io;

use mirrord_utils_win::diagnostics::monitor::vendor_scan::{CompanyRead, serve_helper};
use winapi::{
    shared::minwindef::{DWORD, FALSE, LPVOID},
    um::{
        errhandlingapi::{GetLastError, SetErrorMode},
        winbase::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX},
        winver::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
    },
};

use crate::error::{CliError, CliResult};

/// What turns an NT path (`\Device\HarddiskVolume3\...`) into one the Win32 file APIs open.
///
/// The NT path names the exact file the app mapped, with no drive letter and no WoW64 redirection
/// in the way. Without the prefix, `GetFileVersionInfoSizeW` fails with "file not found".
/// See #5500.
const GLOBALROOT_PREFIX: &str = r"\\?\GLOBALROOT";

/// Answers the monitor's paths until it closes the pipe.
pub(crate) fn run() -> CliResult<()> {
    // A crash in here must not put a Windows Error Reporting dialog on the user's screen: the
    // monitor sees the exit code and records the scan as failed.
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX)
    };

    serve_helper(io::stdin().lock(), io::stdout().lock(), read_company)
        .map_err(CliError::VendorScanHelper)
}

/// Reads the `CompanyName` of the file at an NT path.
///
/// Takes the first translation the version resource lists, then that translation's company.
fn read_company(nt_path: &str) -> CompanyRead {
    let path = wide(&format!("{GLOBALROOT_PREFIX}{nt_path}"));

    let mut ignored: DWORD = 0;
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut ignored) };
    if size == 0 {
        return missing_or_failed();
    }
    let mut block = vec![0u8; size as usize];
    let read = unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, block.as_mut_ptr().cast()) };
    if read == FALSE {
        return missing_or_failed();
    }

    let Some((language, code_page)) = query_translation(&block) else {
        return CompanyRead::Missing;
    };
    let key = format!(r"\StringFileInfo\{language:04x}{code_page:04x}\CompanyName");
    match query_string(&block, &key) {
        Some(company) => CompanyRead::Found(company),
        None => CompanyRead::Missing,
    }
}

/// Reads the first language and code page pair from a version block.
fn query_translation(block: &[u8]) -> Option<(u16, u16)> {
    let (value, length) = query_value(block, r"\VarFileInfo\Translation")?;
    if length < 4 {
        return None;
    }
    // An array of [language, code page] `u16` pairs, inside `block`.
    let pair = value.cast::<u16>();
    Some(unsafe { (pair.read_unaligned(), pair.add(1).read_unaligned()) })
}

/// Reads a string value out of a version block.
fn query_string(block: &[u8], key: &str) -> Option<String> {
    let (value, length) = query_value(block, key)?;
    // A string value's length counts UTF-16 units, the terminating null included.
    let units = unsafe { std::slice::from_raw_parts(value.cast::<u16>(), length as usize) };
    let text = String::from_utf16_lossy(units);
    let text = text.trim_end_matches('\0');
    (!text.is_empty()).then(|| text.to_owned())
}

/// Finds a value in a version block: where it starts, inside `block`, and its length.
fn query_value(block: &[u8], key: &str) -> Option<(*const u8, u32)> {
    let key = wide(key);
    let mut value: LPVOID = std::ptr::null_mut();
    let mut length: u32 = 0;
    let found =
        unsafe { VerQueryValueW(block.as_ptr().cast(), key.as_ptr(), &mut value, &mut length) };
    (found != FALSE && !value.is_null() && length > 0)
        .then_some((value.cast_const().cast(), length))
}

/// A failed `GetFileVersionInfo*` call: a file without a version resource, or one not read.
fn missing_or_failed() -> CompanyRead {
    match unsafe { GetLastError() } {
        winapi::shared::winerror::ERROR_RESOURCE_TYPE_NOT_FOUND
        | winapi::shared::winerror::ERROR_RESOURCE_DATA_NOT_FOUND => CompanyRead::Missing,
        os_error => CompanyRead::Failed { os_error },
    }
}

/// A null-terminated UTF-16 copy of `text`.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use mirrord_utils_win::modules::{get_module_base, mapped_file_name};

    use super::*;

    /// The helper reads a module through the NT path the layer sends for it, as another process:
    /// kernel32 is mapped in every process, and its company is Microsoft's.
    #[test]
    fn the_helper_reads_a_dll_through_its_mapped_nt_path() {
        let kernel32 = get_module_base("kernel32.dll") as usize;
        let nt_path = mapped_file_name(kernel32).expect("kernel32 is mapped from a file");

        assert!(nt_path.starts_with(r"\Device\"), "an NT path: {nt_path}");
        assert_eq!(
            read_company(&nt_path),
            CompanyRead::Found("Microsoft Corporation".to_owned())
        );
    }

    /// A module with no version resource, like this test binary, has no company, and that is
    /// not a failed read.
    #[test]
    fn a_file_without_a_version_resource_has_no_company() {
        let this_binary = a_file_without_a_version_resource_has_no_company as *const () as usize;
        let nt_path = mapped_file_name(this_binary).expect("the test binary is mapped from a file");

        assert_eq!(read_company(&nt_path), CompanyRead::Missing);
    }
}
