use std::{collections::HashSet, ptr};

use iced_x86::{
    BlockEncoder, BlockEncoderOptions, Code, Decoder, DecoderOptions, FlowControl, Instruction,
    InstructionBlock, InstructionInfoFactory, OpKind, Register,
};

use crate::{
    ProbeContext,
    error::{Error, Result},
    invoke_probe,
    memory::{CodeAllocator, MAX_PATCH_LEN, PcMap, PendingPatch, page_size},
};

/// Safely inside signed `i32` ±2 GiB range for `JMP rel32` and RIP-relative displacements.
const NEAR_RANGE_X64: usize = 0x7000_0000;
const NEAR_JMP_LEN: usize = 5;
const FAR_JMP_LEN: usize = 14;
const ENDBR64: [u8; 4] = [0xf3, 0x0f, 0x1e, 0xfa];
const TRAMPOLINE_SLOT_SIZE: usize = 384;
const RELAY_SLOT_SIZE: usize = 16;
const PROBE_STUB_SLOT_SIZE: usize = 320;
/// Maximum bytes scanned past the prologue for backward branches into the stolen bytes.
const MAX_REACHABILITY_SCAN_BYTES: usize = 1024;

/// Identity on x86_64 (no pointer authentication bits).
#[inline]
pub(crate) fn strip_code_pointer(addr: usize) -> usize {
    addr
}

/// Identity on x86_64 (no pointer authentication bits).
#[inline]
pub(crate) fn sign_code_pointer(addr: usize) -> usize {
    addr
}

/// Returns the number of bytes from `addr` to the end of its OS page (at least 1).
#[inline]
fn bytes_left_in_page(addr: usize) -> usize {
    let ps = page_size();
    let page_end = (addr & !(ps - 1)).saturating_add(ps);
    page_end.saturating_sub(addr).max(1)
}

/// Follows direct relative jump thunks (`jmp rel8`, `jmp rel32`) at function entry.
///
/// Indirect `jmp [rip + disp32]` / `jmp [disp32]` stubs (lazy PLT entries and gVisor's `ff 24 25`
/// patched syscalls) are intentionally left unfollowed.
pub(crate) fn resolve_target(mut addr: usize) -> usize {
    for _ in 0..4 {
        // Clamp read to the current OS page so we never fault reading into an unmapped guard page
        // after a short function near a page boundary.
        let avail = bytes_left_in_page(addr).min(16);
        let mut buf = [0u8; 16];
        // SAFETY: `[addr, addr + avail)` lies within `addr`'s mapped code page.
        unsafe {
            ptr::copy_nonoverlapping(addr as *const u8, buf.as_mut_ptr(), avail);
        }
        let Some(head) = buf.get(..avail) else {
            break;
        };
        let skip = if head.starts_with(&ENDBR64) { 4 } else { 0 };
        let Some(slice) = head.get(skip..) else {
            break;
        };
        if slice.is_empty() {
            break;
        }
        let ip = addr.wrapping_add(skip) as u64;
        let mut decoder = Decoder::with_ip(64, slice, ip, DecoderOptions::NONE);
        let insn = decoder.decode();
        if !insn.is_invalid() && matches!(insn.code(), Code::Jmp_rel8_64 | Code::Jmp_rel32_64) {
            let next = insn.near_branch_target() as usize;
            if next != addr && next != 0 {
                addr = next;
                continue;
            }
        }
        break;
    }
    addr
}

