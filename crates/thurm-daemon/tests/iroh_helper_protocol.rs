//! Multi-process protocol integration test for `thurmd --iroh-helper`.
//!
//! Spawns the real `thurmd --iroh-helper --ctl-fd 3 --stream-fd 4` child binary and verifies:
//! - Authorized QUIC peer connects over loopback and arrives as a `UnixStream` FD via `SCM_RIGHTS`
//!   with bidirectional byte forwarding working end-to-end (production `FD_CLOEXEC` handling is
//!   verified directly in `iroh_helper::tests::scm_rights_roundtrip_transfers_usable_unix_stream_with_cloexec`).
//! - Unauthorized QUIC peers are rejected inside the helper before any `SCM_RIGHTS` FD is sent.
//! - Re-sending `Configure` with the same endpoint fingerprint reuses the running QUIC endpoint
//!   in place (`in_place_reused: true`) without interrupting active streams.
//! - `RevokePeer` immediately tears down the active QUIC stream.
//! - `Shutdown` exits cleanly with status 0.

#![allow(clippy::disallowed_methods)] // standalone integration test process

use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::time::Duration;

use serde_json::json;
use thurm_iroh::{
    EndpointAddr, IrohClient, IrohClientConfig, IrohTarget, PeerId, TransportAddr,
    encode_secret_key_hex, generate_secret_key,
};

#[repr(C)]
union CmsgBuf {
    bytes: [u8; 64],
    _align: libc::cmsghdr,
}

fn recv_stream_fd(
    sock: &UnixDatagram,
    buf: &mut [u8],
) -> std::io::Result<(usize, Option<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut cmsg_buf = CmsgBuf { bytes: [0u8; 64] };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { cmsg_buf.bytes.as_mut_ptr() as *mut libc::c_void };
    msg.msg_controllen = std::mem::size_of::<CmsgBuf>() as _;

    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, flags) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut received: Option<OwnedFd> = None;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let mut raw: RawFd = -1;
                std::ptr::copy_nonoverlapping(
                    data_ptr,
                    &mut raw as *mut RawFd as *mut u8,
                    std::mem::size_of::<RawFd>(),
                );
                if raw >= 0 {
                    let flags = libc::fcntl(raw, libc::F_GETFD);
                    assert!(flags >= 0);
                    assert_eq!(libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC), 0);
                    received = Some(OwnedFd::from_raw_fd(raw));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok((n as usize, received))
}

