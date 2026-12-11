//! Module responsible for registering hooks targeting socket operation syscalls.

#![allow(non_snake_case)]
#![allow(non_upper_case_globals)]
#![allow(clippy::too_many_arguments)]

pub(crate) mod addrinfo_ex;
pub(crate) mod hostname;
pub(crate) mod ops;
pub(crate) mod utils;

use std::{
    net::SocketAddr,
    ops::Not,
    ptr,
    sync::{Arc, OnceLock},
};

use minhook_detours_rs::guard::DetourGuard;
use mirrord_intproxy_protocol::{
    ConnMetadataRequest, ConnMetadataResponse, OutgoingConnMetadataRequest, PortSubscribe,
};
use mirrord_layer_lib::{
    detour::{Detour, DetourError, DetourWindowsExt, LastErrorGuard, WinGetAddrInfoInt, WinSocket},
    error::{ConnectError, HookError, HookResult, LayerResult, SendToError, windows::WindowsError},
    proxy_connection::make_proxy_request_with_response,
    setup::{LayerSetup, NetworkHookConfig, setup},
    socket::{
        Bound, Connected, SOCKETS, SocketAddrExt, SocketState, UserSocket,
        dns::{
            remote_dns_resolve_via_proxy,
            windows::{
                MANAGED_ADDRINFO, free_managed_addrinfo, getaddrinfo,
                utils::{ManagedAddrInfoAny, WindowsAddrInfo},
            },
        },
        get_connected_addresses,
        hostname::remote_hostname_string,
        is_socket_managed,
        ops::{ConnectResult, get_last_error, send_to, socket},
        sockets::{SocketDescriptor, socket_kind_from_type},
    },
};
use socket2::SockAddr;
use winapi::{
    ctypes::c_void,
    shared::{
        guiddef::GUID,
        minwindef::{BOOL, FALSE, INT, LPHANDLE, TRUE},
        winerror::ERROR_BUFFER_OVERFLOW,
        ws2def::{
            ADDRINFOA, ADDRINFOEXW, ADDRINFOW, LPWSABUF, NS_ALL, NS_DNS, NS_NETBT, PADDRINFOEXW,
            SIO_GET_EXTENSION_FUNCTION_POINTER, SOCKADDR,
        },
    },
    um::{
        minwinbase::OVERLAPPED,
        sysinfoapi::*,
        winsock2::{
            HOSTENT, INVALID_SOCKET, IPPORT_RESERVED, LPWSAOVERLAPPED_COMPLETION_ROUTINE, SOCKET,
            SOCKET_ERROR, WSA_IO_PENDING, WSAEACCES, WSAEADDRINUSE, WSAECONNABORTED,
            WSAECONNREFUSED, WSAEFAULT, WSAEWOULDBLOCK, WSAGetLastError, WSAHOST_NOT_FOUND,
            WSAOVERLAPPED, WSASend, WSASetLastError, timeval,
        },
        ws2tcpip::LPLOOKUPSERVICE_COMPLETION_ROUTINE,
    },
};
use windows_strings::{PCSTR, PCWSTR};

use self::{
    hostname::{NameTooLong, handle_hostname_ansi, handle_hostname_unicode, is_remote_hostname},
    ops::{
        CONNECTEX_ORIGINAL, WSABufferData, get_connectex_original, hook_connectex_extension,
        log_connection_result,
    },
    utils::{
        AutoCloseSocket, ERROR_SUCCESS_I32, create_thread_local_hostent, determine_local_address,
        get_actual_bound_address,
    },
};
use crate::{
    apply_hook,
    process::{elevation::require_elevation, get_export},
};

// Anchors `ws2_32` as a static import of this DLL, via `#[link]`.
//
// Every socket hook below resolves its target with `GetProcAddress`, which never loads a
// module. The loader resolves a module's imports before it runs that module's `DllMain`, so an
// import descriptor for `ws2_32` is what guarantees the lookups succeed from inside
// `initialize_layer_sync`.
//
// Other winsock calls in the layer produce that descriptor as well, but nothing requires them to
// stay, so this anchor holds the import on its own. Without the import, the first
// `apply_hook!(.. "ws2_32" ..)` fails, which aborts layer startup and runs the target with no
// mirrord at all.
//
// The address is taken and never called.
#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSACleanup() -> INT;
}

#[used]
static WS2_32_IMPORT_ANCHOR: unsafe extern "system" fn() -> INT = WSACleanup;

// Function type definitions for original Windows socket functions
type SocketType = unsafe extern "system" fn(af: INT, r#type: INT, protocol: INT) -> SOCKET;
static SOCKET_ORIGINAL: OnceLock<&SocketType> = OnceLock::new();

type BindType = unsafe extern "system" fn(s: SOCKET, name: *const SOCKADDR, namelen: INT) -> INT;
static BIND_ORIGINAL: OnceLock<&BindType> = OnceLock::new();

type ListenType = unsafe extern "system" fn(s: SOCKET, backlog: INT) -> INT;
static LISTEN_ORIGINAL: OnceLock<&ListenType> = OnceLock::new();

type ConnectType = unsafe extern "system" fn(s: SOCKET, name: *const SOCKADDR, namelen: INT) -> INT;
static CONNECT_ORIGINAL: OnceLock<&ConnectType> = OnceLock::new();

type AcceptType =
    unsafe extern "system" fn(s: SOCKET, addr: *mut SOCKADDR, addrlen: *mut INT) -> SOCKET;
static ACCEPT_ORIGINAL: OnceLock<&AcceptType> = OnceLock::new();

type GetSockNameType =
    unsafe extern "system" fn(s: SOCKET, name: *mut SOCKADDR, namelen: *mut INT) -> INT;
static GET_SOCK_NAME_ORIGINAL: OnceLock<&GetSockNameType> = OnceLock::new();

type GetPeerNameType =
    unsafe extern "system" fn(s: SOCKET, name: *mut SOCKADDR, namelen: *mut INT) -> INT;
static GET_PEER_NAME_ORIGINAL: OnceLock<&GetPeerNameType> = OnceLock::new();

type GetHostNameType = unsafe extern "system" fn(name: *mut i8, namelen: INT) -> INT;
static GET_HOST_NAME_ORIGINAL: OnceLock<&GetHostNameType> = OnceLock::new();

// DNS resolution functions that Python socket.gethostbyname uses
type GetHostByNameType = unsafe extern "system" fn(name: *const i8) -> *mut HOSTENT;
static GET_HOST_BY_NAME_ORIGINAL: OnceLock<&GetHostByNameType> = OnceLock::new();

type GetAddrInfoType = unsafe extern "system" fn(
    node_name: *const u8,
    service_name: *const u8,
    hints: *const ADDRINFOA,
    result: *mut *mut ADDRINFOA,
) -> INT;
static GET_ADDR_INFO_ORIGINAL: OnceLock<&GetAddrInfoType> = OnceLock::new();

type GetAddrInfoWType = unsafe extern "system" fn(
    node_name: *const u16,
    service_name: *const u16,
    hints: *const ADDRINFOW,
    result: *mut *mut ADDRINFOW,
) -> INT;
static GET_ADDR_INFO_W_ORIGINAL: OnceLock<&GetAddrInfoWType> = OnceLock::new();

// `freeaddrinfo` gets its own hook only where `ws2_32` exports it at a different address from
// `FreeAddrInfoW`. See `initialize_hooks`.
type FreeAddrInfoType = unsafe extern "system" fn(addrinfo: *mut ADDRINFOA);
static FREE_ADDR_INFO_ORIGINAL: OnceLock<&FreeAddrInfoType> = OnceLock::new();
type FreeAddrInfoWType = unsafe extern "system" fn(addrinfo: *mut ADDRINFOW);
static FREE_ADDR_INFO_W_ORIGINAL: OnceLock<&FreeAddrInfoWType> = OnceLock::new();

// Async-capable DNS resolution (the overlapped/completion-routine form .NET's
// Dns.GetHostAddressesAsync / Socket.ConnectAsync use).
type GetAddrInfoExWType = unsafe extern "system" fn(
    pName: *const u16,
    pServiceName: *const u16,
    dwNameSpace: u32,
    lpNspId: *mut GUID,
    hints: *const ADDRINFOEXW,
    ppResult: *mut PADDRINFOEXW,
    timeout: *mut timeval,
    lpOverlapped: *mut OVERLAPPED,
    lpCompletionRoutine: LPLOOKUPSERVICE_COMPLETION_ROUTINE,
    lpNameHandle: LPHANDLE,
) -> INT;
static GET_ADDR_INFO_EX_W_ORIGINAL: OnceLock<&GetAddrInfoExWType> = OnceLock::new();

// ADDRINFOEXW chains we allocate must be freed by this (different OS allocator
// than FreeAddrInfoW), so it gets its own dedicated detour + original.
type FreeAddrInfoExWType = unsafe extern "system" fn(pAddrInfoEx: PADDRINFOEXW);
static FREE_ADDR_INFO_EX_W_ORIGINAL: OnceLock<&FreeAddrInfoExWType> = OnceLock::new();

// Cancellation for in-flight async resolutions. We recognize our synthetic
// handles and fall back to the original for anything else.
type GetAddrInfoExCancelType = unsafe extern "system" fn(lpHandle: LPHANDLE) -> INT;
static GET_ADDR_INFO_EX_CANCEL_ORIGINAL: OnceLock<&GetAddrInfoExCancelType> = OnceLock::new();

// Computer-name functions. GetComputerNameW (exported from kernel32) reads the name from the
// registry directly -- it does NOT call GetComputerNameExW (which lives in kernelbase) and bails
// early on the _CLUSTER_NETWORK_NAME_ env var -- so both W functions are hooked. The ANSI variants
// only forward to their W counterparts.
type GetComputerNameWType = unsafe extern "system" fn(lpBuffer: *mut u16, nSize: *mut u32) -> BOOL;
static GET_COMPUTER_NAME_W_ORIGINAL: OnceLock<&GetComputerNameWType> = OnceLock::new();

type GetComputerNameExWType =
    unsafe extern "system" fn(name_type: u32, lpBuffer: *mut u16, nSize: *mut u32) -> BOOL;
static GET_COMPUTER_NAME_EX_W_ORIGINAL: OnceLock<&GetComputerNameExWType> = OnceLock::new();

type WSAIoctlType = unsafe extern "system" fn(
    s: SOCKET,
    dwIoControlCode: u32,
    lpvInBuffer: *mut c_void,
    cbInBuffer: u32,
    lpvOutBuffer: *mut c_void,
    cbOutBuffer: u32,
    lpcbBytesReturned: *mut u32,
    lpOverlapped: *mut WSAOVERLAPPED,
    lpCompletionRoutine: LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> INT;
static WSA_IOCTL_ORIGINAL: OnceLock<&WSAIoctlType> = OnceLock::new();

// WSASocket for advanced socket creation (used by Node.js internally)
type WSASocketType = unsafe extern "system" fn(
    af: i32,
    socket_type: i32,
    protocol: i32,
    lpProtocolInfo: *mut u8,
    g: u32,
    dwFlags: u32,
) -> SOCKET;
static WSA_SOCKET_ORIGINAL: OnceLock<&WSASocketType> = OnceLock::new();

type WSASocketWType = unsafe extern "system" fn(
    af: i32,
    socket_type: i32,
    protocol: i32,
    // LPWSAPROTOCOL_INFOW
    lpProtocolInfo: *mut u16,
    g: u32,
    dwFlags: u32,
) -> SOCKET;
static WSA_SOCKET_W_ORIGINAL: OnceLock<&WSASocketWType> = OnceLock::new();

// WSA async I/O functions that Node.js uses for overlapped operations
type WSAConnectType = unsafe extern "system" fn(
    s: SOCKET,
    name: *const SOCKADDR,
    namelen: INT,
    lpCallerData: *mut u8,
    lpCalleeData: *mut u8,
    lpSQOS: *mut u8,
    lpGQOS: *mut u8,
) -> INT;
static WSA_CONNECT_ORIGINAL: OnceLock<&WSAConnectType> = OnceLock::new();

type WSASendToType = unsafe extern "system" fn(
    s: SOCKET,
    lpBuffers: *mut u8,
    dwBufferCount: u32,
    lpNumberOfBytesSent: *mut u32,
    dwFlags: u32,
    lpTo: *const SOCKADDR,
    iTolen: INT,
    lpOverlapped: *mut OVERLAPPED,
    lpCompletionRoutine: LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> INT;
static WSA_SEND_TO_ORIGINAL: OnceLock<&WSASendToType> = OnceLock::new();

type SendToType = unsafe extern "system" fn(
    s: SOCKET,
    buf: *const i8,
    len: INT,
    flags: INT,
    to: *const SOCKADDR,
    tolen: INT,
) -> INT;
static SEND_TO_ORIGINAL: OnceLock<&SendToType> = OnceLock::new();

// Socket management function types
type CloseSocketType = unsafe extern "system" fn(s: SOCKET) -> INT;
static CLOSE_SOCKET_ORIGINAL: OnceLock<&CloseSocketType> = OnceLock::new();

/// Windows socket hook for socket creation
#[mirrord_layer_macro::internal_bypass(SOCKET_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn socket_detour(af: INT, type_: INT, protocol: INT) -> SOCKET {
    // Call the original function to create the socket
    let original = SOCKET_ORIGINAL.get().unwrap();
    let call_original = || -> Detour<SocketDescriptor> {
        let socket_result = unsafe { original(af, type_, protocol) };
        if socket_result == INVALID_SOCKET {
            Err(DetourError::Error(
                std::io::Error::from_raw_os_error(get_last_error()).into(),
            ))
        } else {
            Ok(socket_result)
        }
    };
    socket(call_original, af, type_, protocol)
        .unwrap_or_bypass_windows_as::<WinSocket, _>(|_| unsafe { original(af, type_, protocol) })
}

/// Windows socket hook for WSASocket (advanced socket creation)
#[mirrord_layer_macro::internal_bypass(WSA_SOCKET_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn wsa_socket_detour(
    af: i32,
    socket_type: i32,
    protocol: i32,
    lpProtocolInfo: *mut u8,
    g: u32,
    dwFlags: u32,
) -> SOCKET {
    let original = WSA_SOCKET_ORIGINAL.get().unwrap();
    let call_original = || -> Detour<SocketDescriptor> {
        let socket_result =
            unsafe { original(af, socket_type, protocol, lpProtocolInfo, g, dwFlags) };
        if socket_result == INVALID_SOCKET {
            Err(DetourError::Error(
                std::io::Error::from_raw_os_error(get_last_error()).into(),
            ))
        } else {
            Ok(socket_result)
        }
    };
    socket(call_original, af, socket_type, protocol).unwrap_or_bypass_windows_as::<WinSocket, _>(
        |_| unsafe { original(af, socket_type, protocol, lpProtocolInfo, g, dwFlags) },
    )
}

#[mirrord_layer_macro::internal_bypass(WSA_SOCKET_W_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn wsa_socket_w_detour(
    af: i32,
    socket_type: i32,
    protocol: i32,
    lpProtocolInfo: *mut u16,
    g: u32,
    dwFlags: u32,
) -> SOCKET {
    let original = WSA_SOCKET_W_ORIGINAL.get().unwrap();
    let call_original = || -> Detour<SOCKET> {
        let socket_result =
            unsafe { original(af, socket_type, protocol, lpProtocolInfo, g, dwFlags) };
        if socket_result == INVALID_SOCKET {
            Err(DetourError::Error(
                std::io::Error::from_raw_os_error(get_last_error()).into(),
            ))
        } else {
            Ok(socket_result)
        }
    };
    socket(call_original, af, socket_type, protocol).unwrap_or_bypass_windows_as::<WinSocket, _>(
        |_| unsafe { original(af, socket_type, protocol, lpProtocolInfo, g, dwFlags) },
    )
}

