//! Copying of remote files into a local directory, before the user process starts.
//!
//! Unix only: the copies exist for the file hooks to serve, and those are unix only.
//!
//! Applications that repeatedly read the same remote files (e.g. an HTTP server reading
//! `/etc/ssl` on every request) pay a round trip to the agent on every read. The paths listed in
//! `feature.fs.prefetch` are instead copied once, here, into a private temporary directory. The
//! layer then serves reads of those paths from that copy, without involving the agent at all.
//!
//! The copy mirrors the remote layout: remote `/etc/ssl/cert.pem` is stored at
//! `<root>/etc/ssl/cert.pem`. The layer can therefore map a requested path to its local copy by
//! path alone, and fall back to the remote when there is no local copy. That fallback is what
//! makes the error handling here safe: prefetching is only an optimization, so a path that could
//! not be copied is reported and skipped rather than failing the whole run.

use std::{
    collections::HashSet,
    fmt::Debug,
    fs::{self, File, Permissions},
    io::{self, Write},
    mem,
    ops::Not,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use mirrord_config::MIRRORD_FS_PREFETCH_DIR;
use mirrord_progress::Progress;
use mirrord_protocol::file::{
    CloseDirRequest, CloseFileRequest, FdOpenDirRequest, MetadataInternal, OpenFileRequest,
    OpenOptionsInternal, READDIR_BATCH_VERSION, ReadDirBatchRequest, ReadDirRequest,
    ReadFileRequest, XstatRequest,
};
use mirrord_protocol_api::client::{ClientError, MirrordClient, MirrordClientRetry, SimpleRequest};
use nix::libc;
use thiserror::Error;
use tracing::Level;
use uuid::Uuid;

/// How much of a file we ask for in a single [`ReadFileRequest`].
const READ_CHUNK_SIZE: u64 = 128 * 1024;

/// How many directory entries we ask for in a single [`ReadDirBatchRequest`].
const READDIR_BATCH_SIZE: usize = 128;

/// Appended to the name of a file while it is being filled.
const PARTIAL_SUFFIX: &str = ".mirrord-partial";

#[derive(Debug, Error)]
pub(crate) enum PrefetchError {
    #[error("failed to create local directory `{0}`: {1}")]
    CreateDir(PathBuf, io::Error),

    #[error("failed to write local file `{0}`: {1}")]
    WriteFile(PathBuf, io::Error),

    #[error("failed to set permissions of `{0}`: {1}")]
    SetPermissions(PathBuf, io::Error),

    #[error("agent request failed: {0}")]
    Request(#[from] ClientError),

    #[error("`{0}` is neither a regular file nor a directory")]
    UnsupportedFileType(PathBuf),
}

/// Copies `paths` and everything below them from the remote filesystem into a fresh local
/// directory, and returns that directory.
///
/// Only a failure to create the directory itself is fatal. Paths that could not be copied are
/// reported through `progress` and left out, to be read from the remote as usual.
#[tracing::instrument(level = Level::TRACE, skip_all, err)]
pub(crate) async fn prefetch_remote_paths<P: Progress>(
    client: &MirrordClient,
    paths: &[String],
    timeout: Duration,
    progress: &P,
) -> Result<PathBuf, PrefetchError> {
    let mut progress = progress.subtask("prefetching remote files");

    let root = std::env::temp_dir().join(format!("mirrord-prefetch-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).map_err(|error| PrefetchError::CreateDir(root.clone(), error))?;

    let mut downloader = Downloader {
        client,
        timeout,
        root: root.clone(),
        visited_directories: Default::default(),
        directory_modes: Default::default(),
        batched_readdir: READDIR_BATCH_VERSION.matches(client.protocol_version()),
    };

    let roots = independent_roots(paths);

    let mut prefetched = 0;
    for &path in &roots {
        match downloader.download_tree(path).await {
            Ok(()) => prefetched += 1,
            Err(error) => progress.warning(&format!(
                "failed to prefetch `{}`: {error}. It will be read from the remote instead.",
                path.display()
            )),
        }
    }

    // Directory permissions are applied only once the whole tree is in place, because a remote
    // directory that denies writes to its owner would otherwise stop us from filling its local
    // copy.
    for (path, mode) in downloader.directory_modes {
        if let Err(error) = set_permissions(&path, mode) {
            progress.warning(&format!("{error}"));
        }
    }

    progress.success(Some(&format!(
        "prefetched {prefetched}/{} path(s)",
        roots.len()
    )));

    Ok(root)
}

fn independent_roots(paths: &[String]) -> Vec<&Path> {
    let mut paths = paths.iter().map(Path::new).collect::<Vec<_>>();
    // Ordering by components puts a directory immediately before everything inside it, so each
    // path need only be checked against the last one kept.
    paths.sort_unstable();

    let mut roots = Vec::<&Path>::with_capacity(paths.len());
    for path in paths {
        if roots
            .last()
            .is_some_and(|root| path.starts_with(root))
            .not()
        {
            roots.push(path);
        }
    }

    roots
}

/// Deletes the copies made by [`prefetch_remote_paths`] when whoever holds it gives up on them.
pub(crate) struct PrefetchedFilesGuard(PathBuf);

impl PrefetchedFilesGuard {
    /// Takes ownership of `directory`.
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self(directory)
    }

    /// Takes ownership of the directory named by `MIRRORD_FS_PREFETCH_DIR`, when there is one.
    pub(crate) fn from_env() -> Option<Self> {
        std::env::var_os(MIRRORD_FS_PREFETCH_DIR).map(|directory| Self(directory.into()))
    }

    /// The directory held.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Leaves the copies in place, for whoever is responsible for them next.
    ///
    /// This leaks the [`PathBuf`], a handful of bytes once per session, which is the price of not
    /// running the deletion below on a directory that is still in use.
    pub(crate) fn release(self) {
        mem::forget(self);
    }
}

impl Drop for PrefetchedFilesGuard {
    fn drop(&mut self) {
        match fs::remove_dir_all(&self.0) {
            Ok(()) => {
                tracing::debug!(directory = %self.0.display(), "Removed prefetched files")
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                directory = %self.0.display(),
                %error,
                "Failed to remove the directory holding prefetched files",
            ),
        }
    }
}

struct Downloader<'a> {
    client: &'a MirrordClient,
    timeout: Duration,
    /// Local directory the remote layout is mirrored into.
    root: PathBuf,
    /// Remote `(device_id, inode)` pairs of the directories copied
    /// for the configured path currently being handled.
    ///
    /// Symlinks are followed, so without this a symlink pointing back
    /// up its own tree would make us recurse forever.
    visited_directories: HashSet<(u64, u64)>,
    /// Permissions to apply to copied directories once the copy is complete.
    directory_modes: Vec<(PathBuf, u32)>,
    /// Whether the agent supports [`ReadDirBatchRequest`].
    batched_readdir: bool,
}

impl Downloader<'_> {
    /// Closes a remote file or directory the download opened.
    ///
    /// Prefetch only reads, so a failed close says nothing about what was copied, and must not
    /// fail the copy or skip its cleanup: the error is only logged, and so is a close the agent
    /// doesn't answer within the request timeout. A close refers to a remote descriptor, so it's
    /// sent once and never retried.
    async fn close_remote<R: SimpleRequest + Clone + Debug + Sync>(&self, request: R) {
        if let Err(error) = self
            .client
            .make_request_retry(request.clone(), self.timeout)
            .await
        {
            tracing::warn!(?request, %error, "Failed to close a prefetched remote file");
        }
    }

    /// Copies `path`, and everything below it when it is a directory.
    ///
    /// The copy of a configured path is all or nothing: the first failure gives up on the tree
    /// and takes whatever was copied of it so far. The layer decides what to serve by looking for
    /// a local copy, so anything left behind would be served for the rest of the session in place
    /// of the remote file - a half written file read as the whole of it, a directory whose
    /// listing failed read as empty, or one missing an entry read as complete.
    async fn download_tree(&mut self, path: &Path) -> Result<(), PrefetchError> {
        self.visited_directories.clear();

        let mut pending = vec![path.to_path_buf()];
        let mut is_root = true;
        let mut failure = None;

        while let Some(remote) = pending.pop() {
            match self.download_one(&remote).await {
                Ok(children) => pending.extend(children),
                Err(PrefetchError::UnsupportedFileType(path)) if is_root.not() => {
                    tracing::debug!(
                        path = %path.display(),
                        "Not prefetching a path that is neither a regular file nor a directory",
                    )
                }

                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }

            is_root = false;
        }

        match failure {
            Some(error) => {
                self.discard(path);

                Err(error)
            }
            None => Ok(()),
        }
    }

    /// Removes the copy of the tree rooted at `remote`, and forgets the permissions owed to it.
    fn discard(&mut self, remote: &Path) {
        let local = self.local_path(remote);

        self.directory_modes
            .retain(|(directory, _)| directory.starts_with(&local).not());

        let removed = if local.is_dir() {
            fs::remove_dir_all(&local)
        } else {
            fs::remove_file(&local)
        };

        match removed {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::error!(
                path = %local.display(),
                %error,
                "Failed to remove a partially copied path, which leaves it to be served in place \
                 of the remote one",
            ),
        }
    }

    /// Copies a single remote path, returning the children to visit when it is a directory.
    async fn download_one(&mut self, remote: &Path) -> Result<Vec<PathBuf>, PrefetchError> {
        let metadata = self.xstat(remote).await?;
        let local = self.local_path(remote);

        // The mode is the target's and the constants are this machine's, which agree on these
        // bits on every unix the CLI is built for. `mode_t` is `u16` on macOS and `u32` on Linux,
        // hence a cast rather than a conversion.
        match metadata.mode as libc::mode_t & libc::S_IFMT {
            libc::S_IFDIR => {
                if self
                    .visited_directories
                    .insert((metadata.device_id, metadata.inode))
                    .not()
                {
                    return Ok(Vec::new());
                }

                fs::create_dir_all(&local)
                    .map_err(|error| PrefetchError::CreateDir(local.clone(), error))?;
                self.directory_modes.push((local, metadata.mode));

                let entries = self.read_dir(remote).await?;

                Ok(entries
                    .into_iter()
                    .map(|entry| remote.join(entry))
                    .collect())
            }

            libc::S_IFREG => {
                self.download_file(remote, &local, metadata.mode).await?;

                Ok(Vec::new())
            }

            _ => Err(PrefetchError::UnsupportedFileType(remote.to_path_buf())),
        }
    }

    async fn xstat(&self, remote: &Path) -> Result<MetadataInternal, PrefetchError> {
        let response = self
            .client
            .make_request_retry(
                XstatRequest {
                    path: Some(remote.to_path_buf()),
                    fd: None,
                    follow_symlink: true,
                },
                self.timeout,
            )
            .await?;

        Ok(response.metadata)
    }

    async fn open_remote(&self, remote: &Path) -> Result<u64, PrefetchError> {
        let response = self
            .client
            .make_request_retry(
                OpenFileRequest {
                    path: remote.to_path_buf(),
                    open_options: OpenOptionsInternal {
                        read: true,
                        ..Default::default()
                    },
                },
                self.timeout,
            )
            .await?;

        Ok(response.fd)
    }

    async fn download_file(
        &self,
        remote: &Path,
        local: &Path,
        mode: u32,
    ) -> Result<(), PrefetchError> {
        if let Some(parent) = local.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| PrefetchError::CreateDir(parent.to_path_buf(), error))?;
        }

        let mut partial = local.as_os_str().to_owned();
        partial.push(PARTIAL_SUFFIX);
        let partial = PathBuf::from(partial);

        let fd = self.open_remote(remote).await?;
        let result = self.copy_contents(fd, &partial).await;
        self.close_remote(CloseFileRequest { fd }).await;

        if let Err(error) = result {
            let _ = fs::remove_file(&partial);

            return Err(error);
        }

        set_permissions(&partial, mode)?;

        fs::rename(&partial, local)
            .map_err(|error| PrefetchError::WriteFile(local.to_path_buf(), error))
    }

    async fn copy_contents(&self, fd: u64, local: &Path) -> Result<(), PrefetchError> {
        let mut file = File::create(local)
            .map_err(|error| PrefetchError::WriteFile(local.to_path_buf(), error))?;

        loop {
            let response = self
                .client
                .make_request_retry(
                    ReadFileRequest {
                        remote_fd: fd,
                        buffer_size: READ_CHUNK_SIZE,
                    },
                    self.timeout,
                )
                .await?;

            if response.read_amount == 0 {
                break Ok(());
            }

            file.write_all(response.bytes.as_ref())
                .map_err(|error| PrefetchError::WriteFile(local.to_path_buf(), error))?;
        }
    }

    /// Lists the names of the entries of the remote directory at `remote`.
    async fn read_dir(&self, remote: &Path) -> Result<Vec<String>, PrefetchError> {
        let fd = self.open_remote(remote).await?;

        let dir_fd = match self
            .client
            .make_request_retry(FdOpenDirRequest { remote_fd: fd }, self.timeout)
            .await
        {
            Ok(response) => response.fd,
            Err(error) => {
                self.close_remote(CloseFileRequest { fd }).await;

                return Err(error.into());
            }
        };

        let entries = self.drain_dir(dir_fd).await;

        self.close_remote(CloseDirRequest { remote_fd: dir_fd })
            .await;
        self.close_remote(CloseFileRequest { fd }).await;

        entries
    }

    async fn drain_dir(&self, dir_fd: u64) -> Result<Vec<String>, PrefetchError> {
        let mut entries = Vec::new();

        // HACK ideally this would be handled by protocol-api
        if self.batched_readdir {
            loop {
                let response = self
                    .client
                    .make_request_retry(
                        ReadDirBatchRequest {
                            remote_fd: dir_fd,
                            amount: READDIR_BATCH_SIZE,
                        },
                        self.timeout,
                    )
                    .await?;

                let received = response.dir_entries.len();
                entries.extend(response.dir_entries.into_iter().map(|entry| entry.name));

                if received < READDIR_BATCH_SIZE {
                    break;
                }
            }
        } else {
            while let Some(entry) = self
                .client
                .make_request_retry(ReadDirRequest { remote_fd: dir_fd }, self.timeout)
                .await?
                .direntry
            {
                entries.push(entry.name);
            }
        }

        Ok(entries)
    }

    /// Where the copy of `remote` lives locally.
    fn local_path(&self, remote: &Path) -> PathBuf {
        self.root
            .join(remote.strip_prefix(Path::new("/")).unwrap_or(remote))
    }
}

