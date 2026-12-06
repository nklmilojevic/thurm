use crate::config::{
    IpCidr, WgConfig, WgEndpoint, is_disallowed_special_ip, normalize_socket_addr,
};
use crate::device::WgDevice;
use crate::error::WgError;
use boringtun::noise::{Tunn, TunnResult};
use mio::net::UdpSocket as MioUdpSocket;
use mio::{Events, Interest, Poll, Token, Waker};
use parking_lot::{Condvar, Mutex};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::socket::tcp::{
    CongestionControl, Socket as TcpSocket, SocketBuffer as TcpSocketBuffer, State as TcpState,
};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{HardwareAddress, IpAddress, IpEndpoint, Ipv4Address, Ipv6Address};
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, ToSocketAddrs, UdpSocket as StdUdpSocket,
};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll as TaskPoll, Waker as TaskWaker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Maximum number of concurrent in-tunnel TCP sockets.
pub const MAX_SOCKETS: usize = 64;

/// Per-socket RX and TX buffer capacity (bytes).
pub const TCP_BUFFER_SIZE: usize = 64 * 1024;

const WG_BUFFER_SIZE: usize = 2200;
const TIMER_TICK_INTERVAL: Duration = Duration::from_millis(250);
const SOCKET_LINGER_TIMEOUT: Duration = Duration::from_secs(2);
const TCP_SOCKET_TIMEOUT_SECS: u64 = 60;
const MAX_ENCAPSULATE_DRAIN: usize = 256;
const MAX_UDP_RX_PER_POLL: usize = 128;
const MAX_POLL_LOOPS: usize = 32;
const MAX_PENDING_COMMANDS: usize = 128;
const MAX_ABORT_POLLS: u8 = 4;

const WG_MSG_HANDSHAKE_RESP: u32 = 2;
const WG_MSG_COOKIE_REPLY: u32 = 3;
const WG_MSG_DATA: u32 = 4;

const UDP_TOKEN: Token = Token(0);
const WAKE_TOKEN: Token = Token(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectFailure {
    Reset,
    TooManySockets,
    TunnelClosed,
    Protocol,
}

impl ConnectFailure {
    fn into_wg_error(self) -> WgError {
        match self {
            Self::Reset => WgError::ConnectionReset,
            Self::TooManySockets => WgError::TooManySockets,
            Self::TunnelClosed => WgError::TunnelClosed,
            Self::Protocol => WgError::Protocol("TCP connect failed".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectStatus {
    Pending,
    Connected,
    Failed(ConnectFailure),
}

struct SocketIo {
    connect_status: ConnectStatus,
    was_connected: bool,
    peer_fin_seen: bool,
    remote_closed: bool,
    reset: bool,
    write_reset: bool,
    local_shutdown_read: bool,
    local_shutdown_write: bool,
    reader_dropped: bool,
    writer_dropped: bool,
    local_closed: bool,
    #[cfg(any(test, feature = "testing"))]
    listener_bound: bool,
    rx_buf: VecDeque<u8>,
    tx_buf: VecDeque<u8>,
    peer_addr: Option<SocketAddr>,
    local_addr: Option<SocketAddr>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    connect_waker: Option<TaskWaker>,
    read_waker: Option<TaskWaker>,
    write_waker: Option<TaskWaker>,
}

impl SocketIo {
    fn new(peer_addr: Option<SocketAddr>) -> Self {
        Self {
            connect_status: ConnectStatus::Pending,
            was_connected: false,
            peer_fin_seen: false,
            remote_closed: false,
            reset: false,
            write_reset: false,
            local_shutdown_read: false,
            local_shutdown_write: false,
            reader_dropped: false,
            writer_dropped: false,
            local_closed: false,
            #[cfg(any(test, feature = "testing"))]
            listener_bound: false,
            rx_buf: VecDeque::with_capacity(4096),
            tx_buf: VecDeque::with_capacity(4096),
            peer_addr,
            local_addr: None,
            read_timeout: None,
            write_timeout: None,
            connect_waker: None,
            read_waker: None,
            write_waker: None,
        }
    }
}

fn take_wakers(io: &mut SocketIo) -> [Option<TaskWaker>; 3] {
    [
        io.connect_waker.take(),
        io.read_waker.take(),
        io.write_waker.take(),
    ]
}

/// Non-secret routing and interface configuration passed to the background driver thread.
struct DriverConfig {
    addresses: Vec<IpCidr>,
    mtu: u16,
    allowed_ips: Vec<IpCidr>,
}

impl DriverConfig {
    fn from_wg_config(cfg: &WgConfig) -> Self {
        Self {
            addresses: cfg.addresses.clone(),
            mtu: cfg.mtu,
            allowed_ips: cfg.peer.allowed_ips.clone(),
        }
    }

    fn matches_allowed_ips(&self, ip: IpAddr) -> bool {
        self.allowed_ips.iter().any(|cidr| cidr.contains(ip))
    }

    fn select_local_ip(&self, remote: IpAddr) -> Option<IpAddr> {
        self.addresses
            .iter()
            .find(|c| c.addr.is_ipv4() == remote.is_ipv4())
            .map(|c| c.addr)
    }
}

struct SocketShared {
    state: Mutex<SocketIo>,
    notify: Condvar,
}

impl SocketShared {
    fn new(peer_addr: Option<SocketAddr>) -> Self {
        Self {
            state: Mutex::new(SocketIo::new(peer_addr)),
            notify: Condvar::new(),
        }
    }

    fn notify_waiters(&self, wakers: [Option<TaskWaker>; 3]) {
        self.notify.notify_all();
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
    }
}

enum Command {
    Dial {
        addr: SocketAddr,
        shared: Arc<SocketShared>,
    },
    #[cfg(any(test, feature = "testing"))]
    Listen {
        port: u16,
        shared: Arc<SocketShared>,
    },
}

struct DriverInbox {
    commands: Mutex<VecDeque<Command>>,
}

impl DriverInbox {
    fn new() -> Self {
        Self {
            commands: Mutex::new(VecDeque::new()),
        }
    }

    fn push(&self, cmd: Command) -> Result<(), WgError> {
        let mut q = self.commands.lock();
        if q.len() >= MAX_PENDING_COMMANDS {
            return Err(WgError::TooManySockets);
        }
        q.push_back(cmd);
        Ok(())
    }
}

/// Userspace WireGuard tunnel driving `boringtun` + `smoltcp` on a single background thread.
pub struct WgTunnel {
    config: WgConfig,
    local_udp_addr: SocketAddr,
    inbox: Arc<DriverInbox>,
    waker: Arc<Waker>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    driver_thread: Option<JoinHandle<()>>,
}

impl WgTunnel {
    /// Start the userspace WireGuard tunnel and background driver thread.
    pub fn connect(config: WgConfig) -> Result<Self, WgError> {
        config.validate()?;
        let peer_addrs = resolve_endpoint(&config.peer.endpoint)?;
        let (std_udp, peer_addr) = bind_udp_for_candidates(&peer_addrs)?;
        std_udp.set_nonblocking(true)?;
        let local_udp_addr = std_udp.local_addr()?;

        let mio_udp = MioUdpSocket::from_std(std_udp);
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN)?);

        let private_key = boringtun::x25519::StaticSecret::from(*config.private_key.as_bytes());
        let peer_public = boringtun::x25519::PublicKey::from(*config.peer.public_key.as_bytes());
        let psk = config.peer.preshared_key.as_ref().map(|k| *k.as_bytes());
        let tunn_idx: u32 = rand::random::<u32>() & 0x00ff_ffff;
        let tunn = Tunn::new(
            private_key,
            peer_public,
            psk,
            config.peer.persistent_keepalive,
            tunn_idx,
            None,
        );

        let inbox = Arc::new(DriverInbox::new());
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));

        let driver_config = DriverConfig::from_wg_config(&config);
        let driver_inbox = Arc::clone(&inbox);
        let driver_alive = Arc::clone(&alive);
        let driver_shutdown = Arc::clone(&shutdown);

        let handle = thread::Builder::new()
            .name("thurm-wg-driver".into())
            .spawn(move || {
                run_driver(
                    driver_config,
                    tunn,
                    poll,
                    mio_udp,
                    peer_addr,
                    driver_inbox,
                    driver_alive,
                    driver_shutdown,
                );
            })
            .map_err(|e| {
                alive.store(false, Ordering::Release);
                WgError::Io(e)
            })?;

        Ok(Self {
            config,
            local_udp_addr,
            inbox,
            waker,
            alive,
            shutdown,
            driver_thread: Some(handle),
        })
    }

    /// Return the local UDP socket address bound by this tunnel.
    pub fn local_udp_addr(&self) -> SocketAddr {
        self.local_udp_addr
    }

    /// Return the parsed tunnel configuration.
    pub fn config(&self) -> &WgConfig {
        &self.config
    }

    /// Return `true` while the background WireGuard driver thread is alive.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Signal the background driver thread to shut down promptly.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.waker.wake();
    }

    fn validate_dial_addr(&self, addr: SocketAddr) -> Result<(), WgError> {
        if addr.port() == 0 {
            return Err(WgError::Config("destination port must be non-zero".into()));
        }
        if is_disallowed_special_ip(addr.ip())
            || !self.config.matches_allowed_ips(addr.ip())
            || !self.config.has_address_family(addr.ip())
        {
            return Err(WgError::AddressNotAllowed(addr.ip()));
        }
        if !self.alive.load(Ordering::Acquire) {
            return Err(WgError::TunnelClosed);
        }
        Ok(())
    }

    /// Open a TCP stream through the WireGuard tunnel to `addr`.
    ///
    /// Fails closed with [`WgError::AddressNotAllowed`] if `addr.ip()` is not covered by
    /// the peer's `AllowedIPs`, is unspecified/multicast/broadcast, or lacks a matching
    /// local interface address family.
    pub fn dial_tcp(&self, addr: SocketAddr, timeout: Duration) -> Result<WgTcpStream, WgError> {
        self.validate_dial_addr(addr)?;

        let shared = Arc::new(SocketShared::new(Some(addr)));
        self.inbox.push(Command::Dial {
            addr,
            shared: Arc::clone(&shared),
        })?;
        self.waker.wake()?;

        wait_for_socket_ready(shared, &self.waker, &self.alive, timeout)
    }

    /// Asynchronously open a TCP stream through the WireGuard tunnel to `addr`.
    ///
    /// Returns a [`WgTcpStream`] implementing [`tokio::io::AsyncRead`] + [`tokio::io::AsyncWrite`].
    /// Fails closed with [`WgError::AddressNotAllowed`] if `addr.ip()` is not covered by
    /// the peer's `AllowedIPs`, is unspecified/multicast/broadcast, or lacks a matching
    /// local interface address family.
    pub async fn connect_tcp(
        &self,
        addr: SocketAddr,
        timeout: Duration,
    ) -> Result<WgTcpStream, WgError> {
        self.validate_dial_addr(addr)?;

        let shared = Arc::new(SocketShared::new(Some(addr)));
        self.inbox.push(Command::Dial {
            addr,
            shared: Arc::clone(&shared),
        })?;
        self.waker.wake()?;

        wait_for_socket_ready_async(
            shared,
            Arc::clone(&self.waker),
            Arc::clone(&self.alive),
            timeout,
        )
        .await
    }

    /// Bind a listening TCP socket inside the tunnel's `smoltcp` stack and wait until
    /// `smoltcp` places it in `Listen` state.
    #[cfg(any(test, feature = "testing"))]
    pub fn bind_listener(&self, port: u16) -> Result<WgListener, WgError> {
        if port == 0 {
            return Err(WgError::Config("listen port must be non-zero".into()));
        }
        if !self.alive.load(Ordering::Acquire) {
            return Err(WgError::TunnelClosed);
        }

        let shared = Arc::new(SocketShared::new(None));
        self.inbox.push(Command::Listen {
            port,
            shared: Arc::clone(&shared),
        })?;
        self.waker.wake()?;

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut io = shared.state.lock();
        loop {
            if let ConnectStatus::Failed(reason) = io.connect_status {
                io.local_closed = true;
                let wakers = take_wakers(&mut io);
                drop(io);
                shared.notify_waiters(wakers);
                let _ = self.waker.wake();
                return Err(reason.into_wg_error());
            }
            if io.listener_bound {
                drop(io);
                return Ok(WgListener {
                    shared,
                    waker: Arc::clone(&self.waker),
                    alive: Arc::clone(&self.alive),
                });
            }
            if !self.alive.load(Ordering::Acquire) {
                return Err(WgError::TunnelClosed);
            }
            let now = Instant::now();
            if now >= deadline {
                io.local_closed = true;
                let wakers = take_wakers(&mut io);
                drop(io);
                shared.notify_waiters(wakers);
                let _ = self.waker.wake();
                return Err(WgError::ConnectTimeout);
            }
            let _ = shared.notify.wait_for(&mut io, deadline - now);
        }
    }
}

