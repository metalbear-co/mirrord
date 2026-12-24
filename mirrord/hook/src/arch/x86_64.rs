use std::ptr;

use iced_x86::{
    BlockEncoder, BlockEncoderOptions, Code, Decoder, DecoderOptions, Instruction,
    InstructionBlock, OpKind, Register,
};

use crate::{
    ProbeContext,
    error::{Error, Result},
    invoke_probe,
    memory::{CodeAllocator, MAX_PATCH_LEN, PendingPatch},
};

/// Safely inside signed `i32` ±2 GiB range for `JMP rel32` and RIP-relative displacements.
const NEAR_RANGE_X64: usize = 0x7000_0000;
const NEAR_JMP_LEN: usize = 5;
const FAR_JMP_LEN: usize = 14;
const ENDBR64: [u8; 4] = [0xf3, 0x0f, 0x1e, 0xfa];
const TRAMPOLINE_SLOT_SIZE: usize = 384;
const RELAY_SLOT_SIZE: usize = 16;
const PROBE_STUB_SLOT_SIZE: usize = 320;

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

/// Follows direct relative jump thunks (`jmp rel8`, `jmp rel32`) at function entry.
///
/// Indirect `jmp [rip + disp32]` / `jmp [disp32]` stubs (lazy PLT entries and gVisor's `ff 24 25`
/// patched syscalls) are intentionally left unfollowed.
pub(crate) fn resolve_target(mut addr: usize) -> usize {
    for _ in 0..4 {
        let mut buf = [0u8; 16];
        // SAFETY: `addr` is a resolved code address in a loaded module.
        unsafe {
            ptr::copy_nonoverlapping(addr as *const u8, buf.as_mut_ptr(), buf.len());
        }
        let skip = if buf.starts_with(&ENDBR64) { 4 } else { 0 };
        let Some(slice) = buf.get(skip..) else {
            break;
        };
        let ip = addr.wrapping_add(skip) as u64;
        let mut decoder = Decoder::with_ip(64, slice, ip, DecoderOptions::NONE);
        let insn = decoder.decode();
        if matches!(insn.code(), Code::Jmp_rel8_64 | Code::Jmp_rel32_64) {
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
    let mut head = [0u8; 4];
    // SAFETY: `target` is a valid code address.
    unsafe {
        ptr::copy_nonoverlapping(target as *const u8, head.as_mut_ptr(), head.len());
    }
    let had_endbr64 = head == ENDBR64;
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
        let (original, stolen_len) = if let Some(tramp_addr) = trampoline_slot {
            build_original_trampoline(patch_addr, NEAR_JMP_LEN, had_endbr64, tramp_addr)?
        } else {
            (0, NEAR_JMP_LEN)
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
            make_padded_patch(patch_addr, &jmp_bytes, stolen_len),
        ));
    }

    // Far fallback: 14-byte indirect jump directly at `patch_addr`.
    let (original, stolen_len) = if build_trampoline {
        let tramp_addr = allocator.alloc_any(TRAMPOLINE_SLOT_SIZE, 16)?;
        build_original_trampoline(patch_addr, FAR_JMP_LEN, had_endbr64, tramp_addr)?
    } else {
        (0, FAR_JMP_LEN)
    };

    let mut patch_bytes = [0u8; FAR_JMP_LEN];
    encode_far_jmp(replacement, &mut patch_bytes);
    Ok((
        original,
        make_padded_patch(patch_addr, &patch_bytes, stolen_len),
    ))
}

