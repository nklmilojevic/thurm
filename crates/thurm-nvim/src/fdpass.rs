//! A file descriptor sent along with a few bytes over a unix socket (`SCM_RIGHTS`).

use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

#[repr(C)]
union ControlBuf {
    _align: libc::cmsghdr,
    bytes: [u8; 64],
}

#[cfg(not(target_os = "linux"))]
fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Sends `bytes`, with `fd` attached.
pub fn send(stream: &UnixStream, bytes: &[u8], fd: RawFd) -> io::Result<()> {
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot send fd with empty payload",
        ));
    }
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    assert!(space <= std::mem::size_of::<ControlBuf>());
    let mut control = ControlBuf { bytes: [0; 64] };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { control.bytes.as_mut_ptr() }.cast();
    msg.msg_controllen = space as _;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control buffer too small",
            ));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut RawFd, fd);
    }
    let sent = loop {
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
        if n > 0 {
            break n as usize;
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "sendmsg wrote zero bytes",
            ));
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    if sent < bytes.len() {
        let mut s = stream;
        s.write_all(&bytes[sent..])?;
    }
    Ok(())
}

/// Receives up to `buf.len()` bytes, and the file descriptor sent with them if any. 0 bytes and
/// no descriptor: the other side hung up.
pub fn recv(stream: &UnixStream, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut control = ControlBuf { bytes: [0; 64] };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { control.bytes.as_mut_ptr() }.cast();
    msg.msg_controllen = std::mem::size_of::<ControlBuf>() as _;
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    let n = loop {
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, flags) };
        if n >= 0 {
            break n as usize;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    let truncated = (msg.msg_flags & libc::MSG_CTRUNC) != 0;
    let mut fd = None;
    unsafe {
        let ctrl_len = (msg.msg_controllen as usize).min(std::mem::size_of::<ControlBuf>());
        let ctrl_end = control.bytes.as_ptr().add(ctrl_len) as usize;
        let hdr_len = libc::CMSG_LEN(0) as usize;
        let min_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let max_cmsg = ctrl_end.saturating_sub(cmsg as usize);
                let cmsg_len = ((*cmsg).cmsg_len as usize).min(max_cmsg);
                if cmsg_len >= min_len && cmsg_len >= hdr_len {
                    let count = (cmsg_len - hdr_len) / std::mem::size_of::<RawFd>();
                    let data = libc::CMSG_DATA(cmsg) as *const RawFd;
                    for i in 0..count {
                        let raw = std::ptr::read_unaligned(data.add(i));
                        let owned = OwnedFd::from_raw_fd(raw);
                        #[cfg(not(target_os = "linux"))]
                        set_cloexec(owned.as_raw_fd());
                        if fd.is_none() && !truncated {
                            fd = Some(owned);
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if truncated {
        drop(fd);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ancillary data truncated",
        ));
    }
    Ok((n, fd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn send_many(stream: &UnixStream, bytes: &[u8], fds: &[RawFd]) -> io::Result<()> {
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr() as *mut libc::c_void,
            iov_len: bytes.len(),
        };
        let payload_len = std::mem::size_of_val(fds) as u32;
        let space = unsafe { libc::CMSG_SPACE(payload_len) } as usize;
        let words = space.div_ceil(std::mem::size_of::<libc::cmsghdr>());
        let mut control: Vec<libc::cmsghdr> = vec![unsafe { std::mem::zeroed() }; words];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert!(!cmsg.is_null());
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload_len) as _;
            let dst = libc::CMSG_DATA(cmsg) as *mut RawFd;
            for (i, &fd) in fds.iter().enumerate() {
                std::ptr::write_unaligned(dst.add(i), fd);
            }
        }
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[test]
    fn a_descriptor_crosses_the_socket_with_cloexec() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut pipe_r, mut pipe_w) = UnixStream::pair().unwrap();
        send(&a, b"p7", pipe_w.as_raw_fd()).unwrap();
        let mut buf = [0; 16];
        let (n, fd) = recv(&b, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"p7");
        let got_fd = fd.unwrap();
        let fd_flags = unsafe { libc::fcntl(got_fd.as_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);

        // Writing through the received descriptor reaches the original's peer.
        let mut got = UnixStream::from(got_fd);
        got.write_all(b"hi").unwrap();
        drop(got);
        pipe_w.flush().unwrap();
        drop(pipe_w);
        let mut s = String::new();
        pipe_r.read_to_string(&mut s).unwrap();
        assert_eq!(s, "hi");

        drop(a);
        assert_eq!(recv(&b, &mut buf).unwrap().0, 0);
    }

    #[test]
    fn send_rejects_empty_payload() {
        let (a, _b) = UnixStream::pair().unwrap();
        let (_r, w) = UnixStream::pair().unwrap();
        let err = send(&a, b"", w.as_raw_fd()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn recv_keeps_first_fd_and_closes_extra_fds() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut r1, w1) = UnixStream::pair().unwrap();
        let (mut r2, w2) = UnixStream::pair().unwrap();
        send_many(&a, b"p", &[w1.as_raw_fd(), w2.as_raw_fd()]).unwrap();
        drop(w1);
        drop(w2);

        let mut buf = [0; 16];
        let (n, fd) = recv(&b, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"p");
        let mut got1 = UnixStream::from(fd.unwrap());
        got1.write_all(b"ok").unwrap();
        drop(got1);

        let mut s = String::new();
        r1.read_to_string(&mut s).unwrap();
        assert_eq!(s, "ok");

        // Second fd was closed by recv, so its peer sees immediate EOF.
        let mut extra = [0u8; 4];
        assert_eq!(r2.read(&mut extra).unwrap(), 0);
    }

    #[test]
    fn recv_errors_on_truncated_control_message_without_leaking_fds() {
        let (a, b) = UnixStream::pair().unwrap();
        let delivered = (std::mem::size_of::<ControlBuf>() - unsafe { libc::CMSG_LEN(0) as usize })
            / std::mem::size_of::<RawFd>();
        let mut readers = Vec::new();
        let mut writers = Vec::new();
        for _ in 0..delivered + 1 {
            let (r, w) = UnixStream::pair().unwrap();
            r.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            readers.push(r);
            writers.push(w);
        }
        let raw_fds: Vec<RawFd> = writers.iter().map(|w| w.as_raw_fd()).collect();
        send_many(&a, b"x", &raw_fds).unwrap();
        drop(writers);

        let mut buf = [0; 16];
        let err = recv(&b, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // No delivered fd from the truncated message may remain open in this process.
        // On macOS/XNU, `unp_externalize()` allocates all sent descriptors in the receiver's
        // fd table before truncating `msg_control`, leaving FDs beyond `msg_controllen`
        // unreported to user space; Linux drops/closes the uncopied tail in the kernel.
        let mut tmp = [0u8; 1];
        #[cfg(target_os = "linux")]
        let checked = &mut readers[..];
        #[cfg(not(target_os = "linux"))]
        let checked = &mut readers[..delivered];
        for r in checked {
            assert_eq!(r.read(&mut tmp).unwrap(), 0);
        }
    }
}
