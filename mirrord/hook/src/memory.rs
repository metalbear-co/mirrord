use std::{collections::BTreeMap, ptr, sync::atomic::Ordering};

use crate::{
    error::{Error, Result},
    threads,
};

/// Maximum inline patch size (up to 16 bytes for aarch64 far jump, or up to 32 bytes for x86_64
/// far jump plus NOP-padded tail bytes).
pub(crate) const MAX_PATCH_LEN: usize = 32;

/// Maximum number of interior stolen-instruction PC relocation entries per patch.
pub(crate) const MAX_PC_MAP_ENTRIES: usize = 16;

/// Maps an original instruction offset (`> 0`) inside a patched prologue to its relocated address
/// in the original trampoline.
#[derive(Clone, Copy, Default)]
pub(crate) struct PcReloc {
    pub orig_offset: u8,
    pub tramp_addr: usize,
}

/// Inline, allocation-free table of PC relocations for a single [`PendingPatch`].
#[derive(Clone, Copy)]
pub(crate) struct PcMap {
    pub entries: [PcReloc; MAX_PC_MAP_ENTRIES],
    pub len: usize,
}

impl PcMap {
    pub(crate) const fn empty() -> Self {
        Self {
            entries: [PcReloc {
                orig_offset: 0,
                tramp_addr: 0,
            }; MAX_PC_MAP_ENTRIES],
            len: 0,
        }
    }

    pub(crate) fn push(&mut self, orig_offset: usize, tramp_addr: usize) {
        if orig_offset == 0 || orig_offset > u8::MAX as usize {
            return;
        }
        if let Some(slot) = self.entries.get_mut(self.len) {
            *slot = PcReloc {
                orig_offset: orig_offset as u8,
                tramp_addr,
            };
            self.len += 1;
        }
    }

    pub(crate) fn lookup(&self, orig_offset: usize) -> Option<usize> {
        let off = u8::try_from(orig_offset).ok()?;
        self.entries
            .get(..self.len)?
            .iter()
            .find(|e| e.orig_offset == off)
            .map(|e| e.tramp_addr)
    }
}

/// A staged inline code patch to apply at `addr`.
#[derive(Clone)]
pub(crate) struct PendingPatch {
    pub addr: usize,
    pub bytes: [u8; MAX_PATCH_LEN],
    pub len: usize,
    pub pc_map: PcMap,
}

impl PendingPatch {
    pub(crate) fn new(addr: usize, src: &[u8]) -> Self {
        Self::with_pc_map(addr, src, PcMap::empty())
    }

    pub(crate) fn with_pc_map(addr: usize, src: &[u8], pc_map: PcMap) -> Self {
        let mut bytes = [0u8; MAX_PATCH_LEN];
        let len = src.len().min(MAX_PATCH_LEN);
        if let (Some(dst), Some(slice)) = (bytes.get_mut(..len), src.get(..len)) {
            dst.copy_from_slice(slice);
        }
        Self {
            addr,
            bytes,
            len,
            pc_map,
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }

    /// Returns whether `pc` lies strictly inside the overwritten range `(addr, addr + len)`.
    ///
    /// A thread paused right at `addr` (offset 0) will cleanly enter the newly installed redirect
    /// on resume, so only strictly interior addresses need relocation or backoff.
    pub(crate) fn contains_interior_pc(&self, pc: usize) -> bool {
        pc > self.addr && pc < self.addr.saturating_add(self.len)
    }

    /// Maps an interior PC inside `(addr, addr + len)` to its relocated trampoline instruction
    /// address, if an original trampoline exists for this patch.
    pub(crate) fn relocate_pc(&self, pc: usize) -> Option<usize> {
        if !self.contains_interior_pc(pc) {
            return None;
        }
        self.pc_map.lookup(pc - self.addr)
    }
}

pub(crate) fn page_size() -> usize {
    static PAGE_SIZE: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(sz)
            .ok()
            .filter(|&v| v >= 4096)
            .unwrap_or(4096)
    });
    *PAGE_SIZE
}

fn align_down(addr: usize, align: usize) -> usize {
    addr & !(align.saturating_sub(1))
}

fn align_up(addr: usize, align: usize) -> usize {
    let mask = align.saturating_sub(1);
    addr.saturating_add(mask) & !mask
}

/// An executable slab holding trampolines and relay stubs.
///
/// Once sealed to `RX` via `seal()`, a slab is never flipped back to `RW` so concurrent threads
/// executing trampolines on it can never hit an NX fault.
struct Slab {
    base: usize,
    size: usize,
    used: usize,
    sealed: bool,
}

impl Slab {
    fn alloc(&mut self, len: usize, align: usize) -> Option<usize> {
        if self.sealed {
            return None;
        }
        let start = align_up(self.used, align);
        let end = start.checked_add(len)?;
        if end <= self.size {
            self.used = end;
            Some(self.base.wrapping_add(start))
        } else {
            None
        }
    }

