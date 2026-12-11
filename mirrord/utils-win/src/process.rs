//! General process helpers.

use std::{
    env,
    os::windows::io::{AsRawHandle, BorrowedHandle},
    path::Path,
};

use mirrord_str_win::{string_to_u16_buffer, u16_buffer_to_string};
use winapi::{
    shared::{
        minwindef::{DWORD, FALSE, FILETIME},
        ntdef::HANDLE,
        winerror::{ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER},
    },
    um::{
        errhandlingapi::GetLastError,
        handleapi::CloseHandle,
        libloaderapi::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        processthreadsapi::{
            GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes,
            OpenProcess, OpenProcessToken, ProcessIdToSessionId,
        },
        securitybaseapi::{GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation},
        synchapi::WaitForSingleObject,
        winbase::{QueryFullProcessImageNameW, WAIT_OBJECT_0},
        winnt::{
            PROCESS_QUERY_LIMITED_INFORMATION, SECURITY_MANDATORY_HIGH_RID,
            SECURITY_MANDATORY_LOW_RID, SECURITY_MANDATORY_MEDIUM_RID,
            SECURITY_MANDATORY_SYSTEM_RID, SYNCHRONIZE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
            TokenIntegrityLevel,
        },
        wow64apiset::IsWow64Process2,
    },
};
use windows_sys::{
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation},
    Win32::System::Threading::PROCESS_BASIC_INFORMATION,
};

/// Returns the current process's executable name.
///
/// The extension is stripped. An empty string is returned when the name cannot be read.
///
/// # Returns
///
/// The executable stem. For example `python` for `C:\Python39\python.exe`.
pub fn get_current_process_name() -> String {
    env::current_exe()
        .ok()
        .and_then(|path| path.file_stem()?.to_str().map(String::from))
        .unwrap_or_default()
}

/// Loads a Windows system DLL from `System32` only, with a hijack-safe search path.
///
/// Plain `LoadLibraryW` searches the application directory, the working directory, and `PATH`, so a
/// malicious DLL planted on any of those can be loaded instead. `LOAD_LIBRARY_SEARCH_SYSTEM32`
/// restricts the search to `System32`, the only correct location for a system DLL such as
/// `dbghelp.dll` or `Msftedit.dll`. The handle is intentionally leaked: callers preload a DLL for
/// the process lifetime and never unload it.
///
/// # Arguments
///
/// * `name` - the system DLL file name, e.g. `dbghelp.dll`.
pub fn load_system_library(name: &str) {
    let wide = string_to_u16_buffer(name);
    unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
}

/// A snapshot of a process's liveness and identity.
#[derive(Debug, Clone)]
pub struct ProcessStatus {
    pub pid: u32,
    pub name: String,
    pub alive: bool,
    pub exit_code: Option<u32>,
}

/// Looks up a process's liveness and image name.
///
/// This is best-effort. Missing access rights yield a not-alive, unnamed result.
///
/// Liveness uses a zero-timeout wait. That avoids the false "alive" that a raw exit-code check
/// gives for a process which exited with code 259.
///
/// # Arguments
///
/// * `pid` - the process id to query.
///
/// # Returns
///
/// A [`ProcessStatus`] snapshot.
pub fn process_status(pid: u32) -> ProcessStatus {
    let mut status = ProcessStatus {
        pid,
        name: String::new(),
        alive: false,
        exit_code: None,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pid);
        if handle.is_null() {
            return status;
        }

        // A signaled process has exited. A timeout means it is still running.
        if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
            let mut code: u32 = 0;
            if GetExitCodeProcess(handle, &mut code) != 0 {
                status.exit_code = Some(code);
            }
        } else {
            status.alive = true;
        }

        if let Some(name) = process_image_name(BorrowedHandle::borrow_raw(handle.cast())) {
            status.name = name;
        }

        CloseHandle(handle);
    }

    status
}

/// Whether a process is still running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Exited,
}

/// Whether the process `pid`, which was already running at `running_at`, has exited since.
///
/// Windows reuses a pid once its process is gone, so a process under the same pid that started
/// after `running_at` is another one, and the first has exited. The handle it opens is closed
/// before it returns, so a caller that asks about many processes holds none of them open.
///
/// # Arguments
///
/// * `pid` - the process to ask about.
/// * `running_at` - a time the process was known to run, as a `FILETIME`'s 100-nanosecond ticks,
///   e.g. the creation time of a file it created (`MetadataExt::creation_time`).
///
/// # Returns
///
/// [`ProcessState::Running`] also when the process can't be opened for lack of access: it exists,
/// and there's no telling more.
pub fn process_state_since(pid: u32, running_at: u64) -> ProcessState {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pid);
        if handle.is_null() {
            return match GetLastError() {
                ERROR_ACCESS_DENIED => ProcessState::Running,
                _ => ProcessState::Exited,
            };
        }

        let mut created = FILETIME::default();
        let mut unused = [FILETIME::default(); 3];
        let [exited_at, kernel, user] = &mut unused;
        let started_later = GetProcessTimes(handle, &mut created, exited_at, kernel, user) != 0
            && filetime_ticks(&created) > running_at;
        let state = if started_later || WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
            ProcessState::Exited
        } else {
            ProcessState::Running
        };

        CloseHandle(handle);
        state
    }
}

