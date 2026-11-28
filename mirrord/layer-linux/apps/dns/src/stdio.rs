//! [`Stream`], a stream of libc's stdio, with which the programs read `resolv.conf` as the
//! resolvers of the libcs do. glibc's stdio makes an `fstat` of the descriptor before the first
//! read, and its `fdopen` makes an `fcntl(F_GETFL)`, so the programs also check how the layer
//! answers those for the file.

use std::{
    ffi::CStr,
    io,
    os::fd::{AsRawFd, IntoRawFd, OwnedFd},
    ptr::NonNull,
};

use nix::errno::Errno;

/// A stream of libc's stdio that reads a file, which `fclose` closes on drop.
pub struct Stream(NonNull<libc::FILE>);

impl Stream {
    /// Opens the file at `path` for reading with `fopen`.
    pub fn open(path: &CStr) -> nix::Result<Self> {
        // SAFETY: both arguments are NUL-terminated strings.
        let stream = unsafe { libc::fopen(path.as_ptr(), c"r".as_ptr()) };

        NonNull::new(stream).map(Self).ok_or_else(Errno::last)
    }

    /// Opens a stream that reads the file that `file` refers to, with `fdopen`.
    pub fn from_fd(file: OwnedFd) -> nix::Result<Self> {
        // SAFETY: the descriptor is open, and the mode is a NUL-terminated string.
        let stream = unsafe { libc::fdopen(file.as_raw_fd(), c"r".as_ptr()) };
        let stream = NonNull::new(stream).ok_or_else(Errno::last)?;
        // The stream owns the descriptor now, and closes it.
        let _ = file.into_raw_fd();

        Ok(Self(stream))
    }
}

impl Iterator for Stream {
    type Item = io::Result<String>;

    /// Reads the next line with `fgets`, without its newline.
    fn next(&mut self) -> Option<Self::Item> {
        /// The capacity of the buffer of `fgets`, which is longer than any line of the
        /// `resolv.conf` files that the tests write.
        const LINE_CAPACITY: usize = 512;

        let mut buffer = [0 as libc::c_char; LINE_CAPACITY];
        // SAFETY: the buffer holds the length that `fgets` gets, and the stream is open.
        let line = unsafe {
            libc::fgets(
                buffer.as_mut_ptr(),
                LINE_CAPACITY as libc::c_int,
                self.0.as_ptr(),
            )
        };
        if line.is_null() {
            // `fgets` returns null both at the end of the file and on an error, which only
            // `ferror` tells apart.
            // SAFETY: the stream is open.
            let failed = unsafe { libc::ferror(self.0.as_ptr()) } != 0;
            return failed.then(|| Err(io::Error::last_os_error()));
        }
        // SAFETY: `fgets` ends what it read with a NUL.
        let line = unsafe { CStr::from_ptr(buffer.as_ptr()) };

        Some(Ok(line.to_string_lossy().trim_end_matches('\n').to_owned()))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: the stream is open, and nothing uses it after this.
        unsafe { libc::fclose(self.0.as_ptr()) };
    }
}
