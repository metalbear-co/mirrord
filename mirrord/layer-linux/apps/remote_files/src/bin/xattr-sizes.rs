//! The `xattr-sizes` program, see [`layer_linux_app_remote_files::helpers::xattr_sizes`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::xattr_sizes::main();
}
