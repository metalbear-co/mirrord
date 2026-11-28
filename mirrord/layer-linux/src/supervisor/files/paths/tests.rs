use std::{
    collections::HashMap,
    fs,
    net::{TcpListener, TcpStream},
    os::fd::{AsRawFd, OwnedFd},
};

use mirrord_config::{
    feature::fs::{FsConfig, FsModeConfig},
    util::VecOrSingle,
};
use nix::unistd::gettid;
use rstest::rstest;

use super::*;

use crate::supervisor::{
    proxy::{DEFAULT_REMOTE_TIMEOUT, ProxyClient},
    remote::{OwnedRemoteFile, Remote, RemoteDir},
};

fn paths(paths: &[&str]) -> Vec<PathBuf> {
    paths.iter().map(PathBuf::from).collect()
}

#[test]
fn remote_paths_keep_the_kernels_checks() {
    let path = RemotePath::parse(b"/");
    assert_eq!(path.path, PathBuf::from("/"));
    assert!(path.is_root() && !path.is_entry() && !path.must_be_dir());

    let path = RemotePath::parse(b"/remote/data/file.txt");
    assert_eq!(path.path, PathBuf::from("/remote/data/file.txt"));
    assert!(path.walked.is_empty() && path.is_entry() && !path.must_be_dir());

    // The kernel requires `hello.txt` to be a directory.
    let path = RemotePath::parse(b"/remote/hello.txt/.");
    assert_eq!(path.path, PathBuf::from("/remote/hello.txt"));
    assert_eq!(path.walked, paths(&["/remote/hello.txt"]));
    assert_eq!(path.last, Last::Dot);
    assert!(path.must_be_dir() && !path.is_entry());

    let path = RemotePath::parse(b"//remote/a/b/../c/./d/");
    assert_eq!(path.path, PathBuf::from("/remote/a/c/d"));
    assert_eq!(path.walked, paths(&["/remote/a/b", "/remote/a/b/../c"]));
    assert_eq!(path.request.as_os_str(), "//remote/a/b/../c/./d");
    assert_eq!(path.last, Last::Normal);
    assert!(path.trailing_slash && path.must_be_dir() && path.is_entry());

    let path = RemotePath::parse(b"/remote/a/./.");
    assert_eq!(path.walked, paths(&["/remote/a"]));

    // The requests get the `..` after a symlink, which the remote resolves from the symlink's
    // target, as the kernel does. `rename` gets the lexically normalized path, as in the
    // `LD_PRELOAD` layer.
    let path = RemotePath::parse(b"/remote/link/../config/");
    assert_eq!(path.path, PathBuf::from("/remote/config"));
    let request = |path: &str| At {
        dir: None,
        path: PathBuf::from(path),
    };
    assert_eq!(path.at(), request("/remote/link/../config"));
    assert_eq!(path.walked, paths(&["/remote/link"]));
    assert_eq!(path.lexical().at(), request("/remote/config"));

    let path = RemotePath::parse(b"/remote/..");
    assert_eq!(path.path, PathBuf::from("/"));
    assert_eq!(path.last, Last::DotDot);
    assert!(path.is_root());

    // The root itself isn't checked, and stays the root.
    let path = RemotePath::parse(b"/../.");
    assert!(path.walked.is_empty() && path.is_root());
}

/// The dummy of the remote directory `/remote/data`, whose remote descriptor is 7, with the
/// remote that registered it, and its descriptor, which keep the dummy registered. No intproxy
/// answers the remote's requests.
fn remote_dir() -> (Remote, OwnedFd, Rc<Dummy>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (proxy, _connection) = ProxyClient::new(stream, DEFAULT_REMOTE_TIMEOUT);
    let remote = Remote::new(proxy.clone());
    let file = OwnedRemoteFile::new(proxy.clone(), 7);
    let dir = RemoteDir::new(proxy, 8);
    let path = PathBuf::from("/remote/data");
    let fd = remote
        .register(file, path, Some(dir), libc::O_RDONLY)
        .unwrap();
    let dummy = remote.lookup(gettid().as_raw(), fd.as_raw_fd()).unwrap();

    (remote, fd, dummy)
}

