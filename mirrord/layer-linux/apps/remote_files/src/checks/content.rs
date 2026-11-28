//! The content of the files that the checks write and read: pseudo-random data, and the
//! comparison with what a file should hold.

use std::{fs, path::Path, process};

use rand::{Rng, SeedableRng, rngs::StdRng};

/// `len` pseudo-random bytes, which differ by `seed` and by process.
pub fn random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = StdRng::seed_from_u64(seed ^ (u64::from(process::id()) << 32));
    let mut bytes = vec![0; len];
    rng.fill_bytes(&mut bytes);

    bytes
}

/// Checks that the file at `path` holds exactly `expected`.
pub fn expect_file(what: &str, path: &Path, expected: &[u8]) {
    let content =
        fs::read(path).unwrap_or_else(|error| panic!("{what}: read {}: {error}", path.display()));
    assert!(
        content == expected,
        "{what}: {} should hold the {} expected bytes, and holds {} bytes, which first differ at \
         offset {}",
        path.display(),
        expected.len(),
        content.len(),
        content
            .iter()
            .zip(expected)
            .take_while(|(byte, expected)| byte == expected)
            .count()
    );
}
