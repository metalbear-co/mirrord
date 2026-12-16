#![warn(clippy::indexing_slicing)]
#![cfg(target_os = "macos")]
#![allow(
    clippy::disallowed_methods,
    reason = "macOS-only, the Windows lookup in `mirrord_command::resolve_command` never applies"
)]
#![deny(unused_crate_dependencies)]

mod bundle;
mod codesign;
mod error;
mod logger;
pub mod rosetta;
mod rpath;

/// Concerns MacOS' SIP (System Integrity Protection) mechanism and how to sidestep it.
///
/// ### Why?
///
/// SIP makes it such that the `mirrord-layer` lib cannot be dynamically loaded into the user's
/// process on MacOS machines, as it blocks the modification of processes ([Wikipedia page](https://en.wikipedia.org/wiki/System_Integrity_Protection)). It does this by removing the relevant environment variables (`DYLD_INSERT_LIBRARIES`) when the process starts.
///
/// Also see Apple's relevant docs: [Hardened Runtime](https://developer.apple.com/documentation/security/hardened-runtime), [Entitlements](https://developer.apple.com/documentation/bundleresources/entitlements) and [Code Signing](https://developer.apple.com/documentation/security/code-signing-services).
///
/// To get around this, the user's process is patched by creating a new unprotected version and
/// signing while mirrord is running. Then the layer is loaded dynamically into the copy without
/// SIP and executes as usual.
///
/// - If the process is a **script**, the shebang must be changed to point to the patched version of
///   the interpreter.
///
/// ### Usage
///
/// Used by `mirrord-cli` and `mirrord-layer`. Called into before the user process is
/// run, during setup on MacOS machines and in the exec hooks in case the program
/// runs a protected binary - see mirrord::execution::MirrordExecution::start_internal,
/// mirrord_layer::exec_hooks::hooks::execve_detour and mirrord_layer::exec_utils::patch_if_sip.
///
/// The entry point when calling this crate is [`main::sip_patch`].
///
/// ### Gotchas and spike pits
///
/// - The directory where patched files exist is not randomly named, but uses the const
///   [`main::MIRRORD_PATCH_DIR`] due to an issue with the temp dir changing between executions.
/// - A shebang is added to scripts without one in order to point it to the patched binary.
/// - When checking a script, only the first line of the file is checked for a shebang, in case the
///   script is encoded unusually.
/// - Some errors may prevent logs from printing out, making it harder to diagnose the issue. In
///   this case, use the `experimental.sip_log_destination` config to print SIP logs to a file.
mod main {
    use std::{
        env,
        ffi::{OsStr, OsString},
        io::{self, BufRead, Cursor, ErrorKind},
        os::{
            macos::fs::MetadataExt,
            unix::{ffi::OsStrExt, fs::PermissionsExt},
        },
        path::{Path, PathBuf},
        str::from_utf8,
    };

    pub use codesign::MIRRORD_SANTA_MODE_ENV;
    use mirrord_apple_codesign::{CodeSignatureFlags, MachFile};
    use object::{
        Architecture, Endianness, FileKind,
        macho::{self, LC_RPATH, MachHeader64},
        read::{
            self,
            macho::{FatArch, LoadCommandVariant::Rpath, MachHeader},
        },
    };
    use once_cell::sync::Lazy;
    use tracing::{debug, trace, warn};
    use which::which;

    use super::*;
    pub use crate::error::SipError;
    use crate::{
        SipError::{FileNotFound, UnlikelyError},
        error::Result,
        logger::{SipLogger, SipLoggerGuard},
        main::SipStatus::{NoSip, SipBinary, SipScript},
    };

    /// Where patched files are stored, relative to the temp dir (`/tmp/mirrord-bin/...`).
    ///
    /// We added some random characters to the end so we'll be able to identify dir better
    /// in situations where $TMPDIR changes between execs, leading to strip not working
    /// <https://github.com/metalbear-co/mirrord/issues/2500#issuecomment-2160026642>
    ///
    /// The version of mirrord is also added to the dir name, to force mirrord to re-patch files
    /// when there is a version change. This is to prevent badly patched files being re-used
    /// <https://github.com/metalbear-co/mirrord/issues/3245>
    pub static MIRRORD_PATCH_DIR: &str =
        concat!("mirrord-bin-ghu3278mz-", env!("CARGO_PKG_VERSION"));

    pub const FRAMEWORKS_ENV_VAR_NAME: &str = "DYLD_FALLBACK_FRAMEWORK_PATH";

    /// Version of the apple utils bundle compiled into this binary. Recorded in
    /// [`MIRRORD_BINARIES_VERSION_PATH_BUF`] on extraction so we can detect when an upgraded CLI
    /// ships a newer bundle and needs to re-extract.
    ///
    /// Must match the version of `apple_utils` that Bazel downloads.
    pub const APPLE_UTILS_VERSION: &str = "v10";

    /// Set on the first patched process when SIP patching had to use an x86_64 system binary.
    pub const MIRRORD_SIP_X64_FALLBACK_ENV: &str = "MIRRORD_SIP_X64_FALLBACK";

    /// The path of mirrord's internal temp binary dir, where we put SIP-patched binaries and
    /// scripts. Uses `temp_dir()`/mirrord/ because this is where the layer is extracted
    pub static MIRRORD_TEMP_BIN_DIR_PATH_BUF: Lazy<PathBuf> =
        Lazy::new(|| env::temp_dir().join("mirrord").join(MIRRORD_PATCH_DIR));

    /// Get the `PathBuf` of the `mirrord-bin` dir, and return a `String` prefix to remove, without
    /// a trailing `/`, so that the stripped path starts with a `/`
    fn get_temp_bin_str_prefix(path: &Path) -> String {
        // lossy: we assume our temp dir path does not contain non-unicode chars.
        path.to_string_lossy()
            .to_string()
            .trim_end_matches('/')
            .to_owned()
    }

    /// The string path of mirrord's internal temp binary dir, where we put SIP-patched binaries and
    /// scripts, without a trailing `/`.
    pub static MIRRORD_TEMP_BIN_DIR_STRING: Lazy<String> =
        Lazy::new(|| get_temp_bin_str_prefix(&MIRRORD_TEMP_BIN_DIR_PATH_BUF));

    /// Path to `~/.mirrord/binaries` where pre-built SIP utility binaries are stored.
    pub static MIRRORD_BINARIES_DIR_PATH_BUF: Lazy<PathBuf> = Lazy::new(|| {
        PathBuf::from(env::var("HOME").unwrap_or_default())
            .join(".mirrord")
            .join("binaries")
    });

    /// String version of [`MIRRORD_BINARIES_DIR_PATH_BUF`], without a trailing `/`.
    pub static MIRRORD_BINARIES_DIR_STRING: Lazy<String> =
        Lazy::new(|| get_temp_bin_str_prefix(&MIRRORD_BINARIES_DIR_PATH_BUF));

    /// Path to `~/.mirrord/binaries_version`, where we record the apple utils version that was last
    /// extracted into [`MIRRORD_BINARIES_DIR_PATH_BUF`]. Used to decide whether the bundled
    /// binaries need to be re-extracted after a CLI upgrade.
    pub static MIRRORD_BINARIES_VERSION_PATH_BUF: Lazy<PathBuf> = Lazy::new(|| {
        PathBuf::from(env::var("HOME").unwrap_or_default())
            .join(".mirrord")
            .join("binaries_version")
    });

