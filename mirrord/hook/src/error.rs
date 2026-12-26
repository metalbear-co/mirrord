use thiserror::Error;

/// Result type returned by `mirrord-hook` operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by `mirrord-hook`.
#[derive(Debug, Error)]
pub enum Error {
    #[error("target or replacement pointer is null")]
    NullTarget,

    #[error("function at {0:#x} is already hooked")]
    AlreadyReplaced(usize),

    #[error("function at {addr:#x} is too small to hook (available {available}, needed {needed})")]
    FunctionTooSmall {
        addr: usize,
        available: usize,
        needed: usize,
    },

    #[error("unsupported instruction while relocating {addr:#x}: {detail}")]
    UnsupportedInstruction { addr: usize, detail: String },

    #[error("memory protection change failed at {addr:#x} (len {len}): code {code}")]
    MemoryProtectFailed { addr: usize, len: usize, code: i32 },

    #[error("executable memory allocation failed: code {code}")]
    MemoryAllocFailed { code: i32 },

    #[error("a running thread remained inside the patch window at {addr:#x}")]
    ThreadInPatchRange { addr: usize },

    #[error("failed to find export for name `{0}`")]
    NoExportName(String),

    #[cfg(target_os = "linux")]
    #[error("failed to find symbol for name `{0}`")]
    NoSymbolName(String),

    #[cfg(target_os = "linux")]
    #[error("failed to find module for name `{0}`")]
    NoModuleName(String),
}