/// Prepares a replacement hook at `target`, returning `(original_trampoline_addr, pending_patch)`.
pub(crate) fn prepare_replace(
    allocator: &mut CodeAllocator,
    target: usize,
    replacement: usize,
    build_trampoline: bool,
) -> Result<(usize, PendingPatch)> {
    let had_endbr64 = starts_with_endbr64(target);
    let patch_addr = if had_endbr64 {
        target.wrapping_add(ENDBR64.len())
    } else {
        target
    };

    // Prefer a near slab within ±1.75 GiB so we only overwrite 5 bytes at `patch_addr` AND all
    // relocated RIP-relative instructions stay within ±2 GiB.
    let near_alloc = if build_trampoline {
        allocator
            .alloc_near(
                patch_addr,
                NEAR_RANGE_X64,
                TRAMPOLINE_SLOT_SIZE + RELAY_SLOT_SIZE,
                16,
            )
            .map(|base| (Some(base), base.wrapping_add(TRAMPOLINE_SLOT_SIZE)))
    } else {
        allocator
            .alloc_near(patch_addr, NEAR_RANGE_X64, RELAY_SLOT_SIZE, 16)
            .map(|relay| (None, relay))
    };

    if let Some((trampoline_slot, relay_addr)) = near_alloc {
        let (original, stolen_len, pc_map) = if let Some(tramp_addr) = trampoline_slot {
            build_original_trampoline(patch_addr, NEAR_JMP_LEN, had_endbr64, tramp_addr)?
        } else {
            (0, NEAR_JMP_LEN, PcMap::empty())
        };

        // Write 14-byte far jump relay -> `replacement`.
        let mut relay_bytes = [0u8; FAR_JMP_LEN];
        encode_far_jmp(replacement, &mut relay_bytes);
        // SAFETY: `relay_addr` is freshly allocated writable slab memory.
        unsafe {
            ptr::copy_nonoverlapping(relay_bytes.as_ptr(), relay_addr as *mut u8, FAR_JMP_LEN);
        }

        let jmp_bytes = encode_near_jmp(patch_addr, relay_addr)?;
        return Ok((
            original,
            make_padded_patch(patch_addr, &jmp_bytes, stolen_len, pc_map),
        ));
    }

    // Far fallback: 14-byte indirect jump directly at `patch_addr`.
    let (original, stolen_len, pc_map) = if build_trampoline {
        let tramp_addr = allocator.alloc_any(TRAMPOLINE_SLOT_SIZE, 16)?;
        build_original_trampoline(patch_addr, FAR_JMP_LEN, had_endbr64, tramp_addr)?
    } else {
        (0, FAR_JMP_LEN, PcMap::empty())
    };

    let mut patch_bytes = [0u8; FAR_JMP_LEN];
    encode_far_jmp(replacement, &mut patch_bytes);
    Ok((
        original,
        make_padded_patch(patch_addr, &patch_bytes, stolen_len, pc_map),
    ))
}

/// Prepares a stateless pre-entry probe at `target`.
pub(crate) fn prepare_probe(
    allocator: &mut CodeAllocator,
    target: usize,
    on_hit: fn(&ProbeContext, *mut libc::c_void),
    user_data: usize,
) -> Result<PendingPatch> {
    let had_endbr64 = starts_with_endbr64(target);
    let patch_addr = if had_endbr64 {
        target.wrapping_add(ENDBR64.len())
    } else {
        target
    };

    let total_size = TRAMPOLINE_SLOT_SIZE + PROBE_STUB_SLOT_SIZE;
    if let Some(base) = allocator.alloc_near(patch_addr, NEAR_RANGE_X64, total_size, 16) {
        let tramp_addr = base;
        let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
        let (original, stolen_len, pc_map) =
            build_original_trampoline(patch_addr, NEAR_JMP_LEN, had_endbr64, tramp_addr)?;
        write_probe_stub(stub_addr, had_endbr64, on_hit as usize, user_data, original)?;
        let jmp_bytes = encode_near_jmp(patch_addr, stub_addr)?;
        return Ok(make_padded_patch(
            patch_addr, &jmp_bytes, stolen_len, pc_map,
        ));
    }

    let base = allocator.alloc_any(total_size, 16)?;
    let tramp_addr = base;
    let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
    let (original, stolen_len, pc_map) =
        build_original_trampoline(patch_addr, FAR_JMP_LEN, had_endbr64, tramp_addr)?;
    write_probe_stub(stub_addr, had_endbr64, on_hit as usize, user_data, original)?;
    let mut patch_bytes = [0u8; FAR_JMP_LEN];
    encode_far_jmp(stub_addr, &mut patch_bytes);
    Ok(make_padded_patch(
        patch_addr,
        &patch_bytes,
        stolen_len,
        pc_map,
    ))
}

fn starts_with_endbr64(target: usize) -> bool {
    if bytes_left_in_page(target) < ENDBR64.len() {
        return false;
    }
    let mut head = [0u8; 4];
    // SAFETY: `[target, target + 4)` lies within `target`'s mapped code page.
    unsafe {
        ptr::copy_nonoverlapping(target as *const u8, head.as_mut_ptr(), head.len());
    }
    head == ENDBR64
}

/// NOP-pads any trailing overwritten instruction bytes in `[patch.len() .. stolen_len]` so
/// disassemblers and debuggers see clean instructions after the redirect.
fn make_padded_patch(addr: usize, patch: &[u8], stolen_len: usize, pc_map: PcMap) -> PendingPatch {
    let total_len = stolen_len.max(patch.len()).min(MAX_PATCH_LEN);
    let mut buf = [0x90u8; MAX_PATCH_LEN];
    if let Some(dst) = buf.get_mut(..patch.len()) {
        dst.copy_from_slice(patch);
    }
    PendingPatch::with_pc_map(addr, buf.get(..total_len).unwrap_or(patch), pc_map)
}