/// A path beneath a remote directory goes relative to the directory, and joined to the
/// directory's path for the requests that take no directory.
#[test]
fn paths_beneath_a_directory() {
    let (_remote, _fd, dir) = remote_dir();
    let at = |path: &str| At {
        dir: Some(7),
        path: PathBuf::from(path),
    };

    let path = RemotePath::beneath(dir.clone(), b"a/b/../c/");
    assert_eq!(path.path, PathBuf::from("/remote/data/a/c"));
    assert_eq!(path.walked, paths(&["/remote/data/a/b"]));
    assert_eq!(path.at(), at("a/b/../c"));
    assert_eq!(path.walked_at().collect_vec(), [at("a/b")]);
    assert_eq!(path.ancestors_at().collect_vec(), [at("a/b"), at("a")]);
    assert!(path.trailing_slash && path.is_entry());

    // The `..` that leave the directory stay at the start, and its parents aren't checked.
    let path = RemotePath::beneath(dir.clone(), b"../x/./y");
    assert_eq!(path.path, PathBuf::from("/remote/x/y"));
    assert_eq!(path.at(), at("../x/./y"));
    assert_eq!(path.walked_at().collect_vec(), [at("../x")]);
    assert_eq!(path.ancestors_at().collect_vec(), [at("../x")]);

    let path = RemotePath::beneath(dir.clone(), b"./..");
    assert_eq!(path.path, PathBuf::from("/remote"));
    assert_eq!(path.at(), at("./.."));
    assert_eq!(path.walked_at().count(), 0);
    assert_eq!(path.last, Last::DotDot);

    // The rest of a magic link, like `/proc/self/fd/<fd>/created`, starts with a slash.
    let path = RemotePath::beneath(dir.clone(), b"/created");
    assert_eq!(path.path, PathBuf::from("/remote/data/created"));
    assert_eq!(path.at(), at("created"));

    // The directory itself, like its magic link.
    let path = RemotePath::beneath(dir, b"");
    assert_eq!(path.path, PathBuf::from("/remote/data"));
    assert_eq!(path.at(), at("."));
    assert!(!path.trailing_slash);
    assert_eq!(path.ancestors_at().count(), 0);

    let absolute = path.absolute();
    assert_eq!(
        absolute.at(),
        At {
            dir: None,
            path: PathBuf::from("/remote/data"),
        }
    );
}

#[rstest]
#[case::own_process("/proc/self/fd/3", Some(ProcFd { task: None, fd: 3, rest: b"" }))]
#[case::own_thread("/proc/thread-self/fd/12/", Some(ProcFd { task: None, fd: 12, rest: b"/" }))]
#[case::dev_fd("/dev/fd/4/a/b", Some(ProcFd { task: None, fd: 4, rest: b"/a/b" }))]
#[case::process("/proc/77/fd/5", Some(ProcFd { task: Some(77), fd: 5, rest: b"" }))]
#[case::thread("/proc/77/task/78/fd/5", Some(ProcFd { task: Some(78), fd: 5, rest: b"" }))]
#[case::thread_of_own_process(
    "/proc/self/task/78/fd/6",
    Some(ProcFd { task: Some(78), fd: 6, rest: b"" })
)]
#[case::fd_directory("/proc/self/fd", None)]
#[case::fd_directory_with_slash("/proc/self/fd/", None)]
#[case::fdinfo("/proc/self/fdinfo/3", None)]
#[case::not_a_number("/proc/self/fd/x", None)]
#[case::double_slash("/proc/self//fd/3", None)]
#[case::not_a_pid("/proc/abc/fd/3", None)]
#[case::no_tid("/proc/self/task/fd/3", None)]
#[case::dev_fd_directory("/dev/fd", None)]
#[case::negative("/dev/fd/-1", None)]
#[case::too_large("/proc/self/fd/99999999999", None)]
fn parses_proc_fd_links(#[case] raw: &str, #[case] expected: Option<ProcFd<'static>>) {
    assert_eq!(ProcFd::parse(raw.as_bytes()), expected);
}

#[rstest]
#[case::descriptor("/proc/self/fd/3", false, Some("/proc/10/fd/3"))]
#[case::directory("/proc/self/", false, Some("/proc/10/"))]
#[case::followed_link("/proc/self", true, Some("/proc/10"))]
#[case::link_itself("/proc/self", false, None)]
#[case::thread("/proc/thread-self/stat", false, Some("/proc/10/task/11/stat"))]
#[case::other_name("/proc/selfish", true, None)]
#[case::other_process("/proc/1/status", true, None)]
#[case::outside_proc("/etc/hosts", true, None)]
fn proc_self_leads_to_the_trapped_thread(
    #[case] path: &str,
    #[case] follow: bool,
    #[case] expected: Option<&str>,
) {
    let rewritten = proc_self(path.as_bytes(), follow, || (10, 11))
        .map(|path| String::from_utf8(path).unwrap());

    assert_eq!(rewritten.as_deref(), expected);
}

