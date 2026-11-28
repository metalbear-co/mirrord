//! The `uname-child` program, see [`layer_linux_app_remote_files::helpers::uname_child`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::uname_child::main()
}
