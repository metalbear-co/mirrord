use super::RemoteDir;

/// The stream of a directory dummy.
pub(super) struct DirState {
    /// The current remote stream, which a new stream replaces when the directory is rewound.
    stream: RemoteDir,
}

impl DirState {
    /// The state of a new `stream`, which is at its start.
    pub(super) fn new(stream: RemoteDir) -> Self {
        Self { stream }
    }
}
