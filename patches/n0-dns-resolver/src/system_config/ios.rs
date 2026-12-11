//! System DNS configuration on iOS (and other non-macOS Apple targets) via
//! Apple's public `<resolv.h>` (`libresolv`) API.
//!
//! `SCDynamicStore` from `SystemConfiguration.framework` is unavailable /
//! private on iOS and causes App Store Connect `ITMS-90338` rejection. Apple's
//! BSD `libresolv` (`res_9_ninit`, `res_9_getservers`, `res_9_ndestroy`) is a
//! public SDK API that returns the live DNS nameservers configured by the OS.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use super::{Config, DnsProtocol, Hosts, Nameserver};

/// Maximum number of nameservers to query from `res_9_getservers`.
const MAX_SERVERS: usize = 16;

/// Opaque, 8-byte-aligned backing buffer for Apple's `struct __res_9_state`
/// (552 bytes on `arm64-apple-ios`, padded generously to 1024 bytes).
#[repr(C, align(8))]
struct Res9State([u64; 128]);

/// Matches Apple's `union res_9_sockaddr_union` (128 bytes in `<resolv.h>`).
#[repr(C)]
#[derive(Clone, Copy)]
union Res9SockaddrUnion {
    sin: libc::sockaddr_in,
    sin6: libc::sockaddr_in6,
    _space: [u8; 128],
}

const _: () = assert!(std::mem::size_of::<Res9SockaddrUnion>() == 128);

#[link(name = "resolv")]
unsafe extern "C" {
    fn res_9_ninit(statp: *mut Res9State) -> libc::c_int;
    fn res_9_getservers(
        statp: *mut Res9State,
        set: *mut Res9SockaddrUnion,
        cnt: libc::c_int,
    ) -> libc::c_int;
    fn res_9_ndestroy(statp: *mut Res9State);
}

struct ResStateGuard(Res9State);

impl Drop for ResStateGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was successfully initialized by `res_9_ninit`.
        unsafe { res_9_ndestroy(&mut self.0) };
    }
}

/// Reads the live system DNS nameservers via `libresolv`.
pub(super) fn read_system_dns() -> Result<Config, std::io::Error> {
    let mut state = Res9State([0u64; 128]);
    // SAFETY: `state` is zero-initialized, 8-byte aligned, and large enough for
    // `struct __res_9_state`.
    let rc = unsafe { res_9_ninit(&mut state) };
    if rc != 0 {
        return Err(std::io::Error::other(format!(
            "res_9_ninit failed with status {rc}"
        )));
    }
    let mut guard = ResStateGuard(state);

    let mut servers = [Res9SockaddrUnion { _space: [0u8; 128] }; MAX_SERVERS];
    // SAFETY: `guard.0` is initialized and `servers` has capacity `MAX_SERVERS`.
    let n = unsafe {
        res_9_getservers(
            &mut guard.0,
            servers.as_mut_ptr(),
            MAX_SERVERS as libc::c_int,
        )
    };
    let count = usize::try_from(n).unwrap_or(0).min(MAX_SERVERS);

    let mut nameservers = Vec::with_capacity(count);
    for entry in &servers[..count] {
        // SAFETY: `sin_family` is at the standard BSD `sockaddr` offset in every
        // member of `union res_9_sockaddr_union` (`sin_len` + `sin_family`).
        let family = unsafe { entry.sin.sin_family } as libc::c_int;
        let addr = match family {
            libc::AF_INET => {
                // SAFETY: `family == AF_INET` identifies the `sin` variant.
                let sin = unsafe { entry.sin };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if ip.is_unspecified() {
                    continue;
                }
                let port = match u16::from_be(sin.sin_port) {
                    0 => DnsProtocol::Udp.port(),
                    p => p,
                };
                SocketAddr::new(IpAddr::V4(ip), port)
            }
            libc::AF_INET6 => {
                // SAFETY: `family == AF_INET6` identifies the `sin6` variant.
                let sin6 = unsafe { entry.sin6 };
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                if ip.is_unspecified() {
                    continue;
                }
                let port = match u16::from_be(sin6.sin6_port) {
                    0 => DnsProtocol::Udp.port(),
                    p => p,
                };
                SocketAddr::new(IpAddr::V6(ip), port)
            }
            _ => continue,
        };
        nameservers.push(Nameserver::new(addr, DnsProtocol::Udp));
    }

    Ok(Config {
        nameservers,
        search_domains: Vec::new(),
        ndots: None,
        hosts: Hosts::default(),
    })
}