/// Windows socket hook for bind
#[mirrord_layer_macro::internal_bypass(BIND_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn bind_detour(s: SOCKET, name: *const SOCKADDR, namelen: INT) -> INT {
    tracing::trace!("bind_detour -> socket: {}, namelen: {}", s, namelen);

    let original = BIND_ORIGINAL.get().unwrap();

    // Define bind function before early returns so it can be reused
    let bind_fn =
        |addr: *const SOCKADDR, addr_len: INT, reason: &str, failure_is_final: bool| -> INT {
            let res = unsafe { original(s, addr, addr_len) };

            if res != ERROR_SUCCESS_I32 {
                let last_error = get_last_error();
                if failure_is_final {
                    tracing::error!(
                        "bind_detour -> {} failed (wsa_last_error={})",
                        reason,
                        last_error
                    );
                } else {
                    tracing::debug!(
                        "bind_detour -> {} failed, retrying on a random port \
                        (wsa_last_error={})",
                        reason,
                        last_error
                    );
                }
            } else {
                tracing::debug!("bind_detour -> {} succeeded", reason);
            }

            res
        };
    let requested_addr = match unsafe { SocketAddr::try_from_raw(name, namelen) } {
        Some(addr) => addr,
        None => {
            tracing::error!("bind_detour -> failed to convert address");
            return bind_fn(name, namelen, "address parse error", true);
        }
    };

    tracing::debug!(
        "bind_detour -> mirrord binding socket to {}",
        requested_addr
    );

    let mut socket = {
        let mut sockets = SOCKETS
            .lock()
            .expect("bind_detour -> failed to lock sockets for socket retrieval");

        let Some(entry) = sockets.remove(&s) else {
            // fallback / early return when the socket isn’t tracked
            drop(sockets);
            return bind_fn(name, namelen, "non-managed socket", true);
        };

        // The user's requested address must behave as taken even though we actually bind to a
        // different local address.
        if requested_addr.port() != 0
            && sockets.values().any(|socket| match &socket.state {
                SocketState::Initialized | SocketState::Connected(_) => false,
                SocketState::Bound { bound, .. } | SocketState::Listening(bound) => {
                    bound.requested_address == requested_addr
                }
            })
        {
            tracing::debug!(
                "bind_detour -> address {} is already bound by another socket",
                requested_addr
            );
            sockets.insert(s, entry);
            unsafe { WSASetLastError(WSAEADDRINUSE) };
            return SOCKET_ERROR;
        }

        entry
    };
    if !matches!(socket.state, SocketState::Initialized) {
        tracing::debug!(
            "bind_detour -> socket {} is not in Initialized state, using original bind",
            s
        );
        return bind_fn(name, namelen, "invalid socket state", true);
    }

    // Check configuration-based early returns
    let incoming_config = setup().incoming_config();
    if incoming_config.ignore_localhost && requested_addr.ip().is_loopback() {
        tracing::debug!("bind_detour -> ignoring localhost bind");
        return bind_fn(name, namelen, "localhost ignored", true);
    }

    // A configured `listen_ports` mapping pins the port; otherwise we may fall back to a
    // random one if the requested port is busy.
    let listen_port = incoming_config
        .listen_ports
        .get_by_left(&requested_addr.port())
        .copied();
    let can_use_random_port = listen_port.is_none();

    let mut local_addr = determine_local_address(requested_addr);
    if let Some(port) = listen_port {
        local_addr.set_port(port);
    }

    // Convert to Windows sockaddr for actual binding
    let (local_addr_storage, local_addr_len) = match local_addr.to_sockaddr() {
        Ok((storage, len)) => (storage, len),
        Err(e) => {
            tracing::error!("bind_detour -> failed to convert local address: {}", e);
            return bind_fn(name, namelen, "address conversion error", true);
        }
    };

    // Attempt primary bind
    let bind_result = bind_fn(
        &local_addr_storage as *const _ as *const SOCKADDR,
        local_addr_len,
        "primary bind",
        can_use_random_port.not(),
    );

    // Handle bind failures
    if bind_result != ERROR_SUCCESS_I32 {
        // Fall back to a random local port when the requested one is busy, mirroring the Unix
        // layer's `bind_similar_address`. The real port is recovered below via `getsockname`.
        if can_use_random_port.not() {
            if get_last_error() == WSAEACCES && local_addr.port() < IPPORT_RESERVED as u16 {
                // The prompt calls Win32, and the caller must still read the bind's error.
                let _bind_error = LastErrorGuard::save();
                require_elevation(&format!(
                    "mirrord failed to bind to privileged port {} - insufficient UAC privileges. On Windows, binding to privileged ports (< {}) requires running as Administrator or with elevated UAC privileges. Please restart your application with elevated privileges.",
                    local_addr.port(),
                    IPPORT_RESERVED
                ));
            }

            return bind_result;
        }

        let fallback_addr = SocketAddr::new(local_addr.ip(), 0);
        let (fallback_storage, fallback_len) = match fallback_addr.to_sockaddr() {
            Ok((storage, len)) => (storage, len),
            Err(e) => {
                tracing::error!("bind_detour -> failed to convert fallback address: {}", e);
                return bind_result;
            }
        };

        let fallback_result = bind_fn(
            &fallback_storage as *const _ as *const SOCKADDR,
            fallback_len,
            "random port fallback",
            true,
        );
        if fallback_result != ERROR_SUCCESS_I32 {
            return fallback_result;
        }
    }

    // Get the actual bound address and update socket state
    let actual_bound_addr = unsafe { get_actual_bound_address(s, requested_addr) };
    Arc::get_mut(&mut socket).unwrap().state = SocketState::Bound {
        bound: Bound {
            requested_address: requested_addr,
            address: actual_bound_addr,
        },
        // Note(Daniel): not yet migrated "will_not_trigger_subscription" from unix layer bind
        is_only_bound: false,
    };
    SOCKETS
        .lock()
        .expect("bind_detour -> failed to lock sockets for state update")
        .insert(s, socket);

    tracing::debug!(
        "bind_detour -> socket {} bound locally to {} for requested {}",
        s,
        actual_bound_addr,
        requested_addr
    );

    ERROR_SUCCESS_I32
}

/// Logs that an original call failed.
///
/// `WSAEWOULDBLOCK` is how a non-blocking socket answers "not yet", so it is logged at debug.
///
/// # Arguments
///
/// * `detour` - the detour that made the call, for the log line.
/// * `call` - which call failed.
fn log_original_failure(detour: &str, call: &str) {
    let last_error = get_last_error();
    if last_error == WSAEWOULDBLOCK {
        tracing::debug!("{detour} -> {call} would block");
    } else {
        tracing::error!("{detour} -> {call} failed (wsa_last_error={last_error})");
    }
}