    /// Check if a cpu subtype (already parsed with the correct endianness) is arm64e, given its
    /// main cpu type is arm64. We only consider the lowest byte in the check.
    fn is_cpu_subtype_arm64e(subtype: u32) -> bool {
        // arm64e.x1 was added with the checked pointer arithmetic slice in Xcode 27.
        const CPU_SUBTYPE_ARM64E_X1: u8 = 12;

        // We only compare the lowest 8 bit since the higher bits may contain "capability bits".
        // For example, usually arm64e would be
        // `macho::CPU_SUBTYPE_ARM64E | macho::CPU_SUBTYPE_PTRAUTH_ABI`.
        // Maybe we could also use arm64e binaries without pointer authentication, but we don't
        // know if that exists in the wild so it was decided not to work with any arm64e
        // binaries for now.
        matches!(
            subtype as u8,
            x if x == macho::CPU_SUBTYPE_ARM64E as u8 || x == CPU_SUBTYPE_ARM64E_X1
        )
    }

    /// Return whether a binary that is a member of a fat binary is arm64 (not arm64e).
    /// We don't include arm64e because the SIP patching trick does not work with arm64e binaries.
    #[cfg(target_arch = "aarch64")]
    fn is_fat_arm64_arch(arch: &impl FatArch) -> bool {
        matches!(arch.architecture(), Architecture::Aarch64)
            && !is_cpu_subtype_arm64e(arch.cpusubtype())
    }

    /// Return whether a binary that is a member of a fat binary is x64.
    fn is_fat_x64_arch(arch: &impl FatArch) -> bool {
        matches!(arch.architecture(), Architecture::X86_64)
    }

