// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Minimal synthetic Mach-O builder for unit tests.

use std::mem::size_of;

use object::{BigEndian, Endianness, U32, U64, bytes_of, macho};

use crate::macho::MachoTarget;

/// Builds minimal, valid 32-bit or 64-bit Mach-O binaries for testing parser and signer edge cases.
pub(crate) struct TestMachOBuilder {
    is_64: bool,
    cputype: u32,
    cpusubtype: u32,
    filetype: u32,
    page_size: usize,
    text_fileoff: usize,
    leading_zerofill_section: bool,
    extra_empty_segment: bool,
    tight_load_commands: bool,
    info_plist: Option<Vec<u8>>,
    target: Option<MachoTarget>,
    use_version_min: bool,
}

impl TestMachOBuilder {
    fn new(is_64: bool, cputype: u32, cpusubtype: u32, page_size: usize) -> Self {
        Self {
            is_64,
            cputype,
            cpusubtype,
            filetype: macho::MH_EXECUTE,
            page_size,
            text_fileoff: 0,
            leading_zerofill_section: false,
            extra_empty_segment: false,
            tight_load_commands: false,
            info_plist: None,
            target: None,
            use_version_min: false,
        }
    }

    pub(crate) fn arm64_executable() -> Self {
        Self::new(
            true,
            macho::CPU_TYPE_ARM64,
            macho::CPU_SUBTYPE_ARM64_ALL,
            16_384,
        )
    }

    pub(crate) fn x86_64_executable() -> Self {
        Self::new(
            true,
            macho::CPU_TYPE_X86_64,
            macho::CPU_SUBTYPE_X86_64_ALL,
            4096,
        )
    }

    pub(crate) fn i386_executable() -> Self {
        Self::new(
            false,
            macho::CPU_TYPE_X86,
            macho::CPU_SUBTYPE_I386_ALL,
            4096,
        )
    }

    pub(crate) fn filetype(mut self, filetype: u32) -> Self {
        self.filetype = filetype;
        self
    }

    pub(crate) fn text_fileoff(mut self, offset: usize) -> Self {
        self.text_fileoff = offset;
        self
    }

    pub(crate) fn leading_zerofill_section(mut self) -> Self {
        self.leading_zerofill_section = true;
        self
    }

    pub(crate) fn extra_empty_segment(mut self) -> Self {
        self.extra_empty_segment = true;
        self
    }

    pub(crate) fn tight_load_commands(mut self) -> Self {
        self.tight_load_commands = true;
        self
    }

    pub(crate) fn info_plist(mut self, data: Vec<u8>) -> Self {
        self.info_plist = Some(data);
        self
    }

    pub(crate) fn target(mut self, target: MachoTarget) -> Self {
        self.target = Some(target);
        self
    }

    pub(crate) fn use_version_min(mut self) -> Self {
        self.use_version_min = true;
        self
    }