    fn is_within(&self, target: usize, max_dist: usize) -> bool {
        let start = self.base;
        let end = self.base.saturating_add(self.size);
        start.abs_diff(target) <= max_dist && end.abs_diff(target) <= max_dist
    }
}

/// Allocator for writable-then-RX trampoline/relay slabs with optional near-address placement.
pub(crate) struct CodeAllocator {
    slabs: Vec<Slab>,
}

impl CodeAllocator {
    pub(crate) fn new() -> Self {
        Self { slabs: Vec::new() }
    }

    /// Allocates `len` bytes (aligned to `align`) within `max_dist` bytes of `target`, if a free
    /// virtual memory region exists in range.
    pub(crate) fn alloc_near(
        &mut self,
        target: usize,
        max_dist: usize,
        len: usize,
        align: usize,
    ) -> Option<usize> {
        for slab in &mut self.slabs {
            if !slab.sealed
                && slab.is_within(target, max_dist)
                && let Some(addr) = slab.alloc(len, align)
            {
                return Some(addr);
            }
        }

        let slab_size = align_up(len.max(page_size()), page_size());
        let base = os_alloc_near(target, max_dist, slab_size)?;
        let mut slab = Slab {
            base,
            size: slab_size,
            used: 0,
            sealed: false,
        };
        let addr = slab.alloc(len, align)?;
        self.slabs.push(slab);
        Some(addr)
    }

    /// Allocates `len` bytes (aligned to `align`) at any virtual address.
    pub(crate) fn alloc_any(&mut self, len: usize, align: usize) -> Result<usize> {
        for slab in &mut self.slabs {
            if !slab.sealed
                && let Some(addr) = slab.alloc(len, align)
            {
                return Ok(addr);
            }
        }

        let slab_size = align_up(len.max(page_size()), page_size());
        let base = os_alloc_any(slab_size)?;
        let mut slab = Slab {
            base,
            size: slab_size,
            used: 0,
            sealed: false,
        };
        let addr = slab
            .alloc(len, align)
            .ok_or(Error::MemoryAllocFailed { code: -1 })?;
        self.slabs.push(slab);
        Ok(addr)
    }

    /// Flips every unsealed slab from `RW` to `RX` and flushes its instruction cache.
    pub(crate) fn seal_all(&mut self) -> Result<()> {
        for slab in &mut self.slabs {
            if !slab.sealed {
                os_make_rx(slab.base, slab.size)?;
                flush_icache(slab.base, slab.size);
                slab.sealed = true;
            }
        }
        Ok(())
    }
}

/// Applies all staged code patches, grouped by OS page so protection transitions happen once per
/// page, with stop-the-world sibling thread coordination when multiple threads are live.
///
/// All heap-allocating preparation (page-protection snapshot, page-group merging, result buffers)
/// runs *before* suspending sibling threads so no allocator or libc locks can deadlock while threads
/// are stopped. Attempts every page group even if one fails, returning the first error alongside
/// any unapplied or conflicting patches so the caller retains them.
pub(crate) fn apply_patches(
    patches: &[PendingPatch],
) -> std::result::Result<(), (Error, Vec<PendingPatch>)> {
    let ps = page_size();
    let prot_snapshot = os_snapshot_page_prots();

    // Group patch indices by the range of pages they touch. Most patches fit inside a single page,
    // but a patch may straddle a page boundary, in which case we unprotect both pages together.
    let mut by_start_page: BTreeMap<usize, (usize, Vec<usize>)> = BTreeMap::new();

    for (idx, patch) in patches.iter().enumerate() {
        if patch.len == 0 {
            continue;
        }
        let start_page = align_down(patch.addr, ps);
        let end_page = align_up(patch.addr.saturating_add(patch.len), ps);
        let entry = by_start_page
            .entry(start_page)
            .or_insert_with(|| (end_page, Vec::new()));
        if end_page > entry.0 {
            entry.0 = end_page;
        }
        entry.1.push(idx);
    }

    // Merge overlapping page ranges (possible when a patch straddles a boundary).
    let mut merged: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    for (start, (end, list)) in by_start_page {
        if let Some(last) = merged.last_mut()
            && start < last.1
        {
            if end > last.1 {
                last.1 = end;
            }
            last.2.extend(list);
            continue;
        }
        merged.push((start, end, list));
    }

    // Pre-allocate result slots before entering STW so the stopped critical section performs zero
    // heap allocations.
    let mut group_errors: Vec<Option<Error>> = (0..merged.len()).map(|_| None).collect();
    let mut final_conflicts: Vec<bool> = vec![false; patches.len()];

    threads::with_threads_stopped(patches, |conflicts, applied| {
        for (dst, &src) in final_conflicts.iter_mut().zip(conflicts.iter()) {
            *dst = src;
        }

        for ((start_page, end_page, patch_indices), err_slot) in
            merged.iter().zip(group_errors.iter_mut())
        {
            let has_applicable = patch_indices
                .iter()
                .any(|&idx| !conflicts.get(idx).copied().unwrap_or(false));
            if !has_applicable {
                continue;
            }

            let range_len = end_page.saturating_sub(*start_page);
            match os_patch_page_group(
                *start_page,
                range_len,
                patches,
                patch_indices,
                conflicts,
                &prot_snapshot,
            ) {
                Ok(()) => {
                    for &idx in patch_indices {
                        if !conflicts.get(idx).copied().unwrap_or(false)
                            && let Some(flag) = applied.get(idx)
                        {
                            flag.store(true, Ordering::Release);
                        }
                    }
                }
                Err(err) => {
                    *err_slot = Some(err);
                }
            }
        }
    });

    // All sibling threads have resumed; collect any group failures or deferred conflicts.
    let mut first_err: Option<Error> = None;
    let mut failed_patches: Vec<PendingPatch> = Vec::new();

    for ((_, _, patch_indices), err_opt) in merged.into_iter().zip(group_errors.into_iter()) {
        if let Some(err) = err_opt {
            if first_err.is_none() {
                first_err = Some(err);
            }
            for idx in patch_indices {
                if let Some(p) = patches.get(idx) {
                    failed_patches.push(p.clone());
                }
            }
        } else {
            for idx in patch_indices {
                if final_conflicts.get(idx).copied().unwrap_or(false)
                    && let Some(p) = patches.get(idx)
                {
                    if first_err.is_none() {
                        first_err = Some(Error::ThreadInPatchRange { addr: p.addr });
                    }
                    failed_patches.push(p.clone());
                }
            }
        }
    }

    if let Some(err) = first_err {
        return Err((err, failed_patches));
    }

    Ok(())
}