/// Windows socket hook for listen
#[mirrord_layer_macro::internal_bypass(LISTEN_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn listen_detour(s: SOCKET, backlog: INT) -> INT {
    tracing::trace!("listen_detour -> socket: {}, backlog: {}", s, backlog);

    // Start listening on the local socket first (like Unix layer)
    let original = LISTEN_ORIGINAL.get().unwrap();
    let listen_fn = |reason: &str| -> INT {
        let res = unsafe { original(s, backlog) };

        if res != ERROR_SUCCESS_I32 {
            log_original_failure("listen_detour", reason);
        } else {
            tracing::debug!("listen_detour -> {} succeeded", reason);
        }

        res
    };
    // Remove from sockets in a separate statement, so that the `SOCKETS` guard is dropped before
    // the original `listen`.
    let removed = SOCKETS
        .lock()
        .expect("listen_detour -> failed to lock sockets for socket retrieval")
        .remove(&s);
    let Some(mut socket) = removed else {
        // fallback / early return when the socket isn’t tracked
        return listen_fn("non-managed socket");
    };

    // Check if this socket is managed by mirrord and get bound state
    let bound_state = match socket.state {
        SocketState::Bound {
            bound,
            is_only_bound,
        } if is_only_bound.not() => bound,
        _ => {
            tracing::debug!(
                "listen_detour -> socket {} is not in Bound state, using original listen",
                s
            );
            return listen_fn("invalid socket state");
        }
    };

    let listen_result = listen_fn("expected listen");
    if listen_result != ERROR_SUCCESS_I32 {
        return listen_result;
    }

    // For Windows socketpair emulation (loopback-bound listener paired with loopback connects),
    // mirrord should leave the socket untouched so the runtime, e.g. python, can manage it locally.
    // Use the requested address to identify synthetic socketpair listeners:
    // they bind to loopback with port 0. Allow normal loopback services on
    // explicit ports to remain managed.
    // On Unix it doesn't matter since socketpair uses AF_UNIX sockets.
    if bound_state.requested_address.is_emulated_socketpair() {
        tracing::debug!(
            "listen_detour -> skipping subscription for local listener {} -> {}",
            bound_state.requested_address,
            bound_state.address
        );
        // Reinsert the socket so later hooks (e.g., connect_to_local_address/getsockname)
        // can find the listener and keep socketpair connections local.
        Arc::get_mut(&mut socket).unwrap().state = SocketState::Listening(bound_state);
        SOCKETS
            .lock()
            .expect("listen_detour -> failed to lock sockets for state update")
            .insert(s, socket);
        return listen_result;
    }

    // Check if incoming traffic is enabled
    if matches!(
        setup().incoming_config().mode,
        mirrord_config::feature::network::incoming::IncomingMode::Off
    ) {
        tracing::debug!("listen_detour -> incoming traffic is disabled");
        return listen_result;
    }

    if setup().targetless() {
        tracing::debug!("listen_detour -> running targetless, binding locally instead");
        return listen_result;
    }

    // Register with the agent for incoming traffic (like Unix layer PortSubscribe)
    let mapped_port = setup()
        .incoming_config()
        .port_mapping
        .get_by_left(&bound_state.requested_address.port())
        .copied()
        .unwrap_or_else(|| bound_state.requested_address.port());

    // Make the request to the agent
    match make_proxy_request_with_response(PortSubscribe {
        listening_on: bound_state.address.into(),
        subscription: setup().incoming_mode().subscription(mapped_port),
    }) {
        Ok(Ok(_)) => {
            // this log message is expected by some E2E tests
            tracing::debug!(
                "daemon subscribed port {}",
                bound_state.requested_address.port()
            );

            setup().warn_if_port_not_in_target(bound_state.requested_address.port(), mapped_port);

            Arc::get_mut(&mut socket).unwrap().state = SocketState::Listening(bound_state);
            SOCKETS
                .lock()
                .expect("listen_detour -> failed to lock sockets for state update")
                .insert(s, socket);
            listen_result
        }
        Ok(Err(e)) => {
            tracing::error!("listen_detour -> agent subscription failed: {}", e);

            // Set WSA error and return failure
            unsafe { WSASetLastError(WSAECONNREFUSED) };
            SOCKET_ERROR
        }
        Err(e) => {
            tracing::error!("listen_detour -> failed to make proxy request: {}", e);

            // Set WSA error and return failure
            unsafe { WSASetLastError(WSAECONNREFUSED) };
            SOCKET_ERROR
        }
    }
}

/// Windows socket hook for connect
#[mirrord_layer_macro::internal_bypass(CONNECT_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn connect_detour(s: SOCKET, name: *const SOCKADDR, namelen: INT) -> INT {
    tracing::trace!("connect_detour -> socket: {}, namelen: {}", s, namelen);

    let connect_fn = |addr: SockAddr| {
        let original = CONNECT_ORIGINAL.get().unwrap();
        let result = unsafe { original(s, addr.as_ptr() as *const _, addr.len()) };
        let last_error = if result == SOCKET_ERROR {
            Some(get_last_error())
        } else {
            None
        };

        log_connection_result(result, "connect_detour", &addr);
        ConnectResult::from_with_addr_and_error(result, addr, last_error)
    };

    match ops::connect(s, name, namelen, "connect_detour", connect_fn) {
        Err(HookError::ConnectError(ConnectError::AddressUnreachable(_))) => {
            return SOCKET_ERROR;
        }
        Err(HookError::DNSNoName) => {
            unsafe { WSASetLastError(WSAHOST_NOT_FOUND) };
            return SOCKET_ERROR;
        }
        Err(e) => {
            tracing::debug!(
                "connect_detour -> socket {} not managed, using original. err: {}",
                s,
                e
            );
        }
        Ok(connect_result) => {
            return connect_result.into();
        }
    }

    // fallback to original
    let original = CONNECT_ORIGINAL.get().unwrap();
    unsafe { original(s, name, namelen) }
}

/// Windows socket hook for accept
#[mirrord_layer_macro::internal_bypass(ACCEPT_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn accept_detour(
    s: SOCKET,
    addr: *mut SOCKADDR,
    addrlen: *mut INT,
) -> SOCKET {
    tracing::trace!("accept_detour -> socket: {}", s);

    // Call original accept first
    let original = ACCEPT_ORIGINAL.get().unwrap();
    let accepted_socket = unsafe { original(s, addr, addrlen) };
    if accepted_socket == INVALID_SOCKET {
        log_original_failure("accept_detour", "original accept");
        return accepted_socket;
    }
    tracing::debug!("accept_detour -> accepted socket {}", accepted_socket);

    // Wrap the accepted socket in RAII wrapper for automatic cleanup on error
    let auto_close_socket = AutoCloseSocket::new(accepted_socket);
    let (domain, protocol, type_, port, listener_address) = {
        let sockets = SOCKETS
            .lock()
            .expect("accept_detour -> failed to lock sockets for socket retrieval");

        let Some(socket) = sockets.get(&s) else {
            tracing::debug!(
                "accept_detour -> socket {} is not tracked, using original accept",
                s
            );
            // fallback / early return when the socket isn’t tracked
            return auto_close_socket.release();
        };

        match &socket.state {
            SocketState::Listening(Bound {
                requested_address,
                address,
            }) => (
                socket.domain,
                socket.protocol,
                socket.type_,
                requested_address.port(),
                *address,
            ),
            _ => {
                tracing::debug!(
                    "accept_detour -> socket {} is not in Bound state, using original accept",
                    s
                );
                return auto_close_socket.release();
            }
        }
    };

    // For Windows socketpair emulation (loopback-bound listener on port 0),
    // do not apply mirrord accept handling. Let the runtime manage it locally.
    if SocketAddr::new(listener_address.ip(), port).is_emulated_socketpair() {
        tracing::debug!(
            "accept_detour -> skipping mirrord handling for socketpair listener {} -> {}",
            SocketAddr::new(listener_address.ip(), port),
            listener_address
        );
        return auto_close_socket.release();
    }

    // Get peer address from the accepted connection (this will be intproxy's address)
    let peer_address = match utils::get_peer_address_from_socket(auto_close_socket.get()) {
        Ok(addr) => addr,
        Err(e) => {
            tracing::error!("accept_detour -> failed to get peer address: {}", e);
            // Socket will be automatically closed by AutoCloseSocket::drop
            unsafe { WSASetLastError(WSAECONNABORTED) };
            return INVALID_SOCKET;
        }
    };

    // Make ConnMetadataRequest to get the real remote source address
    let ConnMetadataResponse {
        remote_source,
        local_address,
    } = match make_proxy_request_with_response(ConnMetadataRequest {
        listener_address,
        peer_address,
    }) {
        Ok(res) => {
            tracing::debug!(
                "accept_detour -> got metadata: remote_source={}, local_address={}",
                res.remote_source,
                res.local_address
            );
            res
        }
        Err(e) => {
            tracing::error!("accept_detour -> failed to get connection metadata: {}", e);
            // Like Unix layer, fail the accept if we can't get metadata
            unsafe { WSASetLastError(WSAECONNABORTED) };
            return INVALID_SOCKET;
        }
    };

    // Register the accepted socket with mirrord
    let Ok(socket_kind) = socket_kind_from_type(type_) else {
        tracing::warn!("Failed to create socket kind");
        return auto_close_socket.release();
    };
    let state = SocketState::Connected(Connected {
        connection_id: None,
        remote_address: remote_source.into(),
        local_address: Some(SocketAddr::new(local_address, port).into()),
        layer_address: None,
    });
    let new_socket = UserSocket::new(domain, type_, protocol, state, socket_kind);

    // fill_address - Fill in the address structure with the real remote address (not intproxy's
    // address)
    if !addr.is_null() && !addrlen.is_null() {
        match unsafe { remote_source.copy_to(addr, addrlen) } {
            Ok(()) => {
                tracing::trace!(
                    "accept_detour -> filled address with real remote source: {}",
                    remote_source
                );
            }
            Err(e) => {
                tracing::warn!("accept_detour -> failed to fill address: {}", e);
            }
        }
    }

    SOCKETS
        .lock()
        .expect("accept_detour -> failed to lock sockets for state update")
        .insert(accepted_socket, Arc::new(new_socket));

    // Success! Release the socket from automatic cleanup and return it
    auto_close_socket.release()
}

/// Windows socket hook for getsockname
#[mirrord_layer_macro::internal_bypass(GET_SOCK_NAME_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn getsockname_detour(
    s: SOCKET,
    name: *mut SOCKADDR,
    namelen: *mut INT,
) -> INT {
    tracing::trace!("getsockname_detour -> socket: {}", s);
    let getsockname_fn = || {
        let original = GET_SOCK_NAME_ORIGINAL.get().unwrap();
        unsafe { original(s, name, namelen) }
    };

    // Look up the socket in a separate statement, so that the `SOCKETS` guard is dropped before
    // the original `getsockname`. A guard in the `match` scrutinee stays alive until the end of
    // the `match`.
    let managed = SOCKETS
        .lock()
        .expect("getsockname_detour -> failed to lock sockets for socket retrieval")
        .get(&s)
        .cloned();
    let socket = match managed {
        Some(sock) => sock,
        None => {
            tracing::debug!("getsockname_detour -> socket not managed: {}", s);
            return getsockname_fn();
        }
    };

    let local_address: Option<SocketAddr> = match &socket.state {
        SocketState::Connected(Connected {
            local_address: Some(addr),
            ..
        }) => Some(addr.clone().try_into().unwrap()),
        SocketState::Connected(Connected {
            connection_id: Some(id),
            ..
        }) => {
            match make_proxy_request_with_response(OutgoingConnMetadataRequest { conn_id: *id }) {
                Ok(Some(res)) => Some(res.in_cluster_address),
                Ok(None) => {
                    tracing::error!(id, "Protocol: could not locate outgoing metadata");
                    None
                }
                Err(e) => {
                    tracing::error!(?e, id, "Proxy: Error getting outgoing metadata");
                    None
                }
            }
        }
        SocketState::Bound {
            bound: Bound {
                requested_address,
                address,
            },
            ..
        }
        | SocketState::Listening(Bound {
            requested_address,
            address,
        }) => Some(if requested_address.port() == 0 {
            SocketAddr::new(requested_address.ip(), address.port())
        } else {
            *requested_address
        }),

        SocketState::Initialized | SocketState::Connected(_) => {
            // For other managed socket states, fall back to original
            tracing::trace!(
                "getsockname_detour -> managed socket not in bound/connected state, using original"
            );
            None
        }
    };

    // fill_address - Fill in the address structure with the mirrord local address
    if let Some(local_address) = local_address {
        match unsafe { local_address.copy_to(name, namelen) } {
            Ok(()) => {
                tracing::trace!("getsockname_detour -> returned mirrord local address");
                // Success
                return ERROR_SUCCESS_I32;
            }

            Err(err) => {
                tracing::debug!(
                    "getsockname_detour -> failed to convert layer address: {}",
                    err
                );

                match err {
                    WindowsError::WinSock(error_code) => unsafe {
                        WSASetLastError(error_code);
                    },

                    WindowsError::Windows(error_code) => {
                        tracing::warn!(
                            "getsockname_detour -> unexpected windows error converting layer address: error {}",
                            error_code
                        );
                    }
                };

                return SOCKET_ERROR;
            }
        }
    }

    // Fall back to original function for non-managed sockets or errors
    getsockname_fn()
}