    pub(crate) fn build(self) -> Vec<u8> {
        let endian = Endianness::Little;
        let header_size = if self.is_64 {
            size_of::<macho::MachHeader64<Endianness>>()
        } else {
            size_of::<macho::MachHeader32<Endianness>>()
        };
        let seg_hdr_size = if self.is_64 {
            size_of::<macho::SegmentCommand64<Endianness>>()
        } else {
            size_of::<macho::SegmentCommand32<Endianness>>()
        };
        let sect_hdr_size = if self.is_64 {
            size_of::<macho::Section64<Endianness>>()
        } else {
            size_of::<macho::Section32<Endianness>>()
        };

        let mut text_sections: Vec<(&str, Vec<u8>, bool)> = Vec::new();
        if self.leading_zerofill_section {
            text_sections.push(("__bss", Vec::new(), true));
        }
        text_sections.push(("__text", vec![0x90; 32], false));
        if let Some(plist) = self.info_plist {
            text_sections.push(("__info_plist", plist, false));
        }

        let mut ncmds = 3u32; // __PAGEZERO, __TEXT, __LINKEDIT
        let mut sizeofcmds = 3 * seg_hdr_size + text_sections.len() * sect_hdr_size;

        if self.extra_empty_segment {
            ncmds += 1;
            sizeofcmds += seg_hdr_size;
        }

        let target_cmd_bytes = self.target.map(|target| {
            if self.use_version_min {
                let cmd = macho::VersionMinCommand {
                    cmd: U32::new(endian, macho::LC_VERSION_MIN_MACOSX),
                    cmdsize: U32::new(
                        endian,
                        size_of::<macho::VersionMinCommand<Endianness>>() as u32,
                    ),
                    version: U32::new(endian, target.minimum_os_version),
                    sdk: U32::new(endian, target.sdk_version),
                };
                bytes_of(&cmd).to_vec()
            } else {
                let cmd = macho::BuildVersionCommand {
                    cmd: U32::new(endian, macho::LC_BUILD_VERSION),
                    cmdsize: U32::new(
                        endian,
                        size_of::<macho::BuildVersionCommand<Endianness>>() as u32,
                    ),
                    platform: U32::new(endian, target.platform),
                    minos: U32::new(endian, target.minimum_os_version),
                    sdk: U32::new(endian, target.sdk_version),
                    ntools: U32::new(endian, 0),
                };
                bytes_of(&cmd).to_vec()
            }
        });
        if let Some(ref cmd) = target_cmd_bytes {
            ncmds += 1;
            sizeofcmds += cmd.len();
        }

        let cmds_end = header_size + sizeofcmds;
        let first_section_offset = if self.tight_load_commands {
            cmds_end
        } else {
            cmds_end.next_multiple_of(self.page_size)
        };

        let mut cursor = first_section_offset;
        let mut section_offsets = Vec::with_capacity(text_sections.len());
        for (_, data, is_zerofill) in &text_sections {
            if *is_zerofill {
                section_offsets.push(0usize);
            } else {
                section_offsets.push(cursor);
                cursor += data.len();
            }
        }

        let linkedit_fileoff = cursor.next_multiple_of(self.page_size);
        let text_filesize = linkedit_fileoff - self.text_fileoff;
        let linkedit_data = [0x00, 0x01, 0x02];
        let vm_base: u64 = if self.is_64 { 0x1_0000_0000 } else { 0x1000 };

        let mut out = Vec::new();
        if self.is_64 {
            let header = macho::MachHeader64 {
                magic: U32::new(BigEndian, macho::MH_CIGAM_64),
                cputype: U32::new(endian, self.cputype),
                cpusubtype: U32::new(endian, self.cpusubtype),
                filetype: U32::new(endian, self.filetype),
                ncmds: U32::new(endian, ncmds),
                sizeofcmds: U32::new(endian, sizeofcmds as u32),
                flags: U32::new(endian, 0),
                reserved: U32::new(endian, 0),
            };
            out.extend_from_slice(bytes_of(&header));
        } else {
            let header = macho::MachHeader32 {
                magic: U32::new(BigEndian, macho::MH_CIGAM),
                cputype: U32::new(endian, self.cputype),
                cpusubtype: U32::new(endian, self.cpusubtype),
                filetype: U32::new(endian, self.filetype),
                ncmds: U32::new(endian, ncmds),
                sizeofcmds: U32::new(endian, sizeofcmds as u32),
                flags: U32::new(endian, 0),
            };
            out.extend_from_slice(bytes_of(&header));
        }

        write_segment(
            &mut out,
            self.is_64,
            endian,
            "__PAGEZERO",
            0,
            vm_base,
            0,
            0,
            0,
        );

        if self.extra_empty_segment {
            write_segment(
                &mut out,
                self.is_64,
                endian,
                "__RESTRICT",
                vm_base + 0x2000_0000,
                0,
                128,
                0,
                0,
            );
        }

        write_segment(
            &mut out,
            self.is_64,
            endian,
            "__TEXT",
            vm_base,
            text_filesize as u64,
            self.text_fileoff as u64,
            text_filesize as u64,
            text_sections.len() as u32,
        );
        for ((name, data, is_zerofill), &off) in text_sections.iter().zip(&section_offsets) {
            write_section(
                &mut out,
                self.is_64,
                endian,
                "__TEXT",
                name,
                vm_base + off as u64,
                if *is_zerofill { 16 } else { data.len() as u64 },
                off as u32,
                if *is_zerofill { macho::S_ZEROFILL } else { 0 },
            );
        }

        write_segment(
            &mut out,
            self.is_64,
            endian,
            "__LINKEDIT",
            vm_base + linkedit_fileoff as u64,
            linkedit_data.len().next_multiple_of(self.page_size) as u64,
            linkedit_fileoff as u64,
            linkedit_data.len() as u64,
            0,
        );

        if let Some(cmd) = target_cmd_bytes {
            out.extend_from_slice(&cmd);
        }

        assert_eq!(out.len(), cmds_end);

        for ((_, data, is_zerofill), &off) in text_sections.iter().zip(&section_offsets) {
            if *is_zerofill {
                continue;
            }
            out.resize(off, 0);
            out.extend_from_slice(data);
        }

        out.resize(linkedit_fileoff, 0);
        out.extend_from_slice(&linkedit_data);
        out
    }
}