/// When this process started, as a `FILETIME`'s 100-nanosecond ticks, the form
/// [`process_state_since`] takes.
pub fn current_process_started_at() -> Option<u64> {
    let mut created = FILETIME::default();
    let mut unused = [FILETIME::default(); 3];
    let [exited_at, kernel, user] = &mut unused;
    let read =
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, exited_at, kernel, user) };
    (read != 0).then(|| filetime_ticks(&created))
}

/// A `FILETIME` as one count of 100-nanosecond ticks.
fn filetime_ticks(time: &FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// The image file name of the process `handle` refers to, without its directory, e.g.
/// `python.exe`. `None` when it can't be read.
///
/// For a process this one created, the handle `CreateProcess` returned reads it even when opening
/// the process again by pid would be refused.
///
/// # Arguments
///
/// * `handle` - a process handle with at least `PROCESS_QUERY_LIMITED_INFORMATION` access.
pub fn process_image_name(handle: BorrowedHandle<'_>) -> Option<String> {
    let full = process_image_path(handle)?;
    Some(
        Path::new(&full)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or(full),
    )
}

/// The full path of the image of the process `handle` refers to, e.g.
/// `C:\Program Files\dotnet\dotnet.exe`. `None` when it can't be read.
///
/// # Arguments
///
/// * `handle` - a process handle with at least `PROCESS_QUERY_LIMITED_INFORMATION` access.
pub fn process_image_path(handle: BorrowedHandle<'_>) -> Option<String> {
    // Sized past `MAX_PATH` (260), matching the buffer `modules.rs` uses, which fits nearly every
    // path. A longer one, which long paths allow, is read again into a buffer of the longest path
    // Windows has.
    match query_image_path(handle, &mut [0u16; 1024]) {
        Err(ERROR_INSUFFICIENT_BUFFER) => {
            query_image_path(handle, &mut vec![0u16; LONGEST_PATH]).ok()
        }
        read => read.ok(),
    }
}

/// The most UTF-16 units a path can have on Windows, a `UNICODE_STRING`'s limit.
const LONGEST_PATH: usize = 32_768;

/// [`process_image_path`], read into `buf`. The error is `GetLastError`'s code.
fn query_image_path(handle: BorrowedHandle<'_>, buf: &mut [u16]) -> Result<String, DWORD> {
    let mut size = DWORD::try_from(buf.len()).unwrap_or(DWORD::MAX);
    // SAFETY: `handle` is open for the borrow, and `buf` holds at least `size` u16s, the most the
    // call writes.
    let read = unsafe {
        QueryFullProcessImageNameW(
            handle.as_raw_handle().cast(),
            0,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    if read == 0 {
        // SAFETY: `GetLastError` only reads this thread's last error, which the call above set.
        return Err(unsafe { GetLastError() });
    }
    let written = buf.get(..size as usize).unwrap_or(buf);
    Ok(u16_buffer_to_string(written))
}

/// A snapshot of the current process's identity.
///
/// Every field is best-effort. A field that cannot be read falls back to a placeholder. This is
/// the context stamped into the early snapshot and the crash report.
#[derive(Debug, Clone)]
pub struct ProcessIdentity {
    /// This process's id.
    pub pid: u32,
    /// The parent process's id, when it could be read.
    pub parent_pid: Option<u32>,
    /// The parent process's image name, when it could be read.
    pub parent_name: Option<String>,
    /// The integrity-level label. For example `medium` or `high`.
    pub integrity: &'static str,
    /// The Windows session id, when it could be read.
    pub session_id: Option<u32>,
    /// Whether the process runs under WOW64. That is 32-bit on 64-bit Windows.
    pub wow64: bool,
}

impl ProcessIdentity {
    /// Gathers the current process's identity.
    ///
    /// This touches several Windows APIs. Run it at a safe time. Never from a crash handler.
    ///
    /// # Returns
    ///
    /// A best-effort [`ProcessIdentity`].
    pub fn capture() -> Self {
        let pid = unsafe { GetCurrentProcessId() };
        let (parent_pid, parent_name) = parent_of_current();
        Self {
            pid,
            parent_pid,
            parent_name,
            integrity: current_integrity(),
            session_id: session_of(pid),
            wow64: current_wow64(),
        }
    }
}

/// Finds this process's parent id and the parent's image name.
///
/// The id is the one the kernel recorded at creation, read with `NtQueryInformationProcess`
/// rather than from a snapshot of every process on the machine. The name is read from the parent
/// itself, so it is missing when the parent is gone or cannot be opened.
fn parent_of_current() -> (Option<u32>, Option<String>) {
    let parent_pid = parent_pid_of_current();
    let parent_name = parent_pid
        .map(|parent| process_status(parent).name)
        .filter(|name| !name.is_empty());
    (parent_pid, parent_name)
}

/// The id of the process that created this one, when the kernel answers.
fn parent_pid_of_current() -> Option<u32> {
    // Every field is an integer or a pointer, for which zero is valid.
    let mut information: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtQueryInformationProcess(
            GetCurrentProcess().cast(),
            ProcessBasicInformation,
            (&mut information as *mut PROCESS_BASIC_INFORMATION).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    (status >= 0)
        .then(|| u32::try_from(information.InheritedFromUniqueProcessId).ok())
        .flatten()
}

/// Reads a process's session id.
fn session_of(pid: u32) -> Option<u32> {
    let mut session: DWORD = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == FALSE {
        None
    } else {
        Some(session)
    }
}

/// Reports whether the current process runs under WOW64.
fn current_wow64() -> bool {
    let mut process_machine: u16 = 0;
    let mut native_machine: u16 = 0;
    let ok = unsafe {
        IsWow64Process2(
            GetCurrentProcess(),
            &mut process_machine,
            &mut native_machine,
        )
    };
    // A non-`IMAGE_FILE_MACHINE_UNKNOWN` process machine marks a WOW64 process.
    ok != FALSE && process_machine != 0
}

/// Reads the current process's integrity level as a short label.
///
/// Returns `unknown` when the token or its mandatory label cannot be read.
fn current_integrity() -> &'static str {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == FALSE {
            return "unknown";
        }

        // The first call sizes the buffer for the mandatory label.
        let mut needed: DWORD = 0;
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
        if needed == 0 {
            CloseHandle(token);
            return "unknown";
        }

        let mut buffer = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buffer.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == FALSE {
            return "unknown";
        }

        let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        let count = GetSidSubAuthorityCount(sid);
        if count.is_null() || *count == 0 {
            return "unknown";
        }
        let rid = *GetSidSubAuthority(sid, (*count - 1) as DWORD);
        integrity_label(rid)
    }
}

/// Maps a mandatory-label RID to a short integrity label.
fn integrity_label(rid: DWORD) -> &'static str {
    if rid >= SECURITY_MANDATORY_SYSTEM_RID {
        "system"
    } else if rid >= SECURITY_MANDATORY_HIGH_RID {
        "high"
    } else if rid >= SECURITY_MANDATORY_MEDIUM_RID {
        "medium"
    } else if rid >= SECURITY_MANDATORY_LOW_RID {
        "low"
    } else {
        "untrusted"
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::windows::io::AsHandle, process::Stdio};

    use super::*;

    /// An image path longer than the first buffer, which long paths allow, is still read.
    #[test]
    fn a_long_image_path_is_read() {
        let root = env::temp_dir().join(format!("utils-win-long-image-{}", std::process::id()));
        let mut dir = root.clone();
        while dir.as_os_str().len() < 1100 {
            dir.push("a".repeat(100));
        }
        fs::create_dir_all(&dir).expect("the long directory is created");
        // `findstr` waits on its stdin, so it runs until it's killed.
        let image = dir.join("findstr.exe");
        fs::copy(r"C:\Windows\System32\findstr.exe", &image).expect("findstr is copied");
        // `CreateProcess` takes a path this long only in its `\\?\` form.
        let mut child = mirrord_command::resolve_command(format!(r"\\?\{}", image.display()))
            .arg("x")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("the copy starts");

        let read = process_image_path(child.as_handle());

        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(read, Some(image.to_string_lossy().into_owned()));
    }

    #[test]
    fn integrity_label_thresholds() {
        assert_eq!(integrity_label(SECURITY_MANDATORY_SYSTEM_RID), "system");
        assert_eq!(integrity_label(SECURITY_MANDATORY_HIGH_RID), "high");
        assert_eq!(integrity_label(SECURITY_MANDATORY_MEDIUM_RID), "medium");
        assert_eq!(integrity_label(SECURITY_MANDATORY_LOW_RID), "low");
        assert_eq!(integrity_label(0), "untrusted");
        // A RID above system still maps to system; one between medium and high rounds down.
        assert_eq!(integrity_label(SECURITY_MANDATORY_SYSTEM_RID + 1), "system");
        assert_eq!(integrity_label(SECURITY_MANDATORY_MEDIUM_RID + 1), "medium");
    }
}
