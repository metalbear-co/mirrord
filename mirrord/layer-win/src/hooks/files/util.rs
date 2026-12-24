//! Utility module for files redirection.

use std::{borrow::Cow, mem::MaybeUninit};

use mirrord_layer_lib::{
    file::{filter::FileMode, pattern_path::PatternPath},
    proxy_connection::make_proxy_request_with_response,
    setup::setup,
};
use mirrord_protocol::file::{MetadataInternal, SeekFileRequest, SeekFromInternal, XstatRequest};
use mirrord_str_win::{
    GLOBAL_NAMESPACE_PATH, UnixPath, path_to_unix_path, string_to_u16_buffer, u16_buffer_to_string,
};
use winapi::{
    shared::{minwindef::FILETIME, ntdef::POBJECT_ATTRIBUTES},
    um::{
        fileapi::QueryDosDeviceW,
        minwinbase::SYSTEMTIME,
        sysinfoapi::GetSystemTime,
        timezoneapi::{FileTimeToSystemTime, SystemTimeToFileTime},
    },
};

/// Attempt to run xstat on pod over file descriptor.
///
/// # Arguments
///
/// * `fd` - Remote (pod) fd for file.
pub fn try_xstat(fd: u64) -> Option<MetadataInternal> {
    let req = make_proxy_request_with_response(XstatRequest {
        path: None,
        fd: Some(fd),
        follow_symlink: true,
    });

    // If the response contains the `XstatResponse`, return the metadata.
    match req {
        Ok(Ok(res)) => Some(res.metadata),
        Ok(Err(e)) => {
            tracing::error!(?e, "Protocol: Error trying to xstat into file!");
            None
        }
        Err(e) => {
            tracing::error!(?e, "Proxy: Error trying to xstat file!");
            None
        }
    }
}

/// Attempt to run seek on pod over file descriptor.
///
/// # Arguments
///
/// * `fd` - Remote (pod) fd for file.
/// * `seek` - Enum to describe the seek configuration.
pub fn try_seek(fd: u64, seek: SeekFromInternal) -> Option<u64> {
    let seek = make_proxy_request_with_response(SeekFileRequest {
        fd,
        seek_from: seek,
    });

    match seek {
        Ok(Ok(res)) => Some(res.result_offset),
        Ok(Err(e)) => {
            tracing::error!(?e, "Protocol: Error trying to seek into file!");
            None
        }
        Err(e) => {
            tracing::error!(?e, "Proxy: Error trying to seek into file!");
            None
        }
    }
}

/// Function responsible for turning a `OBJECT_ATTRIBUTES` structure into a [`String`].
pub fn read_object_attributes_name(object_attributes: POBJECT_ATTRIBUTES) -> String {
    unsafe {
        let name_ustr = (*object_attributes).ObjectName;

        let buf = (*name_ustr).Buffer;
        // `Length` counts bytes, and no NUL has to follow them.
        let len = usize::from((*name_ustr).Length) / size_of::<u16>();

        let name = &*std::ptr::slice_from_raw_parts(buf, len);
        u16_buffer_to_string(name)
    }
}

/// Where a hook that takes a path should send it.
pub enum PathRoute {
    /// The original syscall handles the path.
    Local,
    /// The filter hides the path from the program.
    NotFound,
    /// The agent handles the path.
    Remote {
        /// The path the program asked for.
        requested_path: UnixPath,
        /// The path on the remote, after `feature.fs.mapping`.
        unix_path: String,
    },
}

/// Decides where the path in `object_attributes` goes, from the `feature.fs` config.
pub fn route_path(object_attributes: POBJECT_ATTRIBUTES) -> PathRoute {
    let setup = setup();
    if !setup.fs_hooks_enabled() {
        return PathRoute::Local;
    }

    // Only NT disk paths convertible to a Unix path are candidates.
    let name = read_object_attributes_name(object_attributes);

    if !is_nt_path_disk_path(&name) {
        return PathRoute::Local;
    }

    let Some(requested_path) = path_to_unix_path(name.clone()) else {
        return PathRoute::Local;
    };

    // Some frameworks open the drive root (e.g. `C:\`) to inspect
    // metadata. We don't remote the root directory.
    if requested_path.path == "/" {
        tracing::debug!("route_path: bypassing the remote for root directory \"{name}\"");
        return PathRoute::Local;
    }

    // Patterns see the path with and without its drive.
    let with_drive = requested_path.with_drive();
    let pattern_path = PatternPath {
        path: &requested_path.path,
        with_drive: with_drive.as_deref(),
    };
    let mapped_path = setup
        .file_remapper()
        .change_pattern_path(pattern_path)
        .map(Cow::into_owned);
    let mapped = mapped_path.is_some();
    let unix_path = mapped_path.unwrap_or_else(|| requested_path.path.clone());
    if mapped {
        tracing::debug!("route_path: mapping matched, \"{name}\" -> \"{unix_path}\"");
    }

    // A mapped path is a path on the remote, which has no drives.
    let filter_path = if mapped {
        PatternPath::from(&unix_path)
    } else {
        pattern_path
    };
    match setup.file_filter().check(filter_path) {
        Some(FileMode::Local(_)) => {
            tracing::trace!("route_path: \"{name}\" is local!");
            PathRoute::Local
        }
        Some(FileMode::NotFound(_)) => PathRoute::NotFound,
        Some(FileMode::ReadOnly(_)) | Some(FileMode::ReadWrite(_)) | None => PathRoute::Remote {
            requested_path,
            unix_path,
        },
    }
}

