use rstest::rstest;

use super::*;

#[test]
fn resolv_conf_parsing() {
    let real = b"# comment\n; other comment\nnameserver 127.0.0.53\n  nameserver ::1 \n\
                nameserver fe80::1%1\nnameserver bogus\noptions edns0 trust-ad strict-error\n\
                search home example.org\ndomain home.lan\nsortlist 130.155.160.0\n";
    let conf = ResolvConf::parse(real, 53);
    // The mock leaves out the options that the `resolv-conf` crate doesn't know, like
    // `strict-error`.
    assert_eq!(
        conf.mock,
        "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\n\
         nameserver 127.53.53.54\nnameserver 127.53.53.55\nsearch home example.org\n\
         domain home.lan\nsortlist 130.155.160.0/255.255.255.0\noptions edns0\noptions trust-ad\n"
    );
    assert_eq!(
        conf.upstream,
        vec![
            "127.0.0.53:53".parse().unwrap(),
            "[::1]:53".parse().unwrap(),
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 53, 0, 1)),
        ]
    );
    // Of the `search` and `domain` lines, the last one sets the search domains, as in glibc.
    assert_eq!(conf.search, vec!["home.lan".to_owned()]);
    assert_eq!(conf.forward_timeout, Duration::from_secs(10));

    let conf = ResolvConf::parse(b"search foo\n", 5353);
    assert_eq!(
        conf.mock,
        "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\nsearch foo\n"
    );
    assert_eq!(conf.upstream, vec!["127.0.0.1:5353".parse().unwrap()]);
    assert_eq!(conf.search, vec!["foo".to_owned()]);
}

/// A forward waits for twice the resolver's `timeout`. The last `timeout` option sets the value,
/// and the server caps the value as glibc does.
#[rstest]
#[case::twice_the_timeout(b"options timeout:20 attempts:1\n", 40)]
#[case::last_value(b"options timeout:20\noptions timeout:3\n", 6)]
#[case::capped(b"options timeout:100\n", 60)]
#[case::at_least_a_second(b"options timeout:0\n", 2)]
#[case::default(b"options timeout:bogus\n", 10)]
fn forward_timeout(#[case] real: &[u8], #[case] seconds: u64) {
    assert_eq!(
        ResolvConf::parse(real, 53).forward_timeout.as_secs(),
        seconds
    );
}

/// A line that isn't UTF-8, like a comment in another encoding, doesn't keep the other lines
/// from being read.
#[test]
fn resolv_conf_not_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("resolv.conf");
    std::fs::write(
        &path,
        b"# caf\xe9\n; \xff\nnameserver 10.0.0.1\nsearch a\xffb\noptions timeout:1\n",
    )
    .unwrap();
    let conf = ResolvConf::read(&path, 53).unwrap();
    assert_eq!(conf.upstream, vec!["10.0.0.1:53".parse().unwrap()]);
    assert!(conf.search.is_empty());
    assert_eq!(
        conf.mock,
        "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\noptions timeout:1\n"
    );
}

/// The supervisor keeps only the first 3 nameservers, because the resolvers use 3 at most.
#[test]
fn too_many_nameservers() {
    let real = b"nameserver 1.1.1.1\nnameserver 1.1.1.2\nnameserver 1.1.1.3\nnameserver 1.1.1.4\n";
    let conf = ResolvConf::parse(real, 53);
    assert_eq!(conf.upstream.len(), MAX_NAMESERVERS);
    assert_eq!(conf.mock.matches("nameserver").count(), MAX_NAMESERVERS);
}

#[test]
fn mocked_resolv_conf_is_sealed() {
    let mock = MockResolvConf::create("nameserver 127.53.53.53\n").unwrap();
    let path = mock.path().to_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "nameserver 127.53.53.53\n"
    );
    let error = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut file| file.write_all(b"nameserver 10.0.0.1\n"))
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error}");
}
