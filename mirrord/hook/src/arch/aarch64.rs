use std::{collections::HashSet, ptr, sync::OnceLock};

use crate::{
    ProbeContext,
    error::{Error, Result},
    invoke_probe,
    memory::{CodeAllocator, PcMap, PendingPatch, page_size},
};

/// Safely inside ARM64 `B imm26` ±128 MiB range.
const NEAR_RANGE_ARM64: usize = 120 * 1024 * 1024;
/// Safely inside ARM64 `ADRP imm21` ±4 GiB range (for 8-byte `ADRP + BR` redirects).
const NEAR_RANGE_ADRP: usize = 0xf000_0000;
const ADRP_PATCH_LEN: usize = 8;
const FAR_PATCH_LEN: usize = 16;
const TRAMPOLINE_SLOT_SIZE: usize = 256;
const RELAY_SLOT_SIZE: usize = 24;
const PROBE_STUB_SLOT_SIZE: usize = 256;
/// Maximum bytes scanned past the prologue for backward branches into the patched window.
const MAX_REACHABILITY_SCAN_BYTES: usize = 1024;

const INSN_NOP: u32 = 0xd503_201f;
const INSN_BTI_C: u32 = 0xd503_245f;
const INSN_BTI_J: u32 = 0xd503_249f;
const INSN_BTI_JC: u32 = 0xd503_24df;
const INSN_PACIASP: u32 = 0xd503_233f;
const INSN_PACIBSP: u32 = 0xd503_237f;

/// Caller-saved non-argument scratch register priority for entry redirects.
const ENTRY_SCRATCH_CANDIDATES: [u32; 9] = [16, 17, 9, 10, 11, 12, 13, 14, 15];
/// Caller-saved non-argument scratch register priority for trampoline exits.
const EXIT_SCRATCH_CANDIDATES: [u32; 9] = [17, 16, 9, 10, 11, 12, 13, 14, 15];
/// Bitmask covering all caller-saved scratch candidates (`x9..=x17`).
const SCRATCH_CANDIDATE_MASK: u32 = 0x0003_fe00;

/// Strips any ARMv8.3-A PAC signature bits from a code pointer using the architectural `XPACLRI`
/// hint (`HINT #7`, a harmless NOP on ARMv8.0–8.2 CPUs without `FEAT_PAuth`).
#[inline]
pub(crate) fn strip_code_pointer(addr: usize) -> usize {
    if addr == 0 {
        return 0;
    }
    let stripped: usize;
    // SAFETY: `hint #7` (`xpaclri`) is in the architectural HINT space and only strips PAC bits
    // from `x30`, which we save and restore around the instruction.
    unsafe {
        std::arch::asm!(
            "mov {tmp}, x30",
            "mov x30, {val}",
            "hint #7",
            "mov {out}, x30",
            "mov x30, {tmp}",
            tmp = out(reg) _,
            val = in(reg) addr,
            out = lateout(reg) stripped,
            options(nomem, nostack, preserves_flags),
        );
    }
    stripped
}

/// Returns whether the current process uses IA-signed code pointers (e.g. macOS `arm64e`).
#[inline]
pub(crate) fn has_ptrauth() -> bool {
    static HAS_PTRAUTH: OnceLock<bool> = OnceLock::new();
    *HAS_PTRAUTH.get_or_init(|| {
        let fn_ptr = has_ptrauth as *const () as usize;
        fn_ptr != strip_code_pointer(fn_ptr)
    })
}

/// Signs a code pointer with the IA key and zero modifier when running under `arm64e` pointer
/// authentication (no-op otherwise), using the architectural `PACIA1716` hint (`HINT #8`).
#[inline]
pub(crate) fn sign_code_pointer(addr: usize) -> usize {
    if addr == 0 || !has_ptrauth() {
        return addr;
    }
    let bare = strip_code_pointer(addr);
    let signed: usize;
    // SAFETY: `hint #8` (`pacia1716`) signs `x17` with key IA and modifier `x16` (0).
    unsafe {
        std::arch::asm!(
            "hint #8",
            in("x16") 0usize,
            inout("x17") bare => signed,
            options(nomem, nostack, preserves_flags),
        );
    }
    signed
}

/// Resolves single-instruction unconditional branch thunks (`B target`) lazily on far fallback.
pub(crate) fn resolve_target(addr: usize) -> usize {
    addr
}

/// Prepares a replacement hook at bare `target`, returning `(bare_original_trampoline, patch)`.
pub(crate) fn prepare_replace(
    allocator: &mut CodeAllocator,
    target: usize,
    replacement: usize,
    build_trampoline: bool,
) -> Result<(usize, PendingPatch)> {
    let first = read_u32(target);
    let had_bti = is_bti(first);
    let patch_addr = if had_bti {
        target.wrapping_add(4)
    } else {
        target
    };

    // Tier 1 (4-byte `B`, ±120 MiB): only overwrites 1 instruction, so it works even on a 4-byte
    // `B` thunk without needing to follow it.
    if let Some(res) = try_prepare_replace_tier1(
        allocator,
        patch_addr,
        had_bti,
        replacement,
        build_trampoline,
    )? {
        return Ok(res);
    }

    // Multi-instruction patches (8-byte `ADRP+BR` or 16-byte far branch): follow 1-instruction `B`
    // thunks and 12-byte macOS dyld stubs first so we don't overwrite past a 4-byte thunk.
    let followed = follow_short_thunk(patch_addr);
    let (effective_patch, effective_bti) = if followed != patch_addr {
        let bti = is_bti(read_u32(followed));
        (
            if bti {
                followed.wrapping_add(4)
            } else {
                followed
            },
            bti,
        )
    } else {
        (patch_addr, had_bti)
    };

    if followed != patch_addr
        && let Some(res) = try_prepare_replace_tier1(
            allocator,
            effective_patch,
            effective_bti,
            replacement,
            build_trampoline,
        )?
    {
        return Ok(res);
    }

    let safe_bytes = max_safe_patch_bytes(effective_patch, FAR_PATCH_LEN);

    // Tier 2 (8-byte `ADRP+BR`, ±3.75 GiB).
    if safe_bytes >= ADRP_PATCH_LEN
        && let Some(res) = try_prepare_replace_tier2(
            allocator,
            effective_patch,
            effective_bti,
            replacement,
            build_trampoline,
        )?
    {
        return Ok(res);
    }

    // Tier 3 (16-byte `LDR+BR[AAZ]+.quad`, anywhere).
    if safe_bytes < FAR_PATCH_LEN {
        return Err(Error::FunctionTooSmall {
            addr: effective_patch,
            available: safe_bytes,
            needed: FAR_PATCH_LEN,
        });
    }

    let entry_reg = pick_entry_scratch_reg(effective_patch, 4, build_trampoline, effective_bti)
        .ok_or_else(|| Error::UnsupportedInstruction {
            addr: effective_patch,
            detail: "no free scratch register for aarch64 far entry redirect".to_owned(),
        })?;
    let (original, pc_map) = if build_trampoline {
        let tramp_addr = allocator.alloc_any(TRAMPOLINE_SLOT_SIZE, 16)?;
        build_original_trampoline(effective_patch, 4, effective_bti, tramp_addr)?
    } else {
        (0, PcMap::empty())
    };

    let mut patch_words = Vec::with_capacity(4);
    emit_far_branch(&mut patch_words, entry_reg, replacement);
    let patch_bytes = words_to_bytes_16(&patch_words);
    Ok((
        original,
        PendingPatch::with_pc_map(effective_patch, &patch_bytes, pc_map),
    ))
}

