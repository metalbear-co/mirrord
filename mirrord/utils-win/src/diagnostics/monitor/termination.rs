//! Reports successful `TerminateProcess` calls without treating an attempt as proof.

use std::{
    mem::size_of,
    os::windows::io::AsRawHandle,
    ptr::null_mut,
    sync::atomic::{AtomicU64, Ordering},
};

use mirrord_str_win::string_to_u16_buffer;
use winapi::{
    shared::{
        minwindef::FALSE,
        ntdef::HANDLE,
        winerror::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS},
    },
    um::{
        errhandlingapi::GetLastError,
        handleapi::{DuplicateHandle, INVALID_HANDLE_VALUE},
        memoryapi::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, OpenFileMappingW},
        processthreadsapi::{GetCurrentProcess, GetProcessId},
        synchapi::WaitForSingleObject,
        winnt::{PAGE_READWRITE, PROCESS_QUERY_LIMITED_INFORMATION},
    },
};

use crate::{
    diagnostics::handle::OwnedHandle,
    event::{EventAccess, NamedEvent},
};

/// Time to accept a confirmation after a process has died. The monitor can wake before the
/// Windows call returns to its caller. A missing confirmation must not stall an external report.
const CONFIRMATION_WAIT_MS: u32 = 200;

/// The event only wakes the watcher. The exit code in the section is the evidence it checks.
struct Confirmation {
    ready: NamedEvent,
    _mapping: OwnedHandle,
    view: OwnedHandle,
}

impl Confirmation {
    fn names(session: u64, pid: u32) -> (String, Vec<u16>) {
        let key = format!("{session:016x}_{pid}");
        let event = format!("mirrord_termination_ready_{key}");
        let mapping = string_to_u16_buffer(format!("mirrord_termination_code_{key}"));
        (event, mapping)
    }

    fn map(ready: NamedEvent, mapping: OwnedHandle) -> Option<Self> {
        // SAFETY: both sides map the same page-backed section with one aligned atomic slot.
        let view = unsafe {
            OwnedHandle::view(MapViewOfFile(
                mapping.as_ptr(),
                FILE_MAP_WRITE,
                0,
                0,
                size_of::<AtomicU64>(),
            ))?
        };
        Some(Self {
            ready,
            _mapping: mapping,
            view,
        })
    }

    fn code(&self) -> &AtomicU64 {
        // SAFETY: the mapped view is page-aligned, initially zero, and used only atomically.
        unsafe { AtomicU64::from_ptr(self.view.as_ptr().cast()) }
    }
}

/// What the monitor trusts about a watched process's termination.
pub(super) struct TerminationWatch(Confirmation);

impl TerminationWatch {
    /// Creates fresh objects; collisions must not supply evidence for a new watch.
    pub(super) fn create(session: u64, pid: u32) -> Option<Self> {
        let (event, mapping) = Confirmation::names(session, pid);
        let ready = NamedEvent::create_fresh(event, EventAccess::Default).ok()?;
        // SAFETY: the name is null-terminated. INVALID_HANDLE_VALUE asks for zeroed pages.
        let mapping = unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                null_mut(),
                PAGE_READWRITE,
                0,
                size_of::<AtomicU64>() as u32,
                mapping.as_ptr(),
            );
            let mapping = OwnedHandle::kernel(handle)?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return None;
            }
            mapping
        };
        Some(Self(Confirmation::map(ready, mapping)?))
    }

    /// Tests for success with the exit code Windows reported for this process.
    pub(super) fn confirmed(&self, exit_code: u32) -> bool {
        let expected = u64::from(exit_code) + 1;
        let observed = self.0.code().load(Ordering::Acquire);
        if observed != 0 {
            return observed == expected;
        }

        // SAFETY: the readiness event stays open for the duration of the wait.
        unsafe { WaitForSingleObject(self.0.ready.as_raw_handle().cast(), CONFIRMATION_WAIT_MS) };
        // A caller can die between writing the code and signalling the event.
        self.0.code().load(Ordering::Acquire) == expected
    }
}

/// The confirmation the caller can publish if Windows accepts its termination request.
pub struct TerminationConfirmation {
    pid: u32,
    confirmation: Confirmation,
}

impl TerminationConfirmation {
    pub(super) fn for_process(session: u64, process: HANDLE) -> Option<Self> {
        let pid = target_pid(process)?;
        if pid == std::process::id() {
            return None;
        }
        let (event, mapping) = Confirmation::names(session, pid);
        let ready = NamedEvent::open(&event).ok()??;
        // SAFETY: the name is null-terminated. The caller's process handle pins the PID.
        let mapping = unsafe {
            OwnedHandle::kernel(OpenFileMappingW(FILE_MAP_WRITE, FALSE, mapping.as_ptr()))?
        };
        let confirmation = Confirmation::map(ready, mapping)?;
        Some(Self { pid, confirmation })
    }

    /// The watched process this confirmation applies to.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Publishes proof after the original `TerminateProcess` returns success.
    pub fn publish(self, exit_code: u32) {
        // Zero is reserved for no confirmation, even when Windows returns exit code zero.
        // Keep the first successful call's code so a later caller cannot overwrite evidence.
        let code = u64::from(exit_code) + 1;
        let _ = self.confirmation.code().compare_exchange(
            0,
            code,
            Ordering::Release,
            Ordering::Relaxed,
        );
        let _ = self.confirmation.ready.set();
    }
}

/// Gets the PID even when `process` allows terminating but not querying the process.
fn target_pid(process: HANDLE) -> Option<u32> {
    // SAFETY: the caller supplies the handle it will pass to Windows; invalid handles are rejected.
    unsafe {
        let pid = GetProcessId(process);
        if pid != 0 {
            return Some(pid);
        }
        if GetLastError() != ERROR_ACCESS_DENIED {
            return None;
        }

        // Ask only for query access on the same object. A failed duplication leaves the death
        // reportable. The actual termination always uses the original handle.
        let current = GetCurrentProcess();
        let mut query = null_mut();
        if DuplicateHandle(
            current,
            process,
            current,
            &mut query,
            PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            0,
        ) == FALSE
        {
            return None;
        }
        let query = OwnedHandle::kernel(query)?;
        let pid = GetProcessId(query.as_ptr());
        (pid != 0).then_some(pid)
    }
}
