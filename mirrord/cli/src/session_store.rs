#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    io,
    ops::Not,
    path::{Path, PathBuf},
    time::Duration,
};

use fs4::tokio::AsyncFileExt;
#[cfg(target_os = "windows")]
use same_file::Handle;
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::{
    fs,
    io::AsyncWriteExt,
    time::{Instant, sleep, timeout_at},
};

type StoreResult<T> = Result<T, SessionStoreError>;

pub(crate) trait LiveSessionStore: Default + Serialize + DeserializeOwned {
    type SessionsDirError;

    /// How often [`Self::lock_existing_session`] retries a held lock.
    ///
    /// The processes of a session (the CLI and its intproxy) hold its lock for only a few
    /// milliseconds at a time (reading and rewriting the state file, and for a background user
    /// command also spawning it), so waiters retry often to keep the start of a session fast.
    const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(5);

    /// How long the processes of a session wait for another process to release the session's
    /// lock before they fail with [`SessionStoreError::SessionLocked`]. These processes are the CLI of
    /// `mirrord ci start` or `mirrord ci container`, and the intproxy that `mirrord ci start`
    /// starts.
    ///
    /// The processes of one session hold the lock for only a few milliseconds each, so this is
    /// generous for them. The long holder is `mirrord ci stop`. It stops every session on the
    /// machine, including one that is still starting, and holds the session's lock while it stops
    /// the session. For a sidecar container, the stop runs `{runtime} rm -f`. Podman's `rm` waits
    /// its default stop timeout of 10 seconds before it kills the container, which is longer than
    /// this timeout, and mirrord sets no limit on the command, so that time is a default of the
    /// runtime rather than a bound. So when a stop reaches a session that is still starting, a
    /// process of that session can fail.
    const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

    const SESSIONS_DIR_NAME: &str;
    const STATE_FILE_NAME: &str = "session.json";
    const LOCK_FILE_NAME: &str = "session.lock";

    /// Temporary file in a session's directory that [`LockedSession::write`] writes the state to
    /// before it replaces the state file.
    ///
    /// Writers hold the session's lock, so they share this one name. A writer that is killed or
    /// fails before the replacement leaves this file behind. The next write removes it and creates
    /// the file exclusively, so that a leftover or a planted symlink is never followed or
    /// truncated. [`LockedSession::remove_session`] also removes it, so that it can't keep the
    /// session's directory.
    const TEMPORARY_STATE_FILE_NAME: &str = "session.json.tmp";

    /// Directory that holds the sessions for this store.
    /// Returns an error if the store cannot resolve its directory.
    fn try_sessions_dir() -> Result<PathBuf, Self::SessionsDirError>;

    fn state_path(session_dir: &Path) -> PathBuf {
        session_dir.join(Self::STATE_FILE_NAME)
    }

    fn lock_path(session_dir: &Path) -> PathBuf {
        session_dir.join(Self::LOCK_FILE_NAME)
    }

