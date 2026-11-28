//! [`Checkpoints`], the steps at which the tests of `release` and `many` count the remote
//! descriptors that the program has open.
//!
//! The programs print `CHECK <name> <n>` at each step, where `<n>` remote descriptors must be
//! open. With a `<syncdir>`, a program waits at each step until the test creates
//! `<syncdir>/<name>`, which it does once it has checked the count.

use std::{path::Path, thread, time::Duration};

/// The steps at which the test counts the open remote descriptors.
pub struct Checkpoints<'a> {
    /// The directory where the test acknowledges each step, if it does.
    pub syncdir: Option<&'a Path>,
}

impl Checkpoints<'_> {
    /// Prints `CHECK <name> <expected>`, and waits until the test acknowledges it.
    pub fn reach(&self, name: &str, expected: usize) {
        println!("CHECK {name} {expected}");
        let Some(syncdir) = self.syncdir else {
            return;
        };
        let acknowledgement = syncdir.join(name);
        for _ in 0..3000 {
            if acknowledgement.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("checkpoint {name}: no acknowledgement from the test within 30 s");
    }
}