fn build_original_trampoline(
    patch_addr: usize,
    patch_len: usize,
    had_endbr64: bool,
    tramp_addr: usize,
) -> Result<(usize, usize, PcMap)> {
    // Decode instruction-by-instruction without unconditionally reading past the end of the
    // current OS page. Only read across a page boundary if the instruction stream itself reaches
    // it before `patch_len` bytes are collected.
    let mut stolen: Vec<Instruction> = Vec::new();
    let mut stolen_len: usize = 0;
    let mut terminated = false;

    while stolen_len < patch_len {
        let cur_addr = patch_addr.wrapping_add(stolen_len);
        // Max x86_64 instruction length is 15 bytes.
        let chunk_len = bytes_left_in_page(cur_addr).min(15);
        let mut buf = [0u8; 15];
        // SAFETY: `[cur_addr, cur_addr + chunk_len)` lies within `cur_addr`'s mapped code page.
        unsafe {
            ptr::copy_nonoverlapping(cur_addr as *const u8, buf.as_mut_ptr(), chunk_len);
        }
        let slice = buf.get(..chunk_len).unwrap_or(&[]);
        let mut decoder = Decoder::with_ip(64, slice, cur_addr as u64, DecoderOptions::NONE);
        let insn = decoder.decode();
        let insn = if insn.is_invalid() && chunk_len < 15 {
            // Instruction straddles the page boundary into the next code page of the function.
            let mut full = [0u8; 15];
            // SAFETY: function prologue continues onto the adjacent mapped code page.
            unsafe {
                ptr::copy_nonoverlapping(cur_addr as *const u8, full.as_mut_ptr(), full.len());
            }
            let mut full_dec = Decoder::with_ip(64, &full, cur_addr as u64, DecoderOptions::NONE);
            full_dec.decode()
        } else {
            insn
        };

        if insn.is_invalid() {
            return Err(Error::UnsupportedInstruction {
                addr: cur_addr,
                detail: "invalid x86_64 instruction in prologue".to_owned(),
            });
        }
        stolen_len = stolen_len.saturating_add(insn.len());
        let flow = insn.flow_control();
        stolen.push(insn);

        if is_terminator_flow(flow) {
            terminated = true;
            break;
        }
    }

    if stolen_len < patch_len {
        let pad_len = patch_len - stolen_len;
        let pad_addr = patch_addr.wrapping_add(stolen_len);
        if bytes_left_in_page(pad_addr) < pad_len {
            return Err(Error::FunctionTooSmall {
                addr: patch_addr,
                available: stolen_len,
                needed: patch_len,
            });
        }
        let mut pad_buf = [0u8; FAR_JMP_LEN];
        // SAFETY: `[pad_addr, pad_addr + pad_len)` lies within the same mapped code page.
        unsafe {
            ptr::copy_nonoverlapping(pad_addr as *const u8, pad_buf.as_mut_ptr(), pad_len);
        }
        if !is_padding(pad_buf.get(..pad_len).unwrap_or(&[])) {
            return Err(Error::FunctionTooSmall {
                addr: patch_addr,
                available: stolen_len,
                needed: patch_len,
            });
        }
    }

    // Refuse if reachable code later in the function jumps back into `(patch_addr, patch_addr +
    // stolen_len)`, which would land inside our redirect patch.
    check_backward_branches(patch_addr, stolen_len, &stolen, terminated)?;

    let resume_addr = patch_addr.wrapping_add(stolen_len);
    let prefix_len = if had_endbr64 { ENDBR64.len() } else { 0 };
    let code_start = tramp_addr.wrapping_add(prefix_len);

    // `BlockEncoder::encode` does NOT fail when a `call`/`jcc`/`jmp` target is out of `rel32`
    // range — it silently rewrites it as an indirect branch and appends `0xCC` + an 8-byte pointer
    // table after the last instruction, which a falling-through trampoline would execute into.
    // Route directly to `encode_far_instructions` whenever any branch or RIP-relative operand is
    // outside ±1.75 GiB or a short-only branch (`LOOP*`/`JRCXZ`) leaves the stolen block.
    let (code_buffer, pc_map) = if needs_far_relocation(&stolen, patch_addr, stolen_len, code_start)
    {
        encode_far_instructions(&stolen, patch_addr, stolen_len, code_start)?
    } else {
        let block = InstructionBlock::new(&stolen, code_start as u64);
        match BlockEncoder::encode(
            64,
            block,
            BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
        ) {
            Ok(encoded) => {
                let mut pc_map = PcMap::empty();
                for (insn, &new_off) in stolen.iter().zip(encoded.new_instruction_offsets.iter()) {
                    if new_off != u32::MAX {
                        let orig_off = (insn.ip() as usize).saturating_sub(patch_addr);
                        pc_map.push(orig_off, code_start.wrapping_add(new_off as usize));
                    }
                }
                (encoded.code_buffer, pc_map)
            }
            Err(_) => encode_far_instructions(&stolen, patch_addr, stolen_len, code_start)?,
        }
    };

    let epilogue_len = if terminated { 0 } else { FAR_JMP_LEN };
    let total_len = prefix_len
        .saturating_add(code_buffer.len())
        .saturating_add(epilogue_len);
    if total_len > TRAMPOLINE_SLOT_SIZE {
        return Err(Error::UnsupportedInstruction {
            addr: patch_addr,
            detail: format!("relocated trampoline ({total_len} bytes) exceeded slot"),
        });
    }

    // SAFETY: `tramp_addr` has `TRAMPOLINE_SLOT_SIZE` writable bytes.
    unsafe {
        let mut cursor = tramp_addr as *mut u8;
        if had_endbr64 {
            ptr::copy_nonoverlapping(ENDBR64.as_ptr(), cursor, ENDBR64.len());
            cursor = cursor.add(ENDBR64.len());
        }
        ptr::copy_nonoverlapping(code_buffer.as_ptr(), cursor, code_buffer.len());
        cursor = cursor.add(code_buffer.len());

        if !terminated {
            let mut jmp_back = [0u8; FAR_JMP_LEN];
            encode_far_jmp(resume_addr, &mut jmp_back);
            ptr::copy_nonoverlapping(jmp_back.as_ptr(), cursor, FAR_JMP_LEN);
        }
    }

    Ok((tramp_addr, stolen_len, pc_map))
}