fn spawn_real_helper() -> (Child, UnixStream, UnixDatagram) {
    let (ctl_ours, ctl_theirs) = UnixStream::pair().unwrap();
    let (stream_ours, stream_theirs) = UnixDatagram::pair().unwrap();
    let raw_ctl = ctl_theirs.as_raw_fd();
    let raw_stream = stream_theirs.as_raw_fd();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurmd"));
    cmd.args(["--iroh-helper", "--ctl-fd", "3", "--stream-fd", "4"])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    unsafe {
        cmd.pre_exec(move || {
            let mut s_fd = raw_stream;
            let mut temp_fd = None;
            if s_fd == 3 {
                let duped = libc::fcntl(s_fd, libc::F_DUPFD, 5);
                if duped < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                s_fd = duped;
                temp_fd = Some(duped);
            }
            if raw_ctl == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(raw_ctl, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if s_fd == 4 {
                let flags = libc::fcntl(4, libc::F_GETFD);
                if flags < 0 || libc::fcntl(4, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(s_fd, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(t) = temp_fd {
                let _ = libc::close(t);
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn thurmd --iroh-helper");
    drop(ctl_theirs);
    drop(stream_theirs);
    ctl_ours
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream_ours
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    (child, ctl_ours, stream_ours)
}

fn rpc(
    writer: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    cmd: serde_json::Value,
) -> serde_json::Value {
    let mut line = serde_json::to_string(&cmd).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).unwrap();
    writer.flush().unwrap();
    let mut reply_line = String::new();
    let n = reader.read_line(&mut reply_line).unwrap();
    assert!(n > 0, "helper closed control socket unexpectedly");
    serde_json::from_str(&reply_line).unwrap()
}

fn offline_client(sk: thurm_iroh::SecretKey) -> IrohClient {
    IrohClient::start_with_config(IrohClientConfig {
        secret_key: sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start offline iroh client")
}

#[test]
fn iroh_helper_scm_rights_auth_reuse_and_live_revocation() {
    let (mut child, mut ctl_writer, stream_sock) = spawn_real_helper();
    let mut ctl_reader = BufReader::new(ctl_writer.try_clone().unwrap());

    let server_sk = generate_secret_key();
    let allowed_sk = generate_secret_key();
    let denied_sk = generate_secret_key();
    let allowed_id = PeerId::from(allowed_sk.public()).to_string();
    let server_sk_hex = encode_secret_key_hex(&server_sk);

    // 1. Configure the helper with loopback-only QUIC and one authorized peer.
    let cfg_reply = rpc(
        &mut ctl_writer,
        &mut ctl_reader,
        json!({
            "cmd": "configure",
            "id": 1,
            "secret_key_hex": &*server_sk_hex,
            "relay_url": null,
            "discovery": false,
            "disable_relay": true,
            "peers": [{
                "endpoint_id": allowed_id,
                "name": "alice-phone",
                "source": "paired"
            }],
            "generation": 1
        }),
    );
    assert_eq!(cfg_reply["ok"], true, "{cfg_reply}");
    assert_eq!(cfg_reply["running"], true, "{cfg_reply}");
    assert_eq!(cfg_reply["in_place_reused"], false, "{cfg_reply}");

    let ep_id_str = cfg_reply["endpoint_id"].as_str().expect("endpoint_id");
    let ep_peer = PeerId::from_str(ep_id_str).unwrap();
    let addrs: Vec<TransportAddr> = cfg_reply["local_addrs"]
        .as_array()
        .expect("local_addrs")
        .iter()
        .filter_map(|v| v.as_str()?.parse::<SocketAddr>().ok())
        .map(TransportAddr::Ip)
        .collect();
    assert!(
        !addrs.is_empty(),
        "helper must bind at least one local UDP addr"
    );
    let target = IrohTarget::from_endpoint_addr(&EndpointAddr::from_parts(ep_peer.into(), addrs))
        .expect("build target");

    // 2. Unauthorized peer is rejected inside the helper before any SCM_RIGHTS FD reaches parent.
    let denied_client = offline_client(denied_sk);
    match denied_client.open_stream(&target, Duration::from_secs(3)) {
        Ok(mut stream) => {
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            // Actively write on the stream so the helper's accept_bi would observe it if the peer
            // were mistakenly admitted; require explicit EOF or non-timeout closure.
            let _ = stream.write_all(b"unauthorized-probe");
            let _ = stream.flush();
            let mut probe_buf = [0u8; 16];
            match stream.read(&mut probe_buf) {
                Ok(0) => {}
                Err(e)
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                other => panic!("unauthorized peer stream was not rejected: {other:?}"),
            }
        }
        Err(e) => {
            assert!(
                !matches!(e, thurm_iroh::IrohError::Timeout),
                "unauthorized peer dial timed out instead of being rejected: {e}"
            );
        }
    }
    stream_sock
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut buf = [0u8; 2048];
    let err =
        recv_stream_fd(&stream_sock, &mut buf).expect_err("unauthorized peer must not send FD");
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "unexpected error: {err}"
    );
    denied_client.shutdown();

    // 3. Authorized peer connects and arrives over SCM_RIGHTS with full bidirectional data flow.
    stream_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let allowed_client = offline_client(allowed_sk);
    let mut client_stream = allowed_client
        .open_stream(&target, Duration::from_secs(5))
        .expect("authorized peer should open QUIC stream");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client_stream.write_all(b"hello-via-helper").unwrap();
    client_stream.flush().unwrap();

    let (n, maybe_fd) = recv_stream_fd(&stream_sock, &mut buf).expect("receive SCM_RIGHTS fd");
    let notice: serde_json::Value = serde_json::from_slice(&buf[..n]).unwrap();
    assert_eq!(notice["peer_id"], allowed_id);
    assert_eq!(notice["peer_name"], "alice-phone");
    assert_eq!(notice["generation"], 1);

    let fd = maybe_fd.expect("SCM_RIGHTS must carry UnixStream FD");
    let mut server_stream = UnixStream::from(fd);
    server_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut got = [0u8; 16];
    server_stream.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"hello-via-helper");

    server_stream.write_all(b"reply-from-parent").unwrap();
    server_stream.flush().unwrap();
    let mut reply = [0u8; 17];
    client_stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"reply-from-parent");

    // 4. Re-sending Configure with the same endpoint fingerprint reuses the listener in place
    //    (zero QUIC restart across SIGUSR2 adopt -> configure) while keeping the live stream open.
    let reuse_reply = rpc(
        &mut ctl_writer,
        &mut ctl_reader,
        json!({
            "cmd": "configure",
            "id": 2,
            "secret_key_hex": &*server_sk_hex,
            "relay_url": null,
            "discovery": false,
            "disable_relay": true,
            "peers": [{
                "endpoint_id": allowed_id,
                "name": "alice-phone",
                "source": "paired"
            }],
            "generation": 2
        }),
    );
    assert_eq!(reuse_reply["ok"], true, "{reuse_reply}");
    assert_eq!(reuse_reply["in_place_reused"], true, "{reuse_reply}");

    client_stream.write_all(b"still-alive").unwrap();
    client_stream.flush().unwrap();
    let mut alive_buf = [0u8; 11];
    server_stream.read_exact(&mut alive_buf).unwrap();
    assert_eq!(&alive_buf, b"still-alive");

    // 5. RevokePeer immediately tears down the active QUIC connection inside the helper.
    let revoke_reply = rpc(
        &mut ctl_writer,
        &mut ctl_reader,
        json!({
            "cmd": "revoke_peer",
            "id": 3,
            "endpoint_id": allowed_id
        }),
    );
    assert_eq!(revoke_reply["ok"], true, "{revoke_reply}");
    assert!(
        revoke_reply["closed_conns"].as_u64().unwrap_or(0) >= 1,
        "expected active QUIC conn closed: {revoke_reply}"
    );
    let mut eof_buf = [0u8; 16];
    match server_stream.read(&mut eof_buf) {
        Ok(0) => {}
        Err(e) => panic!("expected EOF on the revoked stream, got {e}"),
        Ok(k) => panic!("expected revoked stream to close, got {k} bytes"),
    }

    // 6. Shutdown exits cleanly with status 0.
    let shutdown_reply = rpc(
        &mut ctl_writer,
        &mut ctl_reader,
        json!({ "cmd": "shutdown", "id": 4 }),
    );
    assert_eq!(shutdown_reply["ok"], true, "{shutdown_reply}");
    let exit_status = child.wait().expect("wait helper");
    assert!(exit_status.success(), "helper exited with {exit_status}");
    allowed_client.shutdown();
}
