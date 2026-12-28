use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_void},
    path::Path,
    sync::OnceLock,
};

use object::{Object, ObjectSymbol};

const STT_GNU_IFUNC: u8 = 10;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const SHN_UNDEF: u16 = 0;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const DT_NULL: i64 = 0;
const DT_HASH: i64 = 4;
const DT_STRTAB: i64 = 5;
const DT_SYMTAB: i64 = 6;
const DT_GNU_HASH: i64 = 0x6fff_fef5;
const DT_VERSYM: i64 = 0x6fff_fff0;

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Dyn {
    d_tag: i64,
    d_val: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Sym {
    st_name: u32,
    st_info: u8,
    st_other: u8,
    st_shndx: u16,
    st_value: u64,
    st_size: u64,
}

/// A loaded ELF module (main executable or shared library) in the current process.
pub struct Module {
    name: String,
    path: String,
    /// Whether this module is the process's main executable (for `/proc/self/exe` symbol reads).
    is_main: bool,
    /// Load bias (`dlpi_addr`). Add to link-time virtual addresses to get runtime addresses.
    base: usize,
    /// Runtime address of the module's `PT_DYNAMIC` table, if present.
    dynamic_addr: Option<usize>,
    /// Mapped `PT_LOAD` runtime address intervals `(start, end)`, used to tell whether a `d_ptr`
    /// entry in `PT_DYNAMIC` was already relocated by the dynamic linker.
    load_ranges: Vec<(usize, usize)>,
    /// Lazily loaded disk `.symtab` + `.dynsym` map for non-exported symbol lookup (Go symbols).
    disk_symbols: OnceLock<HashMap<String, usize>>,
}

impl Module {
    /// Returns the module's basename (e.g. `"libc.so.6"`).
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

    /// Resolves an exported symbol directly from this module's in-memory `PT_DYNAMIC` table.
    ///
    /// Does not call `dlopen`, avoiding dynamic-linker lock contention inside `dlopen` hooks or
    /// constructors.
    pub fn find_export_by_name(&self, symbol: &str) -> Option<*mut c_void> {
        let dyn_addr = self.dynamic_addr?;
        let info = self.parse_dynamic(dyn_addr)?;

        if let Some(addr) = self.lookup_gnu_hash(&info, symbol) {
            return Some(addr as *mut c_void);
        }
        if let Some(addr) = self.lookup_sysv_hash(&info, symbol) {
            return Some(addr as *mut c_void);
        }
        None
    }

    /// Resolves a symbol (including non-exported `.symtab` symbols such as Go runtime symbols)
    /// from this module's on-disk ELF image.
    pub fn find_symbol_by_name(&self, symbol: &str) -> Option<*mut c_void> {
        let table = self.disk_symbols.get_or_init(|| self.load_disk_symbols());
        table.get(symbol).map(|&addr| addr as *mut c_void)
    }

    fn load_disk_symbols(&self) -> HashMap<String, usize> {
        let mut map = HashMap::new();
        let bytes = if self.is_main {
            // Reading `/proc/self/exe` directly works even when the executable was unlinked,
            // replaced, or launched via `memfd_create`.
            std::fs::read("/proc/self/exe")
                .or_else(|_| std::fs::read(&self.path))
                .ok()
        } else if self.path.is_empty()
            || self.path.starts_with('[')
            || self.path.starts_with("linux-vdso")
        {
            None
        } else {
            std::fs::read(&self.path).ok()
        };
        let Some(bytes) = bytes else {
            return map;
        };
        let Ok(file) = object::File::parse(&*bytes) else {
            return map;
        };

        for sym in file.symbols().chain(file.dynamic_symbols()) {
            if !sym.is_definition() {
                continue;
            }
            let Ok(name) = sym.name() else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let addr = self.base.wrapping_add(sym.address() as usize);
            map.entry(name.to_owned()).or_insert(addr);
        }
        map
    }

    fn relocate_dyn_ptr(&self, raw: usize) -> usize {
        if raw == 0 {
            return 0;
        }
        // glibc relocates `d_ptr` entries in place on most arches; musl and some static-PIE
        // loaders leave them as link-time virtual addresses relative to `base`.
        if self
            .load_ranges
            .iter()
            .any(|&(start, end)| raw >= start && raw < end)
        {
            raw
        } else {
            self.base.wrapping_add(raw)
        }
    }

    fn parse_dynamic(&self, dyn_addr: usize) -> Option<DynamicInfo> {
        let mut info = DynamicInfo::default();
        let mut ptr = dyn_addr as *const Elf64Dyn;

        // Bound iterations defensively against malformed tables.
        for _ in 0..4096 {
            // SAFETY: `dyn_addr` comes from the kernel/loader's `PT_DYNAMIC` phdr.
            let entry = unsafe { ptr.read() };
            if entry.d_tag == DT_NULL {
                break;
            }
            let val = entry.d_val as usize;
            match entry.d_tag {
                DT_STRTAB => info.strtab = self.relocate_dyn_ptr(val),
                DT_SYMTAB => info.symtab = self.relocate_dyn_ptr(val),
                DT_GNU_HASH => info.gnu_hash = self.relocate_dyn_ptr(val),
                DT_HASH => info.sysv_hash = self.relocate_dyn_ptr(val),
                DT_VERSYM => info.versym = self.relocate_dyn_ptr(val),
                _ => {}
            }
            // SAFETY: advancing within the `DT_NULL`-terminated `PT_DYNAMIC` array.
            ptr = unsafe { ptr.add(1) };
        }

        if info.strtab == 0 || info.symtab == 0 {
            return None;
        }
        Some(info)
    }

    fn resolve_elf_sym(&self, sym: &Elf64Sym) -> Option<usize> {
        if sym.st_shndx == SHN_UNDEF || sym.st_value == 0 {
            return None;
        }
        let bind = sym.st_info >> 4;
        if bind != STB_GLOBAL && bind != STB_WEAK {
            return None;
        }
        let st_type = sym.st_info & 0x0f;
        let addr = self.base.wrapping_add(sym.st_value as usize);
        if st_type == STT_GNU_IFUNC {
            // Resolve IFUNC by calling its resolver. On aarch64 glibc passes AT_HWCAP as arg0.
            // SAFETY: `addr` is a valid IFUNC resolver in this loaded module.
            let resolved = unsafe {
                let hwcap = libc::getauxval(libc::AT_HWCAP) as usize;
                let resolver: unsafe extern "C" fn(usize, usize) -> usize =
                    std::mem::transmute(addr);
                resolver(hwcap, 0)
            };
            if resolved == 0 {
                return None;
            }
            return Some(resolved);
        }
        Some(addr)
    }

    fn is_hidden_version(info: &DynamicInfo, sym_idx: usize) -> bool {
        if info.versym == 0 {
            return false;
        }
        // SAFETY: `versym` has one `u16` entry per `DT_SYMTAB` symbol.
        let ver = unsafe { (info.versym as *const u16).add(sym_idx).read() };
        // Bit 15 (`0x8000`) marks a non-default (compat/hidden) symbol version.
        (ver & 0x8000) != 0
    }

    fn sym_name_matches(info: &DynamicInfo, sym: &Elf64Sym, target: &str) -> bool {
        let name_ptr = info.strtab.wrapping_add(sym.st_name as usize) as *const libc::c_char;
        // SAFETY: `st_name` is a valid NUL-terminated offset into `DT_STRTAB`.
        let cstr = unsafe { CStr::from_ptr(name_ptr) };
        cstr.to_bytes() == target.as_bytes()
    }

    fn lookup_gnu_hash(&self, info: &DynamicInfo, symbol: &str) -> Option<usize> {
        if info.gnu_hash == 0 {
            return None;
        }
        let header = info.gnu_hash as *const u32;
        // SAFETY: `DT_GNU_HASH` starts with four `u32` header words.
        let (nbuckets, symoffset, bloom_size, bloom_shift) = unsafe {
            (
                header.read() as usize,
                header.add(1).read() as usize,
                header.add(2).read() as usize,
                header.add(3).read(),
            )
        };
        if nbuckets == 0 || bloom_size == 0 {
            return None;
        }

        let hash = gnu_hash(symbol.as_bytes());
        // SAFETY: bloom filter of `bloom_size` `u64` words immediately follows the 4-word header.
        let bloom_ptr = unsafe { header.add(4) as *const u64 };
        let bloom_word = unsafe { bloom_ptr.add((hash as usize / 64) % bloom_size).read() };
        let mask = (1u64 << (hash % 64)) | (1u64 << ((hash >> bloom_shift) % 64));
        if (bloom_word & mask) != mask {
            return None;
        }

        // SAFETY: buckets array (`nbuckets` `u32`s) follows bloom filter; chains follow buckets.
        let buckets = unsafe { bloom_ptr.add(bloom_size) as *const u32 };
        let chains = unsafe { buckets.add(nbuckets) };

        let mut idx = unsafe { buckets.add((hash as usize) % nbuckets).read() as usize };
        if idx < symoffset {
            return None;
        }

        let mut fallback: Option<usize> = None;
        loop {
            let sym = unsafe { (info.symtab as *const Elf64Sym).add(idx).read() };
            let chain_val = unsafe { chains.add(idx - symoffset).read() };
            if ((chain_val ^ hash) & !1) == 0
                && Self::sym_name_matches(info, &sym, symbol)
                && let Some(addr) = self.resolve_elf_sym(&sym)
            {
                if !Self::is_hidden_version(info, idx) {
                    return Some(addr);
                }
                fallback.get_or_insert(addr);
            }
            if (chain_val & 1) != 0 {
                break;
            }
            idx = idx.saturating_add(1);
        }

        fallback
    }

    fn lookup_sysv_hash(&self, info: &DynamicInfo, symbol: &str) -> Option<usize> {
        if info.sysv_hash == 0 {
            return None;
        }
        let header = info.sysv_hash as *const u32;
        // SAFETY: `DT_HASH` starts with `nbucket`, `nchain`.
        let (nbucket, nchain) = unsafe { (header.read() as usize, header.add(1).read() as usize) };
        if nbucket == 0 || nchain == 0 {
            return None;
        }

        let buckets = unsafe { header.add(2) };
        let chains = unsafe { buckets.add(nbucket) };
        let hash = elf_hash(symbol.as_bytes());
        let mut idx = unsafe { buckets.add((hash as usize) % nbucket).read() as usize };

        let mut fallback: Option<usize> = None;
        let mut steps = 0usize;
        while idx != 0 && idx < nchain && steps < nchain {
            steps += 1;
            let sym = unsafe { (info.symtab as *const Elf64Sym).add(idx).read() };
            if Self::sym_name_matches(info, &sym, symbol)
                && let Some(addr) = self.resolve_elf_sym(&sym)
            {
                if !Self::is_hidden_version(info, idx) {
                    return Some(addr);
                }
                fallback.get_or_insert(addr);
            }
            idx = unsafe { chains.add(idx).read() as usize };
        }

        fallback
    }
}

#[derive(Default)]
struct DynamicInfo {
    strtab: usize,
    symtab: usize,
    gnu_hash: usize,
    sysv_hash: usize,
    versym: usize,
}

fn gnu_hash(bytes: &[u8]) -> u32 {
    let mut h: u32 = 5381;
    for &b in bytes {
        h = h.wrapping_mul(33).wrapping_add(u32::from(b));
    }
    h
}

fn elf_hash(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in bytes {
        h = (h << 4).wrapping_add(u32::from(b));
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// Snapshot of loaded modules in the current process.
pub struct Process {
    modules: Vec<Module>,
}

impl Process {
    /// Enumerates loaded modules using `dl_iterate_phdr`.
    pub fn current() -> Self {
        let mut modules: Vec<Module> = Vec::new();
        // SAFETY: `callback` receives a valid pointer to `modules` for the duration of
        // `dl_iterate_phdr`.
        unsafe {
            libc::dl_iterate_phdr(
                Some(dl_phdr_callback),
                (&mut modules as *mut Vec<Module>).cast::<c_void>(),
            );
        }
        Self { modules }
    }

    /// Returns the main executable module (first entry returned by `dl_iterate_phdr`).
    pub fn main_module(&self) -> Option<&Module> {
        self.modules.first()
    }

    /// Returns all enumerated modules.
    pub fn modules(&self) -> &[Module] {
        &self.modules
    }
}

unsafe extern "C" fn dl_phdr_callback(
    info: *mut libc::dl_phdr_info,
    _size: libc::size_t,
    data: *mut c_void,
) -> libc::c_int {
    let (info, modules) = unsafe { (&*info, &mut *data.cast::<Vec<Module>>()) };
    let base = info.dlpi_addr as usize;

    let raw_name = if info.dlpi_name.is_null() {
        String::new()
    } else {
        // SAFETY: `dlpi_name` is a NUL-terminated C string when non-null.
        unsafe { CStr::from_ptr(info.dlpi_name) }
            .to_string_lossy()
            .into_owned()
    };

    let is_main = raw_name.is_empty() && modules.is_empty();
    let path = if is_main {
        std::fs::read_link("/proc/self/exe")
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        raw_name
    };

    let name = Path::new(&path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());

    let mut dynamic_addr = None;
    let mut load_ranges = Vec::new();
    let phnum = usize::from(info.dlpi_phnum);
    if !info.dlpi_phdr.is_null() {
        // SAFETY: `dlpi_phdr` points to `dlpi_phnum` valid `Elf64_Phdr` entries.
        let phdrs = unsafe { std::slice::from_raw_parts(info.dlpi_phdr, phnum) };
        for phdr in phdrs {
            match phdr.p_type {
                PT_DYNAMIC => {
                    dynamic_addr = Some(base.wrapping_add(phdr.p_vaddr as usize));
                }
                PT_LOAD => {
                    let start = base.wrapping_add(phdr.p_vaddr as usize);
                    let end = start.saturating_add(phdr.p_memsz as usize);
                    load_ranges.push((start, end));
                }
                _ => {}
            }
        }
    }

    modules.push(Module {
        name,
        path,
        is_main,
        base,
        dynamic_addr,
        load_ranges,
        disk_symbols: OnceLock::new(),
    });

    0
}