fn name16(s: &str) -> [u8; 16] {
    let mut buf = [0u8; 16];
    let bytes = s.as_bytes();
    buf[..bytes.len()].copy_from_slice(bytes);
    buf
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to Mach-O segment header fields"
)]
fn write_segment(
    out: &mut Vec<u8>,
    is_64: bool,
    endian: Endianness,
    name: &str,
    vmaddr: u64,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
    nsects: u32,
) {
    if is_64 {
        let cmdsize = size_of::<macho::SegmentCommand64<Endianness>>()
            + nsects as usize * size_of::<macho::Section64<Endianness>>();
        let seg = macho::SegmentCommand64 {
            cmd: U32::new(endian, macho::LC_SEGMENT_64),
            cmdsize: U32::new(endian, cmdsize as u32),
            segname: name16(name),
            vmaddr: U64::new(endian, vmaddr),
            vmsize: U64::new(endian, vmsize),
            fileoff: U64::new(endian, fileoff),
            filesize: U64::new(endian, filesize),
            maxprot: U32::new(endian, 0),
            initprot: U32::new(endian, 0),
            nsects: U32::new(endian, nsects),
            flags: U32::new(endian, 0),
        };
        out.extend_from_slice(bytes_of(&seg));
    } else {
        let cmdsize = size_of::<macho::SegmentCommand32<Endianness>>()
            + nsects as usize * size_of::<macho::Section32<Endianness>>();
        let seg = macho::SegmentCommand32 {
            cmd: U32::new(endian, macho::LC_SEGMENT),
            cmdsize: U32::new(endian, cmdsize as u32),
            segname: name16(name),
            vmaddr: U32::new(endian, vmaddr as u32),
            vmsize: U32::new(endian, vmsize as u32),
            fileoff: U32::new(endian, fileoff as u32),
            filesize: U32::new(endian, filesize as u32),
            maxprot: U32::new(endian, 0),
            initprot: U32::new(endian, 0),
            nsects: U32::new(endian, nsects),
            flags: U32::new(endian, 0),
        };
        out.extend_from_slice(bytes_of(&seg));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to Mach-O section header fields"
)]
fn write_section(
    out: &mut Vec<u8>,
    is_64: bool,
    endian: Endianness,
    segname: &str,
    sectname: &str,
    addr: u64,
    size: u64,
    offset: u32,
    flags: u32,
) {
    if is_64 {
        let sect = macho::Section64 {
            sectname: name16(sectname),
            segname: name16(segname),
            addr: U64::new(endian, addr),
            size: U64::new(endian, size),
            offset: U32::new(endian, offset),
            align: U32::new(endian, 0),
            reloff: U32::new(endian, 0),
            nreloc: U32::new(endian, 0),
            flags: U32::new(endian, flags),
            reserved1: U32::new(endian, 0),
            reserved2: U32::new(endian, 0),
            reserved3: U32::new(endian, 0),
        };
        out.extend_from_slice(bytes_of(&sect));
    } else {
        let sect = macho::Section32 {
            sectname: name16(sectname),
            segname: name16(segname),
            addr: U32::new(endian, addr as u32),
            size: U32::new(endian, size as u32),
            offset: U32::new(endian, offset),
            align: U32::new(endian, 0),
            reloff: U32::new(endian, 0),
            nreloc: U32::new(endian, 0),
            flags: U32::new(endian, flags),
            reserved1: U32::new(endian, 0),
            reserved2: U32::new(endian, 0),
        };
        out.extend_from_slice(bytes_of(&sect));
    }
}
