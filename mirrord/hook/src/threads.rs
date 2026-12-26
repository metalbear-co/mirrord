//! Stop-the-world thread coordination for live multi-threaded inline code patching.
//!
//! When a process only has a single thread (the common case during constructor initialization),
//! patching runs directly with zero suspension overhead. When multiple threads are live (e.g.
//! `dlopen` of a Go shared library whose init spawns background threads), all sibling threads are
//! paused before any code bytes are written:
//!
//! - **Linux (`x86_64`, `aarch64`)**: discovers sibling TIDs from `/proc/self/task` via raw inline
//!   syscalls (avoiding any hooked libc wrappers or heap allocations while threads are parked) and
//!   parks them in an async-signal-safe real-time signal handler (`SA_SIGINFO | SA_RESTART |
//!   SA_ONSTACK`, blocking other signals while parked). Each parked thread inspects its own
//!   `ucontext_t` PC (and `LR` on `aarch64` if preceded by `BL`/`BLR`), relocates interior PCs into
//!   the already-sealed original trampoline if available, or flags a conflict for backoff/retry.
//! - **macOS (`x86_64`, `aarch64`)**: enumerates and suspends sibling threads via Mach
//!   `task_threads` / `thread_suspend`, synchronizes and inspects each thread's register state via
//!   `thread_get_state`, relocates interior PCs via `thread_set_state` (when permitted by ptrauth),
//!   and retries or defers any patch with an un-relocatable thread still inside `(addr, addr+len)`.
//!
//! No heap allocations, logging, or libc locks are touched while sibling threads are suspended.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::memory::PendingPatch;

/// Maximum suspend-check-resume attempts when a thread is transiently inside an un-relocatable
/// patch window (e.g. a `replace_fast` prologue with no original trampoline).
const MAX_CONFLICT_RETRIES: usize = 16;

/// Serializes concurrent live patch commits (e.g. two threads calling `dlopen` simultaneously) so
/// they never mutually suspend each other. Never held across `fork()` or user callbacks.
static STW_LOCK: AtomicBool = AtomicBool::new(false);

struct StwLockGuard;

impl StwLockGuard {
    fn acquire() -> Self {
        while STW_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            os_yield();
        }
        Self
    }
}

impl Drop for StwLockGuard {
    fn drop(&mut self) {
        STW_LOCK.store(false, Ordering::Release);
    }
}

