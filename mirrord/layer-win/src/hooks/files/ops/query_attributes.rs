//! Bodies of `nt_query_attributes_file_hook` and
//! `nt_query_full_attributes_file_hook`. The hooks in `super::super`
//! are thin delegates into [`basic`] and [`full`].
//!
//! `GetFileAttributes` and `GetFileAttributesEx` reach these syscalls,
//! and programs use them to check that a file exists before opening it.
//! A path that `nt_create_file_hook` opens remotely gets its answer from
//! a remote `stat`. A file the remote doesn't have goes to the original
//! syscall, like a failed remote open.
//!
//! ## Caveats
//!
//! - Remote directories are not reported: they can't be listed yet, and creating a file or a
//!   directory in one happens locally, so the original answers for them.
//! - The agent sends no usable timestamps, so every remote file has the time of the first query.
//!   It stays the same so that a program polling for changes doesn't see one on every query.

use std::{
    path::PathBuf,
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

use mirrord_layer_lib::proxy_connection::make_proxy_request_with_response;
use mirrord_protocol::file::{MetadataInternal, XstatRequest};
use phnt::ffi::{PFILE_BASIC_INFORMATION, PFILE_NETWORK_OPEN_INFORMATION};
use winapi::{
    shared::{
        ntdef::{NTSTATUS, POBJECT_ATTRIBUTES},
        ntstatus::{STATUS_ACCESS_VIOLATION, STATUS_OBJECT_PATH_NOT_FOUND, STATUS_SUCCESS},
    },
    um::winnt::FILE_ATTRIBUTE_NORMAL,
};

use crate::{
    hooks::files::{
        types::{NT_QUERY_ATTRIBUTES_FILE_ORIGINAL, NT_QUERY_FULL_ATTRIBUTES_FILE_ORIGINAL},
        util::{PathRoute, WindowsTime, route_path},
    },
    process::memory::is_memory_valid,
};

/// `S_IFMT` and `S_IFDIR` of the remote's `st_mode`.
const FILE_TYPE_MASK: u32 = 0o170000;
const DIRECTORY: u32 = 0o040000;

/// The timestamp of every remote file.
static FILE_TIME: LazyLock<i64> = LazyLock::new(|| WindowsTime::current().as_file_time_i64());

/// Set while remote queries get no answer from the proxy at all, so that each period of failures is
/// one warning rather than one per query.
static REMOTE_QUERY_UNREACHABLE: AtomicBool = AtomicBool::new(false);

/// Who answers a query.
enum Answer {
    Original,
    NotFound,
    Remote(MetadataInternal),
}

fn query(object_attributes: POBJECT_ATTRIBUTES) -> Answer {
    let unix_path = match route_path(object_attributes) {
        PathRoute::Local => return Answer::Original,
        PathRoute::NotFound => return Answer::NotFound,
        PathRoute::Remote { unix_path, .. } => unix_path,
    };

    let response = make_proxy_request_with_response(XstatRequest {
        path: Some(PathBuf::from(&unix_path)),
        fd: None,
        follow_symlink: true,
    });

    // Any answer means the request went through, and ends a period of failures to get one.
    if response.is_ok() && REMOTE_QUERY_UNREACHABLE.swap(false, Ordering::Relaxed) {
        tracing::info!("query_attributes: remote queries get an answer from the proxy again");
    }

    match response {
        Ok(Ok(response)) if response.metadata.mode & FILE_TYPE_MASK != DIRECTORY => {
            Answer::Remote(response.metadata)
        }
        Ok(Ok(_)) => Answer::Original,
        // Routine for a program probing for files.
        Ok(Err(error)) => {
            tracing::debug!(?error, unix_path, "query_attributes: remote stat failed");
            Answer::Original
        }
        // No answer at all: the connection or the protocol failed, and the program is about to be
        // told about this machine's file instead of the remote one.
        Err(error) => {
            if REMOTE_QUERY_UNREACHABLE.swap(true, Ordering::Relaxed) {
                tracing::debug!(
                    ?error,
                    unix_path,
                    "query_attributes: no answer from the proxy"
                );
            } else {
                tracing::warn!(
                    ?error,
                    unix_path,
                    "query_attributes: a remote query got no answer from the proxy, so it checks \
                     the local file. Later failures like it are logged at debug until one gets \
                     through"
                );
            }
            Answer::Original
        }
    }
}

/// Body of `nt_query_attributes_file_hook`.
pub(in crate::hooks::files) unsafe fn basic(
    object_attributes: POBJECT_ATTRIBUTES,
    file_information: PFILE_BASIC_INFORMATION,
) -> NTSTATUS {
    unsafe {
        match query(object_attributes) {
            Answer::Original => {
                // `apply_hook!` stores the original before the hook is enabled.
                let original = NT_QUERY_ATTRIBUTES_FILE_ORIGINAL.get().unwrap();
                original(object_attributes, file_information)
            }
            Answer::NotFound => STATUS_OBJECT_PATH_NOT_FOUND,
            Answer::Remote(_) => {
                if !is_memory_valid(file_information) {
                    return STATUS_ACCESS_VIOLATION;
                }
                (*file_information).CreationTime.QuadPart = *FILE_TIME;
                (*file_information).LastAccessTime.QuadPart = *FILE_TIME;
                (*file_information).LastWriteTime.QuadPart = *FILE_TIME;
                (*file_information).ChangeTime.QuadPart = *FILE_TIME;
                (*file_information).FileAttributes = FILE_ATTRIBUTE_NORMAL;
                STATUS_SUCCESS
            }
        }
    }
}

/// Body of `nt_query_full_attributes_file_hook`.
pub(in crate::hooks::files) unsafe fn full(
    object_attributes: POBJECT_ATTRIBUTES,
    file_information: PFILE_NETWORK_OPEN_INFORMATION,
) -> NTSTATUS {
    unsafe {
        match query(object_attributes) {
            Answer::Original => {
                // `apply_hook!` stores the original before the hook is enabled.
                let original = NT_QUERY_FULL_ATTRIBUTES_FILE_ORIGINAL.get().unwrap();
                original(object_attributes, file_information)
            }
            Answer::NotFound => STATUS_OBJECT_PATH_NOT_FOUND,
            Answer::Remote(metadata) => {
                if !is_memory_valid(file_information) {
                    return STATUS_ACCESS_VIOLATION;
                }
                let size = i64::try_from(metadata.size).unwrap_or(i64::MAX);
                (*file_information).CreationTime.QuadPart = *FILE_TIME;
                (*file_information).LastAccessTime.QuadPart = *FILE_TIME;
                (*file_information).LastWriteTime.QuadPart = *FILE_TIME;
                (*file_information).ChangeTime.QuadPart = *FILE_TIME;
                (*file_information).AllocationSize.QuadPart = size;
                (*file_information).EndOfFile.QuadPart = size;
                (*file_information).FileAttributes = FILE_ATTRIBUTE_NORMAL;
                STATUS_SUCCESS
            }
        }
    }
}