/// Type to work with Windows times.
pub struct WindowsTime {
    time: SYSTEMTIME,
}

impl WindowsTime {
    /// Get [`WindowsTime`] from current system time.
    pub fn current() -> Self {
        let mut time: SYSTEMTIME = unsafe { MaybeUninit::zeroed().assume_init() };
        unsafe { GetSystemTime(&mut time) };

        Self { time }
    }

    /// Get current Windows time as [`SYSTEMTIME`].
    #[allow(dead_code)]
    pub fn as_system_time(&self) -> SYSTEMTIME {
        self.time
    }

    /// Get current Windows time as [`FILETIME`].
    pub fn as_file_time(&self) -> FILETIME {
        let mut fs_time: FILETIME = unsafe { MaybeUninit::zeroed().assume_init() };
        unsafe { SystemTimeToFileTime(&self.time, &mut fs_time) };

        fs_time
    }

    /// Get current Windows time as [`u64`] from [`FILETIME`].
    pub fn as_file_time_u64(&self) -> u64 {
        let file_time = self.as_file_time();
        ((file_time.dwHighDateTime as u64) << 32) | file_time.dwLowDateTime as u64
    }

    /// Get current Windows time as [`i64`] from [`FILETIME`].
    pub fn as_file_time_i64(&self) -> i64 {
        i64::try_from(self.as_file_time_u64()).unwrap()
    }
}

impl From<SYSTEMTIME> for WindowsTime {
    fn from(value: SYSTEMTIME) -> Self {
        Self { time: value }
    }
}

impl From<FILETIME> for WindowsTime {
    fn from(value: FILETIME) -> Self {
        let mut system_time: SYSTEMTIME = unsafe { MaybeUninit::zeroed().assume_init() };
        unsafe { FileTimeToSystemTime(&value, &mut system_time) };
        Self { time: system_time }
    }
}

impl PartialEq for WindowsTime {
    fn eq(&self, other: &Self) -> bool {
        self.as_file_time_u64() == other.as_file_time_u64()
    }
}

impl PartialEq<u64> for WindowsTime {
    fn eq(&self, other: &u64) -> bool {
        self.as_file_time_u64() == *other
    }
}

/// Check if NT path points to a harddisk.
///
/// # Arguments
///
/// * `path` - The path to check.
pub fn is_nt_path_disk_path<T: AsRef<str>>(path: T) -> bool {
    let mut path = path.as_ref();

    if !path.starts_with(GLOBAL_NAMESPACE_PATH) {
        return false;
    }

    // Remove global namespace path to normalize.
    path = &path[GLOBAL_NAMESPACE_PATH.len()..];

    // Make sure to support both \\??\\C: and \\??\\C:\abc
    let volume_path = path.split_once('\\').map(|(a, _)| a).unwrap_or(path);

    let mut path = [0u16; 512];
    let volume_path = string_to_u16_buffer(volume_path);

    let ret = unsafe {
        QueryDosDeviceW(
            volume_path.as_ptr() as _,
            path.as_mut_ptr() as _,
            path.len() as _,
        )
    };

    if ret == 0 {
        false
    } else {
        let path = u16_buffer_to_string(path).to_lowercase();

        // Multiple possible varaiations of this, but the start is always consistent.
        const DEVICE_HARDDISK: &str = "\\Device\\Harddisk";

        let prefix = DEVICE_HARDDISK.to_owned().to_lowercase();
        path.starts_with(&prefix)
    }
}

#[cfg(test)]
mod tests {
    use winapi::shared::ntdef::{OBJECT_ATTRIBUTES, UNICODE_STRING};

    use super::*;

    /// The name ends after `Length` bytes, whatever follows it in memory.
    #[test]
    fn object_name_ends_at_its_length() {
        let name = r"\??\C:\app\file";
        let mut wide = format!("{name}.not-the-name").encode_utf16().collect::<Vec<_>>();
        let bytes = u16::try_from(name.len() * size_of::<u16>()).expect("the test path is short");
        let mut object_name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: wide.as_mut_ptr(),
        };
        // SAFETY: all-zero is a valid `OBJECT_ATTRIBUTES`: no root directory and null pointers.
        let mut attributes: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
        attributes.ObjectName = &mut object_name;

        assert_eq!(read_object_attributes_name(&mut attributes), name);
    }
}