/// Tier 1: 4-byte `B rel26` to a relay stub within ±120 MiB.
fn try_prepare_replace_tier1(
    allocator: &mut CodeAllocator,
    patch_addr: usize,
    had_bti: bool,
    replacement: usize,
    build_trampoline: bool,
) -> Result<Option<(usize, PendingPatch)>> {
    let tier1_alloc = if build_trampoline {
        allocator
            .alloc_near(
                patch_addr,
                NEAR_RANGE_ARM64,
                TRAMPOLINE_SLOT_SIZE + RELAY_SLOT_SIZE,
                16,
            )
            .map(|base| (Some(base), base.wrapping_add(TRAMPOLINE_SLOT_SIZE)))
    } else {
        allocator
            .alloc_near(patch_addr, NEAR_RANGE_ARM64, RELAY_SLOT_SIZE, 16)
            .map(|relay| (None, relay))
    };

    if let Some((trampoline_slot, relay_addr)) = tier1_alloc {
        let (original, pc_map) = if let Some(tramp_addr) = trampoline_slot {
            build_original_trampoline(patch_addr, 1, had_bti, tramp_addr)?
        } else {
            (0, PcMap::empty())
        };
        write_relay(relay_addr, had_bti, replacement);
        let b_insn = encode_b(patch_addr, relay_addr)?;
        return Ok(Some((
            original,
            PendingPatch::with_pc_map(patch_addr, &b_insn.to_le_bytes(), pc_map),
        )));
    }

    Ok(None)
}

/// Tier 2: 8-byte `ADRP Xscratch, relay_page; BR Xscratch` within ±3.75 GiB.
fn try_prepare_replace_tier2(
    allocator: &mut CodeAllocator,
    patch_addr: usize,
    had_bti: bool,
    replacement: usize,
    build_trampoline: bool,
) -> Result<Option<(usize, PendingPatch)>> {
    let Some(entry_reg) = pick_entry_scratch_reg(patch_addr, 2, build_trampoline, had_bti) else {
        return Ok(None);
    };

    // Place `relay_addr` at the 4 KiB-aligned base so `ADRP` directly yields `relay_addr`.
    let relay_stride = align_up_16(RELAY_SLOT_SIZE);
    let tier2_alloc = if build_trampoline {
        allocator
            .alloc_near(
                patch_addr,
                NEAR_RANGE_ADRP,
                relay_stride + TRAMPOLINE_SLOT_SIZE,
                4096,
            )
            .map(|base| (base, Some(base.wrapping_add(relay_stride))))
    } else {
        allocator
            .alloc_near(patch_addr, NEAR_RANGE_ADRP, RELAY_SLOT_SIZE, 4096)
            .map(|base| (base, None))
    };

    if let Some((relay_addr, trampoline_slot)) = tier2_alloc
        && relay_addr.is_multiple_of(4096)
        && let Ok(adrp) = encode_adrp(patch_addr, entry_reg, relay_addr)
    {
        let br = 0xd61f_0000 | ((entry_reg & 0x1f) << 5); // unsigned BR (no auth for ADRP page)

        let (original, pc_map) = if let Some(tramp_addr) = trampoline_slot {
            build_original_trampoline(patch_addr, 2, had_bti, tramp_addr)?
        } else {
            (0, PcMap::empty())
        };
        write_relay(relay_addr, had_bti, replacement);

        let mut patch_bytes = [0u8; ADRP_PATCH_LEN];
        if let Some(dst) = patch_bytes.get_mut(0..4) {
            dst.copy_from_slice(&adrp.to_le_bytes());
        }
        if let Some(dst) = patch_bytes.get_mut(4..8) {
            dst.copy_from_slice(&br.to_le_bytes());
        }
        return Ok(Some((
            original,
            PendingPatch::with_pc_map(patch_addr, &patch_bytes, pc_map),
        )));
    }

    Ok(None)
}

fn write_relay(relay_addr: usize, had_bti: bool, replacement: usize) {
    let mut relay = Vec::with_capacity(5);
    if had_bti {
        relay.push(INSN_BTI_JC);
    }
    emit_far_branch(&mut relay, 16, replacement);
    write_u32s(relay_addr, &relay);
}

/// Prepares a stateless pre-entry probe at bare `target`.
pub(crate) fn prepare_probe(
    allocator: &mut CodeAllocator,
    target: usize,
    on_hit: fn(&ProbeContext, *mut libc::c_void),
    user_data: usize,
) -> Result<PendingPatch> {
    let first = read_u32(target);
    let had_bti = is_bti(first);
    let patch_addr = if had_bti {
        target.wrapping_add(4)
    } else {
        target
    };

    if let Some(patch) =
        try_prepare_probe_tier1(allocator, patch_addr, had_bti, on_hit as usize, user_data)?
    {
        return Ok(patch);
    }

    let followed = follow_short_thunk(patch_addr);
    let (effective_patch, effective_bti) = if followed != patch_addr {
        let bti = is_bti(read_u32(followed));
        (
            if bti {
                followed.wrapping_add(4)
            } else {
                followed
            },
            bti,
        )
    } else {
        (patch_addr, had_bti)
    };

    if followed != patch_addr
        && let Some(patch) = try_prepare_probe_tier1(
            allocator,
            effective_patch,
            effective_bti,
            on_hit as usize,
            user_data,
        )?
    {
        return Ok(patch);
    }

    let safe_bytes = max_safe_patch_bytes(effective_patch, FAR_PATCH_LEN);
    if safe_bytes >= ADRP_PATCH_LEN
        && let Some(patch) = try_prepare_probe_tier2(
            allocator,
            effective_patch,
            effective_bti,
            on_hit as usize,
            user_data,
        )?
    {
        return Ok(patch);
    }

    if safe_bytes < FAR_PATCH_LEN {
        return Err(Error::FunctionTooSmall {
            addr: effective_patch,
            available: safe_bytes,
            needed: FAR_PATCH_LEN,
        });
    }

    let entry_reg =
        pick_entry_scratch_reg(effective_patch, 4, true, effective_bti).ok_or_else(|| {
            Error::UnsupportedInstruction {
                addr: effective_patch,
                detail: "no free scratch register for aarch64 far probe redirect".to_owned(),
            }
        })?;

    let total_size = TRAMPOLINE_SLOT_SIZE + PROBE_STUB_SLOT_SIZE;
    let base = allocator.alloc_any(total_size, 16)?;
    let tramp_addr = base;
    let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
    let (original, pc_map) =
        build_original_trampoline(effective_patch, 4, effective_bti, tramp_addr)?;
    write_probe_stub(
        stub_addr,
        effective_bti,
        on_hit as usize,
        user_data,
        original,
    )?;

    let mut patch_words = Vec::with_capacity(4);
    emit_far_branch(&mut patch_words, entry_reg, stub_addr);
    let patch_bytes = words_to_bytes_16(&patch_words);
    Ok(PendingPatch::with_pc_map(
        effective_patch,
        &patch_bytes,
        pc_map,
    ))
}

fn try_prepare_probe_tier1(
    allocator: &mut CodeAllocator,
    patch_addr: usize,
    had_bti: bool,
    on_hit: usize,
    user_data: usize,
) -> Result<Option<PendingPatch>> {
    let total_size = TRAMPOLINE_SLOT_SIZE + PROBE_STUB_SLOT_SIZE;

    if let Some(base) = allocator.alloc_near(patch_addr, NEAR_RANGE_ARM64, total_size, 16) {
        let tramp_addr = base;
        let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
        let (original, pc_map) = build_original_trampoline(patch_addr, 1, had_bti, tramp_addr)?;
        write_probe_stub(stub_addr, had_bti, on_hit, user_data, original)?;
        let b_insn = encode_b(patch_addr, stub_addr)?;
        return Ok(Some(PendingPatch::with_pc_map(
            patch_addr,
            &b_insn.to_le_bytes(),
            pc_map,
        )));
    }

    Ok(None)
}