/// Windows socket hook for getpeername
#[mirrord_layer_macro::internal_bypass(GET_PEER_NAME_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn getpeername_detour(
    s: SOCKET,
    name: *mut SOCKADDR,
    namelen: *mut INT,
) -> INT {
    tracing::trace!("getpeername_detour -> socket: {}", s);

    // Check if this socket is managed and get connected addresses
    if let Some((remote_addr, _, _)) = get_connected_addresses(s) {
        // Return the remote address for connected sockets

        match unsafe { remote_addr.copy_to(name, namelen) } {
            Ok(()) => {
                tracing::trace!("getpeername_detour -> returned mirrord remote address");
                // Success
                return ERROR_SUCCESS_I32;
            }

            Err(err) => {
                tracing::debug!(
                    "getpeername_detour -> failed to convert remote address: {}",
                    err
                );

                match err {
                    WindowsError::WinSock(error_code) => unsafe {
                        WSASetLastError(error_code);
                    },

                    WindowsError::Windows(error_code) => {
                        tracing::warn!(
                            "getpeername_detour -> unexpected windows error converting remote address: error {}",
                            error_code
                        );
                    }
                };

                return SOCKET_ERROR;
            }
        }
    } else if is_socket_managed(s) {
        tracing::trace!(
            "getpeername_detour -> managed socket not in connected state, using original"
        );
    }

    // Fall back to original function for non-managed sockets or errors
    let original = GET_PEER_NAME_ORIGINAL.get().unwrap();
    unsafe { original(s, name, namelen) }
}

/// Socket management detour for WSAIoctl - intercepts extension lookups
#[mirrord_layer_macro::internal_bypass(WSA_IOCTL_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn wsa_ioctl_detour(
    s: SOCKET,
    dwIoControlCode: u32,
    lpvInBuffer: *mut c_void,
    cbInBuffer: u32,
    lpvOutBuffer: *mut c_void,
    cbOutBuffer: u32,
    lpcbBytesReturned: *mut u32,
    lpOverlapped: *mut WSAOVERLAPPED,
    lpCompletionRoutine: LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> INT {
    let original = WSA_IOCTL_ORIGINAL.get().unwrap();
    let result = unsafe {
        original(
            s,
            dwIoControlCode,
            lpvInBuffer,
            cbInBuffer,
            lpvOutBuffer,
            cbOutBuffer,
            lpcbBytesReturned,
            lpOverlapped,
            lpCompletionRoutine,
        )
    };

    if result == ERROR_SUCCESS_I32 && dwIoControlCode == SIO_GET_EXTENSION_FUNCTION_POINTER {
        unsafe {
            hook_connectex_extension(
                lpvInBuffer,
                cbInBuffer,
                lpvOutBuffer,
                cbOutBuffer,
                Some(connectex_detour),
            );
        }
    }

    result
}

/// Windows socket hook for ConnectEx (overlapped connect)
/// This function properly handles libuv's expectations for overlapped I/O completion
///
/// It is installed by pointer substitution in `wsa_ioctl_detour` rather than by `apply_hook!`.
/// `hook_connectex_extension` fills `CONNECTEX_ORIGINAL` before it hands out the pointer.
#[mirrord_layer_macro::internal_bypass(CONNECTEX_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn connectex_detour(
    s: SOCKET,
    name: *const SOCKADDR,
    namelen: INT,
    lpSendBuffer: *mut c_void,
    dwSendDataLength: u32,
    lpdwBytesSent: *mut u32,
    lpOverlapped: *mut OVERLAPPED,
) -> BOOL {
    tracing::debug!(
        "connectex_detour -> socket: {}, namelen: {}, send_length: {}, overlapped: {:?}",
        s,
        namelen,
        dwSendDataLength,
        lpOverlapped
    );

    let original_connectex = match get_connectex_original() {
        Some(ptr) => ptr,
        None => {
            tracing::error!("connectex_detour -> original ConnectEx pointer not initialized");
            unsafe { WSASetLastError(WSAEFAULT) };
            return FALSE;
        }
    };

    let socket_addr = match unsafe { SocketAddr::try_from_raw(name, namelen) } {
        Some(addr) => addr,
        None => {
            tracing::error!(
                "connectex_detour -> failed to convert raw sockaddr for socket {}",
                s
            );
            unsafe { WSASetLastError(WSAEFAULT) };
            return FALSE;
        }
    };
    let raw_addr = SockAddr::from(socket_addr);

    // Check if this socket is managed
    let is_managed = is_socket_managed(s);

    // Unified connect function for both managed and unmanaged sockets
    let connect_fn = |addr: SockAddr| {
        let addr_description = if is_managed {
            format!("proxy at {:?}", addr)
        } else {
            format!("target at {:?}", addr)
        };

        tracing::debug!(
            "connectex_detour connect_fn -> establishing connection for socket {} to {}",
            s,
            addr_description
        );

        // Connect using original ConnectEx
        let result = unsafe {
            original_connectex(
                s,
                addr.as_ptr() as *const SOCKADDR,
                addr.len(),
                lpSendBuffer,
                dwSendDataLength,
                lpdwBytesSent,
                lpOverlapped,
            )
        };

        let last_error = unsafe { WSAGetLastError() };

        tracing::debug!(
            "connectex_detour connect_fn -> original ConnectEx to {} result: {}, last_error: {}",
            addr_description,
            result,
            last_error
        );

        // Return the result from ConnectEx - layer-lib will handle the conversion
        if result != 0 {
            ConnectResult::new(ERROR_SUCCESS_I32, None)
        } else {
            ConnectResult::new(SOCKET_ERROR, Some(last_error))
        }
    };

    // For managed sockets, use connect which will call connect_fn with proxy
    // address
    if is_managed {
        match ops::connect(s, name, namelen, "connectex_detour", connect_fn) {
            Ok(connect_result) => {
                tracing::debug!(
                    "connectex_detour -> proxy connection result: {:?}",
                    connect_result
                );

                // Handle the proxy connection result
                let error_opt = connect_result.error();
                let result_code: i32 = connect_result.into();
                tracing::debug!(
                    "connectex_detour -> proxy connection result: {}",
                    result_code
                );

                if result_code == ERROR_SUCCESS_I32 {
                    return TRUE;
                } else if error_opt == Some(WSA_IO_PENDING) {
                    tracing::debug!(
                        "connectex_detour -> socket {} ConnectEx to proxy returned WSA_IO_PENDING, attempting immediate completion check",
                        s
                    );
                    unsafe {
                        WSASetLastError(WSA_IO_PENDING);
                    }
                    return FALSE;
                } else {
                    // For async operations, set the last error and return FALSE
                    if let Some(error) = error_opt {
                        unsafe {
                            WSASetLastError(error);
                        }
                        tracing::debug!(
                            "connectex_detour -> set last error to {} for async operation",
                            error
                        );
                    }
                    return FALSE;
                }
            }
            Err(HookError::ConnectError(ConnectError::AddressUnreachable(e))) => {
                tracing::error!(
                    "connectex_detour -> socket {} connect target {:?} is unreachable: {}",
                    s,
                    raw_addr,
                    e
                );
                unsafe { WSASetLastError(WSAEFAULT) };
                return FALSE;
            }
            Err(e) => {
                tracing::debug!(
                    "connectex_detour -> socket {} proxy connection setup failed, err: {}",
                    s,
                    e
                );
                // Fall back to direct connection using the same connect_fn
            }
        }
    } else {
        tracing::debug!("connectex_detour -> socket {} not managed", s);
        // For unmanaged sockets, call connect_fn directly with the original target address
    }

    tracing::debug!("connectex_detour -> using original for socket {}", s);
    let connect_result = connect_fn(raw_addr);
    let error_opt = connect_result.error();
    let result_code: i32 = connect_result.into();

    if result_code == ERROR_SUCCESS_I32 {
        TRUE
    } else {
        // Set last error if provided and return FALSE
        if let Some(error) = error_opt {
            unsafe {
                WSASetLastError(error);
            }
        }
        FALSE
    }
}

/// Windows socket hook for WSAConnect (asynchronous connect)
/// Node.js uses this for non-blocking connect operations
#[mirrord_layer_macro::internal_bypass(WSA_CONNECT_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn wsa_connect_detour(
    s: SOCKET,
    name: *const SOCKADDR,
    namelen: INT,
    lpCallerData: *mut u8,
    lpCalleeData: *mut u8,
    lpSQOS: *mut u8,
    lpGQOS: *mut u8,
) -> INT {
    tracing::trace!("wsa_connect_detour -> socket: {}, namelen: {}", s, namelen);

    let connect_fn = |addr: SockAddr| {
        // Call the original function with the prepared sockaddr
        let original = WSA_CONNECT_ORIGINAL.get().unwrap();
        let result = unsafe {
            original(
                s,
                addr.as_ptr() as *const _,
                addr.len(),
                lpCallerData,
                lpCalleeData,
                lpSQOS,
                lpGQOS,
            )
        };
        let last_error = if result == SOCKET_ERROR {
            Some(get_last_error())
        } else {
            None
        };

        log_connection_result(result, "wsa_connect_detour", &addr);
        ConnectResult::from_with_addr_and_error(result, addr, last_error)
    };

    let socket_addr = match unsafe { SocketAddr::try_from_raw(name, namelen) } {
        Some(addr) => addr,
        None => {
            tracing::error!(
                "wsa_connect_detour -> failed to convert raw sockaddr for socket {}",
                s
            );
            return SOCKET_ERROR;
        }
    };
    let raw_addr = SockAddr::from(socket_addr);

    match ops::connect(s, name, namelen, "wsa_connect_detour", connect_fn) {
        Err(HookError::ConnectError(ConnectError::AddressUnreachable(e))) => {
            tracing::error!(
                "wsa_connect_detour -> socket {} connect target {:?} is unreachable: {}",
                s,
                raw_addr,
                e
            );
            return SOCKET_ERROR;
        }
        Err(HookError::DNSNoName) => {
            unsafe { WSASetLastError(WSAHOST_NOT_FOUND) };
            return SOCKET_ERROR;
        }
        Err(_) => {
            tracing::debug!(
                "wsa_connect_detour -> socket {} not managed, using original",
                s
            );
        }
        Ok(connect_result) => {
            return connect_result.result();
        }
    }

    // Fallback to original function
    let connect_res = connect_fn(raw_addr);
    connect_res.result()
}