impl fmt::Debug for WgTunnel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WgTunnel")
            .field("local_udp_addr", &self.local_udp_addr)
            .field("alive", &self.is_alive())
            .field("config", &self.config)
            .finish()
    }
}

#[cfg(any(test, feature = "testing"))]
pub struct WgListener {
    shared: Arc<SocketShared>,
    waker: Arc<Waker>,
    alive: Arc<AtomicBool>,
}

#[cfg(any(test, feature = "testing"))]
impl WgListener {
    pub fn accept(self, timeout: Duration) -> Result<WgTcpStream, WgError> {
        wait_for_socket_ready(self.shared, &self.waker, &self.alive, timeout)
    }
}

impl Drop for WgTunnel {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.waker.wake();
        if let Some(handle) = self.driver_thread.take() {
            let _ = handle.join();
        }
    }
}

fn wait_for_socket_ready(
    shared: Arc<SocketShared>,
    waker: &Arc<Waker>,
    alive: &Arc<AtomicBool>,
    timeout: Duration,
) -> Result<WgTcpStream, WgError> {
    let deadline = Instant::now().checked_add(timeout);
    let mut io = shared.state.lock();
    loop {
        match io.connect_status {
            ConnectStatus::Connected => {
                drop(io);
                return Ok(WgTcpStream::new(
                    shared,
                    Arc::clone(waker),
                    Arc::clone(alive),
                ));
            }
            ConnectStatus::Failed(reason) => {
                io.local_closed = true;
                let wakers = take_wakers(&mut io);
                drop(io);
                shared.notify_waiters(wakers);
                let _ = waker.wake();
                return Err(reason.into_wg_error());
            }
            ConnectStatus::Pending => {
                if !alive.load(Ordering::Acquire) {
                    return Err(WgError::TunnelClosed);
                }
                if let Some(dl) = deadline {
                    let now = Instant::now();
                    if now >= dl {
                        io.local_closed = true;
                        let wakers = take_wakers(&mut io);
                        drop(io);
                        shared.notify_waiters(wakers);
                        let _ = waker.wake();
                        return Err(WgError::ConnectTimeout);
                    }
                    let _ = shared.notify.wait_for(&mut io, dl - now);
                } else {
                    shared.notify.wait(&mut io);
                }
            }
        }
    }
}

async fn wait_for_socket_ready_async(
    shared: Arc<SocketShared>,
    waker: Arc<Waker>,
    alive: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<WgTcpStream, WgError> {
    struct DialCancelGuard {
        shared: Arc<SocketShared>,
        waker: Arc<Waker>,
        armed: bool,
    }
    impl Drop for DialCancelGuard {
        fn drop(&mut self) {
            if self.armed {
                let mut io = self.shared.state.lock();
                io.local_closed = true;
                let wakers = take_wakers(&mut io);
                drop(io);
                self.shared.notify_waiters(wakers);
                let _ = self.waker.wake();
            }
        }
    }

    let mut guard = DialCancelGuard {
        shared: Arc::clone(&shared),
        waker: Arc::clone(&waker),
        armed: true,
    };

    let wait_fut = std::future::poll_fn(|cx| {
        let mut io = shared.state.lock();
        match io.connect_status {
            ConnectStatus::Connected => TaskPoll::Ready(Ok(())),
            ConnectStatus::Failed(reason) => {
                io.local_closed = true;
                let wakers = take_wakers(&mut io);
                drop(io);
                shared.notify_waiters(wakers);
                let _ = waker.wake();
                TaskPoll::Ready(Err(reason.into_wg_error()))
            }
            ConnectStatus::Pending => {
                if !alive.load(Ordering::Acquire) {
                    return TaskPoll::Ready(Err(WgError::TunnelClosed));
                }
                io.connect_waker = Some(cx.waker().clone());
                TaskPoll::Pending
            }
        }
    });

    match tokio::time::timeout(timeout, wait_fut).await {
        Ok(Ok(())) => {
            guard.armed = false;
            Ok(WgTcpStream::new(shared, waker, alive))
        }
        Ok(Err(e)) => {
            guard.armed = false;
            Err(e)
        }
        Err(_) => Err(WgError::ConnectTimeout),
    }
}

struct ReaderGuard {
    shared: Arc<SocketShared>,
    waker: Arc<Waker>,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let mut io = self.shared.state.lock();
        io.reader_dropped = true;
        io.local_shutdown_read = true;
        io.rx_buf.clear();
        if io.writer_dropped {
            io.local_closed = true;
        }
        let wakers = take_wakers(&mut io);
        drop(io);
        self.shared.notify_waiters(wakers);
        let _ = self.waker.wake();
    }
}

struct WriterGuard {
    shared: Arc<SocketShared>,
    waker: Arc<Waker>,
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        let mut io = self.shared.state.lock();
        io.writer_dropped = true;
        io.local_shutdown_write = true;
        if io.reader_dropped {
            io.local_closed = true;
        }
        let wakers = take_wakers(&mut io);
        drop(io);
        self.shared.notify_waiters(wakers);
        let _ = self.waker.wake();
    }
}

/// Bidirectional in-tunnel TCP stream implementing [`Read`] and [`Write`].
pub struct WgTcpStream {
    shared: Arc<SocketShared>,
    reader: Arc<ReaderGuard>,
    writer: Arc<WriterGuard>,
    waker: Arc<Waker>,
    tunnel_alive: Arc<AtomicBool>,
}

/// Owned read half of a split [`WgTcpStream`].
pub struct WgTcpReader {
    shared: Arc<SocketShared>,
    _guard: Arc<ReaderGuard>,
    waker: Arc<Waker>,
    tunnel_alive: Arc<AtomicBool>,
}

/// Owned write half of a split [`WgTcpStream`].
pub struct WgTcpWriter {
    shared: Arc<SocketShared>,
    _guard: Arc<WriterGuard>,
    waker: Arc<Waker>,
    tunnel_alive: Arc<AtomicBool>,
}

impl WgTcpStream {
    fn new(shared: Arc<SocketShared>, waker: Arc<Waker>, tunnel_alive: Arc<AtomicBool>) -> Self {
        let reader = Arc::new(ReaderGuard {
            shared: Arc::clone(&shared),
            waker: Arc::clone(&waker),
        });
        let writer = Arc::new(WriterGuard {
            shared: Arc::clone(&shared),
            waker: Arc::clone(&waker),
        });
        Self {
            shared,
            reader,
            writer,
            waker,
            tunnel_alive,
        }
    }