/// Applies the remote file's permission bits to its local copy.
///
/// Only permissions are restored. [`MetadataInternal`]'s timestamps carry just the sub-second
/// component of the remote ones (they come from `st_atime_nsec` and friends), so there is no
/// meaningful time to restore from them.
fn set_permissions(path: &Path, mode: u32) -> Result<(), PrefetchError> {
    // Everything but the file type is the permission bits. `mode_t` is `u16` on macOS, where the
    // cast widens it, but `u32` on Linux, where clippy calls it useless.
    #[allow(clippy::unnecessary_cast)]
    let permissions = mode & !(libc::S_IFMT as u32);

    fs::set_permissions(path, Permissions::from_mode(permissions))
        .map_err(|error| PrefetchError::SetPermissions(path.to_path_buf(), error))
}

/// Remote files are always on a unix filesystem, so their permission bits have nothing to map onto
/// here.
#[cfg(not(unix))]
fn set_permissions(_path: &Path, _mode: u32) -> Result<(), PrefetchError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// A path inside another is copied by it anyway, whichever order they are configured in.
    #[rstest]
    #[case(&["/etc", "/etc/ssl"], &["/etc"])]
    #[case(&["/etc/ssl", "/etc"], &["/etc"])]
    #[case(&["/etc/ssl/certs", "/etc", "/etc/ssl"], &["/etc"])]
    #[case(&["/etc", "/etc"], &["/etc"])]
    // Sharing the start of a name is not being inside it.
    #[case(&["/etc/ssl", "/etc/sslkeys"], &["/etc/ssl", "/etc/sslkeys"])]
    #[case(&["/etc", "/etcetera"], &["/etc", "/etcetera"])]
    // Unrelated paths are all kept.
    #[case(&["/var/log", "/etc/ssl"], &["/etc/ssl", "/var/log"])]
    #[case(&["/"], &["/"])]
    #[case(&["/", "/etc"], &["/"])]
    fn collapses_paths_inside_other_paths(#[case] paths: &[&str], #[case] expected: &[&str]) {
        let paths = paths
            .iter()
            .map(|path| (*path).to_owned())
            .collect::<Vec<_>>();
        let expected = expected.iter().map(Path::new).collect::<Vec<_>>();

        assert_eq!(independent_roots(&paths), expected);
    }
}