/// Windows socket hook for WSASendTo (asynchronous UDP send)
/// Node.js uses this for overlapped UDP operations
/// This implementation uses the shared layer-lib sendto functionality to handle DNS resolution
/// and socket routing while preserving compatibility with Windows overlapped I/O.
#[mirrord_layer_macro::internal_bypass(WSA_SEND_TO_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn wsa_send_to_detour(
    s: SOCKET,
    lpBuffers: *mut u8,
    dwBufferCount: u32,
    lpNumberOfBytesSent: *mut u32,
    dwFlags: u32,
    lpTo: *const SOCKADDR,
    iTolen: INT,
    lpOverlapped: *mut OVERLAPPED,
    lpCompletionRoutine: LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> INT {
    tracing::debug!(
        "wsa_send_to_detour -> socket: {}, buffer_count: {}, to_len: {}",
        s,
        dwBufferCount,
        iTolen
    );

    // Helper function to consolidate all fallback calls to original WSASendTo
    let fallback_to_original = |reason: &str| {
        tracing::debug!("wsa_send_to_detour -> falling back to original: {}", reason);
        let original = WSA_SEND_TO_ORIGINAL.get().unwrap();
        unsafe {
            original(
                s,
                lpBuffers,
                dwBufferCount,
                lpNumberOfBytesSent,
                dwFlags,
                lpTo,
                iTolen,
                lpOverlapped,
                lpCompletionRoutine,
            )
        }
    };

    // Handle overlapped I/O operations by falling back to original for async operations
    if !lpOverlapped.is_null() || lpCompletionRoutine.is_some() {
        return fallback_to_original("overlapped I/O detected");
    }

    // For synchronous operations, we can use layer-lib functionality
    // Extract buffer data using our safe wrapper
    let buffer_data = match WSABufferData::try_from((lpBuffers, dwBufferCount)) {
        Ok(data) => data,
        Err(_) => {
            return fallback_to_original("invalid buffer parameters");
        }
    };

    tracing::debug!(
        "wsa_send_to_detour -> buffer_count: {}, total_length: {}, is_single: {}",
        buffer_data.buffer_count(),
        buffer_data.total_length(),
        buffer_data.is_single_buffer()
    );

    tracing::debug!("wsa_send_to_detour -> buffer: {:?}", buffer_data);

    // From Docs: (https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsasendto#remarks)
    // The WSASendTo function is normally used on a connectionless socket specified by s to send a
    // datagram contained in one or more buffers to a specific peer socket identified by the lpTo
    // parameter. Even if the connectionless socket has been previously connected using the
    // connect function to a specific address, lpTo overrides the destination address for that
    // particular datagram only. On a connection-oriented socket, the lpTo and iToLen parameters
    // are ignored; in this case, the WSASendTo is equivalent to WSASend.
    if lpTo.is_null() || iTolen <= 0 {
        // For connection-oriented sockets or when no destination is specified,
        // WSASendTo is equivalent to WSASend
        return unsafe {
            WSASend(
                s,
                lpBuffers as LPWSABUF,
                dwBufferCount,
                lpNumberOfBytesSent,
                dwFlags,
                lpOverlapped,
                lpCompletionRoutine,
            )
        };
    }

    // Convert Windows destination address to cross-platform format
    let raw_destination = match unsafe { SocketAddr::try_from_raw(lpTo as *const _, iTolen as _) } {
        Some(addr) => addr,
        None => unreachable!(),
    };

    // For simple single-buffer case, use layer-lib functionality
    if buffer_data.is_single_buffer() {
        let (first_buf_ptr, first_buf_len) = buffer_data.first_buffer().unwrap();

        // Windows WSASendTo function wrapper for layer-lib
        let wsa_sendto_fn = |sockfd: SOCKET,
                             buffer: *const u8,
                             length: usize,
                             send_flags: i32,
                             addr: SockAddr|
         -> HookResult<isize> {
            if lpNumberOfBytesSent.is_null() {
                return Err(HookError::NullPointer);
            }

            let original = WSA_SEND_TO_ORIGINAL.get().unwrap();

            // Create a WSABUF for the single buffer using our helper
            let wsabuf = buffer_data.create_single_wsabuf(buffer, length as u32);

            let mut bytes_sent = 0u32;
            let result = unsafe {
                original(
                    sockfd,
                    &wsabuf as *const _ as *mut u8,
                    1, // dwBufferCount
                    &mut bytes_sent,
                    send_flags as u32,
                    addr.as_ptr() as *const SOCKADDR,
                    addr.len() as INT,
                    std::ptr::null_mut(), // lpOverlapped
                    None,                 // lpCompletionRoutine
                )
            };

            if result == ERROR_SUCCESS_I32 {
                // Success - update bytes sent if caller provided pointer
                unsafe { *lpNumberOfBytesSent = bytes_sent };
                Ok(result.try_into().unwrap())
            } else {
                Err(SendToError::SendFailed(result.try_into().unwrap()).into())
            }
        };

        // Use the shared layer-lib sendto functionality
        match send_to(
            s,
            first_buf_ptr,
            first_buf_len as usize,
            dwFlags as i32,
            raw_destination,
            wsa_sendto_fn,
        ) {
            Ok(sendto_result) => {
                tracing::debug!(
                    "wsa_send_to_detour -> layer-lib sendto success: {} bytes",
                    sendto_result
                );
                // WSASendTo returns 0 on success
                ERROR_SUCCESS_I32
            }
            Err(_) => {
                // On error, fall back to original function
                fallback_to_original("layer-lib sendto failed")
            }
        }
    } else {
        // For multi-buffer or complex cases, fall back to original function
        fallback_to_original(&format!(
            "multi-buffer case (count: {})",
            buffer_data.buffer_count()
        ))
    }
}

/// Windows winsock hook for gethostname
#[mirrord_layer_macro::internal_bypass(GET_HOST_NAME_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn gethostname_detour(name: *mut i8, namelen: INT) -> INT {
    tracing::debug!("gethostname_detour called with namelen: {}", namelen);
    let original = GET_HOST_NAME_ORIGINAL.get().unwrap();

    // IN namelen is not writable, as a workaround we work on local variable we'll just ditch
    let mut namelen_mut = namelen as u32;
    let namelen_ptr: *mut u32 = &mut namelen_mut;
    unsafe {
        // gethostname is similar to hostname_ansi except:
        //     * different ret vals
        //     * GLE (GetLastError) -> WSAGLE
        handle_hostname_ansi(
            name,
            namelen_ptr,
            || original(name, namelen),
            || remote_hostname_string(true),
            "gethostname",
            // If no error occurs, gethostname returns zero. Otherwise, it returns SOCKET_ERROR
            //  and a specific error code can be retrieved by calling WSAGetLastError.
            (ERROR_SUCCESS_I32, SOCKET_ERROR),
            // gethostname uses the size-probe contract (fails with WSAEFAULT + required size).
            NameTooLong::Fail(ERROR_BUFFER_OVERFLOW),
        )
    }
}

/// kernel32 hook for `GetComputerNameW` (the basic computer name).
///
/// This is what .NET's `Environment.MachineName` ends up calling:
/// `MachineName => Interop.Kernel32.GetComputerName() ?? throw ...`. The P/Invoke targets
/// `GetComputerNameW` with a fixed `MAX_COMPUTERNAME_LENGTH + 1` (16) wchar buffer. A `FALSE`
/// (null) return is thrown as `InvalidOperationException`.
///
/// The remote pod hostname is routinely longer than that buffer. So [`handle_hostname_unicode`]
/// writes only what fits and returns success (truncating only when it must). .NET gets a valid name
/// instead of a hard failure, and callers with a larger buffer still get the full name.
///
/// # Note
///
/// We hook `GetComputerNameW` separately from `GetComputerNameExW`. It reads the name straight from
/// the registry, with an early `_CLUSTER_NETWORK_NAME_` env-var bail, and does not funnel through
/// `GetComputerNameExW`.
#[mirrord_layer_macro::internal_bypass(GET_COMPUTER_NAME_W_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn get_computer_name_w_detour(lpBuffer: *mut u16, nSize: *mut u32) -> BOOL {
    let original = GET_COMPUTER_NAME_W_ORIGINAL.get().unwrap();
    unsafe {
        handle_hostname_unicode(
            lpBuffer,
            nSize,
            || original(lpBuffer, nSize),
            || remote_hostname_string(true),
            "GetComputerNameW",
            // .NET's Environment.MachineName passes a fixed 16-wchar buffer and throws on FALSE,
            // so truncate the (longer) pod hostname to fit instead of failing.
            NameTooLong::Truncate,
        )
    }
}

/// kernelbase hook for `GetComputerNameExW`.
///
/// Hooked in addition to `GetComputerNameW` because callers can request the Ex name formats
/// directly (DNS hostname / fully-qualified / NetBIOS). The ANSI `GetComputerNameExA` just forwards
/// here, so it needs no separate hook.
///
/// The per-format buffer policy comes from `hostname::ex_w_policy`:
///
/// * NetBIOS formats truncate to fit. They're <=15 on Windows and queried with a fixed buffer the
///   caller can't grow (e.g. SChannel/SSPI during a TLS handshake).
/// * DNS formats keep the size-probe contract, since those names can be long.
#[mirrord_layer_macro::internal_bypass(GET_COMPUTER_NAME_EX_W_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn get_computer_name_ex_w_detour(
    name_type: u32,
    lpBuffer: *mut u16,
    nSize: *mut u32,
) -> BOOL {
    let original = GET_COMPUTER_NAME_EX_W_ORIGINAL.get().unwrap();

    // supported name types for hostname interception
    let should_intercept = matches!(
        name_type,
        ComputerNameDnsHostname
            | ComputerNameDnsFullyQualified
            | ComputerNamePhysicalDnsHostname
            | ComputerNamePhysicalDnsFullyQualified
            | ComputerNameNetBIOS
            | ComputerNamePhysicalNetBIOS
    );

    if should_intercept {
        return handle_hostname_unicode(
            lpBuffer,
            nSize,
            || unsafe { original(name_type, lpBuffer, nSize) },
            || hostname::get_hostname_for_name_type(name_type),
            "GetComputerNameExW",
            // NetBIOS formats truncate to fit; DNS formats keep the size-probe contract.
            hostname::ex_w_policy(name_type),
        );
    }

    // forward non-supported name_types to original func
    tracing::debug!(
        "GetComputerNameExW: unsupported name_type {}, falling back to original",
        name_type
    );
    unsafe { original(name_type, lpBuffer, nSize) }
}

/// Hook for gethostbyname to handle DNS resolution of our modified hostname
#[mirrord_layer_macro::internal_bypass(GET_HOST_BY_NAME_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn gethostbyname_detour(name: *const i8) -> *mut HOSTENT {
    let fallback_to_original = || unsafe { GET_HOST_BY_NAME_ORIGINAL.get().unwrap()(name) };

    if name.is_null() {
        tracing::debug!("gethostbyname: name is null, calling original");
        return fallback_to_original();
    }

    // SAFETY: Validate the string pointer before dereferencing
    let hostname_cstr = match unsafe { std::ffi::CStr::from_ptr(name) }.to_str() {
        Ok(s) => s,
        Err(_) => {
            tracing::debug!("gethostbyname: invalid UTF-8 in hostname, calling original");
            return fallback_to_original();
        }
    };

    tracing::debug!("gethostbyname: resolving hostname: {}", hostname_cstr);

    // Check if this is our remote hostname
    if is_remote_hostname(hostname_cstr.to_owned()) {
        tracing::debug!(
            "gethostbyname: intercepting resolution for our hostname: {}",
            hostname_cstr
        );
    }

    // Check if we should resolve this hostname remotely using the DNS selector
    if let Err(DetourError::Bypass(reason)) = setup()
        .dns_selector()
        .check_query(hostname_cstr.as_ref(), 0)
    {
        tracing::debug!(
            ?reason,
            "DNS selector check returned local for '{}'",
            hostname_cstr,
        );
        return fallback_to_original();
    }

    // Try to resolve the hostname using mirrord's remote DNS resolution
    match remote_dns_resolve_via_proxy(hostname_cstr) {
        Ok(results) => {
            if let Some((name, ip)) = results.first() {
                // Use the first IP address from the results
                tracing::debug!(
                    "Remote DNS resolution successful: {} -> {}",
                    hostname_cstr,
                    ip
                );

                // Create a proper HOSTENT structure from the resolved data using thread-local
                // storage This mimics WinSock's behavior where each thread has its
                // own HOSTENT buffer
                match create_thread_local_hostent(name.clone(), *ip) {
                    Ok(hostent_ptr) => return hostent_ptr,
                    Err(e) => {
                        tracing::warn!(
                            "Failed to create HOSTENT structure for {}: {:?}",
                            hostname_cstr,
                            e
                        );
                        // Fall back to original function
                    }
                }
            } else {
                tracing::warn!(
                    "Remote DNS resolution returned empty results for {}",
                    hostname_cstr
                );
            }
            // fallback to original
        }
        Err(e) => {
            tracing::warn!("Remote DNS resolution failed for {}: {}", hostname_cstr, e);
            // fallback to original
        }
    }

    // For all other hostnames or if our hostname resolution fails, call original function
    tracing::debug!(
        "gethostbyname: calling original function for hostname: {}",
        hostname_cstr
    );
    fallback_to_original()
}