    /// Clone this stream handle (sharing the underlying in-tunnel TCP socket).
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            shared: Arc::clone(&self.shared),
            reader: Arc::clone(&self.reader),
            writer: Arc::clone(&self.writer),
            waker: Arc::clone(&self.waker),
            tunnel_alive: Arc::clone(&self.tunnel_alive),
        })
    }

    /// Split into independent read and write halves for concurrent I/O across threads.
    pub fn into_split(self) -> (WgTcpReader, WgTcpWriter) {
        let reader = WgTcpReader {
            shared: Arc::clone(&self.shared),
            _guard: self.reader,
            waker: Arc::clone(&self.waker),
            tunnel_alive: Arc::clone(&self.tunnel_alive),
        };
        let writer = WgTcpWriter {
            shared: self.shared,
            _guard: self.writer,
            waker: self.waker,
            tunnel_alive: self.tunnel_alive,
        };
        (reader, writer)
    }

    /// Set the read timeout (`None` blocks until data or EOF).
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        validate_timeout(dur)?;
        self.shared.state.lock().read_timeout = dur;
        Ok(())
    }

    /// Set the write timeout (`None` blocks until buffer space is available).
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        validate_timeout(dur)?;
        self.shared.state.lock().write_timeout = dur;
        Ok(())
    }

    /// Shut down the read, write, or both halves of the TCP stream.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        let mut io = self.shared.state.lock();
        match how {
            Shutdown::Read => {
                io.local_shutdown_read = true;
                io.rx_buf.clear();
            }
            Shutdown::Write => {
                io.local_shutdown_write = true;
            }
            Shutdown::Both => {
                io.local_shutdown_read = true;
                io.local_shutdown_write = true;
                io.rx_buf.clear();
            }
        }
        let wakers = take_wakers(&mut io);
        drop(io);
        self.shared.notify_waiters(wakers);
        let _ = self.waker.wake();
        Ok(())
    }

    /// Return the remote peer socket address, if known.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.shared
            .state
            .lock()
            .peer_addr
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "peer address unknown"))
    }

    /// Return the local tunnel socket address, if known.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.shared
            .state
            .lock()
            .local_addr
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "local address unknown"))
    }
}

impl Read for WgTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read_shared(&self.shared, &self.waker, &self.tunnel_alive, buf)
    }
}

impl Write for WgTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_shared(&self.shared, &self.waker, &self.tunnel_alive, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        flush_shared(&self.shared, &self.waker, &self.tunnel_alive)
    }
}

impl WgTcpReader {
    /// Set the read timeout (`None` blocks until data or EOF).
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        validate_timeout(dur)?;
        self.shared.state.lock().read_timeout = dur;
        Ok(())
    }
}

impl Read for WgTcpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read_shared(&self.shared, &self.waker, &self.tunnel_alive, buf)
    }
}

impl WgTcpWriter {
    /// Set the write timeout (`None` blocks until buffer space is available).
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        validate_timeout(dur)?;
        self.shared.state.lock().write_timeout = dur;
        Ok(())
    }

    /// Shut down the write half (sends TCP FIN once buffered writes flush).
    pub fn shutdown(&self) -> io::Result<()> {
        let mut io = self.shared.state.lock();
        io.local_shutdown_write = true;
        let wakers = take_wakers(&mut io);
        drop(io);
        self.shared.notify_waiters(wakers);
        let _ = self.waker.wake();
        Ok(())
    }
}

impl Write for WgTcpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_shared(&self.shared, &self.waker, &self.tunnel_alive, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        flush_shared(&self.shared, &self.waker, &self.tunnel_alive)
    }
}

impl AsyncRead for WgTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> TaskPoll<io::Result<()>> {
        poll_read_shared(&self.shared, &self.waker, &self.tunnel_alive, cx, buf)
    }
}

impl AsyncWrite for WgTcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> TaskPoll<io::Result<usize>> {
        poll_write_shared(&self.shared, &self.waker, &self.tunnel_alive, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> TaskPoll<io::Result<()>> {
        poll_flush_shared(&self.shared, &self.waker, &self.tunnel_alive, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> TaskPoll<io::Result<()>> {
        poll_shutdown_shared(&self.shared, &self.waker, &self.tunnel_alive, cx)
    }
}

impl AsyncRead for WgTcpReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> TaskPoll<io::Result<()>> {
        poll_read_shared(&self.shared, &self.waker, &self.tunnel_alive, cx, buf)
    }
}

impl AsyncWrite for WgTcpWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> TaskPoll<io::Result<usize>> {
        poll_write_shared(&self.shared, &self.waker, &self.tunnel_alive, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> TaskPoll<io::Result<()>> {
        poll_flush_shared(&self.shared, &self.waker, &self.tunnel_alive, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> TaskPoll<io::Result<()>> {
        poll_shutdown_shared(&self.shared, &self.waker, &self.tunnel_alive, cx)
    }
}

fn poll_read_shared(
    shared: &SocketShared,
    waker: &Waker,
    tunnel_alive: &AtomicBool,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> TaskPoll<io::Result<()>> {
    if buf.remaining() == 0 {
        return TaskPoll::Ready(Ok(()));
    }
    let mut io = shared.state.lock();
    if io.local_shutdown_read {
        return TaskPoll::Ready(Ok(()));
    }
    if !io.rx_buf.is_empty() {
        let n = buf.remaining().min(io.rx_buf.len());
        let dst = buf.initialize_unfilled_to(n);
        for slot in dst {
            *slot = io.rx_buf.pop_front().expect("checked non-empty");
        }
        buf.advance(n);
        drop(io);
        let _ = waker.wake();
        return TaskPoll::Ready(Ok(()));
    }
    if io.remote_closed || io.local_closed {
        return TaskPoll::Ready(Ok(()));
    }
    if io.reset {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "TCP connection reset by peer",
        )));
    }
    if !tunnel_alive.load(Ordering::Acquire) {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "WireGuard tunnel closed",
        )));
    }
    io.read_waker = Some(cx.waker().clone());
    TaskPoll::Pending
}

fn poll_write_shared(
    shared: &SocketShared,
    waker: &Waker,
    tunnel_alive: &AtomicBool,
    cx: &mut Context<'_>,
    buf: &[u8],
) -> TaskPoll<io::Result<usize>> {
    if buf.is_empty() {
        return TaskPoll::Ready(Ok(0));
    }
    let mut io = shared.state.lock();
    if io.local_shutdown_write || io.local_closed {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "write half closed",
        )));
    }
    if io.reset || io.write_reset {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "TCP connection reset by peer",
        )));
    }
    if !tunnel_alive.load(Ordering::Acquire) {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "WireGuard tunnel closed",
        )));
    }
    let avail = TCP_BUFFER_SIZE.saturating_sub(io.tx_buf.len());
    if avail > 0 {
        let n = buf.len().min(avail);
        io.tx_buf.extend(&buf[..n]);
        drop(io);
        let _ = waker.wake();
        return TaskPoll::Ready(Ok(n));
    }
    io.write_waker = Some(cx.waker().clone());
    TaskPoll::Pending
}

fn poll_flush_shared(
    shared: &SocketShared,
    waker: &Waker,
    tunnel_alive: &AtomicBool,
    cx: &mut Context<'_>,
) -> TaskPoll<io::Result<()>> {
    let mut io = shared.state.lock();
    if io.tx_buf.is_empty() {
        return TaskPoll::Ready(Ok(()));
    }
    if io.reset || io.write_reset {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "TCP connection reset by peer",
        )));
    }
    if io.local_closed || !tunnel_alive.load(Ordering::Acquire) {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "TCP stream closed before flush completed",
        )));
    }
    io.write_waker = Some(cx.waker().clone());
    drop(io);
    let _ = waker.wake();
    TaskPoll::Pending
}

fn poll_shutdown_shared(
    shared: &SocketShared,
    waker: &Waker,
    tunnel_alive: &AtomicBool,
    cx: &mut Context<'_>,
) -> TaskPoll<io::Result<()>> {
    let mut io = shared.state.lock();
    let was_shutdown = io.local_shutdown_write;
    io.local_shutdown_write = true;
    if io.tx_buf.is_empty() || io.local_closed {
        let wakers = if !was_shutdown {
            take_wakers(&mut io)
        } else {
            [None, None, None]
        };
        drop(io);
        if !was_shutdown {
            shared.notify_waiters(wakers);
        }
        let _ = waker.wake();
        return TaskPoll::Ready(Ok(()));
    }
    if io.reset || io.write_reset {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "TCP connection reset by peer",
        )));
    }
    if !tunnel_alive.load(Ordering::Acquire) {
        return TaskPoll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "WireGuard tunnel closed",
        )));
    }
    io.write_waker = Some(cx.waker().clone());
    drop(io);
    let _ = waker.wake();
    TaskPoll::Pending
}

fn validate_timeout(dur: Option<Duration>) -> io::Result<()> {
    if let Some(d) = dur
        && d.is_zero()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot set a 0 duration timeout",
        ));
    }
    Ok(())
}

fn read_shared(
    shared: &SocketShared,
    waker: &Waker,
    tunnel_alive: &AtomicBool,
    buf: &mut [u8],
) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let mut io = shared.state.lock();
    let deadline = io.read_timeout.and_then(|d| Instant::now().checked_add(d));
    loop {
        if io.local_shutdown_read {
            return Ok(0);
        }
        if !io.rx_buf.is_empty() {
            let n = buf.len().min(io.rx_buf.len());
            for slot in &mut buf[..n] {
                *slot = io.rx_buf.pop_front().expect("checked non-empty");
            }
            drop(io);
            let _ = waker.wake();
            return Ok(n);
        }
        if io.remote_closed || io.local_closed {
            return Ok(0);
        }
        if io.reset {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "TCP connection reset by peer",
            ));
        }
        if !tunnel_alive.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "WireGuard tunnel closed",
            ));
        }
        if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "read timed out"));
            }
            let _ = shared.notify.wait_for(&mut io, dl - now);
        } else {
            shared.notify.wait(&mut io);
        }
    }
}

fn write_shared(
    shared: &SocketShared,
    waker: &Waker,
    tunnel_alive: &AtomicBool,
    buf: &[u8],
) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let mut io = shared.state.lock();
    let deadline = io.write_timeout.and_then(|d| Instant::now().checked_add(d));
    loop {
        if io.local_shutdown_write || io.local_closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "write half closed",
            ));
        }
        if io.reset || io.write_reset {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "TCP connection reset by peer",
            ));
        }
        if !tunnel_alive.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "WireGuard tunnel closed",
            ));
        }
        let avail = TCP_BUFFER_SIZE.saturating_sub(io.tx_buf.len());
        if avail > 0 {
            let n = buf.len().min(avail);
            io.tx_buf.extend(&buf[..n]);
            drop(io);
            let _ = waker.wake();
            return Ok(n);
        }
        if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "write timed out"));
            }
            let _ = shared.notify.wait_for(&mut io, dl - now);
        } else {
            shared.notify.wait(&mut io);
        }
    }
}