/// Scans reachable instructions past `[patch_addr, patch_addr + stolen_len)` within the same OS
/// page (up to `MAX_REACHABILITY_SCAN_BYTES`) and returns `Error::FunctionTooSmall` if any branch
/// lands inside `(patch_addr, patch_addr + stolen_len)`.
fn check_backward_branches(
    patch_addr: usize,
    stolen_len: usize,
    stolen: &[Instruction],
    entry_terminated: bool,
) -> Result<()> {
    let block_end = patch_addr.wrapping_add(stolen_len);
    let ps = page_size();
    let page_start = patch_addr & !(ps - 1);
    let page_end = page_start.saturating_add(ps);

    let mut visited: HashSet<usize> = HashSet::new();
    let mut worklist: Vec<usize> = Vec::new();

    for &insn in stolen {
        if matches!(
            insn.flow_control(),
            FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch
        ) && insn.op0_kind() == OpKind::NearBranch64
        {
            let target = insn.near_branch_target() as usize;
            if target >= block_end && visited.insert(target) {
                worklist.push(target);
            }
        }
    }

    if !entry_terminated && visited.insert(block_end) {
        worklist.push(block_end);
    }

    let mut budget = MAX_REACHABILITY_SCAN_BYTES;
    while let Some(mut cur) = worklist.pop() {
        while budget > 0 && cur >= page_start && cur < page_end {
            let avail = (page_end - cur).min(15);
            let mut buf = [0u8; 15];
            // SAFETY: `[cur, cur + avail)` lies within `patch_addr`'s mapped code page.
            unsafe {
                ptr::copy_nonoverlapping(cur as *const u8, buf.as_mut_ptr(), avail);
            }
            let mut decoder = Decoder::with_ip(
                64,
                buf.get(..avail).unwrap_or(&[]),
                cur as u64,
                DecoderOptions::NONE,
            );
            let insn = decoder.decode();
            if insn.is_invalid() || insn.len() == 0 {
                break;
            }
            budget = budget.saturating_sub(insn.len());

            match insn.flow_control() {
                FlowControl::UnconditionalBranch => {
                    if insn.op0_kind() == OpKind::NearBranch64 {
                        let target = insn.near_branch_target() as usize;
                        if target > patch_addr && target < block_end {
                            return Err(Error::FunctionTooSmall {
                                addr: patch_addr,
                                available: target - patch_addr,
                                needed: stolen_len,
                            });
                        }
                        if target >= block_end && visited.insert(target) {
                            worklist.push(target);
                        }
                    }
                    break;
                }
                FlowControl::ConditionalBranch => {
                    if insn.op0_kind() == OpKind::NearBranch64 {
                        let target = insn.near_branch_target() as usize;
                        if target > patch_addr && target < block_end {
                            return Err(Error::FunctionTooSmall {
                                addr: patch_addr,
                                available: target - patch_addr,
                                needed: stolen_len,
                            });
                        }
                        if target >= block_end && visited.insert(target) {
                            worklist.push(target);
                        }
                    }
                }
                FlowControl::Return | FlowControl::IndirectBranch | FlowControl::Exception => {
                    break;
                }
                _ => {}
            }

            cur = cur.wrapping_add(insn.len());
        }
        if budget == 0 {
            break;
        }
    }

    Ok(())
}

