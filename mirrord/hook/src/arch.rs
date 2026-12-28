#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "x86_64")]
mod x86_64;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use aarch64::has_ptrauth;
#[cfg(target_arch = "aarch64")]
pub(crate) use aarch64::{
    prepare_probe, prepare_replace, resolve_target, sign_code_pointer, strip_code_pointer,
};
#[cfg(target_arch = "x86_64")]
pub(crate) use x86_64::{
    prepare_probe, prepare_replace, resolve_target, sign_code_pointer, strip_code_pointer,
};