fn flush_shared(shared: &SocketShared, waker: &Waker, tunnel_alive: &AtomicBool) -> io::Result<()> {
    let _ = waker.wake();
    let mut io = shared.state.lock();
    let deadline = io.write_timeout.and_then(|d| Instant::now().checked_add(d));
    loop {
        if io.tx_buf.is_empty() {
            return Ok(());
        }
        if io.reset || io.write_reset {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "TCP connection reset by peer",
            ));
        }
        if io.local_closed || !tunnel_alive.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TCP stream closed before flush completed",
            ));
        }
        if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "flush timed out"));
            }
            let _ = shared.notify.wait_for(&mut io, dl - now);
        } else {
            shared.notify.wait(&mut io);
        }
    }
}

struct ActiveSocket {
    handle: SocketHandle,
    shared: Arc<SocketShared>,
    local_port: u16,
    linger_deadline: Option<Instant>,
    aborted: bool,
    abort_polls: u8,
}

#[allow(clippy::too_many_arguments)]
fn run_driver(
    config: DriverConfig,
    mut tunn: Tunn,
    mut poll: Poll,
    mut udp_socket: MioUdpSocket,
    mut peer_addr: SocketAddr,
    inbox: Arc<DriverInbox>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    if let Err(err) = poll
        .registry()
        .register(&mut udp_socket, UDP_TOKEN, Interest::READABLE)
    {
        log::error!("thurm-wg failed to register UDP socket with mio Poll: {err}");
        shutdown_cleanup(&inbox, &[], &alive);
        return;
    }

    let mut device = WgDevice::new(config.mtu);
    let mut iface_cfg = IfaceConfig::new(HardwareAddress::Ip);
    iface_cfg.random_seed = rand::random();

    let start = Instant::now();
    let mut iface = Interface::new(iface_cfg, &mut device, SmolInstant::from_millis(0));
    let mut has_v4 = false;
    let mut has_v6 = false;
    iface.update_ip_addrs(|addrs| {
        for cidr in &config.addresses {
            if addrs.push(cidr.to_smoltcp_cidr()).is_ok() {
                match cidr.addr {
                    IpAddr::V4(_) => has_v4 = true,
                    IpAddr::V6(_) => has_v6 = true,
                }
            } else {
                log::warn!("thurm-wg exceeded smoltcp max interface addresses; truncating");
                break;
            }
        }
    });
    if has_v4 {
        let _ = iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::UNSPECIFIED);
    }
    if has_v6 {
        let _ = iface
            .routes_mut()
            .add_default_ipv6_route(Ipv6Address::UNSPECIFIED);
    }

    let mut sockets = SocketSet::new(vec![]);
    let mut active_sockets: Vec<ActiveSocket> = Vec::new();
    let mut next_ephemeral_port: u16 = 49152 + (rand::random::<u16>() % 16384);
    let mut udp_rx_buf = [0u8; WG_BUFFER_SIZE];
    let mut wg_out = [0u8; WG_BUFFER_SIZE];
    let mut events = Events::with_capacity(64);
    let mut next_wg_timer = Instant::now() + TIMER_TICK_INTERVAL;

    // Proactively initiate the WireGuard Noise handshake on startup.
    if let TunnResult::WriteToNetwork(pkt) = tunn.format_handshake_initiation(&mut wg_out, false) {
        send_udp_packet(&udp_socket, pkt, peer_addr);
    }

    while !shutdown.load(Ordering::Acquire) {
        // 1. Accept pending Dial/Listen commands.
        process_commands(
            &inbox,
            &config,
            &mut iface,
            &mut sockets,
            &mut active_sockets,
            &mut next_ephemeral_port,
        );

        // 2. Drain inbound UDP datagrams through boringtun.
        let udp_hit_cap = drain_udp_rx(
            &udp_socket,
            &mut tunn,
            &config,
            &mut peer_addr,
            &mut device,
            &mut udp_rx_buf,
            &mut wg_out,
        );

        // 3. Push app TX buffers into smoltcp and poll interface <-> WireGuard egress.
        let mut poll_converged = false;
        for _ in 0..MAX_POLL_LOOPS {
            let mut app_tx_pushed = false;
            pump_sockets(&mut sockets, &mut active_sockets, &mut app_tx_pushed);

            let now_ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
            let smol_now = SmolInstant::from_millis(now_ms);
            let poll_res = iface.poll(smol_now, &mut device, &mut sockets);

            let mut post_poll_changed = false;
            pump_sockets(&mut sockets, &mut active_sockets, &mut post_poll_changed);
            let tx_flushed = flush_wg_tx(
                &mut device,
                &mut tunn,
                &config,
                &udp_socket,
                peer_addr,
                &mut wg_out,
            );

            if !app_tx_pushed
                && !post_poll_changed
                && !tx_flushed
                && !device.has_rx()
                && !device.has_tx()
                && matches!(poll_res, smoltcp::iface::PollResult::None)
            {
                poll_converged = true;
                break;
            }
        }

        // 4. Reap closed / lingered sockets (and flush any abort RST immediately).
        let abort_emitted = reap_sockets(&mut sockets, &mut active_sockets);

        // 5. Run boringtun timers periodically.
        let now = Instant::now();
        if now >= next_wg_timer {
            match tunn.update_timers(&mut wg_out) {
                TunnResult::WriteToNetwork(pkt) => {
                    send_udp_packet(&udp_socket, pkt, peer_addr);
                }
                TunnResult::Err(err) => {
                    log::debug!("thurm-wg timer error: {err:?}");
                }
                _ => {}
            }
            next_wg_timer = now + TIMER_TICK_INTERVAL;
        }

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        // 6. Compute poll wait without busy spinning or missing edge-triggered data.
        let now_ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
        let smol_now = SmolInstant::from_millis(now_ms);
        let wg_wait = next_wg_timer.saturating_duration_since(Instant::now());
        let wait = if udp_hit_cap
            || !poll_converged
            || abort_emitted
            || device.has_rx()
            || device.has_tx()
        {
            Duration::ZERO
        } else if let Some(smol_delay) = iface.poll_delay(smol_now, &sockets) {
            Duration::from_millis(smol_delay.total_millis()).min(wg_wait)
        } else {
            wg_wait
        };

        if let Err(err) = poll.poll(&mut events, Some(wait))
            && err.kind() != io::ErrorKind::Interrupted
        {
            log::error!("thurm-wg poll error: {err}");
            break;
        }
    }

    for entry in &active_sockets {
        sockets.get_mut::<TcpSocket>(entry.handle).abort();
    }
    shutdown_cleanup(&inbox, &active_sockets, &alive);
}

fn fail_queued_commands(inbox: &DriverInbox) {
    let mut cmds = inbox.commands.lock();
    while let Some(cmd) = cmds.pop_front() {
        let shared = match cmd {
            Command::Dial { shared, .. } => shared,
            #[cfg(any(test, feature = "testing"))]
            Command::Listen { shared, .. } => shared,
        };
        let wakers = {
            let mut io = shared.state.lock();
            io.connect_status = ConnectStatus::Failed(ConnectFailure::TunnelClosed);
            io.reset = true;
            io.write_reset = true;
            take_wakers(&mut io)
        };
        shared.notify_waiters(wakers);
    }
}

fn shutdown_cleanup(inbox: &DriverInbox, active: &[ActiveSocket], alive: &AtomicBool) {
    fail_queued_commands(inbox);
    for entry in active {
        let wakers = {
            let mut io = entry.shared.state.lock();
            if io.connect_status == ConnectStatus::Pending {
                io.connect_status = ConnectStatus::Failed(ConnectFailure::TunnelClosed);
            }
            if !io.remote_closed {
                io.reset = true;
            }
            io.write_reset = true;
            take_wakers(&mut io)
        };
        entry.shared.notify_waiters(wakers);
    }
    alive.store(false, Ordering::Release);
    // Re-drain commands that slipped into `inbox` before `alive` became false so callers fail
    // immediately with `TunnelClosed` instead of waiting for their connect timeout.
    fail_queued_commands(inbox);
    for entry in active {
        let wakers = {
            let mut io = entry.shared.state.lock();
            take_wakers(&mut io)
        };
        entry.shared.notify_waiters(wakers);
    }
}

fn process_commands(
    inbox: &DriverInbox,
    config: &DriverConfig,
    iface: &mut Interface,
    sockets: &mut SocketSet<'_>,
    active_sockets: &mut Vec<ActiveSocket>,
    next_ephemeral_port: &mut u16,
) {
    loop {
        let cmd = {
            let mut q = inbox.commands.lock();
            q.pop_front()
        };
        let Some(cmd) = cmd else {
            break;
        };

        let is_cancelled = match &cmd {
            Command::Dial { shared, .. } => shared.state.lock().local_closed,
            #[cfg(any(test, feature = "testing"))]
            Command::Listen { shared, .. } => shared.state.lock().local_closed,
        };
        if is_cancelled {
            continue;
        }

        if active_sockets.len() >= MAX_SOCKETS {
            let shared = match cmd {
                Command::Dial { shared, .. } => shared,
                #[cfg(any(test, feature = "testing"))]
                Command::Listen { shared, .. } => shared,
            };
            let wakers = {
                let mut io = shared.state.lock();
                io.connect_status = ConnectStatus::Failed(ConnectFailure::TooManySockets);
                io.local_closed = true;
                take_wakers(&mut io)
            };
            shared.notify_waiters(wakers);
            continue;
        }

        match cmd {
            Command::Dial { addr, shared } => {
                let Some(local_ip) = config.select_local_ip(addr.ip()) else {
                    let wakers = {
                        let mut io = shared.state.lock();
                        io.connect_status = ConnectStatus::Failed(ConnectFailure::Protocol);
                        io.local_closed = true;
                        take_wakers(&mut io)
                    };
                    shared.notify_waiters(wakers);
                    continue;
                };
                let Some(local_port) = alloc_ephemeral_port(active_sockets, next_ephemeral_port)
                else {
                    let wakers = {
                        let mut io = shared.state.lock();
                        io.connect_status = ConnectStatus::Failed(ConnectFailure::TooManySockets);
                        io.local_closed = true;
                        take_wakers(&mut io)
                    };
                    shared.notify_waiters(wakers);
                    continue;
                };

                let mut tcp = new_tcp_socket();

                let local_ep = IpEndpoint::new(to_smol_ip(local_ip), local_port);
                let remote_ep = IpEndpoint::new(to_smol_ip(addr.ip()), addr.port());
                if let Err(err) = tcp.connect(iface.context(), remote_ep, local_ep) {
                    log::debug!("thurm-wg smoltcp connect error: {err:?}");
                    let wakers = {
                        let mut io = shared.state.lock();
                        io.connect_status = ConnectStatus::Failed(ConnectFailure::Protocol);
                        io.local_closed = true;
                        take_wakers(&mut io)
                    };
                    shared.notify_waiters(wakers);
                    continue;
                }

                shared.state.lock().local_addr = Some(SocketAddr::new(local_ip, local_port));
                let handle = sockets.add(tcp);
                active_sockets.push(ActiveSocket {
                    handle,
                    shared,
                    local_port,
                    linger_deadline: None,
                    aborted: false,
                    abort_polls: 0,
                });
            }
            #[cfg(any(test, feature = "testing"))]
            Command::Listen { port, shared } => {
                let mut tcp = new_tcp_socket();
                if let Err(err) = tcp.listen(port) {
                    log::debug!("thurm-wg smoltcp listen error: {err:?}");
                    let wakers = {
                        let mut io = shared.state.lock();
                        io.connect_status = ConnectStatus::Failed(ConnectFailure::Protocol);
                        io.local_closed = true;
                        take_wakers(&mut io)
                    };
                    shared.notify_waiters(wakers);
                    continue;
                }
                let handle = sockets.add(tcp);
                active_sockets.push(ActiveSocket {
                    handle,
                    shared: Arc::clone(&shared),
                    local_port: port,
                    linger_deadline: None,
                    aborted: false,
                    abort_polls: 0,
                });
                let wakers = {
                    let mut io = shared.state.lock();
                    io.listener_bound = true;
                    take_wakers(&mut io)
                };
                shared.notify_waiters(wakers);
            }
        }
    }
}