/// Prepares a stateless pre-entry probe at `target`.
pub(crate) fn prepare_probe(
    allocator: &mut CodeAllocator,
    target: usize,
    on_hit: fn(&ProbeContext, *mut libc::c_void),
    user_data: usize,
) -> Result<PendingPatch> {
    let mut head = [0u8; 4];
    unsafe {
        ptr::copy_nonoverlapping(target as *const u8, head.as_mut_ptr(), head.len());
    }
    let had_endbr64 = head == ENDBR64;
    let patch_addr = if had_endbr64 {
        target.wrapping_add(ENDBR64.len())
    } else {
        target
    };

    let total_size = TRAMPOLINE_SLOT_SIZE + PROBE_STUB_SLOT_SIZE;
    if let Some(base) = allocator.alloc_near(patch_addr, NEAR_RANGE_X64, total_size, 16) {
        let tramp_addr = base;
        let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
        let (original, stolen_len) =
            build_original_trampoline(patch_addr, NEAR_JMP_LEN, had_endbr64, tramp_addr)?;
        write_probe_stub(stub_addr, had_endbr64, on_hit as usize, user_data, original)?;
        let jmp_bytes = encode_near_jmp(patch_addr, stub_addr)?;
        return Ok(make_padded_patch(patch_addr, &jmp_bytes, stolen_len));
    }

    let base = allocator.alloc_any(total_size, 16)?;
    let tramp_addr = base;
    let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
    let (original, stolen_len) =
        build_original_trampoline(patch_addr, FAR_JMP_LEN, had_endbr64, tramp_addr)?;
    write_probe_stub(stub_addr, had_endbr64, on_hit as usize, user_data, original)?;
    let mut patch_bytes = [0u8; FAR_JMP_LEN];
    encode_far_jmp(stub_addr, &mut patch_bytes);
    Ok(make_padded_patch(patch_addr, &patch_bytes, stolen_len))
}

/// NOP-pads any trailing overwritten instruction bytes in `[patch.len() .. stolen_len]` so
/// disassemblers and debuggers see clean instructions after the redirect.
fn make_padded_patch(addr: usize, patch: &[u8], stolen_len: usize) -> PendingPatch {
    let total_len = stolen_len.max(patch.len()).min(MAX_PATCH_LEN);
    let mut buf = [0x90u8; MAX_PATCH_LEN];
    if let Some(dst) = buf.get_mut(..patch.len()) {
        dst.copy_from_slice(patch);
    }
    PendingPatch::new(addr, buf.get(..total_len).unwrap_or(patch))
}