/// The configuration of a targetless run whose `feature.fs` sends `/remote` to the remote,
/// doesn't find `/remote/secret`, and maps `/mapped` to `/remote/data` and `/elsewhere` to
/// the local `/proc/self/elsewhere`.
fn targetless() -> (FileFilter, FileRemapper) {
    let filter = FileFilter::try_new(FsConfig {
        mode: FsModeConfig::LocalWithOverrides,
        read_write: Some(VecOrSingle::Single("^/remote(/|$)".to_owned())),
        not_found: Some(VecOrSingle::Single("^/remote/secret".to_owned())),
        ..Default::default()
    })
    .unwrap();
    let remapper = FileRemapper::try_new(HashMap::from([
        ("^/mapped".to_owned(), "/remote/data".to_owned()),
        ("^/elsewhere".to_owned(), "/proc/self/elsewhere".to_owned()),
    ]))
    .unwrap();

    (filter, remapper)
}

/// The configuration of the fs mode `read`.
fn read_mode() -> FileFilter {
    FileFilter::try_new(FsConfig {
        mode: FsModeConfig::Read,
        ..Default::default()
    })
    .unwrap()
}

/// Where a path leads, as the tests compare it.
#[derive(Debug, PartialEq, Eq)]
enum Leads {
    /// The kernel executes the syscall.
    Kernel,

    /// The supervisor executes the operation on this local path.
    Local(String),

    /// The path is remote. The tests pick the form of the remote path that they check.
    Remote(String),

    /// The operation fails with `ENOENT`.
    NotFound,
}

impl Leads {
    /// Where `resolved` leads, with the remote path in the form that `remote` gives.
    fn of(resolved: io::Result<Resolved>, remote: impl FnOnce(&RemotePath) -> PathBuf) -> Self {
        match resolved {
            Ok(Resolved::Kernel) => Self::Kernel,
            Ok(Resolved::Local(path)) => Self::Local(path.into_string().unwrap()),
            Ok(Resolved::Remote(path)) => Self::Remote(remote(&path).display().to_string()),
            Ok(Resolved::Dummy(..) | Resolved::Mock(..)) => {
                unreachable!("the configuration never leads to a dummy or the mock")
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Self::NotFound,
            Err(error) => panic!("unexpected error: {error}"),
        }
    }
}

/// Where the path `raw`, relative to the dummy of a remote directory, leads with `filter`. A
/// remote path is the path relative to the directory.
fn beneath(
    filter: &FileFilter,
    dir: &Rc<Dummy>,
    prefetched: &PrefetchedFiles,
    raw: &str,
    write: bool,
    prefetchable: bool,
) -> Leads {
    let access = Access {
        write,
        follow: true,
        path_use: PathUse::Other,
        prefetchable,
    };
    let resolved = Resolved::beneath(filter, dir.clone(), raw.as_bytes(), access, prefetched);

    Leads::of(resolved, |path| path.at().path)
}

/// A write relative to the dummy of a remote directory goes where the configuration sends a write
/// to the directory's path joined with the relative path: to that local path, as the program gave
/// it, when the configuration only reads the path remotely, so that the write never changes the
/// remote. The reads stay remote.
#[rstest]
#[case::read_mode(read_mode())]
#[case::read_only_pattern(
    FileFilter::try_new(FsConfig {
        mode: FsModeConfig::LocalWithOverrides,
        read_only: Some(VecOrSingle::Single("^/remote(/|$)".to_owned())),
        ..Default::default()
    })
    .unwrap()
)]
fn writes_beneath_a_directory_that_is_read_remotely(#[case] filter: FileFilter) {
    let (_remote, _fd, dir) = remote_dir();
    let prefetched = PrefetchedFiles::default();
    let beneath = |raw, write| beneath(&filter, &dir, &prefetched, raw, write, false);

    assert_eq!(beneath("a/../b", false), Leads::Remote("a/../b".into()));
    assert_eq!(
        beneath("a/../b", true),
        Leads::Local("/remote/data/a/../b".into())
    );
}

