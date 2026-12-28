Fixed a crash on Linux x86-64, new in 3.300.1, in programs that call `dirfd` on a remote directory, as Rust's `DirEntry::metadata` does.