fn build_original_trampoline(
    patch_addr: usize,
    patch_len: usize,
    had_endbr64: bool,
    tramp_addr: usize,
) -> Result<(usize, usize)> {
    let mut raw = [0u8; 48];
    // SAFETY: reading the target function prologue bytes.
    unsafe {
        ptr::copy_nonoverlapping(patch_addr as *const u8, raw.as_mut_ptr(), raw.len());
    }

    let mut decoder = Decoder::with_ip(64, &raw, patch_addr as u64, DecoderOptions::NONE);
    let mut stolen: Vec<Instruction> = Vec::new();
    let mut stolen_len: usize = 0;
    let mut terminated = false;

    while stolen_len < patch_len {
        if !decoder.can_decode() {
            return Err(Error::FunctionTooSmall {
                addr: patch_addr,
                available: stolen_len,
                needed: patch_len,
            });
        }
        let insn = decoder.decode();
        if insn.is_invalid() {
            return Err(Error::UnsupportedInstruction {
                addr: patch_addr.wrapping_add(stolen_len),
                detail: "invalid x86_64 instruction in prologue".to_owned(),
            });
        }
        stolen_len = stolen_len.saturating_add(insn.len());
        let code = insn.code();
        stolen.push(insn);

        if is_terminator(code) {
            terminated = true;
            break;
        }
    }

    if stolen_len < patch_len {
        let pad_slice = raw.get(stolen_len..patch_len).unwrap_or(&[]);
        if !is_padding(pad_slice) {
            return Err(Error::FunctionTooSmall {
                addr: patch_addr,
                available: stolen_len,
                needed: patch_len,
            });
        }
    }

    let resume_addr = patch_addr.wrapping_add(stolen_len);
    let prefix_len = if had_endbr64 { ENDBR64.len() } else { 0 };
    let code_start = tramp_addr.wrapping_add(prefix_len);

    // Fast path: let `iced-x86::BlockEncoder` relocate everything directly (succeeds whenever
    // `tramp_addr` is within ±2 GiB of `patch_addr` and no short-only `LOOP`/`JRCXZ` leaves the
    // stolen block).
    let block = InstructionBlock::new(&stolen, code_start as u64);
    let code_buffer = match BlockEncoder::encode(64, block, BlockEncoderOptions::NONE) {
        Ok(encoded) => encoded.code_buffer,
        Err(_) => encode_far_instructions(&stolen, patch_addr, stolen_len, code_start)?,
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

    Ok((tramp_addr, stolen_len))
}

/// Far-trampoline relocation fallback for when `tramp_addr` is outside ±2 GiB of `patch_addr`
/// (re-encoding `[rip + disp32]` operands via a SysV red-zone scratch spill) or when a stolen
/// instruction is a short-only branch (`LOOP*` / `JRCXZ`) targeting outside the trampoline.
fn encode_far_instructions(
    stolen: &[Instruction],
    patch_addr: usize,
    stolen_len: usize,
    code_start: usize,
) -> Result<Vec<u8>> {
    let block_end = patch_addr.wrapping_add(stolen_len);
    let mut out: Vec<u8> = Vec::with_capacity(TRAMPOLINE_SLOT_SIZE);

    for &insn in stolen {
        let cur_ip = code_start.wrapping_add(out.len()) as u64;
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

            if matches!(code, Code::Push_rm64 | Code::Pop_rm64) || uses_rsp(&insn) {
                return Err(Error::UnsupportedInstruction {
                    addr: insn.ip() as usize,
                    detail: "RIP-relative stack instruction outside ±2 GiB".to_owned(),
                });
            }

            let Some(scratch) = pick_unused_gpr(&insn) else {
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

    Ok(out)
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

fn full_gpr(reg: Register) -> Option<Register> {
    match reg {
        Register::AL | Register::AH | Register::AX | Register::EAX | Register::RAX => {
            Some(Register::RAX)
        }
        Register::CL | Register::CH | Register::CX | Register::ECX | Register::RCX => {
            Some(Register::RCX)
        }
        Register::DL | Register::DH | Register::DX | Register::EDX | Register::RDX => {
            Some(Register::RDX)
        }
        Register::SPL | Register::SP | Register::ESP | Register::RSP => Some(Register::RSP),
        Register::R8L | Register::R8W | Register::R8D | Register::R8 => Some(Register::R8),
        Register::R9L | Register::R9W | Register::R9D | Register::R9 => Some(Register::R9),
        Register::R10L | Register::R10W | Register::R10D | Register::R10 => Some(Register::R10),
        Register::R11L | Register::R11W | Register::R11D | Register::R11 => Some(Register::R11),
        _ => None,
    }
}

fn uses_rsp(insn: &Instruction) -> bool {
    if full_gpr(insn.memory_base()) == Some(Register::RSP)
        || full_gpr(insn.memory_index()) == Some(Register::RSP)
    {
        return true;
    }
    for i in 0..insn.op_count() {
        if insn.op_kind(i) == OpKind::Register
            && full_gpr(insn.op_register(i)) == Some(Register::RSP)
        {
            return true;
        }
    }
    false
}

fn pick_unused_gpr(insn: &Instruction) -> Option<Register> {
    const CANDIDATES: [Register; 7] = [
        Register::RAX,
        Register::RCX,
        Register::RDX,
        Register::R10,
        Register::R11,
        Register::R8,
        Register::R9,
    ];
    'outer: for cand in CANDIDATES {
        if full_gpr(insn.memory_index()) == Some(cand) {
            continue;
        }
        for i in 0..insn.op_count() {
            if insn.op_kind(i) == OpKind::Register && full_gpr(insn.op_register(i)) == Some(cand) {
                continue 'outer;
            }
        }
        return Some(cand);
    }
    None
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

fn is_terminator(code: Code) -> bool {
    matches!(
        code,
        Code::Retnq
            | Code::Retnq_imm16
            | Code::Jmp_rel8_64
            | Code::Jmp_rel32_64
            | Code::Jmp_rm64
            | Code::Ud0
            | Code::Ud2
            | Code::Int3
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