/// Returns true if any stolen instruction cannot be safely encoded directly by `BlockEncoder`
/// without appending indirect-branch pointer tables or failing out-of-range checks.
fn needs_far_relocation(
    stolen: &[Instruction],
    patch_addr: usize,
    stolen_len: usize,
    code_start: usize,
) -> bool {
    let block_end = patch_addr.wrapping_add(stolen_len);
    for &insn in stolen {
        if insn.op0_kind() == OpKind::NearBranch64 {
            let target = insn.near_branch_target() as usize;
            let is_internal = target >= patch_addr && target < block_end;
            if !is_internal
                && (is_short_only_branch(insn.code())
                    || target.abs_diff(code_start) > NEAR_RANGE_X64)
            {
                return true;
            }
        }
        if insn.is_ip_rel_memory_operand() {
            let target = insn.ip_rel_memory_address() as usize;
            if target.abs_diff(code_start) > NEAR_RANGE_X64 {
                return true;
            }
        }
    }
    false
}

fn is_short_only_branch(code: Code) -> bool {
    matches!(
        code,
        Code::Loop_rel8_64_RCX
            | Code::Loope_rel8_64_RCX
            | Code::Loopne_rel8_64_RCX
            | Code::Loop_rel8_64_ECX
            | Code::Loope_rel8_64_ECX
            | Code::Loopne_rel8_64_ECX
            | Code::Jrcxz_rel8_64
            | Code::Jecxz_rel8_64
    )
}