    /// Whether `lock_file` is still the lock file at the lock path of `session_dir`.
    ///
    /// `mirrord ci stop` deletes a stopped session's lock file while it holds the lock. A process
    /// that opened the file before the deletion gets the lock once stop releases it, but holds
    /// it on a file nobody else can open any more, so it has to start over with the file now at
    /// the path.
    #[cfg(not(target_os = "windows"))]
    async fn holds_current_lock_file(session_dir: &Path, lock_file: &fs::File) -> io::Result<bool> {
        let held = lock_file.metadata().await?;
        match fs::metadata(Self::lock_path(session_dir)).await {
            Ok(current) => Ok(current.dev() == held.dev() && current.ino() == held.ino()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    #[cfg(target_os = "windows")]
    async fn holds_current_lock_file(session_dir: &Path, lock_file: &fs::File) -> io::Result<bool> {
        let current = match fs::File::open(Self::lock_path(session_dir)).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let held = lock_file.try_clone().await?.into_std().await;
        Ok(Handle::from_file(held)? == Handle::from_file(current.into_std().await)?)
    }

    /// Takes the lock of the session in `session_dir` for one of the session's own processes (the
    /// CLI or its intproxy), creating the directory if needed, and waiting up to `lock_timeout`
    /// for another holder to release the lock.
    ///
    /// The other processes of the session hold the lock for a few milliseconds, and a
    /// `mirrord ci stop` holds it while it stops the session, so a held lock is a reason to wait
    /// rather than to fail. A stop uses [`Self::lock_existing_session`] instead, so that it never
    /// creates a session's directory.
    ///
    /// The directory is created again only when it is gone. A lock file that can't be opened in a
    /// directory that exists is returned as an error, because creating the directory again
    /// wouldn't change the outcome of the next open.
    ///
    /// The deadline covers the whole call, but the lock is tried at least once after each open of
    /// the lock file, so a zero `lock_timeout` fails only if another process holds the lock.
    async fn lock_or_create_session(
        session_dir: &Path,
        lock_timeout: Duration,
    ) -> StoreResult<LockedSession<Self>> {
        let deadline = Instant::now() + lock_timeout;
        loop {
            fs::create_dir_all(session_dir)
                .await
                .map_err(SessionStoreError::session_file("create", session_dir))?;
            // `None` means that `mirrord ci stop` removed the session's directory after
            // `create_dir_all` made sure that it exists, so it is created again for the state that
            // the caller is about to write.
            if let Some(lock) =
                Self::lock_existing_session(session_dir, deadline, lock_timeout).await?
            {
                return Ok(lock);
            }
        }
    }

    /// Takes the lock of the session in `session_dir`, waiting until `deadline` for another
    /// holder to release it, or returns `None` when the session's directory doesn't exist.
    ///
    /// The directory is never created here, so a `mirrord ci stop` that reaches a session that
    /// another stop has just removed finds it gone, instead of bringing back an empty one. A lock
    /// file that can't be opened in a directory that exists is an error rather than `None`, so that
    /// a session the caller can't lock is never taken for one that another stop removed.
    ///
    /// The caller computes `deadline` once, so that every wait of the call, including the one
    /// after a reopen of a lock file that a stop deleted, counts against it. The lock is still
    /// tried at least once after each open of the lock file, so a deadline that has already passed
    /// fails only if another process holds the lock. The failure is [`SessionStoreError::SessionLocked`]
    /// with `lock_timeout`, the timeout that the caller computed `deadline` from.
    async fn lock_existing_session(
        session_dir: &Path,
        deadline: Instant,
        lock_timeout: Duration,
    ) -> StoreResult<Option<LockedSession<Self>>> {
        let lock_path = Self::lock_path(session_dir);
        let lock_file_error = |operation| SessionStoreError::session_file(operation, &lock_path);
        loop {
            let lock_file = match fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .await
            {
                Ok(lock_file) => lock_file,
                // On APFS, the open can fail with `EINVAL` rather than `ENOENT` while another
                // process removes the directory. Either error means that the session is gone only
                // if its directory is, because the lock file also fails to be created in a
                // directory that exists, for example when `session.lock` is a dangling symlink.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                    ) =>
                {
                    return match fs::symlink_metadata(session_dir).await {
                        Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(None),
                        _ => Err(lock_file_error("open")(error)),
                    };
                }
                Err(error) => return Err(lock_file_error("open")(error)),
            };
            // `timeout_at` polls the wait before it checks the deadline, so the lock is tried at
            // least once after each open, even past the deadline.
            timeout_at(deadline, async {
                while lock_file.try_lock_exclusive()?.not() {
                    sleep(Self::LOCK_RETRY_INTERVAL).await;
                }
                io::Result::Ok(())
            })
            .await
            .map_err(|_| SessionStoreError::SessionLocked {
                timeout: lock_timeout,
            })?
            .map_err(lock_file_error("lock"))?;
            if Self::holds_current_lock_file(session_dir, &lock_file)
                .await
                .map_err(lock_file_error("inspect"))?
            {
                return Ok(Some(LockedSession {
                    store: Self::read_from_file_or_default(&Self::state_path(session_dir)).await?,
                    session_dir: session_dir.to_owned(),
                    _file: lock_file,
                }));
            }
        }
    }

    /// Tries to read the store from `path` (normally the [`Self::state_path`] of a
    /// session). A missing file is an empty store; a damaged file is an error, so cleanup cannot
    /// silently report success while its recorded targets remain running.
    async fn read_from_file_or_default(path: &Path) -> StoreResult<Self> {
        match fs::read(path).await {
            Ok(contents) => Ok(serde_json::from_slice(&contents)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(SessionStoreError::session_file("read", path)(error)),
        }
    }

    /// Check if the store is empty. Return `true` if no process is found.
    ///
    /// Used to avoid errors when calling `mirrord [...] stop` multiple times, since that command
    /// should've `kill`ed everything already on the 1st run.
    #[cfg_attr(windows, allow(dead_code))]
    fn is_empty(&self) -> bool;

    /// Reads the stored state of the session in `session_dir`, changes it with `apply`, and
    /// writes the result back.
    ///
    /// Fails with [`SessionStoreError::SessionLocked`] if the lock isn't free within `lock_timeout`.
    async fn update(
        session_dir: &Path,
        lock_timeout: Duration,
        apply: impl FnOnce(&mut Self),
    ) -> StoreResult<()> {
        let mut session = Self::lock_or_create_session(session_dir, lock_timeout).await?;
        apply(&mut session.store);
        session.write().await
    }
}

/// Exclusive lock on the state of the session in `session_dir`, held across every
/// read-modify-write of it.
///
/// The read happens under the same lock as the write. A process that read the session's state
/// before it took the lock could write back a copy that misses the cleanup targets that
/// another process of the session recorded in between, and `mirrord ci stop` would then leave
/// those processes running.
///
/// Keeping the same lock across a stop's read, signals, and ledger update prevents lock
/// contention from leaving already-signalled numeric IDs available for a later retry.
///
/// The state is read, written, and removed only through the lock, which keeps the directory it was
/// taken in, so that a caller can't change one session's state under another session's lock.
pub(crate) struct LockedSession<S> {
    pub(crate) store: S,
    session_dir: PathBuf,
    _file: fs::File,
}

/// Removes the file at `path`, and treats a file that is already gone as removed.
async fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl<S: LiveSessionStore> LockedSession<S> {
    /// The last process to leave a session can remove its files while it still holds the lock.
    pub(crate) async fn write_or_remove(self) -> StoreResult<()> {
        if self.store.is_empty() {
            self.remove_session().await
        } else {
            self.write().await
        }
    }

    /// Replaces the state of the locked session with `self.store`, only after its contents are
    /// complete. A partial write must not erase the cleanup targets from the previous successful
    /// invocation.
    pub(crate) async fn write(&self) -> StoreResult<()> {
        let contents = serde_json::to_vec(&self.store)?;
        let temporary_path = self.session_dir.join(S::TEMPORARY_STATE_FILE_NAME);
        let temporary_file_error =
            |operation| SessionStoreError::session_file(operation, &temporary_path);
        // `remove_file` removes a symlink itself rather than its target.
        remove_file_if_exists(&temporary_path)
            .await
            .map_err(temporary_file_error("remove"))?;
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        // The state file takes this file's mode when it is replaced, and the temporary directory
        // is readable by other users.
        #[cfg(unix)]
        options.mode(0o600);
        let mut temporary_file = options
            .open(&temporary_path)
            .await
            .map_err(temporary_file_error("create"))?;
        temporary_file
            .write_all(&contents)
            .await
            .map_err(temporary_file_error("write"))?;
        temporary_file
            .flush()
            .await
            .map_err(temporary_file_error("write"))?;
        temporary_file
            .sync_all()
            .await
            .map_err(temporary_file_error("sync"))?;
        drop(temporary_file);
        fs::rename(&temporary_path, S::state_path(&self.session_dir))
            .await
            .map_err(temporary_file_error("rename"))?;
        #[cfg(target_os = "linux")]
        {
            let session_dir_error =
                |operation| SessionStoreError::session_file(operation, &self.session_dir);
            fs::File::open(&self.session_dir)
                .await
                .map_err(session_dir_error("open"))?
                .sync_all()
                .await
                .map_err(session_dir_error("sync"))?;
        }
        Ok(())
    }

    /// Removes the temporary state file of the locked session, then its state file, then its lock
    /// file, then the directory itself, and treats each one that is already gone as removed.
    ///
    /// While this lock is held, no other process can be in [`Self::write`], so a temporary state
    /// file is what a writer that was killed or failed before the replacement left behind.
    ///
    /// The state file goes before the lock file because, once the lock file is gone, another
    /// process can create a new lock file and lock it while this lock is still held on the old
    /// one. That process then finds no state, rather than the targets that this lock was held to
    /// signal. It may also have started writing in the directory, so a directory that isn't empty
    /// stays.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) async fn remove_session(&self) -> StoreResult<()> {
        for path in [
            self.session_dir.join(S::TEMPORARY_STATE_FILE_NAME),
            S::state_path(&self.session_dir),
            S::lock_path(&self.session_dir),
        ] {
            remove_file_if_exists(&path)
                .await
                .map_err(SessionStoreError::session_file("remove", &path))?;
        }
        match fs::remove_dir(&self.session_dir).await {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Ok(())
            }
            result => result.map_err(SessionStoreError::session_file("remove", &self.session_dir)),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum SessionStoreError {
    /// A file operation on the state of a session failed. A session's directory holds several
    /// files (the lock file, the state file, and the temporary state file), so the error names the
    /// operation and the path that it failed on.
    #[error("failed to {operation} {}: {source}", path.display())]
    SessionFile {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },

    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),

    #[error("another mirrord process held the session's lock for more than {timeout:?}")]
    SessionLocked { timeout: Duration },
}

impl SessionStoreError {
    /// Turns the [`io::Error`] of `operation` on `path` into [`SessionStoreError::SessionFile`], for use in
    /// `map_err`.
    fn session_file(operation: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_owned();
        move |source| Self::SessionFile {
            operation,
            path,
            source,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::{collections::HashSet, ops::Not, time::Duration};

    use rstest::rstest;

    use super::{LiveSessionStore, SessionStoreError};

    pub(crate) trait TestStore: LiveSessionStore + Send + Sync + 'static {
        fn pids(&mut self) -> &mut HashSet<u32>;
    }

    const LOCK_TIMEOUT: Duration = Duration::from_secs(1);

    #[rstest]
    #[case::up(crate::up::test_store())]
    #[cfg_attr(unix, case::ci(crate::ci::test_store()))]
    #[tokio::test]
    async fn rejects_invalid_files_and_replaces_complete_state<Store: TestStore>(
        #[case] store: Store,
    ) {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path();
        let path = Store::state_path(session_dir);

        assert!(
            Store::read_from_file_or_default(&path)
                .await
                .unwrap()
                .is_empty()
        );

        let mut truncated = serde_json::to_string(&store).unwrap();
        truncated.pop();
        for contents in ["", truncated.as_str()] {
            tokio::fs::write(&path, contents).await.unwrap();
            assert!(Store::read_from_file_or_default(&path).await.is_err());
            assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), contents);
            assert!(matches!(
                Store::update(session_dir, LOCK_TIMEOUT, |store| {
                    store.pids().insert(5678);
                })
                .await,
                Err(SessionStoreError::SerdeJson(_))
            ));
            assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), contents);
        }

        // `Store::update` reads before it writes, so it rejects the damaged file; start
        // from a missing one.
        tokio::fs::remove_file(&path).await.unwrap();
        Store::update(session_dir, LOCK_TIMEOUT, |store| {
            assert!(store.is_empty());
            store.pids().extend([1234, 5678]);
        })
        .await
        .unwrap();
        Store::update(session_dir, LOCK_TIMEOUT, |store| {
            assert!(store.pids().remove(&5678));
        })
        .await
        .unwrap();
        assert_eq!(
            Store::read_from_file_or_default(&path)
                .await
                .unwrap()
                .pids(),
            &HashSet::from([1234])
        );

        Store::update(session_dir, LOCK_TIMEOUT, |store| store.pids().clear())
            .await
            .unwrap();
        assert!(
            Store::read_from_file_or_default(&path)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A writer that was killed before it replaced the state file leaves the temporary state file
    /// behind. The next write of the session must still succeed, or the session's later records,
    /// such as a background command that is already running, would never reach the state.
    #[rstest]
    #[case::up(crate::up::test_store())]
    #[cfg_attr(unix, case::ci(crate::ci::test_store()))]
    #[tokio::test]
    async fn update_succeeds_after_killed_writer_left_temporary_state_file<Store: TestStore>(
        #[case] _store: Store,
    ) {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path().join("session");
        Store::update(&session_dir, LOCK_TIMEOUT, |store| {
            store.pids().insert(1234);
        })
        .await
        .unwrap();
        std::fs::write(session_dir.join(Store::TEMPORARY_STATE_FILE_NAME), "{").unwrap();

        Store::update(&session_dir, LOCK_TIMEOUT, |store| {
            store.pids().insert(42);
        })
        .await
        .unwrap();

        let mut store = Store::read_from_file_or_default(&Store::state_path(&session_dir))
            .await
            .unwrap();
        assert_eq!(store.pids(), &HashSet::from([42, 1234]));
    }

    #[cfg(unix)]
    /// A session whose directory exists but whose lock file can't be created, here because
    /// `session.lock` is a dangling symlink, must fail with the open's error rather than be taken
    /// for a removed session, which `Store::update` would create again forever.
    #[rstest]
    #[case::up(crate::up::test_store())]
    #[cfg_attr(unix, case::ci(crate::ci::test_store()))]
    #[tokio::test]
    async fn update_with_dangling_lock_symlink_fails<Store: TestStore>(#[case] _store: Store) {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path().join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let lock_path = Store::lock_path(&session_dir);
        symlink(temp_dir.path().join("missing").join("lock"), &lock_path).unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            Store::update(&session_dir, LOCK_TIMEOUT, |_| {}),
        )
        .await
        .expect("update did not return within 3 s (LOCK_TIMEOUT is 1 s)");
        assert!(
            matches!(
                &result,
                Err(SessionStoreError::SessionFile { operation: "open", path, .. }) if *path == lock_path
            ),
            "{result:?}"
        );
    }

    #[rstest]
    #[case::up(crate::up::test_store())]
    #[cfg_attr(unix, case::ci(crate::ci::test_store()))]
    #[tokio::test]
    async fn contested_write_preserves_existing_state<Store: TestStore>(#[case] _store: Store) {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path();
        Store::update(session_dir, LOCK_TIMEOUT, |store| {
            store.pids().insert(1234);
        })
        .await
        .unwrap();

        let lock = Store::lock_or_create_session(session_dir, Duration::ZERO)
            .await
            .unwrap();
        assert!(matches!(
            Store::update(session_dir, Duration::from_millis(100), |store| {
                *store = Store::default()
            })
            .await,
            Err(SessionStoreError::SessionLocked { .. })
        ));
        assert_eq!(
            Store::read_from_file_or_default(&Store::state_path(session_dir))
                .await
                .unwrap()
                .pids(),
            &HashSet::from([1234])
        );
        drop(lock);

        Store::update(session_dir, LOCK_TIMEOUT, |store| {
            store.pids().insert(5678);
        })
        .await
        .unwrap();
        let mut session = Store::lock_or_create_session(session_dir, LOCK_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(session.store.pids(), &HashSet::from([1234, 5678]));
    }

    /// The processes of one session contend for its lock; the later one
    /// must wait for it and keep the targets the earlier one recorded.
    #[rstest]
    #[case::up(crate::up::test_store())]
    #[cfg_attr(unix, case::ci(crate::ci::test_store()))]
    #[tokio::test]
    async fn update_waits_for_lock_and_keeps_existing_state<Store: TestStore>(
        #[case] _store: Store,
    ) {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path().to_owned();

        let mut session = Store::lock_or_create_session(&session_dir, Duration::ZERO)
            .await
            .unwrap();
        let holder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            session.store.pids().insert(1234);
            session.write().await.unwrap();
            drop(session);
        });

        Store::update(&session_dir, LOCK_TIMEOUT, |store| {
            store.pids().insert(5678);
        })
        .await
        .unwrap();
        holder.await.unwrap();

        assert_eq!(
            Store::read_from_file_or_default(&Store::state_path(&session_dir))
                .await
                .unwrap()
                .pids(),
            &HashSet::from([1234, 5678])
        );
    }

    #[rstest]
    #[case::up(crate::up::test_store())]
    #[cfg_attr(unix, case::ci(crate::ci::test_store()))]
    #[tokio::test]
    async fn a_replaced_lock_file_no_longer_protects_the_session<Store: TestStore>(
        #[case] _store: Store,
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let lock_path = Store::lock_path(path);
        let original = tokio::fs::File::create(&lock_path).await?;

        assert!(Store::holds_current_lock_file(path, &original).await?);

        std::fs::rename(&lock_path, path.join("old.lock"))?;
        assert!(Store::holds_current_lock_file(path, &original).await?.not());

        let replacement = tokio::fs::File::create(&lock_path).await?;
        assert!(Store::holds_current_lock_file(path, &original).await?.not());
        assert!(Store::holds_current_lock_file(path, &replacement).await?);

        Ok(())
    }
}