fn new_tcp_socket() -> TcpSocket<'static> {
    let mut tcp = TcpSocket::new(
        TcpSocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
        TcpSocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
    );
    tcp.set_nagle_enabled(false);
    tcp.set_congestion_control(CongestionControl::Cubic);
    tcp.set_timeout(Some(SmolDuration::from_secs(TCP_SOCKET_TIMEOUT_SECS)));
    tcp
}

fn drain_udp_rx(
    udp_socket: &MioUdpSocket,
    tunn: &mut Tunn,
    config: &DriverConfig,
    peer_addr: &mut SocketAddr,
    device: &mut WgDevice,
    udp_rx_buf: &mut [u8],
    wg_out: &mut [u8],
) -> bool {
    for _ in 0..MAX_UDP_RX_PER_POLL {
        let (n, src_addr) = loop {
            match udp_socket.recv_from(udp_rx_buf) {
                Ok(pair) => break pair,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return false,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    log::debug!("thurm-wg UDP recv_from error: {err}");
                    return false;
                }
            }
        };
        if n == 0 {
            continue;
        }

        let datagram = &udp_rx_buf[..n];
        let incoming_type = datagram
            .get(..4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes);

        match tunn.decapsulate(Some(src_addr.ip()), datagram, wg_out) {
            TunnResult::WriteToNetwork(pkt) => {
                let out_type = pkt
                    .get(..4)
                    .and_then(|b| b.try_into().ok())
                    .map(u32::from_le_bytes);
                if out_type == Some(WG_MSG_COOKIE_REPLY) {
                    // Stateless rate-limiter challenge: reply to src_addr only, do not roam
                    // peer_addr and do not flush queued packets.
                    send_udp_packet(udp_socket, pkt, src_addr);
                } else {
                    if matches!(out_type, Some(WG_MSG_HANDSHAKE_RESP | WG_MSG_DATA)) {
                        *peer_addr = src_addr;
                    }
                    send_udp_packet(udp_socket, pkt, *peer_addr);
                    if out_type == Some(WG_MSG_DATA) {
                        drain_queued_wg(tunn, udp_socket, *peer_addr, wg_out);
                    }
                }
            }
            TunnResult::WriteToTunnelV4(ip_pkt, src_ip) => {
                *peer_addr = src_addr;
                let boringtun_src = IpAddr::V4(src_ip);
                match validate_inbound_ip_packet(ip_pkt, true) {
                    Some(hdr_src)
                        if hdr_src == boringtun_src && config.matches_allowed_ips(hdr_src) =>
                    {
                        let _ = device.push_rx(ip_pkt.to_vec());
                    }
                    _ => {
                        log::warn!(
                            "thurm-wg dropped invalid/disallowed inbound IPv4 packet from {boringtun_src}"
                        );
                    }
                }
                drain_queued_wg(tunn, udp_socket, *peer_addr, wg_out);
            }
            TunnResult::WriteToTunnelV6(ip_pkt, src_ip) => {
                *peer_addr = src_addr;
                let boringtun_src = IpAddr::V6(src_ip);
                match validate_inbound_ip_packet(ip_pkt, false) {
                    Some(hdr_src)
                        if hdr_src == boringtun_src && config.matches_allowed_ips(hdr_src) =>
                    {
                        let _ = device.push_rx(ip_pkt.to_vec());
                    }
                    _ => {
                        log::warn!(
                            "thurm-wg dropped invalid/disallowed inbound IPv6 packet from {boringtun_src}"
                        );
                    }
                }
                drain_queued_wg(tunn, udp_socket, *peer_addr, wg_out);
            }
            TunnResult::Done => {
                if incoming_type == Some(WG_MSG_DATA) {
                    // Authenticated empty WireGuard keepalive packet.
                    *peer_addr = src_addr;
                    drain_queued_wg(tunn, udp_socket, *peer_addr, wg_out);
                }
            }
            TunnResult::Err(err) => {
                log::trace!("thurm-wg decapsulate error from {src_addr}: {err:?}");
            }
        }
    }
    true
}

pub(crate) fn validate_inbound_ip_packet(ip_pkt: &[u8], expected_v4: bool) -> Option<IpAddr> {
    if expected_v4 {
        if ip_pkt.len() < 20 || (ip_pkt[0] >> 4) != 4 {
            return None;
        }
        let ihl = usize::from(ip_pkt[0] & 0x0f) * 4;
        if ihl < 20 || ihl > ip_pkt.len() {
            return None;
        }
        let total_len = usize::from(u16::from_be_bytes([ip_pkt[2], ip_pkt[3]]));
        if total_len < ihl || total_len > ip_pkt.len() {
            return None;
        }
        Some(IpAddr::V4(Ipv4Addr::new(
            ip_pkt[12], ip_pkt[13], ip_pkt[14], ip_pkt[15],
        )))
    } else {
        if ip_pkt.len() < 40 || (ip_pkt[0] >> 4) != 6 {
            return None;
        }
        let payload_len = usize::from(u16::from_be_bytes([ip_pkt[4], ip_pkt[5]]));
        if 40usize.checked_add(payload_len) != Some(ip_pkt.len()) {
            return None;
        }
        let src_bytes: [u8; 16] = ip_pkt[8..24].try_into().ok()?;
        Some(IpAddr::V6(Ipv6Addr::from(src_bytes)))
    }
}

fn drain_queued_wg(
    tunn: &mut Tunn,
    udp_socket: &MioUdpSocket,
    peer_addr: SocketAddr,
    wg_out: &mut [u8],
) {
    for _ in 0..MAX_ENCAPSULATE_DRAIN {
        match tunn.decapsulate(None, &[], wg_out) {
            TunnResult::WriteToNetwork(pkt) => {
                send_udp_packet(udp_socket, pkt, peer_addr);
            }
            _ => break,
        }
    }
}

fn flush_wg_tx(
    device: &mut WgDevice,
    tunn: &mut Tunn,
    config: &DriverConfig,
    udp_socket: &MioUdpSocket,
    peer_addr: SocketAddr,
    wg_out: &mut [u8],
) -> bool {
    let mut any = false;
    while let Some(ip_pkt) = device.pop_tx() {
        let Some(dst_ip) = Tunn::dst_address(&ip_pkt) else {
            continue;
        };
        if !config.matches_allowed_ips(dst_ip) {
            log::warn!("thurm-wg dropped outbound packet to disallowed {dst_ip}");
            continue;
        }
        any = true;
        match tunn.encapsulate(&ip_pkt, wg_out) {
            TunnResult::WriteToNetwork(pkt) => {
                send_udp_packet(udp_socket, pkt, peer_addr);
            }
            TunnResult::Done => {}
            TunnResult::Err(err) => {
                log::debug!("thurm-wg encapsulate error: {err:?}");
            }
            _ => {}
        }
    }
    any
}