/// Writes `bytes` to `addr` using a single atomic word store whenever possible (4-byte aarch64
/// `B`, or any patch fitting within a single naturally aligned 8-byte word).
///
/// For larger or unaligned multi-word patches (already protected by stop-the-world thread
/// coordination), writes trailing words/bytes before the leading opcode bytes with a `SeqCst`
/// fence in between so the entry instruction is published last as defense-in-depth.
unsafe fn write_code_bytes(addr: usize, bytes: &[u8]) {
    if bytes.len() == 4
        && addr.is_multiple_of(4)
        && let Ok(arr) = <[u8; 4]>::try_from(bytes)
    {
        let val = u32::from_ne_bytes(arr);
        // SAFETY: caller made the page writable and `addr` is 4-byte aligned.
        unsafe {
            let atomic = &*(addr as *const std::sync::atomic::AtomicU32);
            atomic.store(val, Ordering::Release);
        }
        return;
    }

    let word_base = addr & !7;
    let offset = addr - word_base;
    if offset + bytes.len() <= 8 {
        // SAFETY: caller made the page writable and `word_base` is 8-byte aligned within the same
        // page.
        unsafe {
            let atomic = &*(word_base as *const std::sync::atomic::AtomicU64);
            let mut word = atomic.load(Ordering::Acquire).to_ne_bytes();
            if let Some(dst) = word.get_mut(offset..offset + bytes.len()) {
                dst.copy_from_slice(bytes);
            }
            atomic.store(u64::from_ne_bytes(word), Ordering::Release);
        }
        return;
    }

    #[cfg(target_arch = "aarch64")]
    if addr.is_multiple_of(4) && bytes.len().is_multiple_of(4) && bytes.len() >= 8 {
        let mut off = 4usize;
        while off < bytes.len() {
            if let Some(chunk) = bytes.get(off..off + 4)
                && let Ok(arr) = <[u8; 4]>::try_from(chunk)
            {
                let val = u32::from_ne_bytes(arr);
                // SAFETY: caller made `[addr, addr + bytes.len())` writable and 4-byte aligned.
                unsafe {
                    let atomic = &*(addr.wrapping_add(off) as *const std::sync::atomic::AtomicU32);
                    atomic.store(val, Ordering::Release);
                }
            }
            off += 4;
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        if let Some(head) = bytes.get(0..4)
            && let Ok(arr) = <[u8; 4]>::try_from(head)
        {
            let val = u32::from_ne_bytes(arr);
            // SAFETY: caller made `addr` writable and 4-byte aligned.
            unsafe {
                let atomic = &*(addr as *const std::sync::atomic::AtomicU32);
                atomic.store(val, Ordering::Release);
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 2
        && addr.is_multiple_of(2)
        && let (Some(head), Some(tail)) = (bytes.get(0..2), bytes.get(2..))
        && let Ok(head_arr) = <[u8; 2]>::try_from(head)
    {
        // Write displacement/target tail bytes first, then publish the leading 2-byte opcode.
        // SAFETY: caller made `[addr, addr + bytes.len())` writable.
        unsafe {
            ptr::copy_nonoverlapping(tail.as_ptr(), addr.wrapping_add(2) as *mut u8, tail.len());
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        let head_val = u16::from_ne_bytes(head_arr);
        // SAFETY: `addr` is 2-byte aligned and writable.
        unsafe {
            let atomic = &*(addr as *const std::sync::atomic::AtomicU16);
            atomic.store(head_val, Ordering::Release);
        }
        return;
    }

    if let (Some(&first), Some(rest)) = (bytes.first(), bytes.get(1..)) {
        // SAFETY: caller made `[addr, addr + bytes.len())` writable.
        unsafe {
            ptr::copy_nonoverlapping(rest.as_ptr(), addr.wrapping_add(1) as *mut u8, rest.len());
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        // SAFETY: `addr` is writable.
        unsafe {
            let atomic = &*(addr as *const std::sync::atomic::AtomicU8);
            atomic.store(first, Ordering::Release);
        }
    }
}

/// Flushes the CPU instruction cache for `[addr, addr + len)`.
pub(crate) fn flush_icache(addr: usize, len: usize) {
    if len == 0 {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        // Flush data cache before invalidating instruction cache on macOS (both arm64 and
        // x86_64/Rosetta 2).
        // SAFETY: `sys_dcache_flush` and `sys_icache_invalidate` are standard Darwin libSystem
        // symbols.
        unsafe {
            darwin::sys_dcache_flush(addr as *mut libc::c_void, len);
            darwin::sys_icache_invalidate(addr as *mut libc::c_void, len);
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        // Flush data cache to Point of Unification, then invalidate instruction cache.
        // Cache line step of 16 bytes is a conservative lower bound (CTR_EL0 minimum is 4 bytes,
        // practical ARMv8 cores use 32-64 bytes; query CTR_EL0 for exact line sizes).
        let (dcache_step, icache_step) = unsafe {
            let ctr: u64;
            std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
            let dmin = ((ctr >> 16) & 0xf) as u32;
            let imin = (ctr & 0xf) as u32;
            (4usize << dmin, 4usize << imin)
        };
        let end = addr.saturating_add(len);

        let mut p = align_down(addr, dcache_step);
        while p < end {
            unsafe {
                std::arch::asm!("dc cvau, {}", in(reg) p, options(nostack, preserves_flags));
            }
            p = p.saturating_add(dcache_step);
        }
        unsafe {
            std::arch::asm!("dsb ish", options(nostack, preserves_flags));
        }

        let mut p = align_down(addr, icache_step);
        while p < end {
            unsafe {
                std::arch::asm!("ic ivau, {}", in(reg) p, options(nostack, preserves_flags));
            }
            p = p.saturating_add(icache_step);
        }
        unsafe {
            std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let _ = (addr, len);
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Linux memory operations
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn os_alloc_any(size: usize) -> Result<usize> {
    // SAFETY: anonymous private RW mapping.
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        return Err(Error::MemoryAllocFailed { code });
    }
    Ok(ptr as usize)
}

#[cfg(target_os = "linux")]
fn os_alloc_near(target: usize, max_dist: usize, size: usize) -> Option<usize> {
    let ps = page_size();
    // Avoid mapping near address 0 (`mmap_min_addr`).
    let min_addr = align_up(target.saturating_sub(max_dist).max(0x10000), ps);
    let max_addr = align_down(target.saturating_add(max_dist), ps);
    if min_addr.saturating_add(size) > max_addr {
        return None;
    }

    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let mut regions: Vec<(usize, usize)> = Vec::new();
    for line in maps.lines() {
        let Some(range) = line.split_whitespace().next() else {
            continue;
        };
        let Some((s, e)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (usize::from_str_radix(s, 16), usize::from_str_radix(e, 16))
        else {
            continue;
        };
        if end > min_addr && start < max_addr {
            regions.push((start, end));
        }
    }
    regions.sort_unstable_by_key(|r| r.0);

    // Collect candidate free gaps within `[min_addr, max_addr]`, preferring ones closest to
    // `target`.
    let mut candidates: Vec<usize> = Vec::new();
    let mut cursor = min_addr;
    for (start, end) in regions {
        if start > cursor {
            let gap_start = align_up(cursor, ps);
            let gap_end = align_down(start.min(max_addr), ps);
            if gap_end.saturating_sub(gap_start) >= size {
                // Pick the edge of the gap closest to `target`.
                let pick = if gap_end <= target {
                    gap_end.saturating_sub(size)
                } else {
                    gap_start
                };
                candidates.push(pick);
            }
        }
        if end > cursor {
            cursor = end;
        }
    }
    if max_addr > cursor {
        let gap_start = align_up(cursor, ps);
        if max_addr.saturating_sub(gap_start) >= size {
            candidates.push(gap_start);
        }
    }

    candidates.sort_unstable_by_key(|&addr| addr.abs_diff(target));

    for hint in candidates {
        // SAFETY: hint-only anonymous RW mmap; we verify the returned address is in range.
        let ptr = unsafe {
            libc::mmap(
                hint as *mut libc::c_void,
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            continue;
        }
        let addr = ptr as usize;
        let end = addr.saturating_add(size);
        if addr.abs_diff(target) <= max_dist && end.abs_diff(target) <= max_dist {
            return Some(addr);
        }
        // SAFETY: `ptr` was just returned by `mmap`.
        unsafe {
            libc::munmap(ptr, size);
        }
    }

    None
}

#[cfg(target_os = "linux")]
fn os_make_rx(addr: usize, size: usize) -> Result<()> {
    // SAFETY: `addr` and `size` are page-aligned from `mmap`.
    let rc = unsafe {
        libc::mprotect(
            addr as *mut libc::c_void,
            size,
            libc::PROT_READ | libc::PROT_EXEC,
        )
    };
    if rc != 0 {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        return Err(Error::MemoryProtectFailed {
            addr,
            len: size,
            code,
        });
    }
    Ok(())
}

#[cfg(target_os = "linux")]
struct PageProtSnapshot {
    ranges: Vec<(usize, usize, libc::c_int)>,
}

#[cfg(target_os = "linux")]
fn os_snapshot_page_prots() -> PageProtSnapshot {
    let mut ranges = Vec::new();
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return PageProtSnapshot { ranges };
    };
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let (Some(range), Some(perms)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some((s, e)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (usize::from_str_radix(s, 16), usize::from_str_radix(e, 16))
        else {
            continue;
        };
        let mut prot = 0;
        if perms.contains('r') {
            prot |= libc::PROT_READ;
        }
        if perms.contains('w') {
            prot |= libc::PROT_WRITE;
        }
        if perms.contains('x') {
            prot |= libc::PROT_EXEC;
        }
        if prot != 0 {
            ranges.push((start, end, prot));
        }
    }
    PageProtSnapshot { ranges }
}

#[cfg(target_os = "linux")]
impl PageProtSnapshot {
    fn prot_for(&self, addr: usize) -> libc::c_int {
        self.ranges
            .iter()
            .find(|&&(start, end, _)| addr >= start && addr < end)
            .map(|&(_, _, prot)| prot)
            .unwrap_or(libc::PROT_READ | libc::PROT_EXEC)
    }
}

#[cfg(target_os = "linux")]
fn os_patch_page_group(
    start_page: usize,
    len: usize,
    patches: &[PendingPatch],
    patch_indices: &[usize],
    conflicts: &[bool],
    prot_snapshot: &PageProtSnapshot,
) -> Result<()> {
    let orig_prot = prot_snapshot.prot_for(start_page);

    // Use raw inline-asm `SYS_mprotect` so patching never touches a hooked libc wrapper or `errno`
    // while sibling threads are parked. Prefer temporary RWX; fall back to RW if forbidden.
    // SAFETY: `start_page` and `len` are page-aligned.
    let mut rc = unsafe {
        threads::raw_mprotect(
            start_page,
            len,
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
        )
    };
    if rc < 0 {
        rc = unsafe { threads::raw_mprotect(start_page, len, libc::PROT_READ | libc::PROT_WRITE) };
    }
    if rc < 0 {
        return Err(Error::MemoryProtectFailed {
            addr: start_page,
            len,
            code: (-rc) as i32,
        });
    }

    for &idx in patch_indices {
        if conflicts.get(idx).copied().unwrap_or(false) {
            continue;
        }
        if let Some(patch) = patches.get(idx) {
            // SAFETY: `[start_page, start_page + len)` is now writable and covers every patch.
            unsafe {
                write_code_bytes(patch.addr, patch.as_slice());
            }
        }
    }

    // Restore original page permissions (typically RX, preserving W if the page was already RWX).
    // SAFETY: `start_page` and `len` are page-aligned.
    let restore = unsafe { threads::raw_mprotect(start_page, len, orig_prot) };
    if restore < 0 {
        return Err(Error::MemoryProtectFailed {
            addr: start_page,
            len,
            code: (-restore) as i32,
        });
    }

    for &idx in patch_indices {
        if conflicts.get(idx).copied().unwrap_or(false) {
            continue;
        }
        if let Some(patch) = patches.get(idx) {
            flush_icache(patch.addr, patch.len);
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// macOS (Darwin) memory operations
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod darwin {
    use libc::c_void;

    pub(super) const KERN_SUCCESS: i32 = 0;
    pub(super) const VM_FLAGS_FIXED: i32 = 0x0000;
    pub(super) const VM_FLAGS_ANYWHERE: i32 = 0x0001;
    pub(super) const VM_FLAGS_OVERWRITE: i32 = 0x4000;
    pub(super) const VM_PROT_READ: i32 = 0x01;
    pub(super) const VM_PROT_WRITE: i32 = 0x02;
    pub(super) const VM_PROT_EXECUTE: i32 = 0x04;
    pub(super) const VM_PROT_COPY: i32 = 0x10;
    pub(super) const VM_INHERIT_COPY: i32 = 1;
    pub(super) const VM_REGION_SUBMAP_SHORT_INFO_COUNT_64: u32 =
        (size_of::<VmRegionSubmapShortInfo64>() / size_of::<u32>()) as u32;

    /// Matches Darwin's `#pragma pack(push, 4)` `vm_region_submap_short_info_64` (48 bytes).
    #[allow(dead_code)]
    #[repr(C, packed(4))]
    #[derive(Clone, Copy, Default)]
    pub(super) struct VmRegionSubmapShortInfo64 {
        pub(super) protection: i32,
        pub(super) max_protection: i32,
        pub(super) inheritance: u32,
        pub(super) offset: u64,
        pub(super) user_tag: u32,
        pub(super) ref_count: u32,
        pub(super) shadow_depth: u16,
        pub(super) external_pager: u8,
        pub(super) share_mode: u8,
        pub(super) is_submap: i32,
        pub(super) behavior: i32,
        pub(super) object_id: u32,
        pub(super) user_wired_count: u16,
        pub(super) flags: u16,
    }

    unsafe extern "C" {
        pub(super) static mach_task_self_: u32;
        pub(super) fn mach_vm_allocate(
            target: u32,
            address: *mut u64,
            size: u64,
            flags: i32,
        ) -> i32;
        pub(super) fn mach_vm_deallocate(target: u32, address: u64, size: u64) -> i32;
        pub(super) fn mach_vm_protect(
            target: u32,
            address: u64,
            size: u64,
            set_maximum: i32,
            new_protection: i32,
        ) -> i32;
        pub(super) fn mach_vm_region_recurse(
            target: u32,
            address: *mut u64,
            size: *mut u64,
            nesting_depth: *mut u32,
            info: *mut VmRegionSubmapShortInfo64,
            info_cnt: *mut u32,
        ) -> i32;
        pub(super) fn mach_vm_remap(
            target_task: u32,
            target_address: *mut u64,
            size: u64,
            mask: u64,
            flags: i32,
            src_task: u32,
            src_address: u64,
            copy: i32,
            cur_protection: *mut i32,
            max_protection: *mut i32,
            inheritance: i32,
        ) -> i32;
        pub(super) fn sys_dcache_flush(start: *mut c_void, len: usize);
        pub(super) fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }

    pub(super) fn task_self() -> u32 {
        // SAFETY: `mach_task_self_` is initialized by libSystem before any constructor runs.
        unsafe { mach_task_self_ }
    }
}

#[cfg(target_os = "macos")]
fn os_alloc_any(size: usize) -> Result<usize> {
    let mut addr: u64 = 0;
    // SAFETY: `mach_vm_allocate` with `VM_FLAGS_ANYWHERE` allocates fresh RW pages.
    let kr = unsafe {
        darwin::mach_vm_allocate(
            darwin::task_self(),
            &mut addr,
            size as u64,
            darwin::VM_FLAGS_ANYWHERE,
        )
    };
    if kr != darwin::KERN_SUCCESS {
        return Err(Error::MemoryAllocFailed { code: kr });
    }
    Ok(addr as usize)
}

#[cfg(target_os = "macos")]
fn os_alloc_near(target: usize, max_dist: usize, size: usize) -> Option<usize> {
    let ps = page_size();
    let min_addr = align_up(target.saturating_sub(max_dist).max(0x1_0000_0000), ps);
    let max_addr = align_down(target.saturating_add(max_dist), ps);
    if min_addr.saturating_add(size) > max_addr {
        return None;
    }

    let task = darwin::task_self();
    let mut regions: Vec<(usize, usize)> = Vec::new();
    let mut cursor: u64 = min_addr as u64;
    let mut depth: u32 = 0;

    while (cursor as usize) < max_addr {
        let mut reg_addr = cursor;
        let mut reg_size: u64 = 0;
        let mut info = darwin::VmRegionSubmapShortInfo64::default();
        let mut info_cnt = darwin::VM_REGION_SUBMAP_SHORT_INFO_COUNT_64;
        // SAFETY: `info` matches `VM_REGION_SUBMAP_SHORT_INFO_COUNT_64`.
        let kr = unsafe {
            darwin::mach_vm_region_recurse(
                task,
                &mut reg_addr,
                &mut reg_size,
                &mut depth,
                &mut info,
                &mut info_cnt,
            )
        };
        if kr != darwin::KERN_SUCCESS {
            break;
        }
        if info.is_submap != 0 {
            depth = depth.saturating_add(1);
            cursor = reg_addr.max(cursor);
            continue;
        }
        let start = reg_addr as usize;
        let end = start.saturating_add(reg_size as usize);
        if start >= max_addr {
            break;
        }
        regions.push((start, end));
        if end <= cursor as usize {
            break;
        }
        cursor = end as u64;
    }

    let mut candidates: Vec<usize> = Vec::new();
    let mut gap_cursor = min_addr;
    for (start, end) in regions {
        if start > gap_cursor {
            let gap_start = align_up(gap_cursor, ps);
            let gap_end = align_down(start.min(max_addr), ps);
            if gap_end.saturating_sub(gap_start) >= size {
                let pick = if gap_end <= target {
                    gap_end.saturating_sub(size)
                } else {
                    gap_start
                };
                candidates.push(pick);
            }
        }
        if end > gap_cursor {
            gap_cursor = end;
        }
    }
    if max_addr > gap_cursor {
        let gap_start = align_up(gap_cursor, ps);
        if max_addr.saturating_sub(gap_start) >= size {
            candidates.push(gap_start);
        }
    }

    candidates.sort_unstable_by_key(|&addr| addr.abs_diff(target));

    for candidate in candidates {
        let mut addr = candidate as u64;
        // SAFETY: `VM_FLAGS_FIXED` without `VM_FLAGS_OVERWRITE` fails cleanly if occupied.
        let kr = unsafe {
            darwin::mach_vm_allocate(task, &mut addr, size as u64, darwin::VM_FLAGS_FIXED)
        };
        if kr == darwin::KERN_SUCCESS {
            let allocated = addr as usize;
            let end = allocated.saturating_add(size);
            if allocated.abs_diff(target) <= max_dist && end.abs_diff(target) <= max_dist {
                return Some(allocated);
            }
            unsafe {
                darwin::mach_vm_deallocate(task, addr, size as u64);
            }
        }
    }

    None
}

#[cfg(target_os = "macos")]
fn os_make_rx(addr: usize, size: usize) -> Result<()> {
    // SAFETY: `addr` and `size` are page-aligned from `mach_vm_allocate`.
    let kr = unsafe {
        darwin::mach_vm_protect(
            darwin::task_self(),
            addr as u64,
            size as u64,
            0,
            darwin::VM_PROT_READ | darwin::VM_PROT_EXECUTE,
        )
    };
    if kr != darwin::KERN_SUCCESS {
        return Err(Error::MemoryProtectFailed {
            addr,
            len: size,
            code: kr,
        });
    }
    Ok(())
}

#[cfg(target_os = "macos")]
struct PageProtSnapshot;

#[cfg(target_os = "macos")]
fn os_snapshot_page_prots() -> PageProtSnapshot {
    PageProtSnapshot
}

#[cfg(target_os = "macos")]
fn os_patch_page_group(
    start_page: usize,
    len: usize,
    patches: &[PendingPatch],
    patch_indices: &[usize],
    conflicts: &[bool],
    _prot_snapshot: &PageProtSnapshot,
) -> Result<()> {
    let task = darwin::task_self();

    // On macOS x86_64 (including Rosetta 2 on Apple Silicon), `mach_vm_remap` does not invalidate
    // Rosetta's already-translated code cache, while `mach_vm_protect(RWX | VM_PROT_COPY)` ->
    // write -> `mach_vm_protect(RX)` both keeps `mach_vm_protect`'s own page executable and
    // triggers Rosetta cache invalidation.
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `start_page` and `len` are page-aligned.
        let rwx_kr = unsafe {
            darwin::mach_vm_protect(
                task,
                start_page as u64,
                len as u64,
                0,
                darwin::VM_PROT_READ
                    | darwin::VM_PROT_WRITE
                    | darwin::VM_PROT_EXECUTE
                    | darwin::VM_PROT_COPY,
            )
        };
        if rwx_kr == darwin::KERN_SUCCESS {
            for &idx in patch_indices {
                if conflicts.get(idx).copied().unwrap_or(false) {
                    continue;
                }
                if let Some(patch) = patches.get(idx) {
                    // SAFETY: `[start_page, start_page + len)` is now a private RWX copy.
                    unsafe {
                        write_code_bytes(patch.addr, patch.as_slice());
                    }
                }
            }
            let restore_kr = unsafe {
                darwin::mach_vm_protect(
                    task,
                    start_page as u64,
                    len as u64,
                    0,
                    darwin::VM_PROT_READ | darwin::VM_PROT_EXECUTE,
                )
            };
            if restore_kr != darwin::KERN_SUCCESS {
                return Err(Error::MemoryProtectFailed {
                    addr: start_page,
                    len,
                    code: restore_kr,
                });
            }
            for &idx in patch_indices {
                if conflicts.get(idx).copied().unwrap_or(false) {
                    continue;
                }
                if let Some(patch) = patches.get(idx) {
                    flush_icache(patch.addr, patch.len);
                }
            }
            return Ok(());
        }
    }

    // On Apple Silicon (16 KiB pages, W^X enforced), hooked `libsystem_kernel.dylib` stubs such as
    // `close`, `read`, `write`, `connect`, and `socket` share pages with `mach_msg2_trap` and
    // `mach_vm_protect` itself, so removing `VM_PROT_EXECUTE` from the live page causes an
    // immediate `SIGBUS`. Atomic RX -> RX replacement via `mach_vm_remap` keeps the page
    // executable throughout.
    let mut temp_addr: u64 = 0;
    let alloc_kr = unsafe {
        darwin::mach_vm_allocate(task, &mut temp_addr, len as u64, darwin::VM_FLAGS_ANYWHERE)
    };
    if alloc_kr == darwin::KERN_SUCCESS {
        // SAFETY: `start_page` is readable code and `temp_addr` is fresh writable memory of `len`
        // bytes.
        unsafe {
            ptr::copy_nonoverlapping(start_page as *const u8, temp_addr as *mut u8, len);
            for &idx in patch_indices {
                if conflicts.get(idx).copied().unwrap_or(false) {
                    continue;
                }
                if let Some(patch) = patches.get(idx) {
                    let rel = patch.addr.saturating_sub(start_page);
                    let dst = (temp_addr as usize).saturating_add(rel);
                    ptr::copy_nonoverlapping(patch.as_slice().as_ptr(), dst as *mut u8, patch.len);
                }
            }
        }

        let rx_kr = unsafe {
            darwin::mach_vm_protect(
                task,
                temp_addr,
                len as u64,
                0,
                darwin::VM_PROT_READ | darwin::VM_PROT_EXECUTE,
            )
        };
        if rx_kr == darwin::KERN_SUCCESS {
            let mut target_addr = start_page as u64;
            let mut cur_prot: i32 = 0;
            let mut max_prot: i32 = 0;
            let mut remap_kr = unsafe {
                darwin::mach_vm_remap(
                    task,
                    &mut target_addr,
                    len as u64,
                    0,
                    darwin::VM_FLAGS_FIXED | darwin::VM_FLAGS_OVERWRITE,
                    task,
                    temp_addr,
                    0,
                    &mut cur_prot,
                    &mut max_prot,
                    darwin::VM_INHERIT_COPY,
                )
            };
            if remap_kr != darwin::KERN_SUCCESS {
                target_addr = start_page as u64;
                remap_kr = unsafe {
                    darwin::mach_vm_remap(
                        task,
                        &mut target_addr,
                        len as u64,
                        0,
                        darwin::VM_FLAGS_FIXED | darwin::VM_FLAGS_OVERWRITE,
                        task,
                        temp_addr,
                        1,
                        &mut cur_prot,
                        &mut max_prot,
                        darwin::VM_INHERIT_COPY,
                    )
                };
            }

            unsafe {
                darwin::mach_vm_deallocate(task, temp_addr, len as u64);
            }

            if remap_kr == darwin::KERN_SUCCESS {
                for &idx in patch_indices {
                    if conflicts.get(idx).copied().unwrap_or(false) {
                        continue;
                    }
                    if let Some(patch) = patches.get(idx) {
                        flush_icache(patch.addr, patch.len);
                    }
                }
                return Ok(());
            }
        } else {
            unsafe {
                darwin::mach_vm_deallocate(task, temp_addr, len as u64);
            }
        }
    }

    // Fallback: in-place COW via `VM_PROT_COPY` -> write -> restore `RX`.
    // SAFETY: `start_page` and `len` are page-aligned.
    let kr = unsafe {
        darwin::mach_vm_protect(
            task,
            start_page as u64,
            len as u64,
            0,
            darwin::VM_PROT_READ | darwin::VM_PROT_WRITE | darwin::VM_PROT_COPY,
        )
    };
    if kr != darwin::KERN_SUCCESS {
        return Err(Error::MemoryProtectFailed {
            addr: start_page,
            len,
            code: kr,
        });
    }

    for &idx in patch_indices {
        if conflicts.get(idx).copied().unwrap_or(false) {
            continue;
        }
        if let Some(patch) = patches.get(idx) {
            // SAFETY: `[start_page, start_page + len)` is now a private writable copy.
            unsafe {
                write_code_bytes(patch.addr, patch.as_slice());
            }
        }
    }

    // SAFETY: `start_page` and `len` are page-aligned.
    let restore_kr = unsafe {
        darwin::mach_vm_protect(
            task,
            start_page as u64,
            len as u64,
            0,
            darwin::VM_PROT_READ | darwin::VM_PROT_EXECUTE,
        )
    };
    if restore_kr != darwin::KERN_SUCCESS {
        return Err(Error::MemoryProtectFailed {
            addr: start_page,
            len,
            code: restore_kr,
        });
    }

    for &idx in patch_indices {
        if conflicts.get(idx).copied().unwrap_or(false) {
            continue;
        }
        if let Some(patch) = patches.get(idx) {
            flush_icache(patch.addr, patch.len);
        }
    }
    Ok(())
}
