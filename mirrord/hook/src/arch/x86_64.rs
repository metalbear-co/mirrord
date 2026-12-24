use std::ptr;

use iced_x86::{
    BlockEncoder, BlockEncoderOptions, Code, Decoder, DecoderOptions, Instruction, InstructionBlock,
};

use crate::{
    ProbeContext,
    error::{Error, Result},
    invoke_probe,
    memory::{CodeAllocator, PendingPatch},
};

/// Safely inside signed `i32` ±2 GiB range for `JMP rel32` and RIP-relative displacements.
const NEAR_RANGE_X64: usize = 0x7000_0000;
const NEAR_JMP_LEN: usize = 5;
const FAR_JMP_LEN: usize = 14;
const ENDBR64: [u8; 4] = [0xf3, 0x0f, 0x1e, 0xfa];
const TRAMPOLINE_SLOT_SIZE: usize = 256;
const RELAY_SLOT_SIZE: usize = 16;
const PROBE_STUB_SLOT_SIZE: usize = 320;

/// Follows tiny direct short-jump thunks (`jmp rel8`, 2 bytes) that cannot hold a 5-byte patch.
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
        if insn.code() == Code::Jmp_rel8_64 {
            addr = insn.near_branch_target() as usize;
            continue;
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
        let original = if let Some(tramp_addr) = trampoline_slot {
            build_original_trampoline(patch_addr, NEAR_JMP_LEN, had_endbr64, tramp_addr)?
        } else {
            0
        };

        // Write 14-byte far jump relay -> `replacement`.
        let mut relay_bytes = [0u8; FAR_JMP_LEN];
        encode_far_jmp(replacement, &mut relay_bytes);
        // SAFETY: `relay_addr` is freshly allocated writable slab memory.
        unsafe {
            ptr::copy_nonoverlapping(relay_bytes.as_ptr(), relay_addr as *mut u8, FAR_JMP_LEN);
        }

        let patch_bytes = encode_near_jmp(patch_addr, relay_addr)?;
        return Ok((original, PendingPatch::new(patch_addr, &patch_bytes)));
    }

    // Far fallback: 14-byte indirect jump directly at `patch_addr`.
    let original = if build_trampoline {
        let tramp_addr = allocator.alloc_any(TRAMPOLINE_SLOT_SIZE, 16)?;
        build_original_trampoline(patch_addr, FAR_JMP_LEN, had_endbr64, tramp_addr)?
    } else {
        0
    };

    let mut patch_bytes = [0u8; FAR_JMP_LEN];
    encode_far_jmp(replacement, &mut patch_bytes);
    Ok((original, PendingPatch::new(patch_addr, &patch_bytes)))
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
        let original =
            build_original_trampoline(patch_addr, NEAR_JMP_LEN, had_endbr64, tramp_addr)?;
        write_probe_stub(stub_addr, on_hit as usize, user_data, original)?;
        let patch_bytes = encode_near_jmp(patch_addr, stub_addr)?;
        return Ok(PendingPatch::new(patch_addr, &patch_bytes));
    }

    let base = allocator.alloc_any(total_size, 16)?;
    let tramp_addr = base;
    let stub_addr = base.wrapping_add(TRAMPOLINE_SLOT_SIZE);
    let original = build_original_trampoline(patch_addr, FAR_JMP_LEN, had_endbr64, tramp_addr)?;
    write_probe_stub(stub_addr, on_hit as usize, user_data, original)?;
    let mut patch_bytes = [0u8; FAR_JMP_LEN];
    encode_far_jmp(stub_addr, &mut patch_bytes);
    Ok(PendingPatch::new(patch_addr, &patch_bytes))
}

fn build_original_trampoline(
    patch_addr: usize,
    patch_len: usize,
    had_endbr64: bool,
    tramp_addr: usize,
) -> Result<usize> {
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
        // Function ended early (`ret` or `jmp`). Check whether the trailing bytes up to
        // `patch_len` are alignment padding (`0x90` NOP / `0xCC` INT3 / multi-byte NOP).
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

    let block = InstructionBlock::new(&stolen, code_start as u64);
    let encoded = BlockEncoder::encode(64, block, BlockEncoderOptions::NONE).map_err(|err| {
        Error::UnsupportedInstruction {
            addr: patch_addr,
            detail: format!("iced-x86 BlockEncoder failed: {err}"),
        }
    })?;

    let epilogue_len = if terminated { 0 } else { FAR_JMP_LEN };
    let total_len = prefix_len
        .saturating_add(encoded.code_buffer.len())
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
        ptr::copy_nonoverlapping(
            encoded.code_buffer.as_ptr(),
            cursor,
            encoded.code_buffer.len(),
        );
        cursor = cursor.add(encoded.code_buffer.len());

        if !terminated {
            let mut jmp_back = [0u8; FAR_JMP_LEN];
            encode_far_jmp(resume_addr, &mut jmp_back);
            ptr::copy_nonoverlapping(jmp_back.as_ptr(), cursor, FAR_JMP_LEN);
        }
    }

    Ok(tramp_addr)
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
/// `invoke_probe(args_ptr, on_hit)`, restores (possibly modified) argument registers, and jumps to
/// `original_trampoline`.
fn write_probe_stub(
    stub_addr: usize,
    on_hit: usize,
    user_data: usize,
    original_trampoline: usize,
) -> Result<()> {
    let mut code: Vec<u8> = Vec::with_capacity(PROBE_STUB_SLOT_SIZE);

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
