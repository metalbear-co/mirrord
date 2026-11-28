//! Lists a directory, and checks that it holds the entries that the arguments name, and no others:
//! `list-dir <path> <entry>...`.

use std::{fs, path::PathBuf};

use clap::Parser;
use itertools::Itertools;

#[derive(Parser)]
struct Arguments {
    /// The directory to list.
    path: PathBuf,

    /// The names of the entries that the directory should hold.
    entries: Vec<String>,
}

pub fn main() {
    let Arguments { path, mut entries } = Arguments::parse();
    entries.sort_unstable();

    let names = fs::read_dir(&path)
        .expect("open the directory")
        .map(|entry| {
            let entry = entry.expect("read an entry of the directory");
            entry.file_name().into_string().expect("the name is UTF-8")
        })
        .sorted_unstable()
        .collect_vec();
    assert_eq!(names, entries, "the entries of {}", path.display());
}
