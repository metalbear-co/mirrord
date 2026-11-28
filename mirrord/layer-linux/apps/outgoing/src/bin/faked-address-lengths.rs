//! The `faked-address-lengths` program, see [`layer_linux_app_outgoing::faked_address_lengths`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::faked_address_lengths::main);
}
