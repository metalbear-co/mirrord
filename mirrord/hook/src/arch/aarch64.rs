use std::ptr;

use crate::{
    ProbeContext,
    error::{Error, Result},
    invoke_probe,
    memory::{CodeAllocator, PendingPatch},
};

/// Safely inside ARM64 `B imm26` ±128 MiB range.
const NEAR_RANGE_ARM64: usize = 120 * 1024 * 1024;
const FAR_PATCH_LEN: usize = 16;
const TRAMPOLINE_SLOT_SIZE: usize = 256;
const RELAY_SLOT_SIZE: usize = 20;
const PROBE_STUB_SLOT_SIZE: usize = 160;

const INSN_NOP: u32 = 0xd503_201f;
const INSN_BTI_C: u32 = 0xd503_245f;

/// Resolves single-instruction unconditional branch thunks (`B target`) when needed.
///
/// Leaving `B target` unfollowed works when near-allocation succeeds (4-byte `B` replaces 4-byte
/// `B`), so we only follow pure `B` thunks if they are followed by non-executable/terminator
/// instructions (or just leave `resolve_target` minimal and follow on far-patch fallback).
pub(crate) fn resolve_target(addr: usize) -> usize {
    addr
}

/// Prepares a replacement hook at `target`, returning `(original_trampoline_addr, pending_patch)`.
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

    // Prefer a 4-byte near `B rel26` to a relay stub within ±120 MiB: only 1 instruction is
    // overwritten, which works even on tiny functions.
    let near_alloc = if build_trampoline {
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

    if let Some((trampoline_slot, relay_addr)) = near_alloc {
        let original = if let Some(tramp_addr) = trampoline_slot {
            build_original_trampoline(patch_addr, 1, had_bti, tramp_addr)?
        } else {
            0
        };

        // Write relay: optional `BTI c`, then `LDR x16, #8; BR x16; .quad replacement`.
        let mut relay = Vec::with_capacity(5);
        if had_bti {
            relay.push(INSN_BTI_C);
        }
        emit_far_branch(&mut relay, 16, replacement);
        write_u32s(relay_addr, &relay);

        let b_insn = encode_b(patch_addr, relay_addr)?;
        return Ok((
            original,
            PendingPatch::new(patch_addr, &b_insn.to_le_bytes()),
        ));
    }

    // Far fallback (standard for macOS arm64 dyld shared cache where ±128 MiB has no free gaps):
    // 16-byte `LDR x16, #8; BR x16; .quad replacement` directly at `patch_addr`.
    // If `patch_addr` is a 1-instruction `B` thunk or 3-instruction dyld stub, follow it first.
    let effective_patch = follow_short_thunk(patch_addr);
    let effective_bti = if effective_patch != patch_addr {
        is_bti(read_u32(effective_patch))
    } else {
        had_bti
    };
    let effective_patch = if effective_patch != patch_addr && effective_bti {
        effective_patch.wrapping_add(4)
    } else {
        effective_patch
    };

    let original = if build_trampoline {
        let tramp_addr = allocator.alloc_any(TRAMPOLINE_SLOT_SIZE, 16)?;
        build_original_trampoline(effective_patch, 4, effective_bti, tramp_addr)?
    } else {
        0
    };

    let mut patch_words = Vec::with_capacity(4);
    emit_far_branch(&mut patch_words, 16, replacement);
    let patch_bytes = words_to_bytes_16(&patch_words);
    Ok((original, PendingPatch::new(effective_patch, &patch_bytes)))
}

/// Prepares a stateless pre-entry probe at `target`.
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

    let total_size = TRAMPOLINE_SLOT_SIZE + PROBE_STUB_SLOT_SIZE;
    if let Some(base) = allocator.alloc_near(patch_addr, NEAR_RANGE_ARM64, total_size, 16) {
        let tramp_addr = base;
        let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
        let original = build_original_trampoline(patch_addr, 1, had_bti, tramp_addr)?;
        write_probe_stub(stub_addr, had_bti, on_hit as usize, user_data, original)?;
        let b_insn = encode_b(patch_addr, stub_addr)?;
        return Ok(PendingPatch::new(patch_addr, &b_insn.to_le_bytes()));
    }

    let effective_patch = follow_short_thunk(patch_addr);
    let effective_bti = if effective_patch != patch_addr {
        is_bti(read_u32(effective_patch))
    } else {
        had_bti
    };
    let effective_patch = if effective_patch != patch_addr && effective_bti {
        effective_patch.wrapping_add(4)
    } else {
        effective_patch
    };

    let base = allocator.alloc_any(total_size, 16)?;
    let tramp_addr = base;
    let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
    let original = build_original_trampoline(effective_patch, 4, effective_bti, tramp_addr)?;
    write_probe_stub(
        stub_addr,
        effective_bti,
        on_hit as usize,
        user_data,
        original,
    )?;

    let mut patch_words = Vec::with_capacity(4);
    emit_far_branch(&mut patch_words, 16, stub_addr);
    let patch_bytes = words_to_bytes_16(&patch_words);
    Ok(PendingPatch::new(effective_patch, &patch_bytes))
}