fn try_prepare_probe_tier2(
    allocator: &mut CodeAllocator,
    patch_addr: usize,
    had_bti: bool,
    on_hit: usize,
    user_data: usize,
) -> Result<Option<PendingPatch>> {
    let Some(entry_reg) = pick_entry_scratch_reg(patch_addr, 2, true, had_bti) else {
        return Ok(None);
    };

    let total_size = TRAMPOLINE_SLOT_SIZE + PROBE_STUB_SLOT_SIZE;

    if let Some(base) = allocator.alloc_near(patch_addr, NEAR_RANGE_ADRP, total_size, 4096)
        && base.is_multiple_of(4096)
        && let Ok(adrp) = encode_adrp(patch_addr, entry_reg, base)
    {
        let stub_addr = base;
        let tramp_addr = base.wrapping_add(PROBE_STUB_SLOT_SIZE);
        let br = 0xd61f_0000 | ((entry_reg & 0x1f) << 5);

        let (original, pc_map) = build_original_trampoline(patch_addr, 2, had_bti, tramp_addr)?;
        write_probe_stub(stub_addr, had_bti, on_hit, user_data, original)?;

        let mut patch_bytes = [0u8; ADRP_PATCH_LEN];
        if let Some(dst) = patch_bytes.get_mut(0..4) {
            dst.copy_from_slice(&adrp.to_le_bytes());
        }
        if let Some(dst) = patch_bytes.get_mut(4..8) {
            dst.copy_from_slice(&br.to_le_bytes());
        }
        return Ok(Some(PendingPatch::with_pc_map(
            patch_addr,
            &patch_bytes,
            pc_map,
        )));
    }

    Ok(None)
}

/// Scans reachable instructions past `[patch_addr, patch_addr + max_bytes)` (within the same OS
/// page and up to `MAX_REACHABILITY_SCAN_BYTES`) to detect backward branches into
/// `(patch_addr, patch_addr + max_bytes)`, matching Frida's `GUM_RELOCATION_CHECKED`.
fn max_safe_patch_bytes(patch_addr: usize, max_bytes: usize) -> usize {
    let mut safe_bytes = max_bytes & !3;
    if safe_bytes <= 4 {
        return safe_bytes;
    }

    let ps = page_size();
    let page_start = patch_addr & !(ps - 1);
    let page_end = page_start.saturating_add(ps);

    let mut known_targets: HashSet<usize> = HashSet::new();
    let mut worklist: Vec<usize> = Vec::new();
    let mut entry_terminated = false;

    let count = safe_bytes / 4;
    for i in 0..count {
        let pc = patch_addr.wrapping_add(i * 4);
        if pc < page_start || pc.saturating_add(4) > page_end {
            break;
        }
        let insn = read_u32(pc);
        if let Some((dest, uncond)) = extract_branch_target(pc, insn) {
            if dest >= patch_addr.wrapping_add(safe_bytes) && known_targets.insert(dest) {
                worklist.push(dest);
            }
            if uncond {
                entry_terminated = true;
                break;
            }
        } else if is_terminator(insn) {
            entry_terminated = true;
            break;
        }
    }

    if !entry_terminated {
        let fallthrough = patch_addr.wrapping_add(safe_bytes);
        if known_targets.insert(fallthrough) {
            worklist.push(fallthrough);
        }
    }

    let mut budget = MAX_REACHABILITY_SCAN_BYTES;
    while let Some(mut cur) = worklist.pop() {
        while budget >= 4 && cur >= page_start && cur.saturating_add(4) <= page_end {
            let insn = read_u32(cur);
            budget = budget.saturating_sub(4);

            if let Some((dest, uncond)) = extract_branch_target(cur, insn) {
                if known_targets.insert(dest) {
                    worklist.push(dest);
                }
                if uncond {
                    break;
                }
            } else if is_terminator(insn) {
                break;
            }
            cur = cur.wrapping_add(4);
        }
        if budget < 4 {
            break;
        }
    }

    for target in known_targets {
        if target > patch_addr && target < patch_addr.wrapping_add(safe_bytes) {
            let offset = (target - patch_addr) & !3;
            if offset < safe_bytes {
                safe_bytes = offset;
            }
        }
    }

    safe_bytes
}

/// Extracts `(target_addr, is_unconditional)` for direct PC-relative ARM64 branch instructions
/// (`B`, `B.cond`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`). Does not follow `BL` (call).
fn extract_branch_target(pc: usize, insn: u32) -> Option<(usize, bool)> {
    if (insn & 0xfc00_0000) == 0x1400_0000 {
        return Some((decode_b_target(pc, insn), true));
    }
    if (insn & 0xff00_0010) == 0x5400_0000 {
        let cond = insn & 0x0f;
        return Some((decode_imm19_target(pc, insn), cond >= 14));
    }
    if (insn & 0x7e00_0000) == 0x3400_0000 {
        return Some((decode_imm19_target(pc, insn), false));
    }
    if (insn & 0x7e00_0000) == 0x3600_0000 {
        return Some((decode_imm14_target(pc, insn), false));
    }
    None
}

