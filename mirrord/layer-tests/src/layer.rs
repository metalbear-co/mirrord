//! [`Layer`], the layer that a test runs its app under.

/// The layer that a test runs its app under. A test that applies to both layers takes it as a
/// parameter, so that it runs once under each layer that the platform has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// The library that `mirrord exec` loads into the app: the `LD_PRELOAD` layer,
    /// `mirrord-layer`, with `LD_PRELOAD` on Linux and `DYLD_INSERT_LIBRARIES` on macOS, and
    /// `mirrord-layer-win` by injection on Windows. It can't load into a statically linked
    /// program.
    Preload,

    /// The seccomp layer, `mirrord-layer-linux`, which runs the app under
    /// `mirrord layer-linux wrapper`.
    #[cfg(target_os = "linux")]
    Seccomp,
}