/// Far-trampoline relocation fallback for when any branch or RIP-relative operand is outside
/// ±1.75 GiB of `code_start`, or when a stolen instruction is a short-only branch (`LOOP*`/
/// `JRCXZ`) targeting outside the trampoline.
fn encode_far_instructions(
    stolen: &[Instruction],
    patch_addr: usize,
    stolen_len: usize,
    code_start: usize,
) -> Result<(Vec<u8>, PcMap)> {
    let block_end = patch_addr.wrapping_add(stolen_len);
    let mut out: Vec<u8> = Vec::with_capacity(TRAMPOLINE_SLOT_SIZE);
    let mut pc_map = PcMap::empty();
    let mut info_factory = InstructionInfoFactory::new();

    for &insn in stolen {
        let orig_off = (insn.ip() as usize).saturating_sub(patch_addr);
        let tramp_insn_addr = code_start.wrapping_add(out.len());
        pc_map.push(orig_off, tramp_insn_addr);
        let cur_ip = tramp_insn_addr as u64;
        let code = insn.code();

        // Direct `CALL rel32` -> `call +2; jmp +14; <far_jmp target>`.
        if code == Code::Call_rel32_64 {
            let target = insn.near_branch_target() as usize;
            out.extend_from_slice(&[0xe8, 0x02, 0x00, 0x00, 0x00]); // call +2
            out.extend_from_slice(&[0xeb, 0x0e]); // jmp short +14
            let mut jmp = [0u8; FAR_JMP_LEN];
            encode_far_jmp(target, &mut jmp);
            out.extend_from_slice(&jmp);
            continue;
        }

        // Direct `JMP rel8` / `JMP rel32` targeting outside the stolen block.
        if matches!(code, Code::Jmp_rel8_64 | Code::Jmp_rel32_64) {
            let target = insn.near_branch_target() as usize;
            if target >= patch_addr && target < block_end {
                return Err(Error::UnsupportedInstruction {
                    addr: insn.ip() as usize,
                    detail: "internal jump inside far-relocated x86_64 prologue".to_owned(),
                });
            }
            let mut jmp = [0u8; FAR_JMP_LEN];
            encode_far_jmp(target, &mut jmp);
            out.extend_from_slice(&jmp);
            continue;
        }

        // Conditional branch (`Jcc`, `LOOP*`, `JRCXZ`, `JECXZ`) targeting outside the stolen block.
        if insn.op0_kind() == OpKind::NearBranch64 {
            let target = insn.near_branch_target() as usize;
            if target >= patch_addr && target < block_end {
                return Err(Error::UnsupportedInstruction {
                    addr: insn.ip() as usize,
                    detail: "internal conditional branch inside far-relocated x86_64 prologue"
                        .to_owned(),
                });
            }
            // Emit `<short_cond_branch +2>; jmp short +14; <far_jmp target>`.
            let mut probe = insn;
            probe.set_near_branch64(cur_ip.wrapping_add(16));
            let short_len = encode_single(&probe, cur_ip)?.len();
            let mut short_br = insn;
            short_br.set_near_branch64(cur_ip.wrapping_add(short_len as u64 + 2));
            let encoded_br = encode_single(&short_br, cur_ip)?;
            if encoded_br.len() != short_len {
                return Err(Error::UnsupportedInstruction {
                    addr: insn.ip() as usize,
                    detail: "conditional branch changed size during far relocation".to_owned(),
                });
            }
            out.extend_from_slice(&encoded_br);
            out.extend_from_slice(&[0xeb, 0x0e]); // jmp short +14
            let mut jmp = [0u8; FAR_JMP_LEN];
            encode_far_jmp(target, &mut jmp);
            out.extend_from_slice(&jmp);
            continue;
        }

        // RIP-relative memory operand beyond ±2 GiB.
        if insn.is_ip_rel_memory_operand() {
            let abs_addr = insn.ip_rel_memory_address();

            if code == Code::Jmp_rm64 {
                // `push rax; movabs rax, abs_addr; mov rax, [rax]; xchg [rsp], rax; ret`
                out.push(0x50); // push rax
                out.extend_from_slice(&[0x48, 0xb8]); // movabs rax, abs_addr
                out.extend_from_slice(&abs_addr.to_le_bytes());
                out.extend_from_slice(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
                out.extend_from_slice(&[0x48, 0x87, 0x04, 0x24]); // xchg [rsp], rax
                out.push(0xc3); // ret
                continue;
            }

            if code == Code::Call_rm64 {
                // Push return address pointing right after `ret`, then indirect jump via slot.
                out.push(0x50); // push rax
                out.extend_from_slice(&[0x48, 0x8d, 0x05]); // lea rax, [rip + disp32]
                let disp_pos = out.len();
                out.extend_from_slice(&[0, 0, 0, 0]);
                let lea_end = out.len();
                out.extend_from_slice(&[0x48, 0x87, 0x04, 0x24]); // xchg [rsp], rax
                out.push(0x50); // push rax
                out.extend_from_slice(&[0x48, 0xb8]); // movabs rax, abs_addr
                out.extend_from_slice(&abs_addr.to_le_bytes());
                out.extend_from_slice(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
                out.extend_from_slice(&[0x48, 0x87, 0x04, 0x24]); // xchg [rsp], rax
                out.push(0xc3); // ret
                let disp = (out.len().saturating_sub(lea_end)) as i32;
                if let Some(dst) = out.get_mut(disp_pos..disp_pos + 4) {
                    dst.copy_from_slice(&disp.to_le_bytes());
                }
                continue;
            }

            let info = info_factory.info(&insn);
            let used_regs: Vec<Register> = info
                .used_registers()
                .iter()
                .map(|r| r.register().full_register())
                .collect();

            // Reject stack-touching RIP-relative instructions (`PUSH`/`POP`/explicit or implicit
            // `RSP` usage) since our red-zone spill shifts `RSP`.
            if matches!(code, Code::Push_rm64 | Code::Pop_rm64)
                || used_regs.contains(&Register::RSP)
            {
                return Err(Error::UnsupportedInstruction {
                    addr: insn.ip() as usize,
                    detail: "RIP-relative stack instruction outside ±2 GiB".to_owned(),
                });
            }

            // Pick a scratch GPR unused by both explicit and implicit operands (e.g. `cmpxchg`,
            // `mul`, `div` implicitly use `RAX`/`RDX`).
            let Some(scratch) = pick_unused_gpr(&used_regs) else {
                return Err(Error::UnsupportedInstruction {
                    addr: insn.ip() as usize,
                    detail: "no free scratch register for far RIP-relative instruction".to_owned(),
                });
            };

            let mut rewritten = insn;
            rewritten.set_memory_base(scratch);
            rewritten.set_memory_displacement64(0);
            rewritten.set_memory_displ_size(0);

            // Spill below the 128-byte SysV red zone using `lea` (preserves EFLAGS).
            out.extend_from_slice(&[0x48, 0x8d, 0xa4, 0x24, 0x80, 0xff, 0xff, 0xff]); // lea rsp, [rsp - 128]
            emit_push_gpr(&mut out, scratch);
            emit_movabs_gpr(&mut out, scratch, abs_addr);
            let rw_ip = code_start.wrapping_add(out.len()) as u64;
            out.extend_from_slice(&encode_single(&rewritten, rw_ip)?);
            emit_pop_gpr(&mut out, scratch);
            out.extend_from_slice(&[0x48, 0x8d, 0xa4, 0x24, 0x80, 0x00, 0x00, 0x00]); // lea rsp, [rsp + 128]
            continue;
        }

        out.extend_from_slice(&encode_single(&insn, cur_ip)?);
    }

    Ok((out, pc_map))
}

fn encode_single(insn: &Instruction, ip: u64) -> Result<Vec<u8>> {
    let slice = std::slice::from_ref(insn);
    let block = InstructionBlock::new(slice, ip);
    BlockEncoder::encode(64, block, BlockEncoderOptions::NONE)
        .map(|enc| enc.code_buffer)
        .map_err(|err| Error::UnsupportedInstruction {
            addr: insn.ip() as usize,
            detail: format!("iced-x86 BlockEncoder failed: {err}"),
        })
}

fn pick_unused_gpr(used_full_regs: &[Register]) -> Option<Register> {
    const CANDIDATES: [Register; 7] = [
        Register::RAX,
        Register::RCX,
        Register::RDX,
        Register::R10,
        Register::R11,
        Register::R8,
        Register::R9,
    ];
    CANDIDATES
        .into_iter()
        .find(|cand| !used_full_regs.contains(cand))
}

fn gpr_encoding(reg: Register) -> (bool, u8) {
    match reg {
        Register::RAX => (false, 0),
        Register::RCX => (false, 1),
        Register::RDX => (false, 2),
        Register::R8 => (true, 0),
        Register::R9 => (true, 1),
        Register::R10 => (true, 2),
        Register::R11 => (true, 3),
        _ => (false, 0),
    }
}

fn emit_push_gpr(out: &mut Vec<u8>, reg: Register) {
    let (ext, code) = gpr_encoding(reg);
    if ext {
        out.push(0x41);
    }
    out.push(0x50 + code);
}

fn emit_pop_gpr(out: &mut Vec<u8>, reg: Register) {
    let (ext, code) = gpr_encoding(reg);
    if ext {
        out.push(0x41);
    }
    out.push(0x58 + code);
}

fn emit_movabs_gpr(out: &mut Vec<u8>, reg: Register, val: u64) {
    let (ext, code) = gpr_encoding(reg);
    out.push(if ext { 0x49 } else { 0x48 });
    out.push(0xb8 + code);
    out.extend_from_slice(&val.to_le_bytes());
}

fn is_terminator_flow(flow: FlowControl) -> bool {
    matches!(
        flow,
        FlowControl::Return
            | FlowControl::UnconditionalBranch
            | FlowControl::IndirectBranch
            | FlowControl::Exception
    )
}

fn is_padding(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if bytes.iter().all(|&b| b == 0x90 || b == 0xcc) {
        return true;
    }
    let mut decoder = Decoder::new(64, bytes, DecoderOptions::NONE);
    while decoder.can_decode() {
        let insn = decoder.decode();
        if insn.is_invalid() {
            return false;
        }
        let code = insn.code();
        let is_nop_or_int3 = matches!(
            code,
            Code::Nopd
                | Code::Nopq
                | Code::Nopw
                | Code::Nop_rm16
                | Code::Nop_rm32
                | Code::Nop_rm64
                | Code::Int3
        );
        if !is_nop_or_int3 {
            return false;
        }
    }
    true
}

fn encode_near_jmp(from: usize, to: usize) -> Result<[u8; NEAR_JMP_LEN]> {
    let next_ip = from.wrapping_add(NEAR_JMP_LEN);
    let delta = (to as isize).wrapping_sub(next_ip as isize);
    let rel32 = i32::try_from(delta).map_err(|_| Error::UnsupportedInstruction {
        addr: from,
        detail: format!("near jump target {to:#x} out of ±2 GiB range"),
    })?;
    let [b0, b1, b2, b3] = rel32.to_le_bytes();
    Ok([0xe9, b0, b1, b2, b3])
}

fn encode_far_jmp(target: usize, out: &mut [u8; FAR_JMP_LEN]) {
    // `jmp qword ptr [rip + 0]; .quad target`
    let [b0, b1, b2, b3, b4, b5, b6, b7] = (target as u64).to_le_bytes();
    *out = [
        0xff, 0x25, 0x00, 0x00, 0x00, 0x00, b0, b1, b2, b3, b4, b5, b6, b7,
    ];
}

/// Emits a stateless SysV x86_64 pre-entry probe stub at `stub_addr`.
///
/// Saves integer argument/scratch registers and `xmm0..xmm7` on the stack, calls
/// `invoke_probe(args_ptr, on_hit, user_data)`, restores (possibly modified) argument registers,
/// and jumps to `original_trampoline`.
fn write_probe_stub(
    stub_addr: usize,
    had_endbr64: bool,
    on_hit: usize,
    user_data: usize,
    original_trampoline: usize,
) -> Result<()> {
    let mut code: Vec<u8> = Vec::with_capacity(PROBE_STUB_SLOT_SIZE);
    if had_endbr64 {
        code.extend_from_slice(&ENDBR64);
    }

    // Entry rsp % 16 == 8. Subtract 0xc8 (200 = 16*12 + 8) so rsp % 16 == 0 before `call`.
    code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8

    // Save rdi, rsi, rdx, rcx, r8, r9 (ProbeContext args[0..6]) + rax, r10, r11.
    code.extend_from_slice(&[0x48, 0x89, 0x3c, 0x24]); // mov [rsp+0x00], rdi
    code.extend_from_slice(&[0x48, 0x89, 0x74, 0x24, 0x08]); // mov [rsp+0x08], rsi
    code.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x10]); // mov [rsp+0x10], rdx
    code.extend_from_slice(&[0x48, 0x89, 0x4c, 0x24, 0x18]); // mov [rsp+0x18], rcx
    code.extend_from_slice(&[0x4c, 0x89, 0x44, 0x24, 0x20]); // mov [rsp+0x20], r8
    code.extend_from_slice(&[0x4c, 0x89, 0x4c, 0x24, 0x28]); // mov [rsp+0x28], r9
    code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], rax
    code.extend_from_slice(&[0x4c, 0x89, 0x54, 0x24, 0x38]); // mov [rsp+0x38], r10
    code.extend_from_slice(&[0x4c, 0x89, 0x5c, 0x24, 0x40]); // mov [rsp+0x40], r11

    // Save xmm0..xmm7 at [rsp+0x48..0xc8].
    code.extend_from_slice(&[0x0f, 0x11, 0x44, 0x24, 0x48]); // movups [rsp+0x48], xmm0
    code.extend_from_slice(&[0x0f, 0x11, 0x4c, 0x24, 0x58]); // movups [rsp+0x58], xmm1
    code.extend_from_slice(&[0x0f, 0x11, 0x54, 0x24, 0x68]); // movups [rsp+0x68], xmm2
    code.extend_from_slice(&[0x0f, 0x11, 0x5c, 0x24, 0x78]); // movups [rsp+0x78], xmm3
    code.extend_from_slice(&[0x0f, 0x11, 0xa4, 0x24, 0x88, 0x00, 0x00, 0x00]); // xmm4
    code.extend_from_slice(&[0x0f, 0x11, 0xac, 0x24, 0x98, 0x00, 0x00, 0x00]); // xmm5
    code.extend_from_slice(&[0x0f, 0x11, 0xb4, 0x24, 0xa8, 0x00, 0x00, 0x00]); // xmm6
    code.extend_from_slice(&[0x0f, 0x11, 0xbc, 0x24, 0xb8, 0x00, 0x00, 0x00]); // xmm7

    // Call invoke_probe(rdi = rsp, rsi = on_hit, rdx = user_data).
    code.extend_from_slice(&[0x48, 0x89, 0xe7]); // mov rdi, rsp
    code.extend_from_slice(&[0x48, 0xbe]); // movabs rsi, on_hit
    code.extend_from_slice(&(on_hit as u64).to_le_bytes());
    code.extend_from_slice(&[0x48, 0xba]); // movabs rdx, user_data
    code.extend_from_slice(&(user_data as u64).to_le_bytes());
    code.extend_from_slice(&[0x48, 0xb8]); // movabs rax, invoke_probe
    code.extend_from_slice(&(invoke_probe as *const () as usize as u64).to_le_bytes());
    code.extend_from_slice(&[0xff, 0xd0]); // call rax

    // Restore xmm0..xmm7.
    code.extend_from_slice(&[0x0f, 0x10, 0x44, 0x24, 0x48]);
    code.extend_from_slice(&[0x0f, 0x10, 0x4c, 0x24, 0x58]);
    code.extend_from_slice(&[0x0f, 0x10, 0x54, 0x24, 0x68]);
    code.extend_from_slice(&[0x0f, 0x10, 0x5c, 0x24, 0x78]);
    code.extend_from_slice(&[0x0f, 0x10, 0xa4, 0x24, 0x88, 0x00, 0x00, 0x00]);
    code.extend_from_slice(&[0x0f, 0x10, 0xac, 0x24, 0x98, 0x00, 0x00, 0x00]);
    code.extend_from_slice(&[0x0f, 0x10, 0xb4, 0x24, 0xa8, 0x00, 0x00, 0x00]);
    code.extend_from_slice(&[0x0f, 0x10, 0xbc, 0x24, 0xb8, 0x00, 0x00, 0x00]);

    // Restore r11, r10, rax, r9, r8, rcx, rdx, rsi, rdi (picking up any set_arg mutations).
    code.extend_from_slice(&[0x4c, 0x8b, 0x5c, 0x24, 0x40]);
    code.extend_from_slice(&[0x4c, 0x8b, 0x54, 0x24, 0x38]);
    code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x30]);
    code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x28]);
    code.extend_from_slice(&[0x4c, 0x8b, 0x44, 0x24, 0x20]);
    code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x18]);
    code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x10]);
    code.extend_from_slice(&[0x48, 0x8b, 0x74, 0x24, 0x08]);
    code.extend_from_slice(&[0x48, 0x8b, 0x3c, 0x24]);

    // Restore rsp and tail-jump to original trampoline.
    code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]); // add rsp, 0xc8
    let mut jmp = [0u8; FAR_JMP_LEN];
    encode_far_jmp(original_trampoline, &mut jmp);
    code.extend_from_slice(&jmp);

    if code.len() > PROBE_STUB_SLOT_SIZE {
        return Err(Error::UnsupportedInstruction {
            addr: stub_addr,
            detail: "x86_64 probe stub exceeded slot size".to_owned(),
        });
    }

    // SAFETY: `stub_addr` has `PROBE_STUB_SLOT_SIZE` writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(code.as_ptr(), stub_addr as *mut u8, code.len());
    }
    Ok(())
}