fn pump_sockets(
    sockets: &mut SocketSet<'_>,
    active_sockets: &mut [ActiveSocket],
    did_work: &mut bool,
) {
    for entry in active_sockets.iter_mut() {
        let sock = sockets.get_mut::<TcpSocket>(entry.handle);
        let state = sock.state();
        let mut notify = false;

        let mut io = entry.shared.state.lock();

        if io.connect_status == ConnectStatus::Pending {
            match state {
                TcpState::Established | TcpState::CloseWait => {
                    io.connect_status = ConnectStatus::Connected;
                    io.was_connected = true;
                    if matches!(state, TcpState::CloseWait) {
                        io.peer_fin_seen = true;
                    }
                    if let Some(ep) = sock.remote_endpoint() {
                        io.peer_addr = Some(from_smol_ep(ep));
                    }
                    if let Some(ep) = sock.local_endpoint() {
                        io.local_addr = Some(from_smol_ep(ep));
                    }
                    notify = true;
                }
                TcpState::Closed | TcpState::TimeWait => {
                    io.connect_status = ConnectStatus::Failed(ConnectFailure::Reset);
                    io.reset = true;
                    io.write_reset = true;
                    io.local_closed = true;
                    notify = true;
                }
                _ => {}
            }
        }

        if io.local_shutdown_read {
            while sock.can_recv() {
                let _ = sock.recv(|data| (data.len(), ()));
            }
        } else {
            while sock.can_recv() {
                let space = TCP_BUFFER_SIZE.saturating_sub(io.rx_buf.len());
                if space == 0 {
                    break;
                }
                let received = sock
                    .recv(|data| {
                        let take = data.len().min(space);
                        io.rx_buf.extend(&data[..take]);
                        (take, take)
                    })
                    .unwrap_or(0);
                if received == 0 {
                    break;
                }
                notify = true;
                *did_work = true;
            }
        }

        while sock.can_send() && !io.tx_buf.is_empty() {
            let (front, back) = io.tx_buf.as_slices();
            let slice = if !front.is_empty() { front } else { back };
            let sent = sock.send_slice(slice).unwrap_or(0);
            if sent == 0 {
                break;
            }
            io.tx_buf.drain(..sent);
            notify = true;
            *did_work = true;
        }

        if io.local_closed
            && matches!(
                state,
                TcpState::Listen | TcpState::SynSent | TcpState::SynReceived
            )
        {
            sock.abort();
            entry.aborted = true;
            *did_work = true;
        } else if (io.local_shutdown_write || io.local_closed)
            && io.tx_buf.is_empty()
            && matches!(state, TcpState::Established | TcpState::CloseWait)
        {
            sock.close();
            *did_work = true;
        }

        if matches!(
            state,
            TcpState::CloseWait | TcpState::Closing | TcpState::LastAck | TcpState::TimeWait
        ) {
            io.peer_fin_seen = true;
        }

        if io.was_connected && !sock.may_recv() && !io.remote_closed && io.peer_fin_seen {
            io.remote_closed = true;
            notify = true;
        }

        if io.was_connected && state == TcpState::Closed {
            if !io.remote_closed && !sock.may_recv() {
                if io.peer_fin_seen {
                    io.remote_closed = true;
                } else {
                    io.reset = true;
                }
                notify = true;
            }
            if (!io.local_shutdown_write || !io.tx_buf.is_empty()) && !io.write_reset {
                io.write_reset = true;
                notify = true;
            }
        }

        if io.local_closed && entry.linger_deadline.is_none() {
            entry.linger_deadline = Some(Instant::now() + SOCKET_LINGER_TIMEOUT);
        }

        let wakers = if notify {
            take_wakers(&mut io)
        } else {
            [None, None, None]
        };
        drop(io);
        if notify {
            entry.shared.notify_waiters(wakers);
        }
    }
}

fn reap_sockets(sockets: &mut SocketSet<'_>, active_sockets: &mut Vec<ActiveSocket>) -> bool {
    let now = Instant::now();
    let mut emitted_abort = false;
    let mut i = 0;
    while i < active_sockets.len() {
        let remove = {
            let entry = &mut active_sockets[i];
            let sock = sockets.get_mut::<TcpSocket>(entry.handle);
            let should_reap = {
                let io = entry.shared.state.lock();
                io.local_closed || matches!(io.connect_status, ConnectStatus::Failed(_))
            };
            if should_reap {
                // Check `entry.aborted` before `!sock.is_open()` because `sock.abort()`
                // immediately transitions smoltcp state to `Closed` while the RST packet
                // still awaits dispatch on the next `iface.poll` + `flush_wg_tx`.
                if entry.aborted {
                    if sock.remote_endpoint().is_none() || entry.abort_polls >= MAX_ABORT_POLLS {
                        true
                    } else {
                        entry.abort_polls += 1;
                        emitted_abort = true;
                        false
                    }
                } else if !sock.is_open() {
                    true
                } else if entry.linger_deadline.is_some_and(|dl| now >= dl) {
                    sock.abort();
                    entry.aborted = true;
                    emitted_abort = true;
                    false
                } else {
                    false
                }
            } else {
                false
            }
        };

        if remove {
            let entry = active_sockets.swap_remove(i);
            sockets.remove(entry.handle);
        } else {
            i += 1;
        }
    }
    emitted_abort
}

fn send_udp_packet(udp_socket: &MioUdpSocket, pkt: &[u8], peer_addr: SocketAddr) {
    if let Err(err) = udp_socket.send_to(pkt, peer_addr)
        && err.kind() != io::ErrorKind::WouldBlock
    {
        log::debug!("thurm-wg UDP send_to {peer_addr} error: {err}");
    }
}

fn resolve_endpoint(endpoint: &WgEndpoint) -> Result<Vec<SocketAddr>, WgError> {
    match endpoint {
        WgEndpoint::Ip(addr) => {
            let normalized = normalize_socket_addr(*addr);
            if is_disallowed_special_ip(normalized.ip()) {
                return Err(WgError::Config(format!(
                    "Endpoint IP {} cannot be unspecified, multicast, or broadcast",
                    addr.ip()
                )));
            }
            Ok(vec![normalized])
        }
        WgEndpoint::Host { host, port } => {
            let mut addrs = Vec::new();
            let resolved = (host.as_str(), *port)
                .to_socket_addrs()
                .map_err(|e| WgError::ResolveFailed(format!("{host}:{port}: {e}")))?;
            for raw in resolved {
                let normalized = normalize_socket_addr(raw);
                if !is_disallowed_special_ip(normalized.ip()) && !addrs.contains(&normalized) {
                    addrs.push(normalized);
                }
            }
            if addrs.is_empty() {
                return Err(WgError::ResolveFailed(format!(
                    "{host}:{port} resolved to no usable addresses"
                )));
            }
            Ok(addrs)
        }
    }
}