/// Hook for getaddrinfo to handle DNS resolution with full mirrord functionality
///
/// This follows the same pattern as the Unix layer but uses Windows types and calling conventions.
/// It converts Windows ADDRINFOA structures and makes DNS requests through the mirrord agent.
#[mirrord_layer_macro::internal_bypass(GET_ADDR_INFO_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn getaddrinfo_detour(
    raw_node: *const u8,
    raw_service: *const u8,
    raw_hints: *const ADDRINFOA,
    out_addr_info: *mut *mut ADDRINFOA,
) -> INT {
    let node_opt = match Option::from(raw_node) {
        Some(ptr) if !ptr.is_null() => {
            Some(unsafe { mirrord_str_win::u8_buffer_to_string(PCSTR(ptr).as_bytes()) })
        }
        _ => None,
    };
    tracing::debug!("getaddrinfo_detour called for hostname: {:?}", node_opt);

    let service_opt = match Option::from(raw_service) {
        Some(ptr) if !ptr.is_null() => {
            Some(unsafe { mirrord_str_win::u8_buffer_to_string(PCSTR(ptr).as_bytes()) })
        }
        _ => None,
    };

    let hints_ref = unsafe { raw_hints.as_ref() };

    getaddrinfo::<ADDRINFOA>(node_opt, service_opt, hints_ref)
        .map(|info| {
            // Store the managed result pointer and move the object to MANAGED_ADDRINFO
            let addr_ptr = info.as_ptr();
            MANAGED_ADDRINFO
                .lock()
                .expect("getaddrinfo: MANAGED_ADDRINFO was poisoned")
                .insert(addr_ptr as usize, ManagedAddrInfoAny::A(info));
            unsafe { *out_addr_info = addr_ptr };
            ERROR_SUCCESS_I32
        })
        .unwrap_or_bypass_windows_as::<WinGetAddrInfoInt, _>(|bypass| {
            // Fall back to original Windows getaddrinfo
            tracing::debug!(
                ?bypass,
                "getaddrinfo: falling back to original Windows function"
            );
            unsafe {
                GET_ADDR_INFO_ORIGINAL.get().unwrap()(
                    raw_node,
                    raw_service,
                    raw_hints,
                    out_addr_info,
                )
            }
        })
}

/// Hook for GetAddrInfoW (Unicode version) to handle DNS resolution
#[mirrord_layer_macro::internal_bypass(GET_ADDR_INFO_W_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn getaddrinfow_detour(
    node_name: *const u16,
    service_name: *const u16,
    hints: *const ADDRINFOW,
    result: *mut *mut ADDRINFOW,
) -> INT {
    let node_opt = match Option::from(node_name) {
        Some(ptr) if !ptr.is_null() => unsafe {
            Some(mirrord_str_win::u16_buffer_to_string(PCWSTR(ptr).as_wide()))
        },
        _ => None,
    };
    tracing::debug!("GetAddrInfoW_detour called for hostname: {:?}", node_opt);

    let service_opt = match Option::from(service_name) {
        Some(ptr) if !ptr.is_null() => unsafe {
            Some(mirrord_str_win::u16_buffer_to_string(PCWSTR(ptr).as_wide()))
        },
        _ => None,
    };

    let hints_ref = unsafe { hints.as_ref() };

    getaddrinfo::<ADDRINFOW>(node_opt.clone(), service_opt, hints_ref)
        .map(|info| {
            // Store the managed result pointer and move the object to MANAGED_ADDRINFO
            let addr_ptr = info.as_ptr();
            MANAGED_ADDRINFO
                .lock()
                .expect("getaddrinfo: MANAGED_ADDRINFO was poisoned")
                .insert(addr_ptr as usize, ManagedAddrInfoAny::W(info));
            unsafe { *result = addr_ptr };
            ERROR_SUCCESS_I32
        })
        .unwrap_or_bypass_windows_as::<WinGetAddrInfoInt, _>(|bypass| {
            tracing::debug!(
                ?bypass,
                "GetAddrInfoW: calling original function for hostname: {:?}",
                node_opt
            );
            unsafe {
                GET_ADDR_INFO_W_ORIGINAL.get().unwrap()(node_name, service_name, hints, result)
            }
        })
}

/// Frees the chains that `getaddrinfo_detour` and `getaddrinfow_detour` answered with. Ours
/// (tracked in `MANAGED_ADDRINFO`) are dropped by us; anything else goes to `FreeAddrInfoW`.
///
/// Where `ws2_32` exports `freeaddrinfo` and `FreeAddrInfoW` as two names for one address, this
/// is the only hook for both, because the hook engine refuses a second hook on a target it
/// already holds. It then serves `ADDRINFOA` callers too, which works because the body never
/// reads through the pointer: it looks the address up in `MANAGED_ADDRINFO` and drops the owner,
/// which knows its own type. A foreign chain goes to the one original both names share.
// Not `internal_bypass`-annotated: it dispatches on what it was given, not on who called it.
// Any thread can hold a chain this layer allocated, and a bypass would hand that chain to
// `ws2_32`, which frees Rust-allocated memory and leaves a stale `MANAGED_ADDRINFO` entry. The
// next chain at that address then makes it a double free (`0xC0000374`).
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn freeaddrinfow_detour(addrinfo: *mut ADDRINFOW) {
    unsafe {
        if !free_managed_addrinfo(addrinfo) {
            FREE_ADDR_INFO_W_ORIGINAL.get().unwrap()(addrinfo);
        }
    }
}

/// Frees `ADDRINFOA` chains where `freeaddrinfo` is its own export. Ours are dropped by us, like
/// in [`freeaddrinfow_detour`], and a foreign chain goes to the ANSI original, which is the only
/// function that knows how it was allocated.
// Not `internal_bypass`-annotated, for the reason given on `freeaddrinfow_detour`.
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn freeaddrinfo_detour(addrinfo: *mut ADDRINFOA) {
    unsafe {
        if !free_managed_addrinfo(addrinfo) {
            FREE_ADDR_INFO_ORIGINAL.get().unwrap()(addrinfo);
        }
    }
}

/// Hook for `GetAddrInfoExW` — the async-capable resolver.
///
/// Synchronous calls (no overlapped/routine) resolve inline and return 0 with
/// the chain in `*ppResult`; .NET (and the MSDN contract) handle this
/// inline-completion form.
///
/// Asynchronous calls return `WSA_IO_PENDING` and complete later from a worker
/// thread — see [`addrinfo_ex`].
///
/// Namespace policy:
/// - `NS_ALL` / `NS_DNS`: remoted through the proxy.
/// - `NS_NETBT`: remoted, with the name first trimmed to the NetBIOS limit.
/// - `NS_WINS` and everything else: passed straight to the OS.
#[mirrord_layer_macro::internal_bypass(GET_ADDR_INFO_EX_W_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn getaddrinfoexw_detour(
    p_name: *const u16,
    p_service_name: *const u16,
    dw_name_space: u32,
    lp_nsp_id: *mut GUID,
    hints: *const ADDRINFOEXW,
    pp_result: *mut PADDRINFOEXW,
    timeout: *mut timeval,
    lp_overlapped: *mut OVERLAPPED,
    lp_completion_routine: LPLOOKUPSERVICE_COMPLETION_ROUTINE,
    lp_name_handle: LPHANDLE,
) -> INT {
    let original = || unsafe {
        GET_ADDR_INFO_EX_W_ORIGINAL.get().unwrap()(
            p_name,
            p_service_name,
            dw_name_space,
            lp_nsp_id,
            hints,
            pp_result,
            timeout,
            lp_overlapped,
            lp_completion_routine,
            lp_name_handle,
        )
    };

    // A null result out-param is something only the OS can validate/reject
    // (it's a required [out] parameter); don't dereference it ourselves.
    if pp_result.is_null() {
        return original();
    }

    // Namespace gate. NS_WINS and anything else go straight to the OS so native
    // behavior is preserved (the proxy can only do DNS-style resolution).
    if !matches!(dw_name_space, NS_ALL | NS_DNS | NS_NETBT) {
        tracing::trace!(
            dw_name_space,
            "GetAddrInfoExW: non-DNS namespace, bypassing"
        );
        return original();
    }

    // Decode the node name; a null name (e.g. AI_PASSIVE) isn't ours to resolve.
    let mut node = if p_name.is_null() {
        return original();
    } else {
        unsafe { mirrord_str_win::u16_buffer_to_string(PCWSTR(p_name).as_wide()) }
    };
    if dw_name_space == NS_NETBT {
        hostname::trim_netbios_name(&mut node);
    }

    let service_opt = if p_service_name.is_null() {
        None
    } else {
        Some(unsafe { mirrord_str_win::u16_buffer_to_string(PCWSTR(p_service_name).as_wide()) })
    };
    let port = service_opt
        .as_deref()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let is_async = !lp_overlapped.is_null() || lp_completion_routine.is_some();

    if is_async {
        // Make the local/remote (DNS selector) decision synchronously, while
        // the caller's borrowed args are valid. If local, hand the whole async
        // call to the OS unchanged (true passthrough — the OS fires the
        // caller's completion, we add nothing, so there's no double-fire).
        if let Err(DetourError::Bypass(reason)) = setup().dns_selector().check_query(&node, port) {
            tracing::debug!(?reason, %node, "GetAddrInfoExW async: selector says local, bypassing");
            return original();
        }
        // Capture hints fields now; the hints pointer may not outlive the call.
        let (ai_family, ai_socktype, ai_protocol) = unsafe { hints.as_ref() }
            .map(|h| h.get_family_socktype_protocol())
            .unwrap_or((0, 0, 0));
        return unsafe {
            addrinfo_ex::begin(
                node,
                port,
                ai_family,
                ai_socktype,
                ai_protocol,
                pp_result,
                lp_overlapped,
                lp_completion_routine,
                lp_name_handle,
            )
        };
    }

    // Synchronous path: resolve inline, return 0 with the chain in *ppResult.
    // `getaddrinfo::<T>` runs the DNS-selector check itself.
    getaddrinfo::<ADDRINFOEXW>(Some(node), service_opt, unsafe { hints.as_ref() })
        .map(|managed| {
            let head = managed.as_ptr();
            MANAGED_ADDRINFO
                .lock()
                .expect("getaddrinfoexw: MANAGED_ADDRINFO was poisoned")
                .insert(head as usize, ManagedAddrInfoAny::Ex(managed));
            unsafe { *pp_result = head };
            // No async completion pending, so no cancel handle.
            if !lp_name_handle.is_null() {
                unsafe { *lp_name_handle = ptr::null_mut() };
            }
            ERROR_SUCCESS_I32
        })
        .unwrap_or_bypass_windows_as::<WinGetAddrInfoInt, _>(|bypass| {
            tracing::debug!(?bypass, "GetAddrInfoExW sync: falling back to original");
            original()
        })
}

/// Frees `ADDRINFOEXW` chains. Ours (tracked in `MANAGED_ADDRINFO`) are dropped
/// by us; anything else goes to the original `FreeAddrInfoExW`.
// Not `internal_bypass`-annotated, for the reason given on `freeaddrinfow_detour`. This is the
// hook .NET reaches from the completion routine that `addrinfo_ex::deliver` calls.
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn freeaddrinfoexw_detour(addrinfo: PADDRINFOEXW) {
    unsafe {
        if !free_managed_addrinfo(addrinfo) {
            FREE_ADDR_INFO_EX_W_ORIGINAL.get().unwrap()(addrinfo);
        }
    }
}