/// A write relative to the dummy of a remote directory that the configuration reads and writes
/// remotely goes to the remote, unless the configuration doesn't find the path.
#[test]
fn writes_beneath_a_directory_that_is_written_remotely() {
    let (_remote, _fd, dir) = remote_dir();
    let (filter, _) = targetless();
    let prefetched = PrefetchedFiles::default();
    let beneath = |raw, write| beneath(&filter, &dir, &prefetched, raw, write, false);

    assert_eq!(beneath("a/../b", true), Leads::Remote("a/../b".into()));
    assert_eq!(beneath("../secret/x", true), Leads::NotFound);
}

/// Where the absolute path `raw` leads with `filter`, `remapper` and the copies of
/// `feature.fs.prefetch`, for an operation that they serve if `prefetchable`. A remote path is
/// the lexically normalized path.
fn classified(
    filter: &FileFilter,
    remapper: &FileRemapper,
    prefetched: &PrefetchedFiles,
    raw: &str,
    write: bool,
    prefetchable: bool,
) -> Leads {
    let access = Access {
        write,
        follow: true,
        path_use: PathUse::Other,
        prefetchable,
    };
    let task = || (10, 11);
    let resolved = Resolved::classify(filter, remapper, raw.as_bytes(), access, task, prefetched);

    Leads::of(resolved, |path| path.path.clone())
}

/// The configuration decides on the path as the program gave it, after the mapping.
#[rstest]
#[case::remote("/remote", false, Leads::Remote("/remote".into()))]
#[case::normalized("/remote/./a/../b/", true, Leads::Remote("/remote/b".into()))]
#[case::remote_write("/remote/hello.txt", true, Leads::Remote("/remote/hello.txt".into()))]
#[case::similar_name("/remotes/x", false, Leads::Kernel)]
#[case::dot_dot_into_remote("/etc/../remote/x", false, Leads::Kernel)]
#[case::local("/tmp/x", true, Leads::Kernel)]
#[case::mapped_to_remote("/mapped/a", true, Leads::Remote("/remote/data/a".into()))]
#[case::mapped_to_local("/elsewhere/a", false, Leads::Local("/proc/10/elsewhere/a".into()))]
#[case::not_found("/remote/secret/a", false, Leads::NotFound)]
fn configuration_decides_on_the_mapped_path(
    #[case] raw: &str,
    #[case] write: bool,
    #[case] expected: Leads,
) {
    let (filter, remapper) = targetless();
    let prefetched = PrefetchedFiles::default();

    assert_eq!(
        classified(&filter, &remapper, &prefetched, raw, write, true),
        expected
    );
}

/// A remote directory `/remote/data` whose `app.json` `feature.fs.prefetch` copied into the
/// returned temporary directory.
fn prefetched_app_json() -> (tempfile::TempDir, PrefetchedFiles) {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("remote/data")).unwrap();
    fs::write(root.path().join("remote/data/app.json"), "{}").unwrap();
    let prefetched =
        PrefetchedFiles::new(Some(root.path().to_owned()), &["/remote/data".to_owned()]);

    (root, prefetched)
}

/// The operations on the content or the attributes of a remote file that `feature.fs.prefetch`
/// copied go to the copy, the writes too, and so does a path that the mapping leads to it. The
/// other operations, and the paths without a copy, stay remote. A local path in `expected` is
/// relative to the directory that holds the copies.
#[rstest]
#[case::read(
    "/remote/data/app.json",
    false,
    true,
    Leads::Local("/remote/data/app.json".into())
)]
#[case::write(
    "/remote/data/app.json",
    true,
    true,
    Leads::Local("/remote/data/app.json".into())
)]
#[case::normalized(
    "/remote/data/../data/./app.json",
    true,
    true,
    Leads::Local("/remote/data/app.json".into())
)]
#[case::directory("/remote/data/.", false, true, Leads::Local("/remote/data/".into()))]
#[case::mapped("/mapped/app.json", true, true, Leads::Local("/remote/data/app.json".into()))]
#[case::not_prefetchable(
    "/remote/data/app.json",
    true,
    false,
    Leads::Remote("/remote/data/app.json".into())
)]
#[case::not_copied(
    "/remote/data/new.json",
    true,
    true,
    Leads::Remote("/remote/data/new.json".into())
)]
#[case::outside_the_copies(
    "/remote/hello.txt",
    false,
    true,
    Leads::Remote("/remote/hello.txt".into())
)]
fn prefetchable_operations_use_the_copies(
    #[case] raw: &str,
    #[case] write: bool,
    #[case] prefetchable: bool,
    #[case] expected: Leads,
) {
    let (filter, remapper) = targetless();
    let (root, prefetched) = prefetched_app_json();

    let expected = match expected {
        Leads::Local(copy) => Leads::Local(format!("{}{copy}", root.path().display())),
        expected => expected,
    };
    assert_eq!(
        classified(&filter, &remapper, &prefetched, raw, write, prefetchable),
        expected
    );
}