/// Runs `apply` while all sibling threads in the current process are stopped and verified clear of
/// the interior of every non-conflicting patch in `patches`.
///
/// `apply` receives:
/// - `conflicts`: slice of length `patches.len()`; `conflicts[i] == true` means a thread remained
///   un-relocatably inside `(patches[i].addr, patches[i].addr + patches[i].len)` after all retries,
///   so `apply` MUST skip patch `i` and report it as failed.
/// - `applied`: slice of length `patches.len()`; `apply` MUST set `applied[i].store(true, Release)`
///   for every patch `i` that was written to memory so parked threads can apply pending PC
///   relocations into the trampoline on resume.
pub(crate) fn with_threads_stopped<F>(patches: &[PendingPatch], apply: F)
where
    F: FnOnce(&[bool], &[AtomicBool]),
{
    let _guard = StwLockGuard::acquire();
    os_with_threads_stopped(patches, apply);
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn is_aarch64_bl_or_blr(insn: u32) -> bool {
    // `BL imm26`
    (insn & 0xfc00_0000) == 0x9400_0000
        // `BLR Xn`
        || (insn & 0xffff_fc1f) == 0xd63f_0000
        // `BLRAAZ` / `BLRABZ` / `BLRAA` / `BLRAB`
        || (insn & 0xfeff_f800) == 0xd63f_0800
}

/// Returns true if `lr` is a return address strictly inside `(patch.addr, patch.addr + patch.len)`
/// immediately following a `BL`/`BLR*` instruction inside the patch window.
#[cfg(target_arch = "aarch64")]
#[inline]
fn is_aarch64_interior_call_return(patch: &PendingPatch, lr: usize) -> bool {
    if !patch.contains_interior_pc(lr) || !lr.is_multiple_of(4) || lr < patch.addr.saturating_add(4)
    {
        return false;
    }
    let prev_addr = lr - 4;
    // SAFETY: `prev_addr` lies within `[patch.addr, patch.addr + patch.len)`, which is readable
    // code of the function being patched.
    let prev_insn = unsafe { std::ptr::read_unaligned(prev_addr as *const u32) };
    is_aarch64_bl_or_blr(prev_insn)
}

// ---------------------------------------------------------------------------
// Linux implementation (raw syscalls + real-time signal STW)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub(crate) use linux::raw_mprotect;

#[cfg(target_os = "linux")]
fn os_yield() {
    linux::raw_sched_yield();
}

#[cfg(target_os = "linux")]
fn os_with_threads_stopped<F>(patches: &[PendingPatch], apply: F)
where
    F: FnOnce(&[bool], &[AtomicBool]),
{
    linux::with_threads_stopped(patches, apply);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::c_void,
        ptr,
        sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicUsize, Ordering},
    };

    use super::MAX_CONFLICT_RETRIES;
    #[cfg(target_arch = "aarch64")]
    use crate::arch;
    use crate::memory::PendingPatch;

    const FUTEX_WAIT_PRIVATE: usize = 128;
    const FUTEX_WAKE_PRIVATE: usize = 129;

    /// Maximum wait for all signalled threads to enter `stw_signal_handler` (10 ms).
    const PARK_TIMEOUT_ITERATIONS: usize = 100;
    /// Maximum wait for parked threads to exit `stw_signal_handler` after release (250 ms).
    const EXIT_TIMEOUT_ITERATIONS: usize = 2500;
    /// Backoff between conflict retries (100 µs).
    const RETRY_BACKOFF_NS: libc::c_long = 100_000;
    /// Wait step for park/exit loops (100 µs).
    const WAIT_STEP_NS: libc::c_long = 100_000;

    /// Remembered RT signal number if a previous STW round left our harmless handler installed due
    /// to a timed-out/masked thread.
    static INSTALLED_SIG: AtomicI32 = AtomicI32::new(0);

    /// `'static` state shared between the coordinator and `stw_signal_handler`.
    ///
    /// Memory-safety protocol (Dekker `SeqCst` handshake):
    /// - Handler: `in_handler.fetch_add(1, SeqCst)` -> `let g = active_gen.load(SeqCst)`. If
    ///   `g == 0`, immediately `in_handler.fetch_sub(1, SeqCst)` and return without reading any
    ///   slice pointers.
    /// - Coordinator: sets `active_gen.store(0, SeqCst)`, bumps `release_gen` + `FUTEX_WAKE`, then
    ///   waits until `in_handler.load(SeqCst) == 0` before allowing the stack slices to drop.
    struct StwState {
        active_gen: AtomicU32,
        release_gen: AtomicU32,
        in_handler: AtomicUsize,
        parked: AtomicU32,
        exited: AtomicU32,
        patches_ptr: AtomicPtr<PendingPatch>,
        patches_len: AtomicUsize,
        conflict_ptr: AtomicPtr<AtomicBool>,
        applied_ptr: AtomicPtr<AtomicBool>,
    }

    impl StwState {
        const fn new() -> Self {
            Self {
                active_gen: AtomicU32::new(0),
                release_gen: AtomicU32::new(0),
                in_handler: AtomicUsize::new(0),
                parked: AtomicU32::new(0),
                exited: AtomicU32::new(0),
                patches_ptr: AtomicPtr::new(ptr::null_mut()),
                patches_len: AtomicUsize::new(0),
                conflict_ptr: AtomicPtr::new(ptr::null_mut()),
                applied_ptr: AtomicPtr::new(ptr::null_mut()),
            }
        }
    }

    static STW_STATE: StwState = StwState::new();
    static NEXT_GEN: AtomicU32 = AtomicU32::new(1);

    // ---- Raw inline-asm syscalls (bypass hooked libc `syscall`/`open`/`mprotect`) ----

    #[cfg(target_arch = "x86_64")]
    #[inline]
    unsafe fn raw_syscall6(
        nr: usize,
        a1: usize,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
        a6: usize,
    ) -> isize {
        let ret: isize;
        // SAFETY: caller ensures valid syscall arguments.
        unsafe {
            std::arch::asm!(
                "syscall",
                inlateout("rax") nr => ret,
                in("rdi") a1,
                in("rsi") a2,
                in("rdx") a3,
                in("r10") a4,
                in("r8") a5,
                in("r9") a6,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    unsafe fn raw_syscall6(
        nr: usize,
        a1: usize,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
        a6: usize,
    ) -> isize {
        let ret: isize;
        // SAFETY: caller ensures valid syscall arguments.
        unsafe {
            std::arch::asm!(
                "svc #0",
                in("x8") nr,
                inlateout("x0") a1 => ret,
                in("x1") a2,
                in("x2") a3,
                in("x3") a4,
                in("x4") a5,
                in("x5") a6,
                options(nostack),
            );
        }
        ret
    }

    #[inline]
    pub(crate) unsafe fn raw_mprotect(addr: usize, len: usize, prot: libc::c_int) -> isize {
        // SAFETY: caller provides page-aligned `addr` and `len`.
        unsafe {
            raw_syscall6(
                libc::SYS_mprotect as usize,
                addr,
                len,
                prot as usize,
                0,
                0,
                0,
            )
        }
    }

    #[inline]
    pub(super) fn raw_sched_yield() {
        // SAFETY: `sched_yield` takes no arguments.
        unsafe {
            let _ = raw_syscall6(libc::SYS_sched_yield as usize, 0, 0, 0, 0, 0, 0);
        }
    }

    #[inline]
    fn raw_nanosleep(ns: libc::c_long) {
        let req = libc::timespec {
            tv_sec: 0,
            tv_nsec: ns,
        };
        // SAFETY: `req` is a valid stack `timespec`.
        unsafe {
            let _ = raw_syscall6(
                libc::SYS_nanosleep as usize,
                ptr::from_ref(&req) as usize,
                0,
                0,
                0,
                0,
                0,
            );
        }
    }

    #[inline]
    fn raw_getpid() -> i32 {
        // SAFETY: `getpid` takes no arguments.
        unsafe { raw_syscall6(libc::SYS_getpid as usize, 0, 0, 0, 0, 0, 0) as i32 }
    }

    #[inline]
    fn raw_gettid() -> i32 {
        // SAFETY: `gettid` takes no arguments.
        unsafe { raw_syscall6(libc::SYS_gettid as usize, 0, 0, 0, 0, 0, 0) as i32 }
    }

    #[inline]
    fn raw_tgkill(pid: i32, tid: i32, sig: i32) -> isize {
        // SAFETY: `tgkill` validates pid/tid/sig in kernel.
        unsafe {
            raw_syscall6(
                libc::SYS_tgkill as usize,
                pid as usize,
                tid as usize,
                sig as usize,
                0,
                0,
                0,
            )
        }
    }

    #[inline]
    fn raw_futex_wait(word: &AtomicU32, expected: u32, timeout: Option<&libc::timespec>) {
        let ts_ptr = timeout.map_or(0usize, |ts| ptr::from_ref(ts) as usize);
        // SAFETY: `word` has the same layout as a `u32` futex word.
        unsafe {
            let _ = raw_syscall6(
                libc::SYS_futex as usize,
                ptr::from_ref(word) as usize,
                FUTEX_WAIT_PRIVATE,
                expected as usize,
                ts_ptr,
                0,
                0,
            );
        }
    }

    #[inline]
    fn raw_futex_wake(word: &AtomicU32, count: i32) {
        // SAFETY: `word` has the same layout as a `u32` futex word.
        unsafe {
            let _ = raw_syscall6(
                libc::SYS_futex as usize,
                ptr::from_ref(word) as usize,
                FUTEX_WAKE_PRIVATE,
                count as usize,
                0,
                0,
                0,
            );
        }
    }

    /// Reads sibling TIDs (`!= self_tid`) from `/proc/self/task` using raw syscalls and writes
    /// them into `out` without growing `out` past its existing capacity (zero heap allocations).
    ///
    /// Returns `false` if `/proc/self/task` could not be opened.
    fn collect_sibling_tids(self_tid: i32, out: &mut Vec<i32>) -> bool {
        const PATH: &[u8] = b"/proc/self/task\0";
        // SAFETY: `PATH` is NUL-terminated.
        let fd = unsafe {
            raw_syscall6(
                libc::SYS_openat as usize,
                libc::AT_FDCWD as usize,
                PATH.as_ptr() as usize,
                (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as usize,
                0,
                0,
                0,
            )
        };
        if fd < 0 {
            return false;
        }

        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: `buf` is a valid writable stack buffer.
            let nread = unsafe {
                raw_syscall6(
                    libc::SYS_getdents64 as usize,
                    fd as usize,
                    buf.as_mut_ptr() as usize,
                    buf.len(),
                    0,
                    0,
                    0,
                )
            };
            if nread <= 0 {
                break;
            }
            let valid = (nread as usize).min(buf.len());
            let mut pos = 0usize;
            while pos.saturating_add(19) <= valid {
                let Some(reclen_bytes) = buf.get(pos + 16..pos + 18) else {
                    break;
                };
                let Ok(reclen_arr) = <[u8; 2]>::try_from(reclen_bytes) else {
                    break;
                };
                let reclen = u16::from_ne_bytes(reclen_arr) as usize;
                if reclen < 19 || pos.saturating_add(reclen) > valid {
                    break;
                }
                if let Some(name_region) = buf.get(pos + 19..pos + reclen)
                    && let Some(tid) = parse_decimal_tid(name_region)
                    && tid != self_tid
                    && !out.contains(&tid)
                    && out.len() < out.capacity()
                {
                    out.push(tid);
                }
                pos = pos.saturating_add(reclen);
            }
        }

        // SAFETY: `fd` was opened above.
        unsafe {
            let _ = raw_syscall6(libc::SYS_close as usize, fd as usize, 0, 0, 0, 0, 0);
        }
        true
    }

    fn parse_decimal_tid(bytes: &[u8]) -> Option<i32> {
        let mut val: i32 = 0;
        let mut saw_digit = false;
        for &b in bytes {
            if b == 0 {
                break;
            }
            if !b.is_ascii_digit() {
                return None;
            }
            saw_digit = true;
            val = val.checked_mul(10)?.checked_add((b - b'0') as i32)?;
        }
        if saw_digit && val > 0 {
            Some(val)
        } else {
            None
        }
    }

    /// Picks an unused real-time signal (scanning `SIGRTMAX` down to `SIGRTMIN`) and installs
    /// `stw_signal_handler`. Returns `(sig, Some(old_action))` if newly installed, or
    /// `(sig, None)` if reusing a previously kept handler.
    fn install_stw_signal() -> Option<(libc::c_int, Option<libc::sigaction>)> {
        let prev = INSTALLED_SIG.load(Ordering::Acquire);
        if prev > 0 {
            let mut cur: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(prev, ptr::null(), &mut cur) } == 0
                && cur.sa_sigaction == stw_signal_handler as *const () as usize
            {
                return Some((prev, None));
            }
            INSTALLED_SIG.store(0, Ordering::Release);
        }

        let rtmin = libc::SIGRTMIN();
        let rtmax = libc::SIGRTMAX();
        if rtmax < rtmin {
            return None;
        }

        for sig in (rtmin..=rtmax).rev() {
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(sig, ptr::null(), &mut old) } != 0 {
                continue;
            }
            // Only claim a signal whose current disposition is `SIG_DFL` or `SIG_IGN`.
            if old.sa_sigaction != libc::SIG_DFL && old.sa_sigaction != libc::SIG_IGN {
                continue;
            }

            let mut new_act: libc::sigaction = unsafe { std::mem::zeroed() };
            new_act.sa_sigaction = stw_signal_handler as *const () as usize;
            // Mask all other signals while parked so e.g. Go's `SIGURG` preemption handler cannot
            // run on top of a parked thread mid-patch. `SA_ONSTACK` avoids overflowing small Go
            // goroutine stacks (2 KiB).
            unsafe {
                libc::sigfillset(&mut new_act.sa_mask);
            }
            new_act.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART | libc::SA_ONSTACK;

            if unsafe { libc::sigaction(sig, &new_act, &mut old) } == 0 {
                return Some((sig, Some(old)));
            }
        }
        None
    }

    unsafe extern "C" fn stw_signal_handler(
        _sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        uctx_raw: *mut c_void,
    ) {
        STW_STATE.in_handler.fetch_add(1, Ordering::SeqCst);
        let active_gen = STW_STATE.active_gen.load(Ordering::SeqCst);
        if active_gen == 0 {
            STW_STATE.in_handler.fetch_sub(1, Ordering::SeqCst);
            return;
        }

        let patches_ptr = STW_STATE.patches_ptr.load(Ordering::Acquire);
        let patches_len = STW_STATE.patches_len.load(Ordering::Acquire);
        let conflict_ptr = STW_STATE.conflict_ptr.load(Ordering::Acquire);
        let applied_ptr = STW_STATE.applied_ptr.load(Ordering::Acquire);

        let mut pending_pc_reloc: Option<(usize, usize)> = None;
        #[cfg(target_arch = "aarch64")]
        let mut pending_lr_reloc: Option<(usize, usize)> = None;

        if !uctx_raw.is_null()
            && !patches_ptr.is_null()
            && !conflict_ptr.is_null()
            && patches_len > 0
        {
            // SAFETY: coordinator keeps all slices alive until `in_handler == 0`.
            let patches = unsafe { std::slice::from_raw_parts(patches_ptr, patches_len) };
            let conflicts = unsafe { std::slice::from_raw_parts(conflict_ptr, patches_len) };
            let uctx = uctx_raw as *mut libc::ucontext_t;

            if let Some(pc) = read_ucontext_pc(uctx) {
                let pc = arch::strip_code_pointer(pc);
                for (idx, patch) in patches.iter().enumerate() {
                    if patch.contains_interior_pc(pc) {
                        if let Some(new_pc) = patch.relocate_pc(pc) {
                            pending_pc_reloc = Some((idx, new_pc));
                        } else if let Some(flag) = conflicts.get(idx) {
                            flag.store(true, Ordering::Release);
                        }
                        break;
                    }
                }
            }

            #[cfg(target_arch = "aarch64")]
            if let Some(lr) = read_ucontext_lr(uctx) {
                let lr = arch::strip_code_pointer(lr);
                for (idx, patch) in patches.iter().enumerate() {
                    if super::is_aarch64_interior_call_return(patch, lr) {
                        if let Some(new_lr) = patch.relocate_pc(lr) {
                            pending_lr_reloc = Some((idx, new_lr));
                        } else if let Some(flag) = conflicts.get(idx) {
                            flag.store(true, Ordering::Release);
                        }
                        break;
                    }
                }
            }
        }

        // Signal to coordinator that our PC check is published and we are parked.
        STW_STATE.parked.fetch_add(1, Ordering::AcqRel);
        raw_futex_wake(&STW_STATE.parked, 1);

        // Wait until coordinator releases this generation.
        while STW_STATE.release_gen.load(Ordering::Acquire) < active_gen {
            let cur = STW_STATE.release_gen.load(Ordering::Acquire);
            if cur >= active_gen {
                break;
            }
            raw_futex_wait(&STW_STATE.release_gen, cur, None);
        }

        // Apply deferred PC/LR relocation only if that patch was actually written.
        if !uctx_raw.is_null() && !applied_ptr.is_null() && patches_len > 0 {
            // SAFETY: coordinator keeps `applied` alive until `in_handler == 0`.
            let applied = unsafe { std::slice::from_raw_parts(applied_ptr, patches_len) };
            let uctx = uctx_raw as *mut libc::ucontext_t;
            if let Some((idx, new_pc)) = pending_pc_reloc
                && applied.get(idx).is_some_and(|a| a.load(Ordering::Acquire))
            {
                write_ucontext_pc(uctx, new_pc);
            }
            #[cfg(target_arch = "aarch64")]
            if let Some((idx, new_lr)) = pending_lr_reloc
                && applied.get(idx).is_some_and(|a| a.load(Ordering::Acquire))
            {
                write_ucontext_lr(uctx, new_lr);
            }
        }

        STW_STATE.exited.fetch_add(1, Ordering::AcqRel);
        raw_futex_wake(&STW_STATE.exited, 1);
        STW_STATE.in_handler.fetch_sub(1, Ordering::SeqCst);
    }

    #[cfg(target_arch = "x86_64")]
    fn read_ucontext_pc(uctx: *mut libc::ucontext_t) -> Option<usize> {
        // SAFETY: `uctx` is provided by the Linux kernel signal frame.
        unsafe {
            (*uctx)
                .uc_mcontext
                .gregs
                .get(libc::REG_RIP as usize)
                .map(|&rip| rip as usize)
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn write_ucontext_pc(uctx: *mut libc::ucontext_t, new_pc: usize) {
        // SAFETY: `uctx` is exclusively owned by this thread's signal frame.
        unsafe {
            if let Some(slot) = (*uctx).uc_mcontext.gregs.get_mut(libc::REG_RIP as usize) {
                *slot = new_pc as libc::greg_t;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn read_ucontext_pc(uctx: *mut libc::ucontext_t) -> Option<usize> {
        // SAFETY: `uctx` is provided by the Linux kernel signal frame.
        Some(unsafe { (*uctx).uc_mcontext.pc as usize })
    }

    #[cfg(target_arch = "aarch64")]
    fn write_ucontext_pc(uctx: *mut libc::ucontext_t, new_pc: usize) {
        // SAFETY: `uctx` is exclusively owned by this thread's signal frame.
        unsafe {
            (*uctx).uc_mcontext.pc = new_pc as _;
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn read_ucontext_lr(uctx: *mut libc::ucontext_t) -> Option<usize> {
        // SAFETY: `uctx` is provided by the Linux kernel signal frame.
        unsafe { (*uctx).uc_mcontext.regs.get(30).map(|&lr| lr as usize) }
    }

    #[cfg(target_arch = "aarch64")]
    fn write_ucontext_lr(uctx: *mut libc::ucontext_t, new_lr: usize) {
        // SAFETY: `uctx` is exclusively owned by this thread's signal frame.
        unsafe {
            if let Some(slot) = (*uctx).uc_mcontext.regs.get_mut(30) {
                *slot = new_lr as _;
            }
        }
    }

    pub(super) fn with_threads_stopped<F>(patches: &[PendingPatch], apply: F)
    where
        F: FnOnce(&[bool], &[AtomicBool]),
    {
        let n = patches.len();
        let mut conflicts_plain = vec![false; n];
        let applied: Vec<AtomicBool> = (0..n).map(|_| AtomicBool::new(false)).collect();
        let conflicts_atomic: Vec<AtomicBool> = (0..n).map(|_| AtomicBool::new(false)).collect();

        let self_pid = raw_getpid();
        let self_tid = raw_gettid();

        // Pre-allocate thread-tracking Vecs BEFORE suspending any thread so zero heap allocations
        // happen while sibling threads are parked.
        let mut initial_tids: Vec<i32> = Vec::with_capacity(256);
        if !collect_sibling_tids(self_tid, &mut initial_tids) || initial_tids.is_empty() {
            // Single-threaded process (or `/proc` unavailable): apply directly with zero overhead.
            apply(&conflicts_plain, &applied);
            return;
        }

        let Some((sig, old_action)) = install_stw_signal() else {
            // No free RT signal available: fall back to direct ordered writes.
            apply(&conflicts_plain, &applied);
            return;
        };

        let mut signalled_tids: Vec<i32> =
            Vec::with_capacity((initial_tids.len().saturating_add(64)).max(256));
        let mut scan_tids: Vec<i32> = Vec::with_capacity(signalled_tids.capacity());
        let mut any_timed_out = false;
        let mut apply_opt = Some(apply);

        for attempt in 0..MAX_CONFLICT_RETRIES {
            for flag in &conflicts_atomic {
                flag.store(false, Ordering::Relaxed);
            }
            signalled_tids.clear();

            let my_gen = NEXT_GEN.fetch_add(1, Ordering::Relaxed).max(1);
            // Make sure `release_gen < my_gen` before publishing `active_gen`.
            STW_STATE
                .release_gen
                .store(my_gen.saturating_sub(1), Ordering::Relaxed);
            STW_STATE.parked.store(0, Ordering::Relaxed);
            STW_STATE.exited.store(0, Ordering::Relaxed);
            STW_STATE
                .patches_ptr
                .store(patches.as_ptr().cast_mut(), Ordering::Relaxed);
            STW_STATE.patches_len.store(n, Ordering::Relaxed);
            STW_STATE
                .conflict_ptr
                .store(conflicts_atomic.as_ptr().cast_mut(), Ordering::Relaxed);
            STW_STATE
                .applied_ptr
                .store(applied.as_ptr().cast_mut(), Ordering::Relaxed);
            STW_STATE.active_gen.store(my_gen, Ordering::SeqCst);

            // Iteratively discover and signal sibling threads (catching any thread spawned while
            // suspending earlier threads).
            let mut expected_parked: u32 = 0;
            for _pass in 0..4 {
                scan_tids.clear();
                if !collect_sibling_tids(self_tid, &mut scan_tids) {
                    break;
                }
                let mut newly_signalled = 0u32;
                for &tid in &scan_tids {
                    if signalled_tids.contains(&tid) {
                        continue;
                    }
                    if signalled_tids.len() >= signalled_tids.capacity() {
                        break;
                    }
                    if raw_tgkill(self_pid, tid, sig) == 0 {
                        signalled_tids.push(tid);
                        newly_signalled = newly_signalled.saturating_add(1);
                    }
                }
                expected_parked = expected_parked.saturating_add(newly_signalled);

                // Wait for all currently signalled threads to park.
                let wait_ts = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: WAIT_STEP_NS,
                };
                for _ in 0..PARK_TIMEOUT_ITERATIONS {
                    let cur = STW_STATE.parked.load(Ordering::Acquire);
                    if cur >= expected_parked {
                        break;
                    }
                    raw_futex_wait(&STW_STATE.parked, cur, Some(&wait_ts));
                }

                let parked_so_far = STW_STATE.parked.load(Ordering::Acquire);
                if parked_so_far < expected_parked || newly_signalled == 0 {
                    break;
                }
            }

            let parked_now = STW_STATE.parked.load(Ordering::Acquire);
            if parked_now < expected_parked {
                any_timed_out = true;
            }

            let mut any_conflict = false;
            for (dst, src) in conflicts_plain.iter_mut().zip(conflicts_atomic.iter()) {
                let c = src.load(Ordering::Acquire);
                *dst = c;
                if c {
                    any_conflict = true;
                }
            }

            let should_retry = any_conflict && attempt + 1 < MAX_CONFLICT_RETRIES;
            if !should_retry && let Some(f) = apply_opt.take() {
                f(&conflicts_plain, &applied);
            }

            // Release all parked threads using the Dekker `SeqCst` handshake so no handler can
            // still dereference our stack slices after we leave this scope.
            STW_STATE.active_gen.store(0, Ordering::SeqCst);
            STW_STATE.release_gen.store(my_gen, Ordering::SeqCst);
            raw_futex_wake(&STW_STATE.release_gen, i32::MAX);

            let wait_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: WAIT_STEP_NS,
            };
            for _ in 0..EXIT_TIMEOUT_ITERATIONS {
                if STW_STATE.in_handler.load(Ordering::SeqCst) == 0 {
                    break;
                }
                let exited = STW_STATE.exited.load(Ordering::Acquire);
                if exited < parked_now {
                    raw_futex_wait(&STW_STATE.exited, exited, Some(&wait_ts));
                } else {
                    raw_sched_yield();
                }
            }

            // Clear slice pointers while `in_handler == 0`.
            STW_STATE
                .patches_ptr
                .store(ptr::null_mut(), Ordering::Relaxed);
            STW_STATE.patches_len.store(0, Ordering::Relaxed);
            STW_STATE
                .conflict_ptr
                .store(ptr::null_mut(), Ordering::Relaxed);
            STW_STATE
                .applied_ptr
                .store(ptr::null_mut(), Ordering::Relaxed);

            if !should_retry {
                break;
            }
            raw_nanosleep(RETRY_BACKOFF_NS);
        }

        // Only restore the original `SIG_DFL`/`SIG_IGN` handler if every signalled thread entered
        // and exited our handler cleanly. If any thread timed out (e.g. had the signal blocked),
        // keep our no-op-when-idle handler installed so a late-delivered signal can never terminate
        // the process.
        if any_timed_out {
            INSTALLED_SIG.store(sig, Ordering::Release);
        } else if let Some(old) = old_action {
            // SAFETY: every signalled thread entered and exited our handler, so zero signals
            // remain pending.
            unsafe {
                let _ = libc::sigaction(sig, &old, ptr::null_mut());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// macOS (Darwin) implementation (Mach `task_threads` + `thread_suspend`)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn os_yield() {
    // SAFETY: `sched_yield` has no preconditions.
    unsafe {
        libc::sched_yield();
    }
}

#[cfg(target_os = "macos")]
fn os_with_threads_stopped<F>(patches: &[PendingPatch], apply: F)
where
    F: FnOnce(&[bool], &[AtomicBool]),
{
    darwin::with_threads_stopped(patches, apply);
}

#[cfg(target_os = "macos")]
mod darwin {
    use std::{ptr, sync::atomic::AtomicBool};

    use super::MAX_CONFLICT_RETRIES;
    #[cfg(target_arch = "aarch64")]
    use crate::arch;
    use crate::memory::PendingPatch;

    const KERN_SUCCESS: i32 = 0;

    #[cfg(target_arch = "aarch64")]
    const THREAD_STATE_FLAVOR: i32 = 6; // ARM_THREAD_STATE64
    #[cfg(target_arch = "aarch64")]
    const ARM_THREAD_STATE64_FLAGS_NO_PTRAUTH: u32 = 0x1;

    #[cfg(target_arch = "aarch64")]
    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ThreadState {
        x: [u64; 29],
        fp: u64,
        lr: u64,
        sp: u64,
        pc: u64,
        cpsr: u32,
        flags: u32,
    }

    #[cfg(target_arch = "aarch64")]
    impl Default for ThreadState {
        fn default() -> Self {
            Self {
                x: [0; 29],
                fp: 0,
                lr: 0,
                sp: 0,
                pc: 0,
                cpsr: 0,
                flags: 0,
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    const THREAD_STATE_FLAVOR: i32 = 4; // x86_THREAD_STATE64

    #[cfg(target_arch = "x86_64")]
    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ThreadState {
        rax: u64,
        rbx: u64,
        rcx: u64,
        rdx: u64,
        rdi: u64,
        rsi: u64,
        rbp: u64,
        rsp: u64,
        r8: u64,
        r9: u64,
        r10: u64,
        r11: u64,
        r12: u64,
        r13: u64,
        r14: u64,
        r15: u64,
        rip: u64,
        rflags: u64,
        cs: u64,
        fs: u64,
        gs: u64,
    }

    const THREAD_STATE_COUNT: u32 = (size_of::<ThreadState>() / size_of::<u32>()) as u32;

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn pthread_mach_thread_np(thread: libc::pthread_t) -> u32;
        fn task_threads(target_task: u32, act_list: *mut *mut u32, act_list_cnt: *mut u32) -> i32;
        fn thread_suspend(target_act: u32) -> i32;
        fn thread_resume(target_act: u32) -> i32;
        fn thread_get_state(
            target_act: u32,
            flavor: i32,
            old_state: *mut u32,
            old_state_cnt: *mut u32,
        ) -> i32;
        fn thread_set_state(
            target_act: u32,
            flavor: i32,
            new_state: *const u32,
            new_state_cnt: u32,
        ) -> i32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn mach_vm_deallocate(target: u32, address: u64, size: u64) -> i32;
    }

    fn task_self() -> u32 {
        // SAFETY: `mach_task_self_` is initialized by libSystem before any constructor runs.
        unsafe { mach_task_self_ }
    }

    fn self_mach_thread() -> u32 {
        // SAFETY: `pthread_self` and `pthread_mach_thread_np` do not allocate a new send right.
        unsafe { pthread_mach_thread_np(libc::pthread_self()) }
    }

    fn resume_all(task: u32, suspended: &mut Vec<u32>) {
        for &tid in suspended.iter() {
            // SAFETY: every port in `suspended` was suspended by us and holds a send right.
            unsafe {
                let _ = thread_resume(tid);
                let _ = mach_port_deallocate(task, tid);
            }
        }
        suspended.clear();
    }

    fn inspect_and_relocate_thread(
        tid: u32,
        patches: &[PendingPatch],
        conflicts: &mut [bool],
    ) -> bool {
        let mut state = ThreadState::default();
        let mut count = THREAD_STATE_COUNT;
        // Calling `thread_get_state` also acts as a barrier ensuring the suspended thread is no
        // longer executing user instructions.
        // SAFETY: `state` matches `THREAD_STATE_FLAVOR` and `THREAD_STATE_COUNT`.
        let kr = unsafe {
            thread_get_state(
                tid,
                THREAD_STATE_FLAVOR,
                ptr::from_mut(&mut state).cast::<u32>(),
                &mut count,
            )
        };
        if kr != KERN_SUCCESS {
            return false;
        }

        let mut dirty = false;
        let mut any_conflict = false;

        #[cfg(target_arch = "x86_64")]
        let pc = state.rip as usize;
        #[cfg(target_arch = "aarch64")]
        let pc = arch::strip_code_pointer(state.pc as usize);

        #[cfg(target_arch = "x86_64")]
        let can_rewrite_state = true;
        #[cfg(target_arch = "aarch64")]
        let can_rewrite_state =
            !arch::has_ptrauth() || (state.flags & ARM_THREAD_STATE64_FLAGS_NO_PTRAUTH) != 0;

        let mut pc_conflict_idx: Option<usize> = None;
        for (idx, patch) in patches.iter().enumerate() {
            if patch.contains_interior_pc(pc) {
                if can_rewrite_state && let Some(new_pc) = patch.relocate_pc(pc) {
                    #[cfg(target_arch = "x86_64")]
                    {
                        state.rip = new_pc as u64;
                    }
                    #[cfg(target_arch = "aarch64")]
                    {
                        state.pc = new_pc as u64;
                    }
                    dirty = true;
                    pc_conflict_idx = Some(idx);
                } else {
                    if let Some(slot) = conflicts.get_mut(idx) {
                        *slot = true;
                    }
                    any_conflict = true;
                }
                break;
            }
        }

        #[cfg(target_arch = "aarch64")]
        let mut lr_conflict_idx: Option<usize> = None;
        #[cfg(target_arch = "aarch64")]
        {
            let lr = arch::strip_code_pointer(state.lr as usize);
            for (idx, patch) in patches.iter().enumerate() {
                if super::is_aarch64_interior_call_return(patch, lr) {
                    if can_rewrite_state && let Some(new_lr) = patch.relocate_pc(lr) {
                        state.lr = new_lr as u64;
                        dirty = true;
                        lr_conflict_idx = Some(idx);
                    } else {
                        if let Some(slot) = conflicts.get_mut(idx) {
                            *slot = true;
                        }
                        any_conflict = true;
                    }
                    break;
                }
            }
        }

        if dirty {
            // Trampolines are already sealed `RX`, so redirecting PC/LR to the relocated
            // trampoline is valid whether or not the patch subsequently succeeds — and doing it
            // before writing lets us detect `thread_set_state` rejection cleanly.
            // SAFETY: `state` matches `THREAD_STATE_FLAVOR` and `THREAD_STATE_COUNT`.
            let set_kr = unsafe {
                thread_set_state(
                    tid,
                    THREAD_STATE_FLAVOR,
                    ptr::from_ref(&state).cast::<u32>(),
                    THREAD_STATE_COUNT,
                )
            };
            if set_kr != KERN_SUCCESS {
                if let Some(idx) = pc_conflict_idx
                    && let Some(slot) = conflicts.get_mut(idx)
                {
                    *slot = true;
                }
                #[cfg(target_arch = "aarch64")]
                if let Some(idx) = lr_conflict_idx
                    && let Some(slot) = conflicts.get_mut(idx)
                {
                    *slot = true;
                }
                any_conflict = true;
            }
        }

        any_conflict
    }

    pub(super) fn with_threads_stopped<F>(patches: &[PendingPatch], apply: F)
    where
        F: FnOnce(&[bool], &[AtomicBool]),
    {
        let n = patches.len();
        let mut conflicts = vec![false; n];
        let applied: Vec<AtomicBool> = (0..n).map(|_| AtomicBool::new(false)).collect();

        let task = task_self();
        let self_tid = self_mach_thread();

        // Fast-path check for single-threaded processes (common during constructor startup).
        let mut init_list: *mut u32 = ptr::null_mut();
        let mut init_count: u32 = 0;
        let init_kr = unsafe { task_threads(task, &mut init_list, &mut init_count) };
        if init_kr != KERN_SUCCESS {
            apply(&conflicts, &applied);
            return;
        }
        let initial_threads = init_count as usize;
        if !init_list.is_null() {
            let slice = unsafe { std::slice::from_raw_parts(init_list, initial_threads) };
            for &tid in slice {
                unsafe {
                    let _ = mach_port_deallocate(task, tid);
                }
            }
            unsafe {
                let _ = mach_vm_deallocate(
                    task,
                    init_list as u64,
                    (initial_threads * size_of::<u32>()) as u64,
                );
            }
        }
        if initial_threads <= 1 {
            apply(&conflicts, &applied);
            return;
        }

        // Pre-allocate before suspending any thread so zero heap allocations occur while stopped.
        let mut suspended: Vec<u32> = Vec::with_capacity((initial_threads + 64).max(256));
        let mut apply_opt = Some(apply);

        for attempt in 0..MAX_CONFLICT_RETRIES {
            conflicts.fill(false);

            // Iteratively suspend every sibling thread (catching threads spawned during pass 0).
            for _pass in 0..4 {
                let mut list: *mut u32 = ptr::null_mut();
                let mut count: u32 = 0;
                let kr = unsafe { task_threads(task, &mut list, &mut count) };
                if kr != KERN_SUCCESS || list.is_null() {
                    break;
                }
                let slice = unsafe { std::slice::from_raw_parts(list, count as usize) };
                let mut newly_suspended = 0usize;
                for &tid in slice {
                    if tid == self_tid
                        || suspended.contains(&tid)
                        || suspended.len() >= suspended.capacity()
                    {
                        unsafe {
                            let _ = mach_port_deallocate(task, tid);
                        }
                        continue;
                    }
                    let sus_kr = unsafe { thread_suspend(tid) };
                    if sus_kr == KERN_SUCCESS {
                        suspended.push(tid);
                        newly_suspended += 1;
                    } else {
                        unsafe {
                            let _ = mach_port_deallocate(task, tid);
                        }
                    }
                }
                unsafe {
                    let _ = mach_vm_deallocate(
                        task,
                        list as u64,
                        (count as usize * size_of::<u32>()) as u64,
                    );
                }
                if newly_suspended == 0 {
                    break;
                }
            }

            let mut any_conflict = false;
            for &tid in &suspended {
                if inspect_and_relocate_thread(tid, patches, &mut conflicts) {
                    any_conflict = true;
                }
            }

            let should_retry = any_conflict && attempt + 1 < MAX_CONFLICT_RETRIES;
            if !should_retry && let Some(f) = apply_opt.take() {
                f(&conflicts, &applied);
            }

            resume_all(task, &mut suspended);

            if !should_retry {
                break;
            }
            let ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 100_000,
            };
            // SAFETY: `ts` is a valid stack `timespec`.
            unsafe {
                libc::nanosleep(&ts, ptr::null_mut());
            }
        }
    }
}