/// Cancels an in-flight async resolution. Recognizes our synthetic handles via
/// [`addrinfo_ex::cancel`]; for any other handle, defers to the original.
// Not `internal_bypass`-annotated: `lp_handle` holds a synthetic `0x6000_xxxx` handle this layer
// minted, and a bypass would hand that value to `ws2_32`, which answers `WSA_INVALID_HANDLE` and
// leaves the query running.
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn getaddrinfoexcancel_detour(lp_handle: LPHANDLE) -> INT {
    if !lp_handle.is_null() {
        let handle_value = unsafe { *lp_handle } as usize;
        if let Some(code) = unsafe { addrinfo_ex::cancel(handle_value) } {
            return code;
        }
    }
    unsafe { GET_ADDR_INFO_EX_CANCEL_ORIGINAL.get().unwrap()(lp_handle) }
}

/// Data transfer detour for sendto() - sends data to a socket with destination address
///
/// This implementation uses the shared layer-lib sendto functionality to handle DNS resolution
/// and socket routing while preserving compatibility with Windows applications.
#[mirrord_layer_macro::internal_bypass(SEND_TO_ORIGINAL)]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn sendto_detour(
    s: SOCKET,
    buf: *const i8,
    len: INT,
    flags: INT,
    to: *const SOCKADDR,
    tolen: INT,
) -> INT {
    tracing::debug!(
        "sendto_detour -> socket: {}, len: {}, tolen: {}",
        s,
        len,
        tolen
    );

    // Helper function to consolidate all fallback calls to original sendto
    let fallback_to_original = |reason: &str| -> INT {
        tracing::debug!("sendto_detour -> falling back to original: {}", reason);
        let original = SEND_TO_ORIGINAL.get().unwrap();
        unsafe { original(s, buf, len, flags, to, tolen) }
    };

    // Convert Windows parameters to cross-platform format
    let raw_destination = match unsafe { SocketAddr::try_from_raw(to as *const _, tolen as _) } {
        Some(addr) => addr,
        None => {
            return fallback_to_original("failed to parse destination address");
        }
    };

    // Windows sendto function wrapper
    let sendto_fn = |sockfd: SOCKET,
                     buffer: *const u8,
                     length: usize,
                     send_flags: i32,
                     addr: SockAddr|
     -> HookResult<isize> {
        let original = SEND_TO_ORIGINAL.get().unwrap();
        let result = unsafe {
            original(
                sockfd,
                buffer as *const i8,
                length as INT,
                send_flags,
                addr.as_ptr() as *const SOCKADDR,
                addr.len() as INT,
            )
        };
        Ok(result as isize)
    };

    // Use the shared layer-lib sendto functionality
    match send_to(
        s,
        buf as *const u8,
        len as usize,
        flags,
        raw_destination,
        sendto_fn,
    ) {
        Ok(result) => {
            tracing::debug!(
                "sendto_detour -> layer-lib sendto success: {} bytes",
                result
            );
            result as INT
        }
        Err(e) => fallback_to_original(&format!("layer-lib error: {:?}", e)),
    }
}

/// Socket management detour for closesocket() - closes a socket
///
/// A socket in `SOCKETS` is closed through the body whoever closes it. A bypass would leave its
/// entry behind, so the next socket that reuses the value would inherit its state, and a listener
/// would never send its `PortUnsubscribe`.
///
/// The entry goes before the real `closesocket`, as in the unix layer's `close_detour`. Once the
/// kernel frees `s`, another thread can get the same value for a new socket and track it. Removing
/// `s` after the close would drop that new socket's entry, and its connect would bypass mirrord.
///
/// NOTE: a `closesocket` that fails and leaves the socket open, such as a non-blocking socket with
/// a linger timeout (`WSAEWOULDBLOCK`), leaves it untracked from here on. The unix layer does the
/// same.
#[mirrord_layer_macro::internal_bypass(CLOSE_SOCKET_ORIGINAL, managed = is_socket_managed(s))]
#[mirrord_layer_macro::instrument(level = "trace", ret)]
unsafe extern "system" fn closesocket_detour(s: SOCKET) -> INT {
    // The `SOCKETS` guard in the `if let` scrutinee stays alive until the end of the `if` block, so
    // the `CreateProcessInternalW` hook, which locks `SOCKETS` to give the sockets to the child,
    // waits until `PortUnsubscribe` is sent. When the child connects, the intproxy copies the port
    // subscriptions of the parent to it. If the child started between the removal and the
    // request, it would get a copy of the subscription without the socket, and nothing would
    // remove that copy until the child exits.
    if let Some(socket) = SOCKETS.lock().expect("SOCKETS lock failed").remove(&s)
        && matches!(socket.state, SocketState::Listening(_))
    {
        // Call close() method to send PortUnsubscribe if socket was listening
        socket.close();
    }

    // Last, so the caller reads this call's error rather than one the unsubscribe left.
    let original = CLOSE_SOCKET_ORIGINAL.get().unwrap();
    unsafe { original(s) }
}

/// Initialize socket hooks by setting up detours for Windows socket functions
pub fn initialize_hooks(guard: &mut DetourGuard<'static>, setup: &LayerSetup) -> LayerResult<()> {
    // `ws2_32` is already mapped here, because this DLL imports it statically (see the
    // `#[link]` at the top of this module). The loader resolves a module's imports before it
    // runs that module's `DllMain`, so every `apply_hook!` below finds its export.

    let dns_enabled = setup.dns_hooks_enabled();
    let socket_enabled = setup.socket_hooks_enabled();
    let network_config = setup.network_config();

    // Early return if no socket features are enabled
    if !dns_enabled && !socket_enabled {
        tracing::info!("All socket hooks disabled by configuration");
        return Ok(());
    }

    tracing::info!(
        "Initializing socket hooks (DNS: {}, Sockets: {})",
        dns_enabled,
        socket_enabled
    );

    // DNS resolution hooks (if DNS is enabled)
    if dns_enabled {
        tracing::info!("Enabling DNS resolution hooks");

        apply_hook!(
            guard,
            "ws2_32",
            "gethostbyname",
            gethostbyname_detour,
            GetHostByNameType,
            GET_HOST_BY_NAME_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "ws2_32",
            "getaddrinfo",
            getaddrinfo_detour,
            GetAddrInfoType,
            GET_ADDR_INFO_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "ws2_32",
            "GetAddrInfoW",
            getaddrinfow_detour,
            GetAddrInfoWType,
            GET_ADDR_INFO_W_ORIGINAL
        )?;

        // Both frees must reach the layer, or `ws2_32` frees a chain Rust allocated. Where the
        // two names share one address a single hook catches both, and a second hook on the same
        // target would fail. Where they differ, each gets its own hook and its own original.
        let free_ansi = get_export("ws2_32", "freeaddrinfo");
        let free_wide = get_export("ws2_32", "FreeAddrInfoW");

        apply_hook!(
            guard,
            "ws2_32",
            "FreeAddrInfoW",
            freeaddrinfow_detour,
            FreeAddrInfoWType,
            FREE_ADDR_INFO_W_ORIGINAL
        )?;

        if free_ansi != free_wide {
            apply_hook!(
                guard,
                "ws2_32",
                "freeaddrinfo",
                freeaddrinfo_detour,
                FreeAddrInfoType,
                FREE_ADDR_INFO_ORIGINAL
            )?;
        } else {
            tracing::debug!("freeaddrinfo and FreeAddrInfoW share one address, hooked once");
        }

        // Async-capable resolver (.NET's *Async DNS path) + its dedicated free
        // and cancel functions. ADDRINFOEXW has its own free (different OS
        // allocator than FreeAddrInfoW), so it must not share the hook above.
        apply_hook!(
            guard,
            "ws2_32",
            "GetAddrInfoExW",
            getaddrinfoexw_detour,
            GetAddrInfoExWType,
            GET_ADDR_INFO_EX_W_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "ws2_32",
            "GetAddrInfoExCancel",
            getaddrinfoexcancel_detour,
            GetAddrInfoExCancelType,
            GET_ADDR_INFO_EX_CANCEL_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "ws2_32",
            "FreeAddrInfoExW",
            freeaddrinfoexw_detour,
            FreeAddrInfoExWType,
            FREE_ADDR_INFO_EX_W_ORIGINAL
        )?;

        // Hostname hooks
        apply_hook!(
            guard,
            "ws2_32",
            "gethostname",
            gethostname_detour,
            GetHostNameType,
            GET_HOST_NAME_ORIGINAL
        )?;

        // .NET's Environment.MachineName -> GetComputerNameW, which reads the computer name from
        // the registry directly (with an early _CLUSTER_NETWORK_NAME_ env-var bail) and does NOT
        // funnel through GetComputerNameExW -- so both W functions are hooked. The ANSI variants
        // (GetComputerNameA / GetComputerNameExA) only call their W counterparts, so hooking the
        // two W functions covers every computer-name API.
        //
        // GetComputerNameW is exported from kernel32; GetComputerNameExW lives in kernelbase.
        apply_hook!(
            guard,
            "kernel32",
            "GetComputerNameW",
            get_computer_name_w_detour,
            GetComputerNameWType,
            GET_COMPUTER_NAME_W_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "kernelbase",
            "GetComputerNameExW",
            get_computer_name_ex_w_detour,
            GetComputerNameExWType,
            GET_COMPUTER_NAME_EX_W_ORIGINAL
        )?;
    } else {
        tracing::info!("DNS hooks disabled by configuration");
    }

    // Socket operation hooks (if socket features are enabled)
    if socket_enabled {
        tracing::info!("Enabling socket operation hooks");

        // Core socket operations (always needed if sockets enabled)
        apply_hook!(
            guard,
            "ws2_32",
            "socket",
            socket_detour,
            SocketType,
            SOCKET_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "ws2_32",
            "WSASocketA",
            wsa_socket_detour,
            WSASocketType,
            WSA_SOCKET_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "ws2_32",
            "WSASocketW",
            wsa_socket_w_detour,
            WSASocketWType,
            WSA_SOCKET_W_ORIGINAL
        )?;

        // Socket lifecycle management
        apply_hook!(
            guard,
            "ws2_32",
            "closesocket",
            closesocket_detour,
            CloseSocketType,
            CLOSE_SOCKET_ORIGINAL
        )?;

        // Socket information hooks
        apply_hook!(
            guard,
            "ws2_32",
            "getsockname",
            getsockname_detour,
            GetSockNameType,
            GET_SOCK_NAME_ORIGINAL
        )?;

        apply_hook!(
            guard,
            "ws2_32",
            "getpeername",
            getpeername_detour,
            GetPeerNameType,
            GET_PEER_NAME_ORIGINAL
        )?;

        // I/O control
        apply_hook!(
            guard,
            "ws2_32",
            "WSAIoctl",
            wsa_ioctl_detour,
            WSAIoctlType,
            WSA_IOCTL_ORIGINAL
        )?;

        // Incoming connection hooks (if incoming mode is not Off)
        if network_config.requires_incoming_hooks() {
            tracing::info!("Enabling incoming connection hooks");

            apply_hook!(
                guard,
                "ws2_32",
                "bind",
                bind_detour,
                BindType,
                BIND_ORIGINAL
            )?;

            apply_hook!(
                guard,
                "ws2_32",
                "listen",
                listen_detour,
                ListenType,
                LISTEN_ORIGINAL
            )?;

            apply_hook!(
                guard,
                "ws2_32",
                "accept",
                accept_detour,
                AcceptType,
                ACCEPT_ORIGINAL
            )?;
        } else {
            tracing::info!("Incoming connection hooks disabled (incoming mode = Off)");
        }

        // Outgoing connection hooks (if outgoing features enabled)
        if network_config.requires_outgoing_hooks() {
            tracing::info!(
                "Enabling outgoing connection hooks (TCP: {}, UDP: {})",
                network_config.requires_tcp_hooks(),
                network_config.requires_udp_hooks()
            );

            apply_hook!(
                guard,
                "ws2_32",
                "connect",
                connect_detour,
                ConnectType,
                CONNECT_ORIGINAL
            )?;

            apply_hook!(
                guard,
                "ws2_32",
                "WSAConnect",
                wsa_connect_detour,
                WSAConnectType,
                WSA_CONNECT_ORIGINAL
            )?;
        } else {
            tracing::info!("Outgoing connection hooks disabled (no outgoing features enabled)");
        }

        if network_config.requires_udp_hooks() {
            tracing::info!("Enabling UDP data transfer hooks");

            apply_hook!(
                guard,
                "ws2_32",
                "sendto",
                sendto_detour,
                SendToType,
                SEND_TO_ORIGINAL
            )?;

            apply_hook!(
                guard,
                "ws2_32",
                "WSASendTo",
                wsa_send_to_detour,
                WSASendToType,
                WSA_SEND_TO_ORIGINAL
            )?;
        } else {
            tracing::info!("UDP data transfer hooks disabled (UDP outgoing disabled)");
        }
    } else {
        tracing::info!("Socket operation hooks disabled by configuration");
    }

    tracing::info!("Socket hooks initialization completed");
    Ok(())
}