/// A path relative to the dummy of a remote directory that leads to a copy of
/// `feature.fs.prefetch` goes to the copy too, the writes included, so that `openat(dir,
/// "app.json", O_WRONLY | O_TRUNC)` never truncates the remote file.
#[test]
fn prefetched_copies_beneath_a_directory() {
    let (_remote, _fd, dir) = remote_dir();
    let (filter, _) = targetless();
    let (root, prefetched) = prefetched_app_json();
    let beneath = |raw, write| beneath(&filter, &dir, &prefetched, raw, write, true);
    let copy = Leads::Local(format!("{}/remote/data/app.json", root.path().display()));

    assert_eq!(beneath("app.json", true), copy);
    assert_eq!(beneath("./sub/../app.json", false), copy);
    assert_eq!(beneath("new.json", true), Leads::Remote("new.json".into()));
}

/// The magic link of a file dummy leads to the remote file, except for a write that the
/// configuration keeps local, which goes to the local file at the same path, so that reopening
/// `/dev/fd/<fd>` with `O_WRONLY | O_TRUNC` in the `read` mode never truncates the remote file.
#[rstest]
#[case::read_in_read_mode(read_mode(), false, Leads::Remote("/remote/data/app.json".into()))]
#[case::write_in_read_mode(read_mode(), true, Leads::Local("/remote/data/app.json".into()))]
#[case::remote_write(targetless().0, true, Leads::Remote("/remote/data/app.json".into()))]
fn reopened_dummies_lead_to_the_remote_file(
    #[case] filter: FileFilter,
    #[case] write: bool,
    #[case] expected: Leads,
) {
    let access = Access {
        write,
        follow: true,
        path_use: PathUse::Other,
        prefetchable: true,
    };
    let resolved = Resolved::reopen(&filter, Path::new("/remote/data/app.json"), access);

    assert_eq!(Leads::of(resolved, |path| path.path.clone()), expected);
}

/// In the `read` mode, a write to a remote path is local, on the program's path.
#[rstest]
#[case::read(false, Leads::Remote("/data/a".into()))]
#[case::write(true, Leads::Kernel)]
fn read_mode_writes_locally(#[case] write: bool, #[case] expected: Leads) {
    let remapper = FileRemapper::try_new(HashMap::new()).unwrap();

    assert_eq!(
        classified(
            &read_mode(),
            &remapper,
            &PrefetchedFiles::default(),
            "/data/a",
            write,
            true
        ),
        expected
    );
}

/// Only the paths that lead to `/etc/resolv.conf` itself are it, even with empty components,
/// `.` and `..`, which are normalized lexically.
#[rstest]
#[case::plain("/etc/resolv.conf", true)]
#[case::empty_components("//etc//resolv.conf", true)]
#[case::dot("/etc/./resolv.conf", true)]
#[case::dot_dot("/etc/../etc/resolv.conf", true)]
#[case::dot_dot_from_elsewhere("/remote/../etc/resolv.conf", true)]
#[case::relative("etc/resolv.conf", false)]
#[case::name_only("resolv.conf", false)]
#[case::trailing_slash("/etc/resolv.conf/", false)]
#[case::final_dot("/etc/resolv.conf/.", false)]
#[case::final_dot_dot("/etc/resolv.conf/..", false)]
#[case::beneath("/etc/resolv.conf/x/..", false)]
#[case::longer_name("/etc/resolv.conf.d", false)]
#[case::name_prefix("/etc/resolv.confx", false)]
#[case::symlink_target("/run/systemd/resolve/stub-resolv.conf", false)]
fn recognizes_paths_to_resolv_conf(#[case] raw: &str, #[case] expected: bool) {
    assert_eq!(is_resolv_conf(raw.as_bytes()), expected);
}
