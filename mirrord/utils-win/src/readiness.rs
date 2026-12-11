//! The names of the two events a launched process's layer reports its startup through.
//!
//! The launcher creates both, named after the process's pid, before it loads the layer, and the
//! layer sets one of them. When the launcher stops waiting before either is set, it hands the wait
//! to the session's crash monitor, which opens both by these names (see `diagnostics::monitor`).
//!
//! Only the names live here. The protocol itself (which event wins, what each outcome means) is
//! the launcher's: `mirrord_layer_lib::process::windows::sync`.

/// The event the layer sets once it is ready.
pub fn ready_event_name(pid: u32) -> String {
    format!("mirrord_layer_init_{pid}")
}

/// The event the layer sets when it gives up.
pub fn failed_event_name(pid: u32) -> String {
    format!("mirrord_layer_init_failed_{pid}")
}