fn follow_short_thunk(mut addr: usize) -> usize {
    for _ in 0..4 {
        let insn0 = read_u32(addr);
        // Unconditional `B imm26` thunk at function entry: follow if immediately followed by
        // terminator/padding or another function's entry (e.g., 4-byte tail-call wrapper).
        if (insn0 & 0xfc00_0000) == 0x1400_0000 {
            let next = decode_b_target(addr, insn0);
            if next != addr {
                addr = next;
                continue;
            }
        }
        // macOS 12-byte dyld stub: `ADRP x16, page; LDR x16, [x16, #off]; BR x16` or `ADD` + `BR`.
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

    // i0: ADRP X16/X17, page
    if (i0 & 0x9f00_0000) != 0x9000_0000 {
        return None;
    }
    let reg = i0 & 0x1f;
    if reg != 16 && reg != 17 {
        return None;
    }
    let page = decode_adrp_target(addr, i0);

    // i2: BR X16/X17
    if i2 != (0xd61f_0000 | (reg << 5)) {
        return None;
    }

    // i1: LDR Xreg, [Xreg, #imm12*8]
    if (i1 & 0xffc0_03ff) == (0xf940_0000 | (reg << 5) | reg) {
        let imm12 = ((i1 >> 10) & 0xfff) as usize;
        let slot = page.wrapping_add(imm12 * 8);
        // SAFETY: `slot` is an eagerly-bound dyld stub GOT entry.
        let target = unsafe { (slot as *const usize).read() };
        return Some(target);
    }

    // i1: ADD Xreg, Xreg, #imm12
    if (i1 & 0xffc0_03ff) == (0x9100_0000 | (reg << 5) | reg) {
        let imm12 = ((i1 >> 10) & 0xfff) as usize;
        return Some(page.wrapping_add(imm12));
    }

    None
}

/// Relocates `count` ARM64 instructions (1 for 4-byte near patch, 4 for 16-byte far patch) from
/// `patch_addr` into `tramp_addr`, appending a jump back to `patch_addr + count * 4`.
///
/// Uses a two-pass fixup for any branch whose target lies inside `[patch_addr, patch_addr +
/// count * 4)`.
fn build_original_trampoline(
    patch_addr: usize,
    count: usize,
    had_bti: bool,
    tramp_addr: usize,
) -> Result<usize> {
    let stolen_bytes = count * 4;
    let resume_addr = patch_addr.wrapping_add(stolen_bytes);

    let mut insns = Vec::with_capacity(count);
    for i in 0..count {
        insns.push(read_u32(patch_addr.wrapping_add(i * 4)));
    }

    // Check for premature `RET`/`RETAA`/`RETAB` before `count` instructions (only an error if
    // remaining words are not padding/NOP/zeroes).
    let mut active_count = count;
    for (idx, &insn) in insns.iter().enumerate() {
        if is_ret(insn) && idx + 1 < count {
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

    let mut out: Vec<u32> = Vec::with_capacity(48);
    if had_bti {
        out.push(INSN_BTI_C);
    }

    // Track starting word index in `out` for each stolen instruction so intra-prologue branches
    // can be patched in pass 2.
    let mut insn_word_offsets: Vec<usize> = Vec::with_capacity(active_count + 1);
    // (word index of the placeholder `.quad` low word in `out`, target instruction index in `0..=active_count`)
    let mut internal_fixups: Vec<(usize, usize)> = Vec::new();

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

        if (insn & 0xfc00_0000) == 0x1400_0000 {
            // `B imm26`
            let dest = resolve_dest(decode_b_target(pc, insn))?;
            emit_reloc_far_branch(&mut out, &mut internal_fixups, 17, dest);
        } else if (insn & 0xfc00_0000) == 0x9400_0000 {
            // `BL imm26`
            let dest = resolve_dest(decode_b_target(pc, insn))?;
            // +0: LDR x17, #12
            // +4: BLR x17
            // +8: B #12 (skips 8-byte literal)
            // +12: .quad dest
            out.push(encode_ldr_lit64(17, 12));
            out.push(0xd63f_0000 | (17 << 5)); // blr x17
            out.push(0x1400_0003); // b +12
            emit_quad_dest(&mut out, &mut internal_fixups, dest);
        } else if (insn & 0xff00_0010) == 0x5400_0000 {
            // `B.cond imm19`
            let cond = insn & 0x0f;
            let dest = resolve_dest(decode_imm19_target(pc, insn))?;
            if cond >= 14 {
                // AL / NV: unconditional.
                emit_reloc_far_branch(&mut out, &mut internal_fixups, 17, dest);
            } else {
                // +0: B.(cond ^ 1) #20 (skip 16-byte far branch if condition NOT met)
                // +4..+20: LDR x17, #8; BR x17; .quad dest
                let inv_cond = cond ^ 1;
                out.push(0x5400_0000 | (5 << 5) | inv_cond);
                emit_reloc_far_branch(&mut out, &mut internal_fixups, 17, dest);
            }
        } else if (insn & 0x7e00_0000) == 0x3400_0000 {
            // `CBZ` / `CBNZ`
            let dest = resolve_dest(decode_imm19_target(pc, insn))?;
            // Invert bit 24 (CBZ <-> CBNZ) with imm19 = +5 (+20 bytes).
            let inv = ((insn ^ (1 << 24)) & !0x00ff_ffe0) | (5 << 5);
            out.push(inv);
            emit_reloc_far_branch(&mut out, &mut internal_fixups, 17, dest);
        } else if (insn & 0x7e00_0000) == 0x3600_0000 {
            // `TBZ` / `TBNZ`
            let dest = resolve_dest(decode_imm14_target(pc, insn))?;
            // Invert bit 24 (TBZ <-> TBNZ) with imm14 = +5 (+20 bytes).
            let inv = ((insn ^ (1 << 24)) & !0x0007_ffe0) | (5 << 5);
            out.push(inv);
            emit_reloc_far_branch(&mut out, &mut internal_fixups, 17, dest);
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
                    // PRFM or load into XZR/WZR.
                    out.push(INSN_NOP);
                } else {
                    // +0: LDR Xt, #12 (loads `lit_addr` into Xt)
                    // +4: LDR Wt/Xt/LDRSW Xt, [Xt, #0]
                    // +8: B #12
                    // +12: .quad lit_addr
                    out.push(encode_ldr_lit64(rt, 12));
                    let load_insn = match opc {
                        0 => 0xb940_0000 | (rt << 5) | rt, // ldr Wt, [Xt]
                        1 => 0xf940_0000 | (rt << 5) | rt, // ldr Xt, [Xt]
                        _ => 0xb980_0000 | (rt << 5) | rt, // ldrsw Xt, [Xt]
                    };
                    out.push(load_insn);
                    out.push(0x1400_0003); // b +12
                    emit_u64(&mut out, lit_addr as u64);
                }
            } else {
                // SIMD/FP literal load using x17 as address register.
                let load_insn = match opc {
                    0 => 0xbd40_0000 | (17 << 5) | rt, // ldr St, [x17]
                    1 => 0xfd40_0000 | (17 << 5) | rt, // ldr Dt, [x17]
                    2 => 0x3dc0_0000 | (17 << 5) | rt, // ldr Qt, [x17]
                    _ => {
                        return Err(Error::UnsupportedInstruction {
                            addr: pc,
                            detail: format!("unknown FP literal load {insn:#010x}"),
                        });
                    }
                };
                out.push(encode_ldr_lit64(17, 12));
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
    // return/branch.
    let ends_unconditionally = insns
        .get(active_count.saturating_sub(1))
        .copied()
        .is_some_and(|w| is_ret(w) || (w & 0xfc00_0000) == 0x1400_0000);
    if !ends_unconditionally {
        emit_far_branch(&mut out, 17, resume_addr);
    }

    // Pass 2: resolve internal branch `.quad` slots to their final trampoline addresses.
    for (quad_word_idx, target_idx) in internal_fixups {
        let Some(&target_word_off) = insn_word_offsets.get(target_idx) else {
            return Err(Error::UnsupportedInstruction {
                addr: patch_addr,
                detail: "internal branch fixup out of bounds".to_owned(),
            });
        };
        let resolved = (tramp_addr.wrapping_add(target_word_off * 4)) as u64;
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

    write_u32s(tramp_addr, &out);
    Ok(tramp_addr)
}

#[derive(Clone, Copy)]
enum Dest {
    Internal(usize),
    External(usize),
}

fn emit_reloc_far_branch(
    out: &mut Vec<u32>,
    fixups: &mut Vec<(usize, usize)>,
    scratch_reg: u32,
    dest: Dest,
) {
    out.push(encode_ldr_lit64(scratch_reg, 8));
    out.push(0xd61f_0000 | ((scratch_reg & 0x1f) << 5));
    emit_quad_dest(out, fixups, dest);
}

fn emit_quad_dest(out: &mut Vec<u32>, fixups: &mut Vec<(usize, usize)>, dest: Dest) {
    match dest {
        Dest::External(addr) => emit_u64(out, addr as u64),
        Dest::Internal(idx) => {
            let slot = out.len();
            emit_u64(out, 0);
            fixups.push((slot, idx));
        }
    }
}

/// Emits `LDR Xd, #8; B #12; .quad value` (16 bytes).
fn emit_load_u64(out: &mut Vec<u32>, rd: u32, value: u64) {
    out.push(encode_ldr_lit64(rd, 8));
    out.push(0x1400_0003); // b +12
    emit_u64(out, value);
}

/// Emits `LDR Xreg, #8; BR Xreg; .quad target` (16 bytes).
fn emit_far_branch(out: &mut Vec<u32>, reg: u32, target: usize) {
    out.push(encode_ldr_lit64(reg, 8));
    out.push(0xd61f_0000 | ((reg & 0x1f) << 5));
    emit_u64(out, target as u64);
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

fn is_ret(insn: u32) -> bool {
    // RET (any Xn), RETAA, RETAB.
    (insn & 0xffff_fc1f) == 0xd65f_0000 || insn == 0xd65f_0bff || insn == 0xd65f_0fff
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

/// Emits a stateless AAPCS64 pre-entry probe stub at `stub_addr`.
fn write_probe_stub(
    stub_addr: usize,
    had_bti: bool,
    on_hit: usize,
    user_data: usize,
    original_trampoline: usize,
) -> Result<()> {
    let mut out: Vec<u32> = Vec::with_capacity(36);
    if had_bti {
        out.push(INSN_BTI_C);
    }

    // Reserve 96 bytes (16-byte aligned) on stack and save x0..x9, x29, x30.
    out.push(0xd101_83ff); // sub sp, sp, #96
    out.push(encode_stp_sp(0, 1, 0));
    out.push(encode_stp_sp(2, 3, 16));
    out.push(encode_stp_sp(4, 5, 32));
    out.push(encode_stp_sp(6, 7, 48));
    out.push(encode_stp_sp(8, 9, 64));
    out.push(encode_stp_sp(29, 30, 80));

    // x0 = sp (&mut [usize; 6]); x1 = on_hit; x2 = user_data; x16 = invoke_probe; blr x16.
    out.push(0x9100_03e0); // mov x0, sp
    let ldr_on_hit_idx = out.len();
    out.push(0); // placeholder: ldr x1, <on_hit>
    let ldr_data_idx = out.len();
    out.push(0); // placeholder: ldr x2, <user_data>
    let ldr_invoke_idx = out.len();
    out.push(0); // placeholder: ldr x16, <invoke_probe>
    out.push(0xd63f_0000 | (16 << 5)); // blr x16

    // Restore registers (picking up any set_arg mutations in x0..x5).
    out.push(encode_ldp_sp(29, 30, 80));
    out.push(encode_ldp_sp(8, 9, 64));
    out.push(encode_ldp_sp(6, 7, 48));
    out.push(encode_ldp_sp(4, 5, 32));
    out.push(encode_ldp_sp(2, 3, 16));
    out.push(encode_ldp_sp(0, 1, 0));
    out.push(0x9101_83ff); // add sp, sp, #96

    // Jump to original trampoline.
    let ldr_tramp_idx = out.len();
    out.push(0); // placeholder: ldr x16, <original_trampoline>
    out.push(0xd61f_0000 | (16 << 5)); // br x16

    // Literal pool.
    let on_hit_lit = out.len();
    emit_u64(&mut out, on_hit as u64);
    let data_lit = out.len();
    emit_u64(&mut out, user_data as u64);
    let invoke_lit = out.len();
    emit_u64(&mut out, invoke_probe as *const () as usize as u64);
    let tramp_lit = out.len();
    emit_u64(&mut out, original_trampoline as u64);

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
