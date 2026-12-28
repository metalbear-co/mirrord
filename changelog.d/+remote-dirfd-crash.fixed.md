Fixed a crash on Linux x86-64 in programs that call `dirfd` on a remote directory, as Rust's `DirEntry::metadata` does.
