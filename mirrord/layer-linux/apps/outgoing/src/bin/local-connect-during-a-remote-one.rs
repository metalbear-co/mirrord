//! The `local-connect-during-a-remote-one` program, see [`layer_linux_app_outgoing::local_connect_during_a_remote_one`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(
        layer_linux_app_outgoing::local_connect_during_a_remote_one::main,
    );
}
