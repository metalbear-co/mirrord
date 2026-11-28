//! Name resolution with `getaddrinfo(3)`, the call with which libc reads `resolv.conf` and queries
//! its nameservers, and the checks of the addresses that it gives. std's `ToSocketAddrs` calls
//! `getaddrinfo` as well, but only for `AF_UNSPEC`, and the tests also check `AF_INET` and
//! `AF_INET6`.

use std::{
    ffi::{CStr, CString},
    iter, mem,
    net::{AddrParseError, IpAddr, Ipv4Addr, Ipv6Addr},
    ptr::{self, NonNull},
    str::FromStr,
};

use itertools::Itertools;
use libc::c_int;
use nix::{errno::Errno, sys::socket::AddressFamily};

/// The list of addresses that `getaddrinfo(3)` gave for a name, which `freeaddrinfo(3)` frees on
/// drop.
pub struct AddrInfo {
    /// The first entry of the list.
    head: NonNull<libc::addrinfo>,
}

impl AddrInfo {
    /// Resolves `name` to its TCP addresses of `family`.
    pub fn lookup(name: &str, family: AddressFamily) -> Result<Self, LookupError> {
        let name = CString::new(name).expect("the names come from the arguments, without NUL");
        let hints = libc::addrinfo {
            ai_family: family as c_int,
            ai_socktype: libc::SOCK_STREAM,
            // SAFETY: zero is a valid value of each other field, and means no constraint.
            ..unsafe { mem::zeroed() }
        };
        let mut head = ptr::null_mut();

        // SAFETY: the name and the hints are valid, and `head` receives the list.
        match unsafe { libc::getaddrinfo(name.as_ptr(), ptr::null(), &hints, &mut head) } {
            0 => Ok(Self {
                head: NonNull::new(head).expect("getaddrinfo gives at least one address"),
            }),
            libc::EAI_SYSTEM => Err(LookupError::System(Errno::last())),
            code => Err(LookupError::Resolver { code }),
        }
    }

    /// The IPv4 and IPv6 addresses, in the order that `getaddrinfo` gave them.
    pub fn addresses(&self) -> impl Iterator<Item = IpAddr> + '_ {
        // SAFETY: the entries live as long as `self`.
        let entries = iter::successors(Some(unsafe { self.head.as_ref() }), |entry| unsafe {
            entry.ai_next.as_ref()
        });

        entries.filter_map(|entry| match entry.ai_family {
            libc::AF_INET => {
                // SAFETY: the address of an `AF_INET` entry is a `sockaddr_in`.
                let address = unsafe { &*entry.ai_addr.cast::<libc::sockaddr_in>() };
                Some(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)).into())
            }
            libc::AF_INET6 => {
                // SAFETY: the address of an `AF_INET6` entry is a `sockaddr_in6`.
                let address = unsafe { &*entry.ai_addr.cast::<libc::sockaddr_in6>() };
                Some(Ipv6Addr::from(address.sin6_addr.s6_addr).into())
            }
            _ => None,
        })
    }
}

impl Drop for AddrInfo {
    fn drop(&mut self) {
        // SAFETY: the list came from `getaddrinfo`, and nothing borrows it anymore.
        unsafe { libc::freeaddrinfo(self.head.as_ptr()) };
    }
}

/// A failure of `getaddrinfo(3)`.
#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    /// A system error, which `getaddrinfo` reports with `EAI_SYSTEM`.
    #[error(transparent)]
    System(Errno),

    /// A failure of the resolver.
    #[error("{}", Self::resolver_message(*code))]
    Resolver {
        /// The `EAI_*` code of the failure.
        code: c_int,
    },
}

impl LookupError {
    /// The message of the resolver's failure `code`, from `gai_strerror(3)`.
    fn resolver_message(code: c_int) -> String {
        // SAFETY: `gai_strerror` returns a static string for any code.
        let message = unsafe { CStr::from_ptr(libc::gai_strerror(code)) };

        message.to_string_lossy().into_owned()
    }
}

/// What `getaddrinfo` must give for a name: an IPv4 address, `any` or `none` on the command line.
#[derive(Clone, Copy, Debug)]
pub enum Expected {
    /// Exactly this IPv4 address, and no IPv6 address.
    Only(Ipv4Addr),

    /// Any address.
    Any,

    /// A failure.
    Failure,
}

impl FromStr for Expected {
    type Err = AddrParseError;

    fn from_str(arg: &str) -> Result<Self, AddrParseError> {
        match arg {
            "any" => Ok(Self::Any),
            "none" => Ok(Self::Failure),
            ip => ip.parse().map(Self::Only),
        }
    }
}

impl Expected {
    /// Checks what `getaddrinfo` gives for `name` with `family`.
    pub fn check(self, name: &str, family: AddressFamily) {
        let addresses = match (AddrInfo::lookup(name, family), self) {
            (Err(_), Self::Failure) => return,
            (Err(error), _) => panic!("getaddrinfo({name}, {family:?}): {error}"),
            (Ok(_), Self::Failure) => {
                panic!("getaddrinfo({name}, {family:?}) should fail, and resolved the name")
            }
            (Ok(addresses), _) => addresses,
        };

        // `getaddrinfo` may give the same address more than once.
        if let Self::Only(expected) = self {
            assert_eq!(
                addresses.addresses().unique().collect_vec(),
                [IpAddr::V4(expected)],
                "getaddrinfo({name}, {family:?}) should give only {expected}"
            );
        }
    }

    /// Checks what `getaddrinfo` gives for `name` with `AF_UNSPEC` and with `AF_INET`.
    pub fn check_both(self, name: &str) {
        self.check(name, AddressFamily::Unspec);
        self.check(name, AddressFamily::Inet);
    }
}