fn follow_short_thunk(mut addr: usize) -> usize {
    for _ in 0..4 {
        let insn0 = read_u32(addr);
        if (insn0 & 0xfc00_0000) == 0x1400_0000 {
            let next = decode_b_target(addr, insn0);
            if next != addr {
                addr = next;
                continue;
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(next) = try_decode_macos_stub(addr)
                && next != addr
                && next != 0
            {
                addr = next;
                continue;
            }
        }
        break;
    }
    addr
}

#[cfg(target_os = "macos")]
fn try_decode_macos_stub(addr: usize) -> Option<usize> {
    let i0 = read_u32(addr);
    let i1 = read_u32(addr.wrapping_add(4));
    let i2 = read_u32(addr.wrapping_add(8));

    if (i0 & 0x9f00_0000) != 0x9000_0000 {
        return None;
    }
    let reg = i0 & 0x1f;
    if reg != 16 && reg != 17 {
        return None;
    }
    let page = decode_adrp_target(addr, i0);

    let is_br = i2 == (0xd61f_0000 | (reg << 5))
        || i2 == (0xd61f_081f | (reg << 5))
        || i2 == (0xd61f_0c1f | (reg << 5))
        || (i2 & 0xffff_ffe0) == (0xd71f_0800 | (reg << 5))
        || (i2 & 0xffff_ffe0) == (0xd71f_0c00 | (reg << 5));
    if !is_br {
        return None;
    }

    if (i1 & 0xffc0_03ff) == (0xf940_0000 | (reg << 5) | reg) {
        let imm12 = ((i1 >> 10) & 0xfff) as usize;
        let slot = page.wrapping_add(imm12 * 8);
        // SAFETY: `slot` is an eagerly-bound dyld stub GOT entry (may carry PAC on arm64e).
        let target = unsafe { (slot as *const usize).read() };
        return Some(strip_code_pointer(target));
    }

    if (i1 & 0xffc0_03ff) == (0x9100_0000 | (reg << 5) | reg) {
        let imm12 = ((i1 >> 10) & 0xfff) as usize;
        return Some(page.wrapping_add(imm12));
    }

    None
}

/// Picks a caller-saved scratch register for an entry redirect at `patch_addr`.
///
/// When `had_bti` is true, restricts to `x16`/`x17` because `BTI c` / `PACI*SP` landing pads only
/// accept indirect `BR` through `x16` or `x17`. Returns `None` if no candidate is provably free.
fn pick_entry_scratch_reg(
    patch_addr: usize,
    count: usize,
    preserve_for_original: bool,
    had_bti: bool,
) -> Option<u32> {
    if !preserve_for_original {
        return Some(16);
    }
    let live = analyze_live_gprs(patch_addr, count.max(16));
    let candidates: &[u32] = if had_bti {
        &[16, 17]
    } else {
        &ENTRY_SCRATCH_CANDIDATES
    };
    candidates
        .iter()
        .copied()
        .find(|&reg| (live & (1u32 << reg)) == 0)
}

/// Picks a caller-saved scratch register that is provably not live at `resume_addr`.
fn pick_exit_scratch_reg(resume_addr: usize) -> Option<u32> {
    let live = analyze_live_gprs(resume_addr, 16);
    EXIT_SCRATCH_CANDIDATES
        .iter()
        .copied()
        .find(|&reg| (live & (1u32 << reg)) == 0)
}

/// Forward GPR liveness scan within the same OS page starting at `start_pc`.
///
/// Returns a bitmask of GPRs (`0..31`) that may be read before being written. Unrecognized
/// instructions conservatively mark all scratch candidates (`x9..=x17`) as read.
fn analyze_live_gprs(start_pc: usize, max_insns: usize) -> u32 {
    let ps = page_size();
    let page_start = start_pc & !(ps - 1);
    let page_end = page_start.saturating_add(ps);

    let mut live: u32 = 0;
    let mut written: u32 = 0;

    for i in 0..max_insns {
        let pc = start_pc.wrapping_add(i * 4);
        if pc < page_start || pc.saturating_add(4) > page_end {
            break;
        }
        let insn = read_u32(pc);
        let (reads, writes) = describe_gpr_access(insn);
        live |= reads & !written;
        written |= writes;

        if is_terminator(insn) || (insn & 0xfc00_0000) == 0x1400_0000 {
            break;
        }
    }
    live
}

/// Classifies GPR `(reads, writes)` bitmasks (`bit i = Xi`, ignoring `X31`/`SP`/`XZR`).
///
/// Any unrecognized instruction conservatively returns `(SCRATCH_CANDIDATE_MASK, 0)` so liveness
/// analysis never assumes a live scratch register is dead.
fn describe_gpr_access(insn: u32) -> (u32, u32) {
    let bit = |r: u32| -> u32 {
        let r = r & 0x1f;
        if r == 31 { 0 } else { 1u32 << r }
    };

    // `HINT` space (`NOP`, `BTI*`, `PACIASP`, `PACIBSP`, `AUTIASP`, `AUTIBSP`, `XPACLRI`, etc.).
    if (insn & 0xffff_f01f) == 0xd503_201f {
        return (0, 0);
    }
    // `SVC #imm`: reads arg regs x0..x8 + x16 (macOS syscall number).
    if (insn & 0xffe0_001f) == 0xd400_0001 {
        return (0x0001_01ff, bit(0) | bit(1));
    }
    // `B imm26` / `B.cond imm19` (reads flags only).
    if (insn & 0xfc00_0000) == 0x1400_0000 || (insn & 0xff00_0010) == 0x5400_0000 {
        return (0, 0);
    }
    // `BL imm26`: calls a function — caller-saved temps x9..x17 are dead across the call.
    if (insn & 0xfc00_0000) == 0x9400_0000 {
        return (0x0000_01ff, 0x4003_fe00);
    }
    // `RET` / `RETAA` / `RETAB`: caller-saved temps x9..x17 are dead on return.
    if (insn & 0xffff_fc1f) == 0xd65f_0000 || insn == 0xd65f_0bff || insn == 0xd65f_0fff {
        let rn = if insn == 0xd65f_0bff || insn == 0xd65f_0fff {
            bit(30)
        } else {
            bit(insn >> 5)
        };
        return (rn | bit(0) | bit(1), SCRATCH_CANDIDATE_MASK);
    }
    // `MRS Xt, sysreg`
    if (insn & 0xfff0_0000) == 0xd530_0000 {
        return (0, bit(insn));
    }
    // `ADR` / `ADRP`
    if (insn & 0x1f00_0000) == 0x1000_0000 {
        return (0, bit(insn));
    }
    // `MOVZ` / `MOVN` / `MOVK`
    if (insn & 0x1f80_0000) == 0x1280_0000 {
        let opc = (insn >> 29) & 0x3;
        let rd = bit(insn);
        return if opc == 3 { (rd, rd) } else { (0, rd) };
    }
    // `AND`/`ORR`/`EOR`/`ANDS` (immediate)
    if (insn & 0x1f80_0000) == 0x1200_0000 {
        return (bit(insn >> 5), bit(insn));
    }
    // `SBFM` / `BFM` / `UBFM` (bitfield ops, `LSL`/`LSR`/`ASR`/`UXT*`/`SXT*`)
    if (insn & 0x1f80_0000) == 0x1300_0000 {
        let opc = (insn >> 29) & 0x3;
        let rn = bit(insn >> 5);
        let rd = bit(insn);
        // `BFM` (`opc == 1`) also reads `Rd`.
        return if opc == 1 { (rn | rd, rd) } else { (rn, rd) };
    }
    // `LDR (literal)` (GP vs FP/SIMD via bit 26)
    if (insn & 0x3b00_0000) == 0x1800_0000 {
        let is_fp = ((insn >> 26) & 1) != 0;
        return if is_fp { (0, 0) } else { (0, bit(insn)) };
    }
    // `ADD` / `SUB` / `ADDS` / `SUBS` (immediate)
    if (insn & 0x1f00_0000) == 0x1100_0000 {
        return (bit(insn >> 5), bit(insn));
    }
    // `AND`/`ORR`/`EOR`/`ANDS` (shifted reg) or `ADD`/`SUB`/`ADDS`/`SUBS` (shifted/extended reg)
    if (insn & 0x1f00_0000) == 0x0a00_0000 || (insn & 0x1f00_0000) == 0x0b00_0000 {
        return (bit(insn >> 5) | bit(insn >> 16), bit(insn));
    }
    // `CSEL` / `CSINC` / `CSINV` / `CSNEG`
    if (insn & 0x1fe0_0c00) == 0x1a80_0000 {
        return (bit(insn >> 5) | bit(insn >> 16), bit(insn));
    }
    // `MADD` / `MSUB` / `MUL` / `SMADDL` / `UMADDL` (data-processing 3-source)
    if (insn & 0x1f00_0000) == 0x1b00_0000 {
        return (
            bit(insn >> 5) | bit(insn >> 10) | bit(insn >> 16),
            bit(insn),
        );
    }
    // `CCMP` / `CCMN` (reg or imm): S=1 (bit 29), op=0/1 (bit 30), sf=0/1 (bit 31).
    if (insn & 0x3fe0_0410) == 0x3a40_0000 {
        let is_imm = ((insn >> 11) & 1) != 0;
        let rm = if is_imm { 0 } else { bit(insn >> 16) };
        return (bit(insn >> 5) | rm, 0);
    }
    // `PAC*` / `AUT*` / `XPAC*` (1-source pointer authentication): reads Rd & Rn (XZR=31 ignored),
    // writes Rd.
    if (insn & 0xffff_a000) == 0xdac1_0000 {
        let rd = bit(insn);
        return (rd | bit(insn >> 5), rd);
    }
    // Pure SIMD modified immediate (`MOVI` / `MVNI` / `ORR` / `BIC` vector imm, e.g. zeroing a
    // stack struct with `MOVI V0.2D, #0`): touches no GPRs.
    if (insn & 0x9f00_0400) == 0x0f00_0400 {
        return (0, 0);
    }
    // `LDR` / `STR` (unsigned immediate) — check bit 26 (`V`) so FP/SIMD loads don't look like GP.
    if (insn & 0x3b00_0000) == 0x3900_0000 {
        let is_fp = ((insn >> 26) & 1) != 0;
        let is_load = ((insn >> 22) & 0x3) != 0;
        let rn = bit(insn >> 5);
        if is_fp {
            return (rn, 0);
        }
        let rt = bit(insn);
        return if is_load { (rn, rt) } else { (rn | rt, 0) };
    }
    // `LDUR` / `STUR` and pre/post-indexed `LDR` / `STR` (imm9) — check bit 26 (`V`).
    if (insn & 0x3b20_0000) == 0x3800_0000 {
        let is_fp = ((insn >> 26) & 1) != 0;
        let is_load = ((insn >> 22) & 0x3) != 0;
        let rn = bit(insn >> 5);
        let is_wb = ((insn >> 10) & 0x3) != 0 && ((insn >> 10) & 0x3) != 2;
        let wb_write = if is_wb { rn } else { 0 };
        if is_fp {
            return (rn, wb_write);
        }
        let rt = bit(insn);
        return if is_load {
            (rn, rt | wb_write)
        } else {
            (rn | rt, wb_write)
        };
    }
    // `LDR` / `STR` (register offset) — check bit 26 (`V`).
    if (insn & 0x3b20_0c00) == 0x3820_0800 {
        let is_fp = ((insn >> 26) & 1) != 0;
        let is_load = ((insn >> 22) & 0x3) != 0;
        let rn = bit(insn >> 5);
        let rm = bit(insn >> 16);
        if is_fp {
            return (rn | rm, 0);
        }
        let rt = bit(insn);
        return if is_load {
            (rn | rm, rt)
        } else {
            (rn | rm | rt, 0)
        };
    }
    // `LDP` / `STP` — check bit 26 (`V`) so FP/SIMD pairs don't look like GP pairs.
    if (insn & 0x3a00_0000) == 0x2800_0000 {
        let is_fp = ((insn >> 26) & 1) != 0;
        let is_load = ((insn >> 22) & 0x1) != 0;
        let rn = bit(insn >> 5);
        if is_fp {
            return (rn, 0);
        }
        let rt1 = bit(insn);
        let rt2 = bit(insn >> 10);
        return if is_load {
            (rn, rt1 | rt2)
        } else {
            (rn | rt1 | rt2, 0)
        };
    }
    // `CBZ` / `CBNZ` / `TBZ` / `TBNZ`
    if (insn & 0x7e00_0000) == 0x3400_0000 || (insn & 0x7e00_0000) == 0x3600_0000 {
        return (bit(insn), 0);
    }
    // `BR*` / `BLR*`
    if (insn & 0xfe1f_f000) == 0xd61f_0000 {
        let rn = bit(insn >> 5);
        let rm = if (insn & 0x0100_0000) != 0 {
            bit(insn)
        } else {
            0
        };
        return (rn | rm, 0);
    }

    // Unrecognized instruction: conservatively treat every scratch candidate as read so we never
    // clobber a live register.
    (SCRATCH_CANDIDATE_MASK, 0)
}

/// Checks whether `dest` begins with a valid BTI landing pad for an indirect `BR Xreg`.
fn is_valid_bti_target_for_br(dest: usize, reg: u32) -> bool {
    let first = read_u32(dest);
    if reg == 16 || reg == 17 {
        matches!(
            first,
            INSN_BTI_C | INSN_BTI_J | INSN_BTI_JC | INSN_PACIASP | INSN_PACIBSP
        )
    } else {
        matches!(first, INSN_BTI_J | INSN_BTI_JC)
    }
}

/// Relocates `count` ARM64 instructions (1 for 4-byte `B`, 2 for 8-byte `ADRP+BR`, 4 for 16-byte
/// far patch) from `patch_addr` into `tramp_addr`, appending a jump back to `patch_addr + count *
/// 4`.
///
/// Prefers direct PC-relative `B`/`BL` when destinations lie within ±128 MiB (avoiding both
/// scratch-register pressure and BTI landing-pad requirements), falling back to indirect
/// `LDR + BR[AAZ]` with BTI landing-pad verification when out of range.
fn build_original_trampoline(
    patch_addr: usize,
    count: usize,
    had_bti: bool,
    tramp_addr: usize,
) -> Result<(usize, PcMap)> {
    let stolen_bytes = count * 4;
    let resume_addr = patch_addr.wrapping_add(stolen_bytes);

    let mut insns = Vec::with_capacity(count);
    for i in 0..count {
        insns.push(read_u32(patch_addr.wrapping_add(i * 4)));
    }

    // Check for premature terminator (`RET*`, `BR*`, unconditional `B`) before `count`
    // instructions (only an error if remaining words are not padding/NOP/zeroes/BRK).
    let mut active_count = count;
    for (idx, &insn) in insns.iter().enumerate() {
        let is_early_end = is_terminator(insn) || (insn & 0xfc00_0000) == 0x1400_0000;
        if is_early_end && idx + 1 < count {
            let tail = insns.get(idx + 1..).unwrap_or(&[]);
            if tail
                .iter()
                .all(|&w| w == INSN_NOP || w == 0 || w == 0xd420_0000)
            {
                active_count = idx + 1;
                break;
            }
            return Err(Error::FunctionTooSmall {
                addr: patch_addr,
                available: (idx + 1) * 4,
                needed: stolen_bytes,
            });
        }
    }

    let exit_reg_opt = pick_exit_scratch_reg(resume_addr);
    let require_exit_reg = |pc: usize| -> Result<u32> {
        exit_reg_opt.ok_or_else(|| Error::UnsupportedInstruction {
            addr: pc,
            detail: "no provably free scratch register for aarch64 far relocation".to_owned(),
        })
    };

    let mut out: Vec<u32> = Vec::with_capacity(48);
    if had_bti {
        out.push(INSN_BTI_C);
    }

    let mut insn_word_offsets: Vec<usize> = Vec::with_capacity(active_count + 1);
    let mut internal_fixups: Vec<(usize, usize, bool)> = Vec::new();
    let pac = has_ptrauth();

    let resolve_dest = |dest: usize| -> Result<Dest> {
        if dest >= patch_addr && dest < resume_addr {
            let off = dest - patch_addr;
            if !off.is_multiple_of(4) {
                return Err(Error::UnsupportedInstruction {
                    addr: patch_addr,
                    detail: "unaligned internal branch target".to_owned(),
                });
            }
            let target_idx = off / 4;
            if target_idx < active_count {
                return Ok(Dest::Internal(target_idx));
            }
        }
        Ok(Dest::External(dest))
    };

    for (idx, &insn) in insns.iter().take(active_count).enumerate() {
        insn_word_offsets.push(out.len());
        let pc = patch_addr.wrapping_add(idx * 4);
        let cur_tramp_pc = tramp_addr.wrapping_add(out.len() * 4);

        if (insn & 0xfc00_0000) == 0x1400_0000 {
            // `B imm26`
            let dest = resolve_dest(decode_b_target(pc, insn))?;
            if let Dest::External(ext) = dest
                && let Ok(direct_b) = encode_b(cur_tramp_pc, ext)
            {
                out.push(direct_b);
            } else {
                let reg = require_exit_reg(pc)?;
                check_bti_external(had_bti, dest, reg, pc)?;
                emit_reloc_far_branch(&mut out, &mut internal_fixups, reg, dest);
            }
        } else if (insn & 0xfc00_0000) == 0x9400_0000 {
            // `BL imm26`
            let dest = resolve_dest(decode_b_target(pc, insn))?;
            if let Dest::External(ext) = dest
                && let Ok(direct_bl) = encode_bl(cur_tramp_pc, ext)
            {
                out.push(direct_bl);
            } else {
                let reg = require_exit_reg(pc)?;
                out.push(encode_ldr_lit64(reg, 12));
                out.push(encode_blr(reg, pac));
                out.push(0x1400_0003); // b +12
                emit_quad_dest(&mut out, &mut internal_fixups, dest, pac);
            }
        } else if (insn & 0xff00_0010) == 0x5400_0000 {
            // `B.cond imm19`
            let cond = insn & 0x0f;
            let dest = resolve_dest(decode_imm19_target(pc, insn))?;
            if cond >= 14 {
                if let Dest::External(ext) = dest
                    && let Ok(direct_b) = encode_b(cur_tramp_pc, ext)
                {
                    out.push(direct_b);
                } else {
                    let reg = require_exit_reg(pc)?;
                    check_bti_external(had_bti, dest, reg, pc)?;
                    emit_reloc_far_branch(&mut out, &mut internal_fixups, reg, dest);
                }
            } else {
                let inv_cond = cond ^ 1;
                if let Dest::External(ext) = dest
                    && let Ok(direct_b) = encode_b(cur_tramp_pc.wrapping_add(4), ext)
                {
                    // +0: B.(cond ^ 1) #8 (skip 4-byte `B dest`)
                    // +4: B dest
                    out.push(0x5400_0000 | (2 << 5) | inv_cond);
                    out.push(direct_b);
                } else {
                    let reg = require_exit_reg(pc)?;
                    check_bti_external(had_bti, dest, reg, pc)?;
                    out.push(0x5400_0000 | (5 << 5) | inv_cond);
                    emit_reloc_far_branch(&mut out, &mut internal_fixups, reg, dest);
                }
            }
        } else if (insn & 0x7e00_0000) == 0x3400_0000 {
            // `CBZ` / `CBNZ`
            let dest = resolve_dest(decode_imm19_target(pc, insn))?;
            if let Dest::External(ext) = dest
                && let Ok(direct_b) = encode_b(cur_tramp_pc.wrapping_add(4), ext)
            {
                let inv = ((insn ^ (1 << 24)) & !0x00ff_ffe0) | (2 << 5);
                out.push(inv);
                out.push(direct_b);
            } else {
                let reg = require_exit_reg(pc)?;
                check_bti_external(had_bti, dest, reg, pc)?;
                let inv = ((insn ^ (1 << 24)) & !0x00ff_ffe0) | (5 << 5);
                out.push(inv);
                emit_reloc_far_branch(&mut out, &mut internal_fixups, reg, dest);
            }
        } else if (insn & 0x7e00_0000) == 0x3600_0000 {
            // `TBZ` / `TBNZ`
            let dest = resolve_dest(decode_imm14_target(pc, insn))?;
            if let Dest::External(ext) = dest
                && let Ok(direct_b) = encode_b(cur_tramp_pc.wrapping_add(4), ext)
            {
                let inv = ((insn ^ (1 << 24)) & !0x0007_ffe0) | (2 << 5);
                out.push(inv);
                out.push(direct_b);
            } else {
                let reg = require_exit_reg(pc)?;
                check_bti_external(had_bti, dest, reg, pc)?;
                let inv = ((insn ^ (1 << 24)) & !0x0007_ffe0) | (5 << 5);
                out.push(inv);
                emit_reloc_far_branch(&mut out, &mut internal_fixups, reg, dest);
            }
        } else if (insn & 0x9f00_0000) == 0x1000_0000 {
            // `ADR Xd, imm21`
            let rd = insn & 0x1f;
            if rd == 31 {
                out.push(INSN_NOP);
            } else {
                let target_addr = decode_adr_target(pc, insn);
                emit_load_u64(&mut out, rd, target_addr as u64);
            }
        } else if (insn & 0x9f00_0000) == 0x9000_0000 {
            // `ADRP Xd, imm21`
            let rd = insn & 0x1f;
            if rd == 31 {
                out.push(INSN_NOP);
            } else {
                let page_addr = decode_adrp_target(pc, insn);
                emit_load_u64(&mut out, rd, page_addr as u64);
            }
        } else if (insn & 0x3b00_0000) == 0x1800_0000 {
            // `LDR (literal)` / `LDRSW (literal)` / `PRFM (literal)`
            let opc = (insn >> 30) & 0x3;
            let is_fp = ((insn >> 26) & 0x1) != 0;
            let rt = insn & 0x1f;
            let lit_addr = decode_imm19_target(pc, insn);

            if !is_fp {
                if opc == 3 || rt == 31 {
                    out.push(INSN_NOP);
                } else {
                    out.push(encode_ldr_lit64(rt, 12));
                    let load_insn = match opc {
                        0 => 0xb940_0000 | (rt << 5) | rt,
                        1 => 0xf940_0000 | (rt << 5) | rt,
                        _ => 0xb980_0000 | (rt << 5) | rt,
                    };
                    out.push(load_insn);
                    out.push(0x1400_0003); // b +12
                    emit_u64(&mut out, lit_addr as u64);
                }
            } else {
                let reg = require_exit_reg(pc)?;
                let load_insn = match opc {
                    0 => 0xbd40_0000 | (reg << 5) | rt,
                    1 => 0xfd40_0000 | (reg << 5) | rt,
                    2 => 0x3dc0_0000 | (reg << 5) | rt,
                    _ => {
                        return Err(Error::UnsupportedInstruction {
                            addr: pc,
                            detail: format!("unknown FP literal load {insn:#010x}"),
                        });
                    }
                };
                out.push(encode_ldr_lit64(reg, 12));
                out.push(load_insn);
                out.push(0x1400_0003);
                emit_u64(&mut out, lit_addr as u64);
            }
        } else {
            // Position-independent instruction (`MOV`, `STP`, `SUB SP`, `SVC`, `PACIBSP`, etc.).
            out.push(insn);
        }
    }

    insn_word_offsets.push(out.len());

    // Append jump back to `resume_addr` unless the last relocated instruction was an unconditional
    // return/branch. Prefer direct `B resume_addr` when within ±128 MiB (needs neither a scratch
    // register nor a BTI landing pad).
    let ends_unconditionally = insns
        .get(active_count.saturating_sub(1))
        .copied()
        .is_some_and(|w| is_terminator(w) || (w & 0xfc00_0000) == 0x1400_0000);
    if !ends_unconditionally {
        let exit_pc = tramp_addr.wrapping_add(out.len() * 4);
        if let Ok(direct_b) = encode_b(exit_pc, resume_addr) {
            out.push(direct_b);
        } else {
            let reg = require_exit_reg(resume_addr)?;
            // If `resume_addr` sits on a different BTI-guarded page without a landing pad, refuse.
            let ps = page_size();
            let same_page = (resume_addr & !(ps - 1)) == (patch_addr & !(ps - 1));
            if had_bti && !same_page && !is_valid_bti_target_for_br(resume_addr, reg) {
                return Err(Error::UnsupportedInstruction {
                    addr: resume_addr,
                    detail: "aarch64 indirect trampoline exit lacks BTI landing pad".to_owned(),
                });
            }
            emit_far_branch(&mut out, reg, resume_addr);
        }
    }

    // Pass 2: resolve internal branch `.quad` slots to their final trampoline addresses.
    for (quad_word_idx, target_idx, sign_target) in internal_fixups {
        let Some(&target_word_off) = insn_word_offsets.get(target_idx) else {
            return Err(Error::UnsupportedInstruction {
                addr: patch_addr,
                detail: "internal branch fixup out of bounds".to_owned(),
            });
        };
        let bare = tramp_addr.wrapping_add(target_word_off * 4);
        let resolved = if sign_target {
            sign_code_pointer(bare) as u64
        } else {
            bare as u64
        };
        if let Some(lo) = out.get_mut(quad_word_idx) {
            *lo = resolved as u32;
        }
        if let Some(hi) = out.get_mut(quad_word_idx + 1) {
            *hi = (resolved >> 32) as u32;
        }
    }

    let total_bytes = out.len() * 4;
    if total_bytes > TRAMPOLINE_SLOT_SIZE {
        return Err(Error::UnsupportedInstruction {
            addr: patch_addr,
            detail: format!("relocated aarch64 trampoline ({total_bytes} bytes) exceeded slot"),
        });
    }

    let mut pc_map = PcMap::empty();
    for (idx, &word_off) in insn_word_offsets.iter().take(active_count).enumerate() {
        pc_map.push(idx * 4, tramp_addr.wrapping_add(word_off * 4));
    }

    write_u32s(tramp_addr, &out);
    Ok((tramp_addr, pc_map))
}

/// Refuses turning a direct branch into an indirect `BR Xreg` under BTI when the destination lacks
/// a valid BTI landing pad.
fn check_bti_external(had_bti: bool, dest: Dest, reg: u32, pc: usize) -> Result<()> {
    if had_bti
        && let Dest::External(ext) = dest
        && !is_valid_bti_target_for_br(ext, reg)
    {
        return Err(Error::UnsupportedInstruction {
            addr: pc,
            detail: format!("relocated aarch64 branch target {ext:#x} lacks BTI landing pad"),
        });
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Dest {
    Internal(usize),
    External(usize),
}

fn encode_br(reg: u32, pac: bool) -> u32 {
    if pac {
        0xd61f_081f | ((reg & 0x1f) << 5) // BRAAZ Xreg
    } else {
        0xd61f_0000 | ((reg & 0x1f) << 5) // BR Xreg
    }
}

fn encode_blr(reg: u32, pac: bool) -> u32 {
    if pac {
        0xd63f_081f | ((reg & 0x1f) << 5) // BLRAAZ Xreg
    } else {
        0xd63f_0000 | ((reg & 0x1f) << 5) // BLR Xreg
    }
}

fn emit_reloc_far_branch(
    out: &mut Vec<u32>,
    fixups: &mut Vec<(usize, usize, bool)>,
    scratch_reg: u32,
    dest: Dest,
) {
    let pac = has_ptrauth();
    out.push(encode_ldr_lit64(scratch_reg, 8));
    out.push(encode_br(scratch_reg, pac));
    emit_quad_dest(out, fixups, dest, pac);
}

fn emit_quad_dest(
    out: &mut Vec<u32>,
    fixups: &mut Vec<(usize, usize, bool)>,
    dest: Dest,
    pac: bool,
) {
    match dest {
        Dest::External(addr) => {
            let val = if pac { sign_code_pointer(addr) } else { addr };
            emit_u64(out, val as u64);
        }
        Dest::Internal(idx) => {
            let slot = out.len();
            emit_u64(out, 0);
            fixups.push((slot, idx, pac));
        }
    }
}

/// Emits `LDR Xd, #8; B #12; .quad value` (16 bytes).
fn emit_load_u64(out: &mut Vec<u32>, rd: u32, value: u64) {
    out.push(encode_ldr_lit64(rd, 8));
    out.push(0x1400_0003); // b +12
    emit_u64(out, value);
}

/// Emits `LDR Xreg, #8; BR[AAZ] Xreg; .quad target` (16 bytes).
fn emit_far_branch(out: &mut Vec<u32>, reg: u32, target: usize) {
    let pac = has_ptrauth();
    out.push(encode_ldr_lit64(reg, 8));
    out.push(encode_br(reg, pac));
    let val = if pac {
        sign_code_pointer(target)
    } else {
        target
    };
    emit_u64(out, val as u64);
}

fn emit_u64(out: &mut Vec<u32>, val: u64) {
    out.push(val as u32);
    out.push((val >> 32) as u32);
}

fn encode_ldr_lit64(rt: u32, offset_bytes: i32) -> u32 {
    let imm19 = ((offset_bytes >> 2) as u32) & 0x7_ffff;
    0x5800_0000 | (imm19 << 5) | (rt & 0x1f)
}

fn encode_b(from: usize, to: usize) -> Result<u32> {
    let delta = (to as isize).wrapping_sub(from as isize);
    if delta % 4 != 0 || !(-(1 << 27)..(1 << 27)).contains(&delta) {
        return Err(Error::UnsupportedInstruction {
            addr: from,
            detail: format!("aarch64 B target {to:#x} out of ±128 MiB range"),
        });
    }
    let imm26 = ((delta >> 2) as u32) & 0x03ff_ffff;
    Ok(0x1400_0000 | imm26)
}

fn encode_bl(from: usize, to: usize) -> Result<u32> {
    let delta = (to as isize).wrapping_sub(from as isize);
    if delta % 4 != 0 || !(-(1 << 27)..(1 << 27)).contains(&delta) {
        return Err(Error::UnsupportedInstruction {
            addr: from,
            detail: format!("aarch64 BL target {to:#x} out of ±128 MiB range"),
        });
    }
    let imm26 = ((delta >> 2) as u32) & 0x03ff_ffff;
    Ok(0x9400_0000 | imm26)
}

fn encode_adrp(from: usize, rd: u32, to_page: usize) -> Result<u32> {
    let delta_pages = ((to_page & !0xfff) as isize).wrapping_sub((from & !0xfff) as isize) >> 12;
    if !(-(1isize << 20)..(1isize << 20)).contains(&delta_pages) {
        return Err(Error::UnsupportedInstruction {
            addr: from,
            detail: format!("aarch64 ADRP target {to_page:#x} out of ±4 GiB range"),
        });
    }
    let imm21 = (delta_pages as u32) & 0x1f_ffff;
    let immlo = imm21 & 0x3;
    let immhi = (imm21 >> 2) & 0x7_ffff;
    Ok(0x9000_0000 | (immlo << 29) | (immhi << 5) | (rd & 0x1f))
}

fn align_up_16(v: usize) -> usize {
    (v + 15) & !15
}

fn sign_extend(val: u32, bits: u32) -> isize {
    let shift = 64 - bits;
    (((val as u64) << shift) as i64 >> shift) as isize
}

fn decode_b_target(pc: usize, insn: u32) -> usize {
    let imm = sign_extend(insn & 0x03ff_ffff, 26) * 4;
    (pc as isize).wrapping_add(imm) as usize
}

fn decode_imm19_target(pc: usize, insn: u32) -> usize {
    let imm = sign_extend((insn >> 5) & 0x7_ffff, 19) * 4;
    (pc as isize).wrapping_add(imm) as usize
}

fn decode_imm14_target(pc: usize, insn: u32) -> usize {
    let imm = sign_extend((insn >> 5) & 0x3fff, 14) * 4;
    (pc as isize).wrapping_add(imm) as usize
}

fn decode_adr_target(pc: usize, insn: u32) -> usize {
    let immlo = (insn >> 29) & 0x3;
    let immhi = (insn >> 5) & 0x7_ffff;
    let imm = sign_extend((immhi << 2) | immlo, 21);
    (pc as isize).wrapping_add(imm) as usize
}

fn decode_adrp_target(pc: usize, insn: u32) -> usize {
    let immlo = (insn >> 29) & 0x3;
    let immhi = (insn >> 5) & 0x7_ffff;
    let imm = sign_extend((immhi << 2) | immlo, 21) << 12;
    ((pc & !0xfff) as isize).wrapping_add(imm) as usize
}

fn is_bti(insn: u32) -> bool {
    (insn & 0xffff_ff3f) == 0xd503_241f
}

/// Returns true for unconditional non-returning control-flow terminators:
/// `RET`, `RETAA`, `RETAB`, `BR`, `BRAA`, `BRAAZ`, `BRAB`, `BRABZ`.
fn is_terminator(insn: u32) -> bool {
    if (insn & 0xffff_fc1f) == 0xd65f_0000 || insn == 0xd65f_0bff || insn == 0xd65f_0fff {
        return true;
    }
    if (insn & 0xffff_fc1f) == 0xd61f_0000
        || (insn & 0xffff_fc1f) == 0xd61f_081f
        || (insn & 0xffff_fc1f) == 0xd61f_0c1f
    {
        return true;
    }
    (insn & 0xffff_fc00) == 0xd71f_0800 || (insn & 0xffff_fc00) == 0xd71f_0c00
}

fn read_u32(addr: usize) -> u32 {
    // SAFETY: `addr` is a 4-byte aligned ARM64 instruction address.
    unsafe { (addr as *const u32).read() }
}

fn write_u32s(addr: usize, words: &[u32]) {
    // SAFETY: `addr` is writable slab memory with enough capacity for `words`.
    unsafe {
        ptr::copy_nonoverlapping(words.as_ptr(), addr as *mut u32, words.len());
    }
}

fn words_to_bytes_16(words: &[u32]) -> [u8; FAR_PATCH_LEN] {
    let mut out = [0u8; FAR_PATCH_LEN];
    for (i, &w) in words.iter().take(4).enumerate() {
        if let Some(dst) = out.get_mut(i * 4..(i + 1) * 4) {
            dst.copy_from_slice(&w.to_le_bytes());
        }
    }
    out
}

fn encode_stp_sp(rt1: u32, rt2: u32, offset_bytes: u32) -> u32 {
    let imm7 = (offset_bytes / 8) & 0x7f;
    0xa900_0000 | (imm7 << 15) | ((rt2 & 0x1f) << 10) | (31 << 5) | (rt1 & 0x1f)
}

fn encode_ldp_sp(rt1: u32, rt2: u32, offset_bytes: u32) -> u32 {
    let imm7 = (offset_bytes / 8) & 0x7f;
    0xa940_0000 | (imm7 << 15) | ((rt2 & 0x1f) << 10) | (31 << 5) | (rt1 & 0x1f)
}

fn encode_stp_q_sp(qt1: u32, qt2: u32, offset_bytes: u32) -> u32 {
    let imm7 = (offset_bytes / 16) & 0x7f;
    0xad00_0000 | (imm7 << 15) | ((qt2 & 0x1f) << 10) | (31 << 5) | (qt1 & 0x1f)
}

fn encode_ldp_q_sp(qt1: u32, qt2: u32, offset_bytes: u32) -> u32 {
    let imm7 = (offset_bytes / 16) & 0x7f;
    0xad40_0000 | (imm7 << 15) | ((qt2 & 0x1f) << 10) | (31 << 5) | (qt1 & 0x1f)
}

/// Emits a stateless AAPCS64 pre-entry probe stub at `stub_addr`.
///
/// Saves integer argument/scratch registers (`x0..x9`, `x29`, `x30`) and FP/SIMD argument
/// registers (`q0..q7`), calls `invoke_probe`, restores registers (picking up any `set_arg`
/// mutations in `x0..x5`), and jumps to `original_trampoline`.
fn write_probe_stub(
    stub_addr: usize,
    had_bti: bool,
    on_hit: usize,
    user_data: usize,
    original_trampoline: usize,
) -> Result<()> {
    let pac = has_ptrauth();
    let mut out: Vec<u32> = Vec::with_capacity(52);
    if had_bti {
        out.push(INSN_BTI_JC);
    }

    // Reserve 224 bytes (16-byte aligned): 96 bytes for x0..x9,x29,x30 + 128 bytes for q0..q7.
    out.push(0xd103_83ff); // sub sp, sp, #224
    out.push(encode_stp_sp(0, 1, 0));
    out.push(encode_stp_sp(2, 3, 16));
    out.push(encode_stp_sp(4, 5, 32));
    out.push(encode_stp_sp(6, 7, 48));
    out.push(encode_stp_sp(8, 9, 64));
    out.push(encode_stp_sp(29, 30, 80));
    out.push(encode_stp_q_sp(0, 1, 96));
    out.push(encode_stp_q_sp(2, 3, 128));
    out.push(encode_stp_q_sp(4, 5, 160));
    out.push(encode_stp_q_sp(6, 7, 192));

    // x0 = sp (&mut [usize; 6]); x1 = on_hit; x2 = user_data; x16 = invoke_probe; blr[aaz] x16.
    out.push(0x9100_03e0); // mov x0, sp
    let ldr_on_hit_idx = out.len();
    out.push(0); // placeholder: ldr x1, <on_hit>
    let ldr_data_idx = out.len();
    out.push(0); // placeholder: ldr x2, <user_data>
    let ldr_invoke_idx = out.len();
    out.push(0); // placeholder: ldr x16, <invoke_probe>
    out.push(encode_blr(16, pac));

    // Restore FP/SIMD and integer registers (picking up any set_arg mutations in x0..x5).
    out.push(encode_ldp_q_sp(6, 7, 192));
    out.push(encode_ldp_q_sp(4, 5, 160));
    out.push(encode_ldp_q_sp(2, 3, 128));
    out.push(encode_ldp_q_sp(0, 1, 96));
    out.push(encode_ldp_sp(29, 30, 80));
    out.push(encode_ldp_sp(8, 9, 64));
    out.push(encode_ldp_sp(6, 7, 48));
    out.push(encode_ldp_sp(4, 5, 32));
    out.push(encode_ldp_sp(2, 3, 16));
    out.push(encode_ldp_sp(0, 1, 0));
    out.push(0x9103_83ff); // add sp, sp, #224

    // Jump to original trampoline.
    let ldr_tramp_idx = out.len();
    out.push(0); // placeholder: ldr x16, <original_trampoline>
    out.push(encode_br(16, pac));

    // Literal pool (`on_hit` already carries its native arm64e signature if applicable).
    let on_hit_lit = out.len();
    emit_u64(&mut out, on_hit as u64);
    let data_lit = out.len();
    emit_u64(&mut out, user_data as u64);
    let invoke_lit = out.len();
    emit_u64(
        &mut out,
        sign_code_pointer(invoke_probe as *const () as usize) as u64,
    );
    let tramp_lit = out.len();
    emit_u64(&mut out, sign_code_pointer(original_trampoline) as u64);

    // Patch PC-relative literal loads.
    if let Some(slot) = out.get_mut(ldr_on_hit_idx) {
        *slot = encode_ldr_lit64(1, ((on_hit_lit - ldr_on_hit_idx) * 4) as i32);
    }
    if let Some(slot) = out.get_mut(ldr_data_idx) {
        *slot = encode_ldr_lit64(2, ((data_lit - ldr_data_idx) * 4) as i32);
    }
    if let Some(slot) = out.get_mut(ldr_invoke_idx) {
        *slot = encode_ldr_lit64(16, ((invoke_lit - ldr_invoke_idx) * 4) as i32);
    }
    if let Some(slot) = out.get_mut(ldr_tramp_idx) {
        *slot = encode_ldr_lit64(16, ((tramp_lit - ldr_tramp_idx) * 4) as i32);
    }

    if out.len() * 4 > PROBE_STUB_SLOT_SIZE {
        return Err(Error::UnsupportedInstruction {
            addr: stub_addr,
            detail: "aarch64 probe stub exceeded slot size".to_owned(),
        });
    }

    write_u32s(stub_addr, &out);
    Ok(())
}