    /// Options for the [main::sip_patch] function.
    #[derive(Clone, Copy, Default)]
    pub struct SipPatchOptions<'a> {
        /// A list of binaries to patch.
        pub patch: &'a [String],
        /// A list of binaries to skip patching.
        pub skip: &'a [String],
        /// If `Some`, check this dir for a binary with the same filename before SIP-patching.
        pub sip_binaries_dir: Option<&'a Path>,
    }

    /// Info for logging to `config.experimental.sip_log_destination`
    pub struct SipLogInfo<'a> {
        /// The file destination to write logs to
        pub log_destination: &'a Path,
        /// Args to the binary, if available
        pub args: Option<&'a [OsString]>,
        /// The load type, if available
        pub load_type: Option<&'a str>,
    }

    struct BinaryInfo {
        offset: usize,
        size: usize,
        is_x86_64: bool,
    }

    impl BinaryInfo {
        fn new(offset: usize, size: usize, is_x86_64: bool) -> Self {
            Self {
                offset,
                size,
                is_x86_64,
            }
        }

        /// Takes the cpu type and subtype and the bytes of a file that is a non-fat Mach-O, and
        /// returns either an Ok BinaryInfo (which points to the whole file, as it is not
        /// part of a fat file) if it is of a supported CPU architecture, or a
        /// `SipError::NoSupportedArchitecture` otherwise.
        fn from_thin_mach_o(cpu_type: u32, cpu_subtype: u32, bytes: &[u8]) -> Result<Self> {
            if cpu_type == macho::CPU_TYPE_X86_64
                || (cpu_type == macho::CPU_TYPE_ARM64 && !is_cpu_subtype_arm64e(cpu_subtype))
            {
                // The binary has an architecture we know how to patch, so proceed.
                // We don't check if this is a thin arm binary on an intel chip because that would
                // not run regardless of SIP.
                Ok(Self::new(
                    0,
                    bytes.len(),
                    cpu_type == macho::CPU_TYPE_X86_64,
                ))
            } else {
                Err(SipError::NoSupportedArchitecture)
            }
        }

        /// Return the `BinaryInfo` of a supported binary from the file: if the file is a "thin"
        /// binary of a supported architecture then the offset is 0 and the length is the length
        /// of the file.
        ///
        /// If the file is a fat binary, then if it contains an arm64 binary (not arm64e) the info
        /// of that binary is returned. If there is no arm64 but there is an x64 binary, then the
        /// info of that binary is returned.
        ///
        /// # Errors
        ///
        /// - [`SipError::UnsupportedFileFormat`] if the file is not a valid Mach-O file.
        /// - [`SipError::NoSupportedArchitecture`] if the file does not contain any binary from a
        ///   supported architecture (arm64, x64).
        fn from_object_bytes(bytes: &[u8]) -> Result<Self> {
            match FileKind::parse(bytes)? {
                FileKind::MachO64 => {
                    let header: &MachHeader64<Endianness> =
                        MachHeader::parse(bytes, 0).map_err(|_| {
                            SipError::UnsupportedFileFormat(
                                "MachO 64 file parsing failed".to_owned(),
                            )
                        })?;
                    Self::from_thin_mach_o(
                        header.cputype(Endianness::default()),
                        header.cpusubtype(Endianness::default()),
                        bytes,
                    )
                }

                // This is probably where most fat binaries are handled (see comment above
                // `MachOFat64`). A 32 bit archive (fat Mach-O) can contain 64 bit binaries.
                FileKind::MachOFat32 => {
                    let fat_slice = read::macho::MachOFatFile32::parse(bytes).map_err(|_| {
                        SipError::UnsupportedFileFormat("FatMach-O 32-bit".to_owned())
                    })?;
                    #[cfg(target_arch = "aarch64")]
                    let found_arch = fat_slice
                        .arches()
                        .iter()
                        .find(|&arch| is_fat_arm64_arch(arch))
                        .or_else(|| {
                            fat_slice
                                .arches()
                                .iter()
                                .find(|&arch| is_fat_x64_arch(arch))
                        });

                    #[cfg(target_arch = "x86_64")]
                    let found_arch = fat_slice
                        .arches()
                        .iter()
                        .find(|&arch| is_fat_x64_arch(arch));

                    found_arch
                        .map(|arch| {
                            Self::new(
                                arch.offset() as usize,
                                arch.size() as usize,
                                is_fat_x64_arch(arch),
                            )
                        })
                        .ok_or(SipError::NoSupportedArchitecture)
                }

                // It seems like 64 bit fat Mach-Os are only used (if at all) when one of the
                // binaries has 2^32 bytes or more (around 4 GB).
                // See https://github.com/Homebrew/ruby-macho/issues/101#issuecomment-403202114
                FileKind::MachOFat64 => {
                    let fat_slice = read::macho::MachOFatFile64::parse(bytes)
                        .map_err(|_| SipError::UnsupportedFileFormat("Mach-O 32-bit".to_owned()))?;

                    #[cfg(target_arch = "aarch64")]
                    let found_arch = fat_slice
                        .arches()
                        .iter()
                        .find(|&arch| is_fat_arm64_arch(arch))
                        .or_else(|| {
                            fat_slice
                                .arches()
                                .iter()
                                .find(|&arch| is_fat_x64_arch(arch))
                        });

                    #[cfg(target_arch = "x86_64")]
                    let found_arch = fat_slice
                        .arches()
                        .iter()
                        .find(|&arch| is_fat_x64_arch(arch));

                    found_arch
                        .map(|arch| {
                            Self::new(
                                arch.offset() as usize,
                                arch.size() as usize,
                                is_fat_x64_arch(arch),
                            )
                        })
                        .ok_or(SipError::NoSupportedArchitecture)
                }
                other => Err(SipError::UnsupportedFileFormat(format!("{other:?}"))),
            }
        }
    }

    /// The result of patching one SIP-protected executable.
    #[derive(Debug)]
    pub struct SipPatchResult {
        /// Path to the executable that must run instead of the protected executable.
        pub path: PathBuf,
        /// Protected system binary whose x86_64 slice had to be used because it was not bundled.
        pub x64_fallback: Option<PathBuf>,
    }

    impl SipPatchResult {
        pub fn path_string(&self) -> String {
            self.path.to_string_lossy().into()
        }
    }

    fn is_apple_silicon() -> bool {
        let mut value: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&value);
        // SAFETY: the name is static, and `size` bounds the writable `value` buffer.
        let status = unsafe {
            libc::sysctlbyname(
                c"hw.optional.arm64".as_ptr(),
                (&mut value as *mut libc::c_int).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };

        if status == 0 {
            value == 1
        } else {
            cfg!(target_arch = "aarch64")
        }
    }

    /// Get a vector of strings, with a string for each `LC_RPATH` command in `binary`.
    /// Returns errors if the binary is not a 64 bit thin binary, or if the load commands could not
    /// be parsed correctly.
    ///
    /// # Arguments
    /// * `binary`: a slice of just the bytes in a thin 64 bit binary. If the file is a thin binary
    ///   in the first place, the slice will be the whole file. If the file is a fat binary, the
    ///   slice will be just the thin binary we're going to use out of the fat binary.
    fn get_rpath_entries(binary: &[u8]) -> Result<Vec<&str>> {
        let mach_header: &MachHeader64<Endianness> = // we don't support 32 bit binaries.
            // offset 0 - `binary` should only be the thin binary (not the containing fat one).
            MachHeader::parse(binary, 0).map_err(|_| {
                SipError::UnsupportedFileFormat(
                    "MachO 64 file parsing failed".to_owned(),
                )
            })?;
        let mut load_commands = mach_header.load_commands(Endianness::default(), binary, 0)?;
        let mut rpath_entries = Vec::new();
        while let Some(load_command) = load_commands.next()? {
            if load_command.cmd() == LC_RPATH
                && let Ok(Rpath(rpath_command)) = load_command.variant()
            {
                rpath_entries.push(from_utf8(
                    load_command.string(Endianness::default(), rpath_command.path)?,
                )?);
            }
        }
        Ok(rpath_entries)
    }

    /// Computes new rpath entries to add for any `@executable_path` or `@loader_path` rpath in
    /// `binary`, replacing the special prefix with the directory of `original_path`.
    ///
    /// For example, if `original_path` is `/bin/original/binary` and `binary` has rpath entries
    /// `@loader_path/.` and `@loader_path/../lib`, this returns `/bin/original/.` and
    /// `/bin/original/../lib`.
    fn resolve_rpaths(binary: &[u8], original_path: &Path) -> Result<Vec<String>> {
        let original_entries = get_rpath_entries(binary)?;
        let parent_path_str = original_path
            .parent()
            .unwrap_or(original_path)
            .to_string_lossy();
        Ok(original_entries
            .into_iter()
            .filter_map(|path| {
                path.strip_prefix("@executable_path")
                    .or_else(|| path.strip_prefix("@loader_path"))
            })
            .map(|stripped_path| format!("{parent_path_str}{stripped_path}"))
            .collect())
    }

    /// Read the contents (or just the x86_64 section in case of a fat file) from the SIP binary at
    /// `path`, write it into `output`, give it the same permissions, and sign the new binary.
    fn patch_binary(
        path: &Path,
        is_x86_64: bool,
        opts: SipPatchOptions<'_>,
        logger: &mut SipLoggerGuard<'_>,
    ) -> Result<SipPatchResult> {
        let missing_from_bundle = if let Some(bundle_dir) = opts.sip_binaries_dir {
            if let Some(prebuilt) = bundle::find_in_bundle(path, bundle_dir, logger) {
                return Ok(SipPatchResult {
                    path: prebuilt,
                    x64_fallback: None,
                });
            }
            true
        } else {
            logger.log(format_args!(
                "SIP utils directory not set, skipping check for pre-built SIP utility binaries"
            ));
            false
        };

        set_fallback_frameworks_path_if_mac_app(path, logger);

        let output = get_output_path(path)?;
        let report_x64_fallback = missing_from_bundle && is_apple_silicon();
        let x64_fallback = (report_x64_fallback && is_x86_64).then(|| path.to_owned());
        if let Some(binary) = &x64_fallback {
            logger.log(format_args!(
                "The protected system binary {binary:?} is missing from mirrord's native macOS \
                bundle and requires Rosetta. Run `mirrord diagnose sip-report` to send the report \
                to the mirrord team."
            ));
        }

        if output.exists() {
            logger.log(format_args!(
                "Using existing SIP-patched version of {path:?}: {output:?}"
            ));
            return Ok(SipPatchResult {
                path: output,
                x64_fallback,
            });
        }

        let data = std::fs::read(path)?;
        let binary_info = BinaryInfo::from_object_bytes(&data)?;

        // If the same file is executed in parallel, parallel signing could fail. So do the work on
        // a temp file, and then move it to its final destination once ready and signed.
        let temp_binary = tempfile::NamedTempFile::new()?.into_temp_path();

        logger.log(format_args!(
            "{path:?} is a SIP-protected binary, preparing a SIP-patched version at {output:?}"
        ));
        let permissions = std::fs::metadata(path)?.permissions();

        // Just the thin binary - if the file was a thin binary of a supported architecture to
        // begin with then it's the whole file, if its a fat binary then it's just a part of it.
        let binary = data
            .get(binary_info.offset..binary_info.offset + binary_info.size)
            .expect("invalid SIP binary");

        let new_rpaths = match resolve_rpaths(binary, path) {
            Ok(rpaths) => rpaths,
            Err(err) => {
                warn!("Adding Rpath loader commands to SIP-patched binary failed with {err:?}.");
                // Not stopping the SIP-patching as most binaries don't need the rpath fix.
                Vec::new()
            }
        };

        let use_codesign_binary = codesign::use_codesign_binary();

        // When no `install_name_tool` rpath edits are needed and Santa mode is off, sign the thin
        // slice in memory and write the temp file once instead of writing, re-reading, and
        // rewriting it.
        if new_rpaths.is_empty() && !use_codesign_binary {
            logger.log(format_args!("Signing {temp_binary:?}"));
            let signed = codesign::sign_bytes(binary, path, logger)?;
            drop(data);
            std::fs::write(&temp_binary, signed)?;
        } else {
            std::fs::write(&temp_binary, binary)?;
            drop(data);

            if !new_rpaths.is_empty()
                && let Err(err) = rpath::add_rpaths(&temp_binary, new_rpaths)
            {
                warn!("Adding Rpath loader commands to SIP-patched binary failed with {err:?}.");
                // Not stopping the SIP-patching as most binaries don't need the rpath fix.
            }

            logger.log(format_args!("Signing {temp_binary:?}"));
            codesign::sign_path(&temp_binary, path, use_codesign_binary, logger)?;
        }

        // Give the new signed file the same permissions as the old file.
        // This needs to happen *after* signing, because the old file might not be writable.
        // Also, signing can supposedly change permissions.
        logger.log(format_args!(
            "Setting permissions {:#o} for {temp_binary:?}",
            permissions.mode()
        ));
        std::fs::set_permissions(&temp_binary, permissions)?;

        // Move the temp binary into its final location if no other process/thread already did.
        if let Err(err) = temp_binary.persist_noclobber(&output)
            && err.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(SipError::BinaryMoveFailed(err.error));
        }

        Ok(SipPatchResult {
            path: output,
            x64_fallback,
        })
    }

    /// Create a new file at `patched_path` with the same contents as `original_path` except for
    /// the shebang which is `new_shebang`.
    fn patch_script(
        original_path: &Path,
        shebang: ScriptShebang,
        new_shebang: &Path,
        logger: &mut SipLoggerGuard<'_>,
    ) -> Result<PathBuf> {
        let patched_path = get_output_path(original_path)?;

        logger.log(format_args!(
            "Script shebang points to {:?}. \
            Preparing a patched script that uses {new_shebang:?}. \
            New script location {patched_path:?}",
            shebang.interpreter_path,
        ));

        let data = std::fs::read(original_path)?;
        let contents = data
            .get(shebang.start_of_rest_of_file..)
            .expect("original shebang size exceeds file size");
        let mut new_contents =
            Vec::with_capacity(2 + new_shebang.as_os_str().as_bytes().len() + 1 + contents.len());
        new_contents.extend_from_slice(b"#!");
        new_contents.extend_from_slice(new_shebang.as_os_str().as_bytes());
        if shebang.start_of_rest_of_file == 0 {
            // trailing newline is needed for scripts without an original shebang
            new_contents.push(b'\n');
        }
        new_contents.extend_from_slice(contents);

        std::fs::write(&patched_path, new_contents)?;

        // We set the permissions of the patched script to be like those of the original
        // script, but allowing the user to write, so that in the next run, when we are here
        // again, we have permission to overwrite the patched script (we rewrite the script
        // every run, in case it is a user script that was changed).
        let mut permissions = std::fs::metadata(original_path)?.permissions();
        let mode = permissions.mode() | 0o200; // user can write.
        permissions.set_mode(mode);
        std::fs::set_permissions(&patched_path, permissions)?;
        Ok(patched_path)
    }

    /// Entitlement required for writing, from macOS's
    /// [`sys/stat.h`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/stat.h).
    /// libc doesn't define it.
    const SF_RESTRICTED: u32 = 0x00080000;

    /// Extract shebang from first line of file.
    fn get_shebang_from_string(first_line: &str) -> Option<ScriptShebang> {
        let rest = first_line.strip_prefix("#!")?;

        let mut char_iter = rest.char_indices().skip_while(|(_, c)| c.is_whitespace()); // any whitespace directly after #!
        let (start_of_path, _first_char_of_path) = char_iter.next()?;
        let mut path_char_iter = char_iter.skip_while(|(_, c)| !c.is_whitespace()); // Any non-whitespace characters after that (path)

        let (interpreter, len_with_whitespace) =
            if let Some((path_len, _next_char)) = path_char_iter.next() {
                let total_len = path_len + 2; // +2 for #! because the index is in `rest`
                (first_line.get(start_of_path + 2..total_len)?, total_len)
            } else {
                // There is no next character after the interpreter, so the whole file is just
                // magic, whitespace and path.
                (first_line.get(start_of_path + 2..)?, first_line.len())
            };
        Some(ScriptShebang {
            interpreter_path: PathBuf::from(interpreter),
            start_of_rest_of_file: len_with_whitespace,
        })
    }

    /// Including '#!', just until whitespace, no arguments.
    /// will not be called on object files
    fn read_shebang_from_file<P: AsRef<Path>>(path: P) -> Result<Option<ScriptShebang>> {
        let f = std::fs::File::open(path)?;
        let reader = io::BufReader::new(f);
        let mut lines = reader.lines();
        let Some(first_line_res) = lines.next() else {
            trace!("No lines in script.");
            return Ok(None);
        };

        match first_line_res {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                trace!("First line of file is not utf-8. Can't read a shebang.");
                Ok(None)
            }
            Err(e) => Err(SipError::IO(e)),
            Ok(line_string) => Ok(get_shebang_from_string(&line_string)),
        }
    }

    #[derive(Debug)]
    struct ScriptShebang {
        interpreter_path: PathBuf,

        /// The index right after where the path of the interpreter ends.
        /// This is equal to the length of the the magic (`#!`) + any whitespaces + interpreter
        /// path. E.g.:
        ///
        /// !# /usr/bin/env bash
        ///                ^-- Rest of the file starts at index 15.
        start_of_rest_of_file: usize,
    }

    #[derive(Debug)]
    enum SipStatus {
        /// The executable is a script with a shebang that points to a SIP-protected binary.
        SipScript {
            path: PathBuf,
            shebang: ScriptShebang,
            interpreter_is_x86_64: bool,
        },
        /// The executable is a SIP-protected binary.
        SipBinary { path: PathBuf, is_x86_64: bool },
        /// The binary that ends up being executed is not SIP protected.
        NoSip,
    }

    /// Checks if binary is signed with `RESTRICTED` or `RUNTIME` flags.
    /// The code ignores error to allow smoother fallbacks.
    fn is_code_signed(mach: &MachFile<'_>) -> bool {
        mach.machos().iter().any(|macho| {
            macho
                .code_signature()
                .ok()
                .flatten()
                .and_then(|signature| signature.code_directory().ok().flatten())
                .is_some_and(|blob| {
                    blob.flags
                        .intersects(CodeSignatureFlags::RESTRICT | CodeSignatureFlags::RUNTIME)
                })
        })
    }

    /// Checks if the binary has the `com.apple.security.cs.allow-dyld-environment-variables`
    /// entitlement. Binaries with this entitlement allow `DYLD_INSERT_LIBRARIES` even when
    /// restricted, so they don't need SIP patching (node for example, probably for loading 3rd
    /// party dylibs).
    ///
    /// The entitlement must be `true`, because macOS strips the `DYLD_*` variables from binaries
    /// that set it to `false`, like `/usr/bin/aa` on newer macOS versions.
    fn has_dyld_entitlement(mach: &MachFile<'_>) -> bool {
        mach.machos().iter().any(|macho| {
            macho
                .code_signature()
                .ok()
                .flatten()
                .and_then(|signature| signature.entitlements().ok().flatten())
                .and_then(|entitlements| {
                    plist::Value::from_reader_xml(entitlements.as_bytes()).ok()
                })
                .and_then(|entitlements| {
                    entitlements
                        .as_dictionary()?
                        .get("com.apple.security.cs.allow-dyld-environment-variables")?
                        .as_boolean()
                })
                == Some(true)
        })
    }

    /// macOS's command line client for the keychain.
    const KEYCHAIN_CLIENT: &str = "/usr/bin/security";

    /// SIP check for binaries.
    fn is_binary_sip(
        path: &Path,
        mach: Option<&MachFile<'_>>,
        opts: SipPatchOptions,
    ) -> Result<bool> {
        // Skip patching binary if it is in the list of binaries to skip.
        if opts.skip.iter().any(|x| path.ends_with(x)) {
            trace!("Skipping SIP patch for {:?}", path);
            return Ok(false);
        }
        // Patch binary if it is in the list of binaries to patch.
        if opts.patch.iter().any(|x| path.ends_with(x)) {
            return Ok(true);
        }
        // The keychain only answers the copy of `security` that Apple signed, so a patched copy
        // makes macOS ask for the user's password on every run of a tool that keeps its
        // credentials there. It only talks to the local keychain, which mirrord has no part in.
        if path == Path::new(KEYCHAIN_CLIENT) {
            trace!("Skipping SIP patch for {:?}", path);
            return Ok(false);
        }

        let is_restricted = mach.is_some_and(is_code_signed)
            || (std::fs::metadata(path)?.st_flags() & SF_RESTRICTED) > 0;

        // Binaries that are restricted but have the DYLD environment variables entitlement
        // don't need patching — macOS will honor DYLD_INSERT_LIBRARIES for them.
        Ok(is_restricted && !mach.is_some_and(has_dyld_entitlement))
    }

    fn get_complete_path(path: &Path) -> Result<PathBuf> {
        // If which fails, try using the given path as is.
        let complete_path = which(path).unwrap_or_else(|_| path.to_path_buf());
        if !complete_path.exists() {
            return Err(FileNotFound(complete_path.to_string_lossy().to_string()));
        }
        Ok(complete_path)
    }

    fn is_in_mirrord_tmp_dir(path: &Path) -> Result<bool> {
        let canonical_path = path.canonicalize()?;
        Ok(MIRRORD_TEMP_BIN_DIR_PATH_BUF
            .canonicalize()
            .map(|x| canonical_path.starts_with(x))
            .unwrap_or_default()
            || MIRRORD_BINARIES_DIR_PATH_BUF
                .canonicalize()
                .map(|x| canonical_path.starts_with(x))
                .unwrap_or_default())
    }

    /// Checks the SF_RESTRICTED flags on a file (there might be a better check, feel free to
    /// suggest)
    /// If file is a script with shebang, the SipStatus is derived from the SipStatus of the
    /// file the shebang points to.
    fn get_sip_status(path: &str, opts: SipPatchOptions) -> Result<SipStatus> {
        let complete_path = get_complete_path(Path::new(path))?;
        // If the binary is in our temp bin dir, it's not SIP protected.
        if is_in_mirrord_tmp_dir(&complete_path)? {
            return Ok(NoSip);
        }

        // determine if file is object file
        let data = std::fs::read(&complete_path)?;
        if let Ok(mach) = MachFile::parse(data.as_ref()) {
            // file is an object file
            is_binary_sip(&complete_path, Some(&mach), opts).map(|is_sip| {
                if is_sip {
                    SipBinary {
                        path: complete_path,
                        is_x86_64: BinaryInfo::from_object_bytes(&data)
                            .is_ok_and(|binary| binary.is_x86_64),
                    }
                } else {
                    NoSip
                }
            })
        } else {
            // A shell runs a script that has no shebang with itself, so this uses `$SHELL`, or
            // `/bin/sh` when `SHELL` isn't set, as `execvp` does.
            let shebang = read_shebang_from_file(&complete_path)?.unwrap_or_else(|| {
                trace!("Did not find a shebang, defaulting to $SHELL or /bin/sh.");
                ScriptShebang {
                    interpreter_path: env::var_os("SHELL")
                        .map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::from),
                    start_of_rest_of_file: 0,
                }
            });

            let interpreter_complete_path = get_complete_path(&shebang.interpreter_path)?;
            if is_in_mirrord_tmp_dir(&interpreter_complete_path)? {
                return Ok(NoSip);
            }
            let data = std::fs::read(&interpreter_complete_path)?;
            let mach = MachFile::parse(data.as_ref()).ok();
            is_binary_sip(&interpreter_complete_path, mach.as_ref(), opts).map(|is_sip| {
                if is_sip {
                    SipScript {
                        path: complete_path,
                        shebang,
                        interpreter_is_x86_64: BinaryInfo::from_object_bytes(&data)
                            .is_ok_and(|binary| binary.is_x86_64),
                    }
                } else {
                    // The interpreter the shebang points to is not protected.
                    NoSip
                }
            })
        }
    }

    /// When patching a bundled mac application, it try to load libraries from its frameworks
    /// directory. The patch might cause it to search under the `mirrord-bin` temp dir.
    ///
    /// To make sure it can find the libraries, we set (or add to) the
    /// `DYLD_FALLBACK_FRAMEWORK_PATH` env var.
    ///
    /// Example, if we're running `/Applications/Postman.app/Contents/MacOS/Postman`, we'll add
    /// `/Applications/Postman.app/Contents/Frameworks` to that env var.
    fn set_fallback_frameworks_path_if_mac_app(path: &Path, logger: &mut SipLoggerGuard<'_>) {
        let ancestor = path
            .ancestors()
            .find(|ancestor| ancestor.extension().is_some_and(|ext| ext == "app"));
        let Some(ancestor) = ancestor else {
            return;
        };
        let frameworks_dir = ancestor.join("Contents/Frameworks").into_os_string();
        let new_value = if let Some(mut existing_value) = env::var_os(FRAMEWORKS_ENV_VAR_NAME) {
            existing_value.reserve(OsStr::new(":").len() + frameworks_dir.len());
            existing_value.push(":");
            existing_value.push(frameworks_dir);
            existing_value
        } else {
            frameworks_dir
        };
        logger.log(format_args!(
            "Found an .app ancestor, setting {FRAMEWORKS_ENV_VAR_NAME}={new_value:?}"
        ));
        unsafe { env::set_var(FRAMEWORKS_ENV_VAR_NAME, new_value) };
    }

    /// Get new path for patched version, both as PathBuf and as a string, and make the dir
    /// of the path, recursively.
    fn get_output_path(path: &Path) -> Result<PathBuf> {
        // TODO: Change output to be with hash of the contents, so that old versions of changed
        //       files do not get used. (Also change back existing file logic to always use.)

        let output = MIRRORD_TEMP_BIN_DIR_PATH_BUF.join(
            // Strip root path from binary path, as when joined it will clear the previous.
            path.strip_prefix("/").unwrap_or(path), // No prefix - no problem.
        );

        std::fs::create_dir_all(
            output
                .parent()
                .ok_or_else(|| UnlikelyError("Failed to get parent directory".to_owned()))?,
        )?;

        Ok(output)
    }

    /// Whether macOS strips `DYLD_INSERT_LIBRARIES` when `binary_path` runs as it is, unpatched:
    /// it's a SIP-protected binary, or a script whose shebang leads to one.
    ///
    /// Unlike [`sip_patch`], ignores the user's patch and skip lists, so it tells whether a binary
    /// left unpatched will load the layer. A file that can't be inspected reads as `false`.
    pub fn is_sip_protected(binary_path: &str) -> bool {
        matches!(
            get_sip_status(binary_path, SipPatchOptions::default()),
            Ok(SipBinary { .. } | SipScript { .. })
        )
    }

    /// Check if the file that the user wants to execute is a SIP protected binary
    ///
    /// (or a script starting with a shebang that leads to a SIP protected binary).
    /// If it is, create a non-protected version of the file and return `Ok(Some(patched_path))`.
    /// If it is not, `Ok(None)`.
    /// Propagate errors.
    ///
    /// Note about `SipError::TooManyFilesOpen`: We can't recover from this. The caller should act
    /// accordingly by exiting fully.
    pub fn sip_patch(
        binary_path: &str,
        opts: SipPatchOptions,
        log_info: Option<SipLogInfo>,
    ) -> Result<Option<SipPatchResult>> {
        let mut logger = log_info.as_ref().map_or_else(SipLogger::noop, |log_info| {
            SipLogger::new_at(log_info.log_destination)
        });
        let mut logger = logger.lock();

        let args = log_info
            .as_ref()
            .and_then(|info| info.args)
            .unwrap_or_default();
        let load_type = log_info
            .as_ref()
            .and_then(|info| info.load_type)
            .unwrap_or("unknown");
        logger.log(format_args!(
            "Starting SIP patch for {binary_path} with args {args:?}, load type {load_type}"
        ));

        let status = get_sip_status(binary_path, opts);
        logger.log(format_args!("Fetched SIP status: {status:?}"));

        //    ______________________________
        //  / \                             \
        // |   |  ATTENTION! DANGER AHEAD!  |
        //  \_ |                            |
        //     |  ATTENTION! DANGER AHEAD!  |
        //     |                            |
        //     |  ATTENTION! DANGER AHEAD!  |
        //     |   _________________________|___
        //     |  /                            /
        //     \_/____________________________/
        //
        // DO NOT INTRODUCE NEW TRACING LOGS OR CHANGE THE LEVEL OF EXISTING LOGS - tracing logs are
        // NOT fork safe, and have been suspected to cause issues.
        match status {
            Ok(SipScript {
                path,
                shebang,
                interpreter_is_x86_64,
            }) => {
                let patched_interpreter = patch_binary(
                    &shebang.interpreter_path,
                    interpreter_is_x86_64,
                    opts,
                    &mut logger,
                )
                .inspect(|patched_interpreter| {
                    logger.log(format_args!(
                        "Prepared patched script interpreter at {:?}",
                        patched_interpreter.path,
                    ));
                })
                .inspect_err(|error| {
                    logger.log(format_args!(
                        "Failed to prepare patched script interpreter: {error:?}"
                    ));
                })?;
                let patched_script =
                    patch_script(&path, shebang, &patched_interpreter.path, &mut logger)
                        .inspect(|patched_script| {
                            logger.log(format_args!(
                                "Prepared patched script at {patched_script:?}"
                            ));
                        })
                        .inspect_err(|error| {
                            logger.log(format_args!("Failed to prepare patched script: {error:?}"));
                        })?;
                Ok(Some(SipPatchResult {
                    path: patched_script,
                    x64_fallback: patched_interpreter.x64_fallback,
                }))
            }

            Ok(SipBinary { path, is_x86_64 }) => {
                let patched_binary = patch_binary(&path, is_x86_64, opts, &mut logger)
                    .inspect(|patched_binary| {
                        logger.log(format_args!(
                            "Prepared patched binary at {:?}",
                            patched_binary.path,
                        ));
                    })
                    .inspect_err(|error| {
                        logger.log(format_args!("Failed to prepare patched binary: {error:?}"));
                    })?;
                Ok(Some(patched_binary))
            }

            Ok(NoSip) => Ok(None),

            Err(SipError::IO(err)) if err.raw_os_error() == Some(libc::EMFILE) => {
                // The full error is: `{ code: 24, kind: Uncategorized, message: "Too many open
                // files" }`. This error was encountered in the past when using mirrord with Air
                // (hot reloader). We can't recover from this, but we can't `graceful_exit!` within
                // this crate so this error is handled by the caller.
                Err(SipError::TooManyFilesOpen(binary_path.to_owned()))
            }

            Err(SipError::IO(err)) if err.kind() == ErrorKind::NotFound => {
                // In the future, if we know there are other kind of error we can ignore, add them
                // to this match arm
                trace!(
                    "Checking the SIP status of {binary_path} (or of the binary in its shebang, if \
                    applicable) failed with {err:?}. Continuing without SIP-sidestepping.\
                    This type of `error` happens during normal execution flow."
                );
                // E.g. `env` tries to execute a bunch of non-existing files and fails, and
                // that's just its valid flow.
                Ok(None)
            }

            Err(err) => {
                trace!(
                    "Checking the SIP status of {binary_path} (or of the binary in its shebang, if \
                    applicable) failed with {err:?}. Continuing without SIP-sidestepping.\
                    This is not necessarily an error."
                );
                // We know that `NotFound` errors may occur here as part of normal execution, and
                // that other errors may also occur normally, hence why we discard this error. In
                // the case that tracing logs are not being printed, the configuration for
                // `experimental.sip_log_destination` can be used to print this error to a file.
                Ok(None)
            }
        }
    }

    /// Extracts the bundled apple utils archive into `binaries_dir`.
    ///
    /// We record the last extracted version (see [`APPLE_UTILS_VERSION`]) in
    /// [`MIRRORD_BINARIES_VERSION_PATH_BUF`] and only re-extract when it doesn't match (or when
    /// nothing was extracted yet), so that upgrading the CLI refreshes stale binaries while
    /// repeated runs of the same version stay cheap.
    pub fn extract_sip_binaries(binaries_dir: &Path, archive_bytes: &[u8]) -> Result<()> {
        let version_path = &*MIRRORD_BINARIES_VERSION_PATH_BUF;
        // The version marker is always under `.mirrord`.
        let cache_dir = version_path.parent().expect("missing SIP cache directory");
        std::fs::create_dir_all(cache_dir)?;
        // Extraction replaces `binaries_dir`, so lock its parent. Opening the parent read-only
        // also lets sessions reuse a bundle from a read-only cache.
        let lock = std::fs::File::open(cache_dir)?;
        fs4::fs_std::FileExt::lock_exclusive(&lock)?;
        match std::fs::read_to_string(version_path) {
            Ok(extracted) if extracted == APPLE_UTILS_VERSION => {
                debug!(
                    version = APPLE_UTILS_VERSION,
                    "Apple utils binaries already match this version, skipping extraction"
                );
                return Ok(());
            }
            Ok(extracted) => {
                debug!(
                    extracted,
                    expected = APPLE_UTILS_VERSION,
                    "Apple utils binaries version mismatch, re-extracting"
                );
            }
            Err(_) => {
                debug!(
                    version = APPLE_UTILS_VERSION,
                    "No extracted apple utils binaries found, extracting"
                );
            }
        }

        if binaries_dir.exists() {
            std::fs::remove_dir_all(binaries_dir)?;
        }
        std::fs::create_dir_all(binaries_dir)?;
        let gz = flate2::read::GzDecoder::new(Cursor::new(archive_bytes));
        let mut archive = tar::Archive::new(gz);
        archive.unpack(binaries_dir)?;

        std::fs::write(version_path, APPLE_UTILS_VERSION)?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use std::io::Write;

        use super::*;

        #[test]
        fn is_sip_true() {
            assert!(matches!(
                get_sip_status("/bin/ls", SipPatchOptions::default()),
                Ok(SipBinary { .. })
            ));
        }

        #[test]
        fn is_sip_false() {
            let mut f = tempfile::NamedTempFile::new().unwrap();
            let data = std::fs::read("/bin/ls").unwrap();
            f.write_all(&data).unwrap();
            f.flush().unwrap();
            assert!(matches!(
                get_sip_status(f.path().to_str().unwrap(), SipPatchOptions::default()).unwrap(),
                NoSip
            ));
        }

        #[test]
        fn is_sip_notfound() {
            let err = get_sip_status(
                "/donald/duck/was/a/duck/not/a/quack/a/duck",
                SipPatchOptions::default(),
            )
            .unwrap_err();
            assert!(err.to_string().contains("executable file not found"));
        }

        /// Verify the SIP-patch worked.
        ///
        /// Run the given binary with `DYLD_PRINT_LIBRARIES=1`. This env var asks dyld to print all
        /// the mach-o images loaded to the process. However, it is stripped away by SIP, so we can
        /// use it to test the patch worked. If we're getting libsystem_kernel.dylib printed, it
        /// means the binary is not SIP protected.
        fn run_and_verify_dyld_print(patched_bin_path: &Path) {
            let output = std::process::Command::new(patched_bin_path)
                .env("DYLD_PRINT_LIBRARIES", "1")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("libsystem_kernel.dylib"),
                "{} didn't print its libraries, so dyld ignored DYLD_PRINT_LIBRARIES. It exited \
                 with {}, and printed:\n{stderr}",
                patched_bin_path.display(),
                output.status,
            );
        }

        /// Call `patch_binary` directly (it's a private function), verify the patched binary
        /// is no longer protected, and DYLD_PRINT_LIBRARIES is respected when running with it.
        fn patch_binary_and_verify_dyld_print(bin_path: &str) {
            let patched_bin_path = patch_binary(
                bin_path.as_ref(),
                false,
                Default::default(),
                &mut SipLogger::noop().lock(),
            )
            .unwrap();
            assert!(matches!(
                get_sip_status(
                    patched_bin_path
                        .path
                        .to_str()
                        .expect("patched path must be UTF-8"),
                    SipPatchOptions::default()
                )
                .unwrap(),
                NoSip
            ));
            // Check DYLD_* features work on patched binary:
            run_and_verify_dyld_print(&patched_bin_path.path);
        }

        /// Call `sip_patch` (it's the public function this crate exposes), verify the patched
        /// binary is no longer protected, and DYLD_PRINT_LIBRARIES is respected when running with
        /// it.
        fn patch_sip_and_verify_dyld_print(executable_path: &str) {
            let patched_bin_path = sip_patch(executable_path, SipPatchOptions::default(), None)
                .unwrap()
                .unwrap();
            assert!(matches!(
                get_sip_status(&patched_bin_path.path_string(), SipPatchOptions::default())
                    .unwrap(),
                NoSip
            ));
            // Check DYLD_* features work on patched binary:
            run_and_verify_dyld_print(patched_bin_path.path.as_ref());
        }

        #[test]
        fn patch_binary_fat() {
            patch_binary_and_verify_dyld_print("/bin/ls");
        }

        /// Signs a copy of `/bin/wait4path` ad hoc with `flags`, and with the
        /// `allow-dyld-environment-variables` entitlement set to `dyld_entitlement`, if it's given.
        ///
        /// The tests sign their own binary, because no binary in `/bin/` has a code signature flag
        /// set, and the entitlements of Apple's binaries change between macOS versions.
        ///
        /// `wait4path` is the smallest binary in `/bin/` that does nothing without arguments.
        fn sign_wait4path(
            flags: CodeSignatureFlags,
            dyld_entitlement: Option<bool>,
        ) -> tempfile::NamedTempFile {
            let signed_temp_file = tempfile::NamedTempFile::new().unwrap();

            let mut settings = mirrord_apple_codesign::SigningSettings::default();
            settings.set_code_signature_flags(flags);
            settings.set_binary_identifier(
                signed_temp_file
                    .path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy(),
            );
            if let Some(dyld_entitlement) = dyld_entitlement {
                settings
                    .set_entitlements_xml(format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict><key>com.apple.security.cs.allow-dyld-environment-variables</key><{dyld_entitlement}/></dict></plist>"#
                    ))
                    .unwrap();
            }
            let data = std::fs::read("/bin/wait4path").unwrap();
            // The copy keeps only the slice that `patch_binary` takes, x86_64 on Apple Silicon,
            // because macOS 26.3 kills the other slice, arm64e, with SIGILL once Apple's signature
            // is gone.
            let slice = BinaryInfo::from_object_bytes(&data).unwrap();
            let unsigned_temp_file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(
                unsigned_temp_file.path(),
                data.get(slice.offset..slice.offset + slice.size).unwrap(),
            )
            .unwrap();
            // The signed copy, and the binary that `sip_patch` makes of it, take this file's mode,
            // so it must be executable like `wait4path`.
            std::fs::set_permissions(
                unsigned_temp_file.path(),
                std::fs::metadata("/bin/wait4path").unwrap().permissions(),
            )
            .unwrap();

            settings
                .sign_path(unsigned_temp_file.path(), signed_temp_file.path())
                .unwrap();

            signed_temp_file
        }

        /// A binary with the runtime flag and the `allow-dyld-environment-variables` entitlement
        /// set to `true` keeps `DYLD_INSERT_LIBRARIES`, so `sip_patch` leaves it alone.
        #[test]
        fn entitled_binary_is_not_sip() {
            let signed_temp_file = sign_wait4path(
                CodeSignatureFlags::ADHOC | CodeSignatureFlags::RUNTIME,
                Some(true),
            );

            let result = sip_patch(
                signed_temp_file.path().to_str().unwrap(),
                SipPatchOptions::default(),
                None,
            )
            .unwrap();
            assert!(result.is_none(), "entitled binary should not need patching");
            run_and_verify_dyld_print(signed_temp_file.path());
        }

        /// macOS removes `DYLD_INSERT_LIBRARIES` from a binary whose entitlement is `false`, so
        /// `sip_patch` must patch it.
        #[test]
        fn binary_with_false_entitlement_is_patched() {
            let signed_temp_file = sign_wait4path(
                CodeSignatureFlags::ADHOC | CodeSignatureFlags::RUNTIME,
                Some(false),
            );

            patch_sip_and_verify_dyld_print(signed_temp_file.path().to_str().unwrap());
        }

        /// Test that after patching we can Successfully use DYLD features on a binary that had
        /// [the runtime flag](https://developer.apple.com/documentation/security/seccodesignatureflags/runtime)
        /// set before the patch.
        #[test]
        fn patch_binary_with_runtime_flag() {
            let signed_temp_file = sign_wait4path(
                CodeSignatureFlags::ADHOC
                    | CodeSignatureFlags::RUNTIME
                    | CodeSignatureFlags::RESTRICT,
                None,
            );

            patch_sip_and_verify_dyld_print(signed_temp_file.path().to_str().unwrap());
        }

        /// Test that when a fat binary contains an arm64 binary, that binary is used and patching
        /// works.
        ///
        /// This assumes `/usr/bin/file` is present and contains an arm64 binary.
        #[test]
        fn patch_binary_fat_with_arm64() {
            let path = "/usr/bin/file";
            let patched_path_buf = patch_binary(
                path.as_ref(),
                false,
                Default::default(),
                &mut SipLogger::noop().lock(),
            )
            .unwrap();
            let patched_path = patched_path_buf.path.to_str().unwrap();
            assert!(matches!(
                get_sip_status(patched_path, SipPatchOptions::default()).unwrap(),
                SipStatus::NoSip
            ));
            // Check DYLD_* features work on it:
            let output = std::process::Command::new(patched_path)
                .env("DYLD_PRINT_LIBRARIES", "1")
                .output()
                .unwrap();
            assert!(String::from_utf8_lossy(&output.stderr).contains("libsystem_kernel.dylib"));

            // Check that the binary was chosen according to the architecture.
            let data = std::fs::read(patched_path).unwrap();
            let file_kind = FileKind::parse(&data[..]).unwrap();
            assert_eq!(file_kind, FileKind::MachO64);
            let header: &MachHeader64<Endianness> = MachHeader::parse(&data[..], 0).unwrap();
            let cpu_type = header.cputype(Endianness::default());
            #[cfg(target_arch = "aarch64")]
            assert_eq!(cpu_type, macho::CPU_TYPE_ARM64);
            #[cfg(target_arch = "x86_64")]
            assert_eq!(cpu_type, macho::CPU_TYPE_X86_64);
        }

        fn test_patch_script(script_contents: &str) {
            let mut original_file = tempfile::NamedTempFile::new().unwrap();
            original_file.write_all(script_contents.as_ref()).unwrap();
            original_file.flush().unwrap();
            let permissions = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&original_file, permissions).unwrap();
            let patched_path = sip_patch(
                original_file.path().to_str().unwrap(),
                SipPatchOptions::default(),
                None,
            )
            .unwrap()
            .unwrap();
            // Check DYLD_* features work on it:
            let output = std::process::Command::new(&patched_path.path)
                .env("DYLD_PRINT_LIBRARIES", "1")
                .output()
                .unwrap();
            assert!(String::from_utf8_lossy(&output.stderr).contains("libsystem_kernel.dylib"));
        }

        #[test]
        fn sip_patch_for_script_with_shebang() {
            test_patch_script("#!/usr/bin/env bash\necho hello\n");
        }

        #[test]
        fn sip_patch_for_script_with_no_shebang() {
            test_patch_script("echo hello\n");
        }

        #[test]
        fn sip_patch_for_script_with_spaced_shebang() {
            test_patch_script("#! /usr/bin/env bash\necho hello\n");
        }

        #[test]
        fn sip_patch_for_script_with_many_spaces_shebang() {
            test_patch_script("#!    /usr/bin/env bash\necho hello\n");
        }

        #[test]
        fn shebang_from_string() {
            let contents = "#!/usr/bin/env bash\n".to_owned();
            assert_eq!(
                get_shebang_from_string(&contents)
                    .unwrap()
                    .interpreter_path
                    .to_str()
                    .unwrap(),
                "/usr/bin/env"
            );
        }

        #[test]
        fn shebang_from_string_with_space() {
            let contents = "#! /usr/bin/env bash\n".to_owned();
            assert_eq!(
                get_shebang_from_string(&contents)
                    .unwrap()
                    .interpreter_path
                    .to_str()
                    .unwrap(),
                "/usr/bin/env"
            );
            let contents = "#!     /usr/bin/env bash\n".to_owned();
            assert_eq!(
                get_shebang_from_string(&contents)
                    .unwrap()
                    .interpreter_path
                    .to_str()
                    .unwrap(),
                "/usr/bin/env"
            );
        }

        /// Run `sip_patch` on a script with a shebang that points to `env`, verify that a path to
        /// a new script is returned, in which the shebang points to a patched version of `env`
        /// that is not SIPed.
        #[test]
        fn patch_shebang_and_binary() {
            let mut script = tempfile::NamedTempFile::new().unwrap();
            let script_contents = "#!/usr/bin/env bash\nexit\n";
            script.write_all(script_contents.as_ref()).unwrap();
            script.flush().unwrap();
            let changed_script_path = sip_patch(
                script.path().to_str().unwrap(),
                SipPatchOptions::default(),
                None,
            )
            .unwrap()
            .unwrap();
            let new_shebang = read_shebang_from_file(changed_script_path.path)
                .unwrap()
                .unwrap();
            let new_interpreter_path = new_shebang.interpreter_path.to_str().unwrap();
            // Check DYLD_* features work on it:
            let output = std::process::Command::new(new_interpreter_path)
                .env("DYLD_PRINT_LIBRARIES", "1")
                .output()
                .unwrap();
            assert!(String::from_utf8_lossy(&output.stderr).contains("libsystem_kernel.dylib"));
        }

        /// Test that patching the same script twice does not lead to an error.
        /// This is a regression test for a bug where patching a script to which the user did not
        /// have write permissions would fail the second time, because we could not overwrite the
        /// patched script, due to lack of write permissions.
        #[test]
        fn patch_twice() {
            let mut script = tempfile::NamedTempFile::new().unwrap();
            let script_contents = "#!/bin/bash\nexit\n";
            script.write_all(script_contents.as_ref()).unwrap();
            script.flush().unwrap();

            let path = script.path();

            let permissions = std::fs::Permissions::from_mode(0o555); // read and execute, no write.
            std::fs::set_permissions(path, permissions).unwrap();

            let path_str = path.to_str().unwrap();
            let _ = sip_patch(path_str, SipPatchOptions::default(), None)
                .unwrap()
                .unwrap();
            let _ = sip_patch(path_str, SipPatchOptions::default(), None)
                .unwrap()
                .unwrap();
        }

        /// Run `sip_patch` on a file that has a shebang that points to itself and verify that we
        /// don't get stuck in a recursion until the stack overflows.
        #[test]
        fn cyclic_shebangs() {
            let mut script = tempfile::NamedTempFile::new().unwrap();
            let contents = "#!".to_owned() + script.path().to_str().unwrap();
            script.write_all(contents.as_bytes()).unwrap();
            script.flush().unwrap();
            let res = sip_patch(
                script.path().to_str().unwrap(),
                SipPatchOptions::default(),
                None,
            );
            assert!(matches!(res, Ok(None)));
        }

        #[test]
        fn set_fallback_frameworks_path() {
            let example_path = "/Applications/Postman.app/Contents/MacOS/Postman";
            let frameworks_path = "/Applications/Postman.app/Contents/Frameworks";
            let is_frameworks_path = |path: &str| path == frameworks_path;

            // Verify that the path was not there before.
            assert!(
                !env::var(FRAMEWORKS_ENV_VAR_NAME)
                    .map(|value| value.split(':').any(is_frameworks_path))
                    .unwrap_or_default()
            );

            set_fallback_frameworks_path_if_mac_app(
                Path::new(example_path),
                &mut SipLogger::noop().lock(),
            );

            // Verify that the path is there after.
            assert!(
                env::var(FRAMEWORKS_ENV_VAR_NAME)
                    .unwrap()
                    .split(':')
                    .any(is_frameworks_path)
            );
        }

        #[test]
        fn skip_patch() {
            let signed_temp_file = tempfile::NamedTempFile::new().unwrap();
            let signed_temp_file_path = signed_temp_file.path().to_str().unwrap();

            let mut settings = mirrord_apple_codesign::SigningSettings::default();

            settings
                .set_code_signature_flags(CodeSignatureFlags::ADHOC | CodeSignatureFlags::RESTRICT);
            settings.set_binary_identifier(
                signed_temp_file
                    .path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy(),
            );
            settings
                .sign_path("/bin/ls", signed_temp_file.path())
                .unwrap();
            assert!(matches!(
                get_sip_status(signed_temp_file_path, SipPatchOptions::default()).unwrap(),
                SipStatus::SipBinary { .. },
            ));
            assert!(matches!(
                get_sip_status(
                    signed_temp_file_path,
                    SipPatchOptions {
                        patch: &[],
                        skip: &[signed_temp_file_path.to_owned()],
                        sip_binaries_dir: None,
                    }
                )
                .unwrap(),
                SipStatus::NoSip,
            ));
        }
    }
}

pub use main::*;