fn bind_udp_for_candidates(
    candidates: &[SocketAddr],
) -> Result<(StdUdpSocket, SocketAddr), WgError> {
    let mut last_err = None;
    for &peer in candidates {
        let bind_addr: SocketAddr = match peer {
            SocketAddr::V4(v4) if v4.ip().is_loopback() => {
                "127.0.0.1:0".parse().expect("valid IPv4 loopback bind")
            }
            SocketAddr::V4(_) => "0.0.0.0:0".parse().expect("valid IPv4 bind"),
            SocketAddr::V6(v6) if v6.ip().is_loopback() => {
                "[::1]:0".parse().expect("valid IPv6 loopback bind")
            }
            SocketAddr::V6(_) => "[::]:0".parse().expect("valid IPv6 bind"),
        };
        let probe = match StdUdpSocket::bind(bind_addr) {
            Ok(s) => s,
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        if let Err(err) = probe.connect(peer) {
            last_err = Some(err);
            continue;
        }
        drop(probe);
        match StdUdpSocket::bind(bind_addr) {
            Ok(sock) => return Ok((sock, peer)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(WgError::Io(last_err.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "no endpoint candidates")
    })))
}

fn alloc_ephemeral_port(
    active_sockets: &[ActiveSocket],
    next_ephemeral_port: &mut u16,
) -> Option<u16> {
    for _ in 0..16384 {
        let port = *next_ephemeral_port;
        *next_ephemeral_port = if port == u16::MAX { 49152 } else { port + 1 };
        if !active_sockets.iter().any(|s| s.local_port == port) {
            return Some(port);
        }
    }
    None
}

fn to_smol_ip(ip: IpAddr) -> IpAddress {
    match ip {
        IpAddr::V4(v4) => IpAddress::Ipv4(v4),
        IpAddr::V6(v6) => IpAddress::Ipv6(v6),
    }
}

fn from_smol_ep(ep: IpEndpoint) -> SocketAddr {
    let ip = match ep.addr {
        IpAddress::Ipv4(v4) => IpAddr::V4(v4),
        IpAddress::Ipv6(v6) => IpAddr::V6(v6),
    };
    SocketAddr::new(ip, ep.port)
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;
    use crate::config::{IpCidr, SecretKey, WgConfig, WgEndpoint, WgPeerConfig};

    /// Create a connected loopback pair of in-process [`WgTunnel`]s:
    /// `peer_a` (`10.66.66.2/24`) <-> `peer_b` (`10.66.66.1/24`).
    pub fn make_peer_pair(mtu: u16) -> (WgTunnel, WgTunnel) {
        let key_a = SecretKey::generate();
        let pub_a = key_a.public_key();
        let key_b = SecretKey::generate();
        let pub_b = key_b.public_key();
        let psk = SecretKey::generate();

        // Start Peer B first so we know its ephemeral loopback UDP port.
        // Peer B learns Peer A's actual UDP port on the authenticated Noise handshake.
        let cfg_b = WgConfig {
            private_key: key_b,
            addresses: vec!["10.66.66.1/24".parse::<IpCidr>().unwrap()],
            mtu,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: pub_a,
                preshared_key: Some(psk.clone()),
                endpoint: WgEndpoint::Ip("127.0.0.1:1".parse().unwrap()),
                allowed_ips: vec!["10.66.66.2/32".parse::<IpCidr>().unwrap()],
                persistent_keepalive: None,
            },
        };
        let peer_b = WgTunnel::connect(cfg_b).expect("connect peer B");
        let b_udp = peer_b.local_udp_addr();

        let cfg_a = WgConfig {
            private_key: key_a,
            addresses: vec!["10.66.66.2/24".parse::<IpCidr>().unwrap()],
            mtu,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: pub_b,
                preshared_key: Some(psk),
                endpoint: WgEndpoint::Ip(b_udp),
                allowed_ips: vec!["10.66.66.1/32".parse::<IpCidr>().unwrap()],
                persistent_keepalive: None,
            },
        };
        let peer_a = WgTunnel::connect(cfg_a).expect("connect peer A");
        (peer_a, peer_b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{SecretKey, WgConfig, WgEndpoint, WgPeerConfig};
    use std::sync::mpsc;

    fn make_peer_pair(mtu: u16) -> (WgTunnel, WgTunnel) {
        testing::make_peer_pair(mtu)
    }

    #[test]
    fn loopback_handshake_and_bidirectional_multi_kb_transfer() {
        let (peer_a, peer_b) = make_peer_pair(1280);
        let listener = peer_b.bind_listener(2222).expect("bind listener");

        let payload_len = 128 * 1024 + 321; // > MTU (1280) and > TCP_BUFFER_SIZE (64 KiB)
        let a_to_b: Vec<u8> = (0..payload_len)
            .map(|i| ((i * 31 + 7) & 0xff) as u8)
            .collect();
        let b_to_a: Vec<u8> = (0..payload_len)
            .map(|i| ((i * 17 + 93) & 0xff) as u8)
            .collect();

        let b_expected_rx = a_to_b.clone();
        let b_send = b_to_a.clone();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let server_handle = thread::spawn(move || {
            let stream = listener
                .accept(Duration::from_secs(5))
                .expect("peer B accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();

            let (mut reader, mut writer) = stream.into_split();
            let write_thread = thread::spawn(move || {
                writer.write_all(&b_send).expect("peer B write_all");
                writer.flush().expect("peer B flush");
                writer.shutdown().expect("peer B shutdown write");
            });

            let mut received = Vec::with_capacity(b_expected_rx.len());
            reader
                .read_to_end(&mut received)
                .expect("peer B read_to_end");
            write_thread.join().expect("peer B writer join");
            assert_eq!(received.len(), b_expected_rx.len());
            assert_eq!(received, b_expected_rx);
            // Keep peer_b alive until peer_a finishes reading all data + EOF.
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
            drop(peer_b);
        });

        let stream_a = peer_a
            .dial_tcp("10.66.66.1:2222".parse().unwrap(), Duration::from_secs(5))
            .expect("peer A dial");
        assert_eq!(
            stream_a.peer_addr().unwrap(),
            "10.66.66.1:2222".parse::<SocketAddr>().unwrap()
        );
        stream_a
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream_a
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let (mut reader_a, mut writer_a) = stream_a.into_split();
        let write_thread_a = thread::spawn(move || {
            writer_a.write_all(&a_to_b).expect("peer A write_all");
            writer_a.flush().expect("peer A flush");
            writer_a.shutdown().expect("peer A shutdown write");
        });

        let mut received_a = Vec::with_capacity(b_to_a.len());
        reader_a
            .read_to_end(&mut received_a)
            .expect("peer A read_to_end");
        write_thread_a.join().expect("peer A writer join");
        assert_eq!(received_a.len(), b_to_a.len());
        assert_eq!(received_a, b_to_a);

        let _ = done_tx.send(());
        server_handle.join().expect("peer B join");
        drop(peer_a);
    }

    #[test]
    fn dial_tcp_rejects_disallowed_ip_fail_closed() {
        let (peer_a, _peer_b) = make_peer_pair(1280);

        for disallowed in [
            "8.8.8.8:443",
            "[fd00:66::1]:443",
            "0.0.0.0:443",
            "224.0.0.1:443",
            "255.255.255.255:443",
            "[::ffff:255.255.255.255]:443",
        ] {
            let err = peer_a
                .dial_tcp(disallowed.parse().unwrap(), Duration::from_secs(1))
                .err()
                .unwrap_or_else(|| panic!("must reject {disallowed}"));
            assert!(
                matches!(err, WgError::AddressNotAllowed(_)),
                "{disallowed}: {err:?}"
            );
        }
    }

    #[test]
    fn dial_closed_port_does_not_leak_socket_slots() {
        let (peer_a, peer_b) = make_peer_pair(1280);

        // Dialing a closed port triggers TCP RST (ConnectFailure::Reset) and must reap slots.
        for _ in 0..(MAX_SOCKETS + 5) {
            let err = peer_a
                .dial_tcp("10.66.66.1:29999".parse().unwrap(), Duration::from_secs(2))
                .err()
                .expect("closed port must fail");
            assert!(
                matches!(err, WgError::ConnectionReset),
                "expected ConnectionReset, got {err:?}"
            );
        }

        // Now bind a real listener and verify socket slots were not leaked.
        let listener = peer_b.bind_listener(2225).expect("bind listener");
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let mut s = listener.accept(Duration::from_secs(5)).expect("accept");
            s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(b"ok").unwrap();
            s.flush().unwrap();
            s.shutdown(Shutdown::Both).unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
            drop(s);
            drop(peer_b);
        });

        let mut client = peer_a
            .dial_tcp("10.66.66.1:2225".parse().unwrap(), Duration::from_secs(5))
            .expect("dial after resets must succeed");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).expect("read_exact");
        assert_eq!(&buf, b"ok");
        let _ = done_tx.send(());
        drop(client);
        server.join().unwrap();
        drop(peer_a);
    }

    #[test]
    fn try_clone_shares_socket_and_drop_tunnel_unblocks_reader_with_reset() {
        let (peer_a, peer_b) = make_peer_pair(1280);
        let listener = peer_b.bind_listener(3333).expect("bind listener");
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let b_thread = thread::spawn(move || {
            let mut s = listener.accept(Duration::from_secs(5)).expect("accept");
            s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(b"ping").unwrap();
            s.flush().unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
            drop(s);
            drop(peer_b);
        });

        let s1 = peer_a
            .dial_tcp("10.66.66.1:3333".parse().unwrap(), Duration::from_secs(5))
            .expect("dial");
        s1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut s2 = s1.try_clone().expect("try_clone");
        let mut buf = [0u8; 4];
        s2.read_exact(&mut buf)
            .expect("read_exact from cloned handle");
        assert_eq!(&buf, b"ping");

        // Block a reader thread on s2, then drop peer_a; read must unblock promptly with
        // ConnectionReset (not silent Ok(0) EOF).
        let (reading_tx, reading_rx) = mpsc::channel::<()>();
        let reader_thread = thread::spawn(move || {
            let mut extra = [0u8; 8];
            let _ = reading_tx.send(());
            s2.read(&mut extra)
        });

        reading_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(s1);
        drop(peer_a);

        let read_err = reader_thread
            .join()
            .expect("reader join")
            .expect_err("dropping tunnel must not return Ok(0) EOF");
        assert_eq!(read_err.kind(), io::ErrorKind::ConnectionReset);

        let _ = done_tx.send(());
        b_thread.join().expect("peer B join");
    }

    #[test]
    fn peer_fin_then_rst_wakes_write_with_reset_without_false_eof_reset() {
        let (peer_a, peer_b) = make_peer_pair(1280);
        let listener = peer_b.bind_listener(3334).expect("bind listener");
        let (eof_tx, eof_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let b_thread = thread::spawn(move || {
            let mut s = listener.accept(Duration::from_secs(5)).expect("accept");
            s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(b"hi").unwrap();
            s.flush().unwrap();
            s.shutdown(Shutdown::Write).unwrap();
            // Wait until peer A observes EOF, then drop s (triggers linger -> RST after 2s)
            // while keeping peer_b alive so the RST packet is transmitted over WireGuard.
            eof_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(s);
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
            drop(peer_b);
        });

        let mut client = peer_a
            .dial_tcp("10.66.66.1:3334".parse().unwrap(), Duration::from_secs(5))
            .expect("dial");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let mut rx = Vec::new();
        client
            .read_to_end(&mut rx)
            .expect("clean EOF after peer FIN");
        assert_eq!(rx, b"hi");
        eof_tx.send(()).unwrap();

        // Keep writing until peer B's linger expiry emits RST; writes must return
        // ConnectionReset rather than deadlocking.
        let chunk = [0x41u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_reset = false;
        while Instant::now() < deadline {
            match client.write(&chunk) {
                Ok(_) => thread::sleep(Duration::from_millis(50)),
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {
                    saw_reset = true;
                    break;
                }
                Err(err) => panic!("unexpected write error after peer FIN+RST: {err:?}"),
            }
        }
        assert!(
            saw_reset,
            "expected write to wake with ConnectionReset after peer RST"
        );

        let _ = done_tx.send(());
        drop(client);
        b_thread.join().unwrap();
        drop(peer_a);
    }

    #[test]
    fn connect_timeout_when_peer_unreachable() {
        // Bind and immediately drop a UDP socket to pick a dead loopback port.
        let dead_port = {
            let s = StdUdpSocket::bind("127.0.0.1:0").unwrap();
            s.local_addr().unwrap().port()
        };
        let cfg = WgConfig {
            private_key: SecretKey::generate(),
            addresses: vec!["10.66.66.2/24".parse().unwrap()],
            mtu: 1280,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: SecretKey::generate().public_key(),
                preshared_key: None,
                endpoint: WgEndpoint::Ip(SocketAddr::new("127.0.0.1".parse().unwrap(), dead_port)),
                allowed_ips: vec!["10.66.66.1/32".parse().unwrap()],
                persistent_keepalive: None,
            },
        };
        let tunnel = WgTunnel::connect(cfg).expect("connect");
        let start = Instant::now();
        let err = tunnel
            .dial_tcp("10.66.66.1:22".parse().unwrap(), Duration::from_millis(120))
            .err()
            .expect("must time out");
        assert!(matches!(err, WgError::ConnectTimeout));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn loopback_ipv6_in_tunnel_via_from_conf() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let key_a = SecretKey::generate();
        let pub_a = key_a.public_key();
        let key_b = SecretKey::generate();
        let pub_b = key_b.public_key();

        let conf_b = format!(
            "[Interface]\n\
             PrivateKey = {}\n\
             Address = fd00:66::1/64\n\
             MTU = 1280\n\
             [Peer]\n\
             PublicKey = {}\n\
             Endpoint = 127.0.0.1:1\n\
             AllowedIPs = fd00:66::2/128\n",
            BASE64.encode(key_b.as_bytes()),
            pub_a.to_base64()
        );
        let peer_b = WgTunnel::connect(WgConfig::from_conf(&conf_b).unwrap()).expect("peer B");
        let listener = peer_b.bind_listener(4444).expect("bind listener");
        let b_port = peer_b.local_udp_addr().port();

        let conf_a = format!(
            "[Interface]\n\
             PrivateKey = {}\n\
             Address = fd00:66::2/64\n\
             MTU = 1280\n\
             [Peer]\n\
             PublicKey = {}\n\
             Endpoint = 127.0.0.1:{b_port}\n\
             AllowedIPs = fd00:66::1/128\n",
            BASE64.encode(key_a.as_bytes()),
            pub_b.to_base64()
        );
        let peer_a = WgTunnel::connect(WgConfig::from_conf(&conf_a).unwrap()).expect("peer A");

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let mut s = listener.accept(Duration::from_secs(5)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut msg = [0u8; 5];
            s.read_exact(&mut msg).unwrap();
            assert_eq!(&msg, b"hello");
            s.write_all(b"world").unwrap();
            s.flush().unwrap();
            s.shutdown(Shutdown::Both).unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
            drop(s);
            drop(peer_b);
        });

        let mut client = peer_a
            .dial_tcp("[fd00:66::1]:4444".parse().unwrap(), Duration::from_secs(5))
            .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(b"hello").unwrap();
        client.flush().unwrap();
        let mut reply = [0u8; 5];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"world");
        let mut eof = [0u8; 1];
        assert_eq!(client.read(&mut eof).unwrap(), 0);

        let _ = done_tx.send(());
        drop(client);
        server.join().unwrap();
        drop(peer_a);
    }

    #[test]
    fn inbound_ip_packet_validation_rejects_malformed_headers() {
        // Valid IPv4 (20-byte header, total_len = 20, src = 10.66.66.1)
        let mut v4 = vec![0u8; 20];
        v4[0] = 0x45;
        v4[2..4].copy_from_slice(&20u16.to_be_bytes());
        v4[12..16].copy_from_slice(&[10, 66, 66, 1]);
        assert_eq!(
            validate_inbound_ip_packet(&v4, true),
            Some(IpAddr::V4(Ipv4Addr::new(10, 66, 66, 1)))
        );
        assert_eq!(validate_inbound_ip_packet(&v4, false), None);

        // IPv4 with options (ihl = 6 -> 24 bytes) and trailing padding (len = 30)
        let mut v4_opts = vec![0u8; 30];
        v4_opts[0] = 0x46;
        v4_opts[2..4].copy_from_slice(&24u16.to_be_bytes());
        v4_opts[12..16].copy_from_slice(&[10, 66, 66, 2]);
        assert_eq!(
            validate_inbound_ip_packet(&v4_opts, true),
            Some(IpAddr::V4(Ipv4Addr::new(10, 66, 66, 2)))
        );

        // IPv4 ihl = 3 (12 bytes < 20) must be rejected
        let mut bad_ihl = v4.clone();
        bad_ihl[0] = 0x43;
        assert_eq!(validate_inbound_ip_packet(&bad_ihl, true), None);

        // IPv4 ihl > packet len
        let mut huge_ihl = v4.clone();
        huge_ihl[0] = 0x4f;
        assert_eq!(validate_inbound_ip_packet(&huge_ihl, true), None);

        // IPv4 total_len < ihl
        let mut small_total = v4.clone();
        small_total[2..4].copy_from_slice(&19u16.to_be_bytes());
        assert_eq!(validate_inbound_ip_packet(&small_total, true), None);

        // IPv4 total_len > packet len
        let mut big_total = v4.clone();
        big_total[2..4].copy_from_slice(&21u16.to_be_bytes());
        assert_eq!(validate_inbound_ip_packet(&big_total, true), None);

        // Truncated IPv4
        assert_eq!(validate_inbound_ip_packet(&v4[..19], true), None);

        // Valid IPv6 (40-byte header + 4-byte payload)
        let mut v6 = vec![0u8; 44];
        v6[0] = 0x60;
        v6[4..6].copy_from_slice(&4u16.to_be_bytes());
        v6[8..24].copy_from_slice(&Ipv6Addr::new(0xfd00, 0x66, 0, 0, 0, 0, 0, 1).octets());
        assert_eq!(
            validate_inbound_ip_packet(&v6, false),
            Some(IpAddr::V6(Ipv6Addr::new(0xfd00, 0x66, 0, 0, 0, 0, 0, 1)))
        );
        assert_eq!(validate_inbound_ip_packet(&v6, true), None);

        // IPv6 payload_len mismatch (40 + 5 != 44)
        let mut bad_v6_len = v6.clone();
        bad_v6_len[4..6].copy_from_slice(&5u16.to_be_bytes());
        assert_eq!(validate_inbound_ip_packet(&bad_v6_len, false), None);

        // Truncated IPv6
        assert_eq!(validate_inbound_ip_packet(&v6[..39], false), None);
    }

    #[test]
    fn cookie_reply_does_not_hijack_peer_addr() {
        use boringtun::noise::rate_limiter::RateLimiter;

        let local_key = SecretKey::generate();
        let peer_key = SecretKey::generate();
        let local_secret = boringtun::x25519::StaticSecret::from(*local_key.as_bytes());
        let local_pub = boringtun::x25519::PublicKey::from(&local_secret);
        let peer_pub = boringtun::x25519::PublicKey::from(*peer_key.as_bytes());

        // Rate limiter with 0 handshakes/sec forces boringtun to emit COOKIE_REPLY (type 3)
        // when a handshake initiation arrives without mac2.
        let rl = Arc::new(RateLimiter::new(&local_pub, 0));
        let mut tunn = Tunn::new(local_secret, peer_pub, None, None, 1, Some(rl));

        // Build a HandshakeInit from an attacker tunnel and send it from attacker_sock.
        let mut attacker_tunn = Tunn::new(
            boringtun::x25519::StaticSecret::from(*peer_key.as_bytes()),
            local_pub,
            None,
            None,
            2,
            None,
        );
        let mut init_pkt = [0u8; 256];
        let TunnResult::WriteToNetwork(init_bytes) =
            attacker_tunn.format_handshake_initiation(&mut init_pkt, false)
        else {
            panic!("expected HandshakeInit");
        };

        let rx_std = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        rx_std.set_nonblocking(true).unwrap();
        let rx_addr = rx_std.local_addr().unwrap();
        let mut rx_mio = MioUdpSocket::from_std(rx_std);
        let mut poll = Poll::new().unwrap();
        poll.registry()
            .register(&mut rx_mio, UDP_TOKEN, Interest::READABLE)
            .unwrap();
        let mut events = Events::with_capacity(8);

        let attacker_sock = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        attacker_sock
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let attacker_addr = attacker_sock.local_addr().unwrap();
        // Send a zero-length datagram first, then HandshakeInit, so both are queued for drain_udp_rx.
        attacker_sock.send_to(&[], rx_addr).unwrap();
        attacker_sock.send_to(init_bytes, rx_addr).unwrap();

        let legit_peer: SocketAddr = "127.0.0.1:51820".parse().unwrap();
        let mut peer_addr = legit_peer;
        let driver_cfg = DriverConfig {
            addresses: vec!["10.66.66.1/24".parse().unwrap()],
            mtu: 1280,
            allowed_ips: vec!["10.66.66.2/32".parse().unwrap()],
        };
        let mut device = WgDevice::new(1280);
        let mut udp_rx_buf = [0u8; WG_BUFFER_SIZE];
        let mut wg_out = [0u8; WG_BUFFER_SIZE];

        // Poll until the loopback UDP packets are readable on rx_mio, then drain until
        // attacker_sock receives the COOKIE_REPLY (handles async loopback delivery cleanly).
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut reply = [0u8; 128];
        let (n, from) = loop {
            poll.poll(&mut events, Some(Duration::from_millis(50)))
                .unwrap();
            let hit_cap = drain_udp_rx(
                &rx_mio,
                &mut tunn,
                &driver_cfg,
                &mut peer_addr,
                &mut device,
                &mut udp_rx_buf,
                &mut wg_out,
            );
            assert!(!hit_cap);
            match attacker_sock.recv_from(&mut reply) {
                Ok(pair) => break pair,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) && Instant::now() < deadline =>
                {
                    continue;
                }
                Err(err) => panic!("expected COOKIE_REPLY on attacker_sock: {err:?}"),
            }
        };
        // Legitimate peer_addr must NOT be hijacked by COOKIE_REPLY!
        assert_eq!(peer_addr, legit_peer);
        assert_eq!(from, rx_addr);
        assert_eq!(n, 64);
        assert_eq!(u32::from_le_bytes(reply[..4].try_into().unwrap()), 3);
        let _ = attacker_addr;
    }

    #[tokio::test]
    async fn async_connect_tcp_and_bidirectional_io() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (peer_a, peer_b) = make_peer_pair(1280);
        let listener = peer_b.bind_listener(2230).expect("bind listener");

        let server = tokio::task::spawn_blocking(move || {
            let mut stream = listener.accept(Duration::from_secs(5)).expect("accept");
            let mut buf = [0u8; 11];
            std::io::Read::read_exact(&mut stream, &mut buf).unwrap();
            assert_eq!(&buf, b"hello async");
            std::io::Write::write_all(&mut stream, b"pong async").unwrap();
            std::io::Write::flush(&mut stream).unwrap();
            stream.shutdown(Shutdown::Both).unwrap();
            drop(stream);
            peer_b
        });

        let mut stream = peer_a
            .connect_tcp("10.66.66.1:2230".parse().unwrap(), Duration::from_secs(5))
            .await
            .expect("async connect_tcp");
        AsyncWriteExt::write_all(&mut stream, b"hello async")
            .await
            .unwrap();
        AsyncWriteExt::flush(&mut stream).await.unwrap();
        let mut out = Vec::new();
        AsyncReadExt::read_to_end(&mut stream, &mut out)
            .await
            .unwrap();
        assert_eq!(out, b"pong async");
        AsyncWriteExt::shutdown(&mut stream).await.unwrap();

        let _peer_b = server.await.unwrap();
        let dbg = format!("{peer_a:?}");
        assert!(!dbg.is_empty());
        assert!(dbg.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn dial_cancel_closes_socket_even_if_transitioned_to_connected() {
        let poll = mio::Poll::new().unwrap();
        let waker = Arc::new(mio::Waker::new(poll.registry(), WAKE_TOKEN).unwrap());
        let shared = Arc::new(SocketShared::new(None));
        let alive = Arc::new(AtomicBool::new(true));

        let shared_bg = Arc::clone(&shared);
        let fut = wait_for_socket_ready_async(
            Arc::clone(&shared),
            waker,
            alive,
            Duration::from_secs(5),
        );
        let mut pinned = Box::pin(fut);
        // Poll once to arm `DialCancelGuard` in Pending state.
        let noop_waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(noop_waker);
        assert!(matches!(pinned.as_mut().poll(&mut cx), TaskPoll::Pending));

        // Race: socket becomes Connected just before future is cancelled/dropped.
        shared_bg.state.lock().connect_status = ConnectStatus::Connected;
        drop(pinned);
        assert!(
            shared.state.lock().local_closed,
            "DialCancelGuard::drop must set local_closed even after ConnectStatus::Connected"
        );
    }
}