/// The `freeaddrinfo` family decides by the chain it is given, never by who frees it.
///
/// `freeaddrinfow_detour` reclaims an `ADDRINFOA` chain as well as an `ADDRINFOW` one, because
/// it is the only hook where both names share one address. `freeaddrinfo_detour` is installed
/// where they do not, and hands a foreign chain to the ANSI original.
#[cfg(test)]
mod free_addrinfo {
    use std::{
        net::{IpAddr, Ipv4Addr},
        sync::Mutex,
    };

    use mirrord_layer_lib::{
        detour::DetourGuard,
        socket::dns::windows::utils::{ManagedAddrInfo, WindowsAddrInfo},
    };
    use mirrord_utils_win::internal_thread::InternalGuard;

    use super::*;

    /// Every chain `ws2_32`'s `FreeAddrInfoW` was asked to free.
    ///
    /// A list, not a counter. The test harness runs these in parallel and they share one
    /// `OnceLock` for the original, so a counter would measure the other tests. Each test asks
    /// only about the address it published, which nobody else can hold.
    static FREED_BY_WIDE_ORIGINAL: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    /// Every chain `ws2_32`'s `freeaddrinfo` was asked to free.
    static FREED_BY_ANSI_ORIGINAL: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    unsafe extern "system" fn wide_original(addrinfo: *mut ADDRINFOW) {
        FREED_BY_WIDE_ORIGINAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(addrinfo as usize);
    }

    unsafe extern "system" fn ansi_original(addrinfo: *mut ADDRINFOA) {
        FREED_BY_ANSI_ORIGINAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(addrinfo as usize);
    }

    static WIDE_ORIGINAL_IMPL: FreeAddrInfoWType = wide_original;
    static ANSI_ORIGINAL_IMPL: FreeAddrInfoType = ansi_original;

    fn freed_by(list: &Mutex<Vec<usize>>, head: usize) -> bool {
        list.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&head)
    }

    /// Whether `ws2_32` was asked to free this chain. It never may be, for a chain of ours.
    fn reached_ws2_32(head: usize) -> bool {
        freed_by(&FREED_BY_WIDE_ORIGINAL, head) || freed_by(&FREED_BY_ANSI_ORIGINAL, head)
    }

    /// Publishes a managed chain of the given type and returns the address of its head.
    fn publish<T: WindowsAddrInfo>(
        wrap: impl FnOnce(ManagedAddrInfo<T>) -> ManagedAddrInfoAny,
    ) -> usize {
        let _ = FREE_ADDR_INFO_W_ORIGINAL.set(&WIDE_ORIGINAL_IMPL);
        let _ = FREE_ADDR_INFO_ORIGINAL.set(&ANSI_ORIGINAL_IMPL);

        let managed = ManagedAddrInfo::<T>::try_from(vec![(
            "127.0.0.1".to_owned(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )])
        .expect("build a managed chain");
        let head = managed.as_ptr() as usize;
        MANAGED_ADDRINFO
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(head, wrap(managed));
        head
    }

    /// Whether `MANAGED_ADDRINFO` still tracks this head.
    fn is_tracked(head: usize) -> bool {
        MANAGED_ADDRINFO
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&head)
    }

    /// With one shared address, the wide hook reclaims both chain types, and nobody else's chain.
    #[test]
    fn the_shared_hook_reclaims_both_chain_types_and_defers_for_others() {
        // The wide chain, which the parameter type names.
        let wide = publish::<ADDRINFOW>(ManagedAddrInfoAny::W);
        assert!(is_tracked(wide), "published");
        unsafe { freeaddrinfow_detour(wide as *mut ADDRINFOW) };
        assert!(!is_tracked(wide), "the wide chain is reclaimed");
        assert!(!reached_ws2_32(wide), "and never reached ws2_32");

        // The ANSI chain, which reaches this same detour through the `freeaddrinfo` name.
        let ansi = publish::<ADDRINFOA>(ManagedAddrInfoAny::A);
        assert!(is_tracked(ansi), "published");
        unsafe { freeaddrinfow_detour(ansi as *mut ADDRINFOW) };
        assert!(!is_tracked(ansi), "the ANSI chain is reclaimed");
        assert!(!reached_ws2_32(ansi), "and never reached ws2_32");

        // An address no chain of ours was ever published at.
        let foreign = 0x1234_usize;
        unsafe { freeaddrinfow_detour(foreign as *mut ADDRINFOW) };
        assert!(
            freed_by(&FREED_BY_WIDE_ORIGINAL, foreign),
            "a foreign chain belongs to the original"
        );
    }

    /// With two addresses, the ANSI hook reclaims our chains and hands a foreign chain to the
    /// ANSI original, never the wide one.
    #[test]
    fn the_ansi_hook_reclaims_ours_and_defers_to_the_ansi_original() {
        let ansi = publish::<ADDRINFOA>(ManagedAddrInfoAny::A);
        unsafe { freeaddrinfo_detour(ansi as *mut ADDRINFOA) };
        assert!(!is_tracked(ansi), "the ANSI chain is reclaimed");
        assert!(!reached_ws2_32(ansi), "and never reached ws2_32");

        // A wide chain freed through the ANSI name is still ours to reclaim.
        let wide = publish::<ADDRINFOW>(ManagedAddrInfoAny::W);
        unsafe { freeaddrinfo_detour(wide as *mut ADDRINFOA) };
        assert!(!is_tracked(wide), "the wide chain is reclaimed");
        assert!(!reached_ws2_32(wide), "and never reached ws2_32");

        let foreign = 0x5678_usize;
        unsafe { freeaddrinfo_detour(foreign as *mut ADDRINFOA) };
        assert!(
            freed_by(&FREED_BY_ANSI_ORIGINAL, foreign),
            "a foreign ANSI chain belongs to the ANSI original"
        );
        assert!(
            !freed_by(&FREED_BY_WIDE_ORIGINAL, foreign),
            "and never to the wide one"
        );
    }

    /// A thread mirrord marked as its own still reclaims a chain of ours. The hook decides by the
    /// chain, so who frees it must not matter.
    #[test]
    fn a_marked_thread_still_reclaims_our_chain() {
        let head = publish::<ADDRINFOW>(ManagedAddrInfoAny::W);

        let marked = InternalGuard::enter();
        unsafe { freeaddrinfow_detour(head as *mut ADDRINFOW) };
        drop(marked);

        assert!(!is_tracked(head), "an internal thread reclaims it too");
        assert!(
            !reached_ws2_32(head),
            "ws2_32 must never free a chain this layer allocated"
        );
    }

    /// A free made while another detour holds the mark still reclaims a chain of ours.
    ///
    /// Application code runs with the mark set when a user APC, such as a completion routine,
    /// fires during the alertable wait of a blocking call that a detour passed to its original.
    #[test]
    fn a_held_guard_still_reclaims_our_chain() {
        let head = publish::<ADDRINFOW>(ManagedAddrInfoAny::W);

        let guard = DetourGuard::new().expect("the outermost call owns the guard");
        unsafe { freeaddrinfow_detour(head as *mut ADDRINFOW) };
        drop(guard);

        assert!(!is_tracked(head), "a detour reclaims it too");
        assert!(
            !reached_ws2_32(head),
            "ws2_32 must never free a chain this layer allocated"
        );
    }
}

#[cfg(test)]
mod close_socket {
    use std::net::{Ipv4Addr, SocketAddr};

    use mirrord_layer_lib::socket::SocketKind;
    use winapi::shared::ws2def::{AF_INET, SOCK_STREAM};

    use super::*;

    /// A closed socket whose value the kernel hands to a new socket during the close.
    ///
    /// Socket values are kernel handles, which stay far below this, so no real socket of the test
    /// process collides with it.
    const REUSED: SOCKET = 0x7FFF_0004;

    /// A closed socket whose value nobody reuses.
    const NOT_REUSED: SOCKET = 0x7FFF_0008;

    /// Stands in for `ws2_32`'s `closesocket`. For [`REUSED`] it does what another thread's
    /// `socket` hook does once the kernel frees the value: it tracks a new socket under it.
    unsafe extern "system" fn closesocket_original(s: SOCKET) -> INT {
        if s == REUSED {
            SOCKETS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(s, Arc::new(tcp_socket(SocketState::Initialized)));
        }
        ERROR_SUCCESS_I32
    }

    static CLOSESOCKET_ORIGINAL_IMPL: CloseSocketType = closesocket_original;

    fn tcp_socket(state: SocketState) -> UserSocket {
        let any_protocol = 0;
        UserSocket::new(
            AF_INET,
            SOCK_STREAM,
            any_protocol,
            state,
            SocketKind::Tcp(SOCK_STREAM),
        )
    }

    /// Points the detour at [`closesocket_original`]. The tests share the `OnceLock`, so whichever
    /// runs first sets it.
    fn install_fake_closesocket() {
        let _ = CLOSE_SOCKET_ORIGINAL.set(&CLOSESOCKET_ORIGINAL_IMPL);
    }

    /// Tracks a bound socket under `s`, the state the app's socket has when it closes it.
    fn track_bound_socket(s: SOCKET) {
        let address = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0);
        let bound = SocketState::Bound {
            bound: Bound {
                requested_address: address,
                address,
            },
            is_only_bound: false,
        };
        SOCKETS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(s, Arc::new(tcp_socket(bound)));
    }

    fn tracked_state(s: SOCKET) -> Option<SocketState> {
        SOCKETS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&s)
            .map(|socket| socket.state.clone())
    }

    /// A new socket that gets a closed socket's value while it closes stays tracked, so its
    /// connect still goes through mirrord.
    #[test]
    fn a_new_socket_that_reuses_the_value_during_the_close_stays_tracked() {
        install_fake_closesocket();
        track_bound_socket(REUSED);

        let result = unsafe { closesocket_detour(REUSED) };

        assert_eq!(
            result, ERROR_SUCCESS_I32,
            "the original's result comes back"
        );
        assert!(
            matches!(tracked_state(REUSED), Some(SocketState::Initialized)),
            "the new socket's entry must survive the old socket's close, saw {:?}",
            tracked_state(REUSED)
        );
    }

    /// A closed socket is forgotten, so a later socket with its value never inherits its state.
    #[test]
    fn a_closed_socket_is_forgotten() {
        install_fake_closesocket();
        track_bound_socket(NOT_REUSED);

        let result = unsafe { closesocket_detour(NOT_REUSED) };

        assert_eq!(
            result, ERROR_SUCCESS_I32,
            "the original's result comes back"
        );
        assert!(
            tracked_state(NOT_REUSED).is_none(),
            "the closed socket must leave no entry, saw {:?}",
            tracked_state(NOT_REUSED)
        );
    }
}
