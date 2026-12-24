use std::{
    ffi::{CStr, CString, c_char, c_void},
    path::Path,
};

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_SYMTAB: u32 = 0x02;
const LC_SEGMENT_64: u32 = 0x19;
const LC_DYLD_INFO: u32 = 0x22;
const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;
const LC_LOAD_DYLIB: u32 = 0x0c;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
const LC_REEXPORT_DYLIB: u32 = 0x8000_001f;
const LC_LAZY_LOAD_DYLIB: u32 = 0x20;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x8000_0023;

const EXPORT_SYMBOL_FLAGS_KIND_MASK: u64 = 0x03;
const EXPORT_SYMBOL_FLAGS_KIND_REGULAR: u64 = 0x00;
const EXPORT_SYMBOL_FLAGS_KIND_ABSOLUTE: u64 = 0x02;
const EXPORT_SYMBOL_FLAGS_REEXPORT: u64 = 0x08;
const EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER: u64 = 0x10;

const N_STAB: u8 = 0xe0;
const N_TYPE: u8 = 0x0e;
const N_ABS: u8 = 0x02;
const N_SECT: u8 = 0x0e;
const N_EXT: u8 = 0x01;

#[repr(C)]
#[derive(Clone, Copy)]
struct MachHeader64 {
    magic: u32,
    cputype: i32,
    cpusubtype: i32,
    filetype: u32,
    ncmds: u32,
    sizeofcmds: u32,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LoadCommand {
    cmd: u32,
    cmdsize: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SegmentCommand64 {
    cmd: u32,
    cmdsize: u32,
    segname: [u8; 16],
    vmaddr: u64,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
    maxprot: i32,
    initprot: i32,
    nsects: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DyldInfoCommand {
    cmd: u32,
    cmdsize: u32,
    rebase_off: u32,
    rebase_size: u32,
    bind_off: u32,
    bind_size: u32,
    weak_bind_off: u32,
    weak_bind_size: u32,
    lazy_bind_off: u32,
    lazy_bind_size: u32,
    export_off: u32,
    export_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LinkeditDataCommand {
    cmd: u32,
    cmdsize: u32,
    dataoff: u32,
    datasize: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DylibCommand {
    cmd: u32,
    cmdsize: u32,
    name_offset: u32,
    timestamp: u32,
    current_version: u32,
    compatibility_version: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct SymtabCommand {
    cmd: u32,
    cmdsize: u32,
    symoff: u32,
    nsyms: u32,
    stroff: u32,
    strsize: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct Nlist64 {
    n_strx: u32,
    n_type: u8,
    n_sect: u8,
    n_desc: u16,
    n_value: u64,
}

unsafe extern "C" {
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_header(image_index: u32) -> *const MachHeader64;
    fn _dyld_get_image_vmaddr_slide(image_index: u32) -> isize;
    fn _dyld_get_image_name(image_index: u32) -> *const c_char;
}

/// A loaded Mach-O image (main executable or dylib) in the current process.
pub struct Module {
    name: String,
    header: usize,
    slide: isize,
}

impl Module {
    /// Returns the image's basename (e.g. `"libsystem_kernel.dylib"`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Resolves a globally exported symbol via `dlsym(RTLD_DEFAULT, symbol)`.
    pub fn find_global_export_by_name(symbol: &str) -> Option<*mut c_void> {
        let cstr = CString::new(symbol).ok()?;
        // SAFETY: `RTLD_DEFAULT` and `cstr` are valid C arguments.
        let ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, cstr.as_ptr()) };
        if ptr.is_null() { None } else { Some(ptr) }
    }

    /// Resolves an exported symbol from this image's in-memory Mach-O export trie.
    pub fn find_export_by_name(&self, symbol: &str) -> Option<*mut c_void> {
        // Mach-O C symbols carry a leading `_`.
        let prefixed = format!("_{symbol}");
        self.find_export_raw(&prefixed, 0)
            .or_else(|| self.find_export_raw(symbol, 0))
            .map(|addr| addr as *mut c_void)
    }

    fn find_export_raw(&self, symbol: &str, depth: u8) -> Option<usize> {
        if depth > 8 || self.header == 0 {
            return None;
        }
        // SAFETY: `self.header` was returned by `_dyld_get_image_header`.
        let hdr = unsafe { (self.header as *const MachHeader64).read() };
        if hdr.magic != MH_MAGIC_64 {
            return None;
        }

        let mut linkedit_base: Option<usize> = None;
        let mut export_off: u32 = 0;
        let mut export_size: u32 = 0;
        let mut symtab_cmd: Option<SymtabCommand> = None;
        let mut dylib_deps: Vec<String> = Vec::new();

        let cmds_start = self.header.wrapping_add(size_of::<MachHeader64>());
        let mut offset: usize = 0;
        let total_cmds = hdr.sizeofcmds as usize;

        for _ in 0..hdr.ncmds {
            if offset.saturating_add(size_of::<LoadCommand>()) > total_cmds {
                break;
            }
            let cmd_addr = cmds_start.wrapping_add(offset);
            // SAFETY: within `[cmds_start, cmds_start + sizeofcmds)`.
            let lc = unsafe { (cmd_addr as *const LoadCommand).read() };
            if lc.cmdsize < size_of::<LoadCommand>() as u32
                || offset.saturating_add(lc.cmdsize as usize) > total_cmds
            {
                break;
            }

            match lc.cmd {
                LC_SEGMENT_64 if (lc.cmdsize as usize) >= size_of::<SegmentCommand64>() => {
                    // SAFETY: `cmdsize` verified above.
                    let seg = unsafe { (cmd_addr as *const SegmentCommand64).read() };
                    if seg.segname.starts_with(b"__LINKEDIT\0") {
                        let base = (seg.vmaddr as isize)
                            .wrapping_add(self.slide)
                            .wrapping_sub(seg.fileoff as isize)
                            as usize;
                        linkedit_base = Some(base);
                    }
                }
                LC_SYMTAB if (lc.cmdsize as usize) >= size_of::<SymtabCommand>() => {
                    let symtab = unsafe { (cmd_addr as *const SymtabCommand).read() };
                    symtab_cmd = Some(symtab);
                }
                LC_DYLD_EXPORTS_TRIE
                    if (lc.cmdsize as usize) >= size_of::<LinkeditDataCommand>() =>
                {
                    let data = unsafe { (cmd_addr as *const LinkeditDataCommand).read() };
                    if data.datasize > 0 {
                        export_off = data.dataoff;
                        export_size = data.datasize;
                    }
                }
                LC_DYLD_INFO | LC_DYLD_INFO_ONLY
                    if export_size == 0
                        && (lc.cmdsize as usize) >= size_of::<DyldInfoCommand>() =>
                {
                    let info = unsafe { (cmd_addr as *const DyldInfoCommand).read() };
                    if info.export_size > 0 {
                        export_off = info.export_off;
                        export_size = info.export_size;
                    }
                }
                LC_LOAD_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB | LC_LAZY_LOAD_DYLIB
                | LC_LOAD_UPWARD_DYLIB
                    if (lc.cmdsize as usize) >= size_of::<DylibCommand>() =>
                {
                    let dylib = unsafe { (cmd_addr as *const DylibCommand).read() };
                    let name_off = dylib.name_offset as usize;
                    if name_off < lc.cmdsize as usize {
                        let str_ptr = cmd_addr.wrapping_add(name_off) as *const c_char;
                        // SAFETY: NUL-terminated path inside the load command.
                        let dep = unsafe { CStr::from_ptr(str_ptr) }
                            .to_string_lossy()
                            .into_owned();
                        dylib_deps.push(dep);
                    } else {
                        dylib_deps.push(String::new());
                    }
                }
                _ => {}
            }

            offset = offset.saturating_add(lc.cmdsize as usize);
        }

        let linkedit = linkedit_base?;
        if export_size > 0
            && let Some(addr) = self.lookup_export_trie(
                linkedit,
                export_off,
                export_size,
                &dylib_deps,
                symbol,
                depth,
            )
        {
            return Some(addr);
        }

        if let Some(symtab) = symtab_cmd {
            return self.lookup_symtab(linkedit, symtab, symbol);
        }

        None
    }

    fn lookup_export_trie(
        &self,
        linkedit: usize,
        export_off: u32,
        export_size: u32,
        dylib_deps: &[String],
        symbol: &str,
        depth: u8,
    ) -> Option<usize> {
        let trie_addr = linkedit.wrapping_add(export_off as usize);
        // SAFETY: `LC_DYLD_EXPORTS_TRIE` / `LC_DYLD_INFO` specifies a valid mapped slice in
        // `__LINKEDIT`.
        let trie =
            unsafe { std::slice::from_raw_parts(trie_addr as *const u8, export_size as usize) };

        let terminal = walk_export_trie(trie, symbol.as_bytes())?;
        let mut cur = terminal;
        let flags = read_uleb128(&mut cur)?;

        if (flags & EXPORT_SYMBOL_FLAGS_REEXPORT) != 0 {
            let ordinal = usize::try_from(read_uleb128(&mut cur)?).ok()?;
            let imported = read_cstr(&mut cur)?;
            let target_sym = if imported.is_empty() {
                symbol
            } else {
                imported
            };
            let dep_path = ordinal.checked_sub(1).and_then(|i| dylib_deps.get(i))?;
            if dep_path.is_empty() {
                return None;
            }
            let dep_mod = find_loaded_image_by_path(dep_path)?;
            return dep_mod.find_export_raw(target_sym, depth + 1);
        }

        let kind = flags & EXPORT_SYMBOL_FLAGS_KIND_MASK;
        let sym_offset = usize::try_from(read_uleb128(&mut cur)?).ok()?;

        if kind == EXPORT_SYMBOL_FLAGS_KIND_ABSOLUTE {
            return if sym_offset == 0 {
                None
            } else {
                Some(sym_offset)
            };
        }
        if kind != EXPORT_SYMBOL_FLAGS_KIND_REGULAR {
            return None;
        }

        if (flags & EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER) != 0 {
            let resolver_offset = usize::try_from(read_uleb128(&mut cur)?).ok()?;
            let resolver_addr =
                crate::arch::sign_code_pointer(self.header.wrapping_add(resolver_offset));
            // SAFETY: Mach-O stub-and-resolver points to a zero-arg C resolver returning the
            // target function pointer (PAC-signed on arm64e).
            let resolved = unsafe {
                let resolver: unsafe extern "C" fn() -> usize = std::mem::transmute(resolver_addr);
                resolver()
            };
            return if resolved == 0 { None } else { Some(resolved) };
        }

        Some(self.header.wrapping_add(sym_offset))
    }

    fn lookup_symtab(&self, linkedit: usize, symtab: SymtabCommand, symbol: &str) -> Option<usize> {
        if symtab.nsyms == 0 || symtab.strsize == 0 {
            return None;
        }
        let syms_addr = linkedit.wrapping_add(symtab.symoff as usize);
        let strs_addr = linkedit.wrapping_add(symtab.stroff as usize);
        // SAFETY: `LC_SYMTAB` describes mapped `Nlist64` and string tables in `__LINKEDIT`.
        let syms = unsafe {
            std::slice::from_raw_parts(syms_addr as *const Nlist64, symtab.nsyms as usize)
        };
        let strs =
            unsafe { std::slice::from_raw_parts(strs_addr as *const u8, symtab.strsize as usize) };
        let target = symbol.as_bytes();

        for sym in syms {
            if (sym.n_type & N_STAB) != 0 || (sym.n_type & N_EXT) == 0 {
                continue;
            }
            let kind = sym.n_type & N_TYPE;
            if kind != N_SECT && kind != N_ABS {
                continue;
            }
            let strx = sym.n_strx as usize;
            let Some(tail) = strs.get(strx..) else {
                continue;
            };
            let Some(nul) = tail.iter().position(|&b| b == 0) else {
                continue;
            };
            if tail.get(..nul) == Some(target) {
                let addr = if kind == N_ABS {
                    sym.n_value as usize
                } else {
                    (sym.n_value as isize).wrapping_add(self.slide) as usize
                };
                if addr != 0 {
                    return Some(addr);
                }
            }
        }
        None
    }
}

fn find_loaded_image_by_path(target_path: &str) -> Option<Module> {
    let target_name = Path::new(target_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned());
    let count = unsafe { _dyld_image_count() };
    let mut name_match: Option<Module> = None;

    for i in 0..count {
        let header = unsafe { _dyld_get_image_header(i) };
        let name_ptr = unsafe { _dyld_get_image_name(i) };
        if header.is_null() || name_ptr.is_null() {
            continue;
        }
        let path = unsafe { CStr::from_ptr(name_ptr) }
            .to_string_lossy()
            .into_owned();
        let name = Path::new(&path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let slide = unsafe { _dyld_get_image_vmaddr_slide(i) };

        if path == target_path {
            return Some(Module {
                name,
                header: header as usize,
                slide,
            });
        }
        if name_match.is_none() && target_name.as_deref() == Some(name.as_str()) {
            name_match = Some(Module {
                name,
                header: header as usize,
                slide,
            });
        }
    }
    name_match
}

fn walk_export_trie<'a>(trie: &'a [u8], symbol: &[u8]) -> Option<&'a [u8]> {
    let mut node_off: usize = 0;
    let mut remaining = symbol;

    for _ in 0..512 {
        let mut cur = trie.get(node_off..)?;
        let term_size = usize::try_from(read_uleb128(&mut cur)?).ok()?;
        if remaining.is_empty() {
            return if term_size > 0 {
                cur.get(..term_size)
            } else {
                None
            };
        }

        cur = cur.get(term_size..)?;
        let child_count = usize::from(*cur.first()?);
        cur = cur.get(1..)?;

        let mut next_off: Option<usize> = None;
        for _ in 0..child_count {
            let edge = read_cstr_bytes(&mut cur)?;
            let child_off = usize::try_from(read_uleb128(&mut cur)?).ok()?;
            if let Some(rest) = remaining.strip_prefix(edge) {
                remaining = rest;
                next_off = Some(child_off);
                break;
            }
        }
        node_off = next_off?;
    }

    None
}

fn read_uleb128(buf: &mut &[u8]) -> Option<u64> {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        let byte = *buf.first()?;
        *buf = buf.get(1..)?;
        if shift >= 64 {
            return None;
        }
        result |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
}

fn read_cstr_bytes<'a>(buf: &mut &'a [u8]) -> Option<&'a [u8]> {
    let nul = buf.iter().position(|&b| b == 0)?;
    let s = buf.get(..nul)?;
    *buf = buf.get(nul + 1..)?;
    Some(s)
}

fn read_cstr<'a>(buf: &mut &'a [u8]) -> Option<&'a str> {
    let bytes = read_cstr_bytes(buf)?;
    std::str::from_utf8(bytes).ok()
}

/// Snapshot of loaded Mach-O images in the current process.
pub struct Process {
    modules: Vec<Module>,
}

impl Process {
    /// Enumerates loaded Mach-O images using `_dyld_image_*`.
    pub fn current() -> Self {
        let count = unsafe { _dyld_image_count() };
        let mut modules = Vec::with_capacity(count as usize);

        for i in 0..count {
            let header = unsafe { _dyld_get_image_header(i) };
            let name_ptr = unsafe { _dyld_get_image_name(i) };
            if header.is_null() || name_ptr.is_null() {
                continue;
            }
            let slide = unsafe { _dyld_get_image_vmaddr_slide(i) };
            let path = unsafe { CStr::from_ptr(name_ptr) }
                .to_string_lossy()
                .into_owned();
            let name = Path::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());

            modules.push(Module {
                name,
                header: header as usize,
                slide,
            });
        }

        Self { modules }
    }

    /// Returns the main executable image.
    pub fn main_module(&self) -> Option<&Module> {
        self.modules.first()
    }

    /// Returns all enumerated images.
    pub fn modules(&self) -> &[Module] {
        &self.modules
    }
}
