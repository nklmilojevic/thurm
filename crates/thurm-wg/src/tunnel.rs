use crate::config::{WgConfig, WgEndpoint};
use crate::device::WgDevice;
use crate::error::WgError;
use boringtun::noise::{Tunn, TunnResult};
use mio::net::UdpSocket as MioUdpSocket;
use mio::{Events, Interest, Poll, Token, Waker};
use parking_lot::{Condvar, Mutex};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::socket::tcp::{
    Socket as TcpSocket, SocketBuffer as TcpSocketBuffer, State as TcpState,
};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpEndpoint, Ipv4Address, Ipv6Address};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, ToSocketAddrs, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Maximum number of concurrent in-tunnel TCP sockets.
pub const MAX_SOCKETS: usize = 64;

/// Per-socket RX and TX buffer capacity (bytes).
pub const TCP_BUFFER_SIZE: usize = 64 * 1024;

const WG_BUFFER_SIZE: usize = 2200;
const TIMER_TICK_INTERVAL: Duration = Duration::from_millis(250);
const SOCKET_LINGER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ENCAPSULATE_DRAIN: usize = 256;
const MAX_UDP_RX_PER_POLL: usize = 128;
const MAX_POLL_LOOPS: usize = 32;
const MAX_PENDING_COMMANDS: usize = 128;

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
    remote_closed: bool,
    reset: bool,
    local_shutdown_read: bool,
    local_shutdown_write: bool,
    reader_dropped: bool,
    writer_dropped: bool,
    local_closed: bool,
    rx_buf: VecDeque<u8>,
    tx_buf: VecDeque<u8>,
    peer_addr: Option<SocketAddr>,
    local_addr: Option<SocketAddr>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl SocketIo {
    fn new(peer_addr: Option<SocketAddr>) -> Self {
        Self {
            connect_status: ConnectStatus::Pending,
            was_connected: false,
            remote_closed: false,
            reset: false,
            local_shutdown_read: false,
            local_shutdown_write: false,
            reader_dropped: false,
            writer_dropped: false,
            local_closed: false,
            rx_buf: VecDeque::with_capacity(4096),
            tx_buf: VecDeque::with_capacity(4096),
            peer_addr,
            local_addr: None,
            read_timeout: None,
            write_timeout: None,
        }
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
}

enum Command {
    Dial {
        addr: SocketAddr,
        shared: Arc<SocketShared>,
    },
    #[cfg(test)]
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

        let driver_config = config.clone();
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

    /// Open a TCP stream through the WireGuard tunnel to `addr`.
    ///
    /// Fails closed with [`WgError::AddressNotAllowed`] if `addr.ip()` is not covered by
    /// the peer's `AllowedIPs` or lacks a matching local interface address family.
    pub fn dial_tcp(&self, addr: SocketAddr, timeout: Duration) -> Result<WgTcpStream, WgError> {
        if addr.port() == 0 {
            return Err(WgError::Config("destination port must be non-zero".into()));
        }
        if !self.config.matches_allowed_ips(addr.ip()) || !self.config.has_address_family(addr.ip())
        {
            return Err(WgError::AddressNotAllowed(addr.ip()));
        }
        if !self.alive.load(Ordering::Acquire) {
            return Err(WgError::TunnelClosed);
        }

        let shared = Arc::new(SocketShared::new(Some(addr)));
        self.inbox.push(Command::Dial {
            addr,
            shared: Arc::clone(&shared),
        })?;
        self.waker.wake()?;

        wait_for_socket_ready(shared, &self.waker, &self.alive, timeout)
    }

    /// Accept a single incoming TCP connection on `port` inside the tunnel's `smoltcp` stack.
    #[cfg(test)]
    pub(crate) fn listen_tcp(&self, port: u16, timeout: Duration) -> Result<WgTcpStream, WgError> {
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

        wait_for_socket_ready(shared, &self.waker, &self.alive, timeout)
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
            ConnectStatus::Failed(reason) => return Err(reason.into_wg_error()),
            ConnectStatus::Pending => {
                if !alive.load(Ordering::Acquire) {
                    return Err(WgError::TunnelClosed);
                }
                if let Some(dl) = deadline {
                    let now = Instant::now();
                    if now >= dl {
                        io.local_closed = true;
                        drop(io);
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
        drop(io);
        self.shared.notify.notify_all();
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
        drop(io);
        self.shared.notify.notify_all();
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
        drop(io);
        self.shared.notify.notify_all();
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
        drop(io);
        self.shared.notify.notify_all();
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
            return Ok(0);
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
        if io.reset {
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
        if io.reset {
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
}

#[allow(clippy::too_many_arguments)]
fn run_driver(
    config: WgConfig,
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
            match cidr.addr {
                IpAddr::V4(_) => has_v4 = true,
                IpAddr::V6(_) => has_v6 = true,
            }
            if addrs.push(cidr.to_smoltcp_cidr()).is_err() {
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
        drain_udp_rx(
            &udp_socket,
            &mut tunn,
            &config,
            &mut peer_addr,
            &mut device,
            &mut udp_rx_buf,
            &mut wg_out,
        );

        // 3. Push app TX buffers into smoltcp and poll interface <-> WireGuard egress.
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
                break;
            }
        }

        // 4. Reap closed / lingered sockets.
        reap_sockets(&mut sockets, &mut active_sockets);

        // 5. Run boringtun timers periodically.
        let now = Instant::now();
        if now >= next_wg_timer {
            match tunn.update_timers(&mut wg_out) {
                TunnResult::WriteToNetwork(pkt) => {
                    send_udp_packet(&udp_socket, pkt, peer_addr);
                    drain_queued_wg(&mut tunn, &udp_socket, peer_addr, &mut wg_out);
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

        // 6. Compute poll wait without busy spinning.
        let now_ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
        let smol_now = SmolInstant::from_millis(now_ms);
        let wg_wait = next_wg_timer.saturating_duration_since(Instant::now());
        let wait = if device.has_rx() || device.has_tx() {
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

fn shutdown_cleanup(inbox: &DriverInbox, active: &[ActiveSocket], alive: &AtomicBool) {
    alive.store(false, Ordering::Release);
    {
        let mut cmds = inbox.commands.lock();
        while let Some(cmd) = cmds.pop_front() {
            let shared = match cmd {
                Command::Dial { shared, .. } => shared,
                #[cfg(test)]
                Command::Listen { shared, .. } => shared,
            };
            {
                let mut io = shared.state.lock();
                io.connect_status = ConnectStatus::Failed(ConnectFailure::TunnelClosed);
                io.reset = true;
            }
            shared.notify.notify_all();
        }
    }
    for entry in active {
        {
            let mut io = entry.shared.state.lock();
            if io.connect_status == ConnectStatus::Pending {
                io.connect_status = ConnectStatus::Failed(ConnectFailure::TunnelClosed);
            }
            if !io.remote_closed {
                io.reset = true;
            }
        }
        entry.shared.notify.notify_all();
    }
}

fn process_commands(
    inbox: &DriverInbox,
    config: &WgConfig,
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

        if active_sockets.len() >= MAX_SOCKETS {
            let shared = match cmd {
                Command::Dial { shared, .. } => shared,
                #[cfg(test)]
                Command::Listen { shared, .. } => shared,
            };
            shared.state.lock().connect_status =
                ConnectStatus::Failed(ConnectFailure::TooManySockets);
            shared.notify.notify_all();
            continue;
        }

        match cmd {
            Command::Dial { addr, shared } => {
                let Some(local_ip) = select_local_ip(config, addr.ip()) else {
                    shared.state.lock().connect_status =
                        ConnectStatus::Failed(ConnectFailure::Protocol);
                    shared.notify.notify_all();
                    continue;
                };
                let Some(local_port) = alloc_ephemeral_port(active_sockets, next_ephemeral_port)
                else {
                    shared.state.lock().connect_status =
                        ConnectStatus::Failed(ConnectFailure::TooManySockets);
                    shared.notify.notify_all();
                    continue;
                };

                let mut tcp = TcpSocket::new(
                    TcpSocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
                    TcpSocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
                );
                tcp.set_nagle_enabled(false);

                let local_ep = IpEndpoint::new(to_smol_ip(local_ip), local_port);
                let remote_ep = IpEndpoint::new(to_smol_ip(addr.ip()), addr.port());
                if let Err(err) = tcp.connect(iface.context(), remote_ep, local_ep) {
                    log::debug!("thurm-wg smoltcp connect error: {err:?}");
                    shared.state.lock().connect_status =
                        ConnectStatus::Failed(ConnectFailure::Protocol);
                    shared.notify.notify_all();
                    continue;
                }

                shared.state.lock().local_addr = Some(SocketAddr::new(local_ip, local_port));
                let handle = sockets.add(tcp);
                active_sockets.push(ActiveSocket {
                    handle,
                    shared,
                    local_port,
                    linger_deadline: None,
                });
            }
            #[cfg(test)]
            Command::Listen { port, shared } => {
                let mut tcp = TcpSocket::new(
                    TcpSocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
                    TcpSocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
                );
                tcp.set_nagle_enabled(false);
                if let Err(err) = tcp.listen(port) {
                    log::debug!("thurm-wg smoltcp listen error: {err:?}");
                    shared.state.lock().connect_status =
                        ConnectStatus::Failed(ConnectFailure::Protocol);
                    shared.notify.notify_all();
                    continue;
                }
                let handle = sockets.add(tcp);
                active_sockets.push(ActiveSocket {
                    handle,
                    shared,
                    local_port: port,
                    linger_deadline: None,
                });
            }
        }
    }
}

fn drain_udp_rx(
    udp_socket: &MioUdpSocket,
    tunn: &mut Tunn,
    config: &WgConfig,
    peer_addr: &mut SocketAddr,
    device: &mut WgDevice,
    udp_rx_buf: &mut [u8],
    wg_out: &mut [u8],
) {
    for _ in 0..MAX_UDP_RX_PER_POLL {
        let (n, src_addr) = match udp_socket.recv_from(udp_rx_buf) {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => {
                log::debug!("thurm-wg UDP recv_from error: {err}");
                break;
            }
        };

        match tunn.decapsulate(Some(src_addr.ip()), &udp_rx_buf[..n], wg_out) {
            TunnResult::WriteToNetwork(pkt) => {
                *peer_addr = src_addr;
                send_udp_packet(udp_socket, pkt, *peer_addr);
                drain_queued_wg(tunn, udp_socket, *peer_addr, wg_out);
            }
            TunnResult::WriteToTunnelV4(ip_pkt, src_ip) => {
                *peer_addr = src_addr;
                let src = IpAddr::V4(src_ip);
                if config.matches_allowed_ips(src) {
                    let _ = device.push_rx(ip_pkt.to_vec());
                } else {
                    log::warn!("thurm-wg dropped inbound IPv4 packet from disallowed {src}");
                }
            }
            TunnResult::WriteToTunnelV6(ip_pkt, src_ip) => {
                *peer_addr = src_addr;
                let src = IpAddr::V6(src_ip);
                if config.matches_allowed_ips(src) {
                    let _ = device.push_rx(ip_pkt.to_vec());
                } else {
                    log::warn!("thurm-wg dropped inbound IPv6 packet from disallowed {src}");
                }
            }
            TunnResult::Done => {}
            TunnResult::Err(err) => {
                log::trace!("thurm-wg decapsulate error from {src_addr}: {err:?}");
            }
        }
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
    config: &WgConfig,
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

        if (io.local_shutdown_write || io.local_closed)
            && io.tx_buf.is_empty()
            && matches!(state, TcpState::Established | TcpState::CloseWait)
        {
            sock.close();
            *did_work = true;
        }

        if io.was_connected && !sock.may_recv() && !io.remote_closed {
            if matches!(
                state,
                TcpState::CloseWait | TcpState::Closing | TcpState::LastAck | TcpState::TimeWait
            ) {
                io.remote_closed = true;
                notify = true;
            } else if state == TcpState::Closed && !io.reset {
                io.reset = true;
                notify = true;
            }
        }

        if io.local_closed && entry.linger_deadline.is_none() {
            entry.linger_deadline = Some(Instant::now() + SOCKET_LINGER_TIMEOUT);
        }

        drop(io);
        if notify {
            entry.shared.notify.notify_all();
        }
    }
}

fn reap_sockets(sockets: &mut SocketSet<'_>, active_sockets: &mut Vec<ActiveSocket>) {
    let now = Instant::now();
    let mut i = 0;
    while i < active_sockets.len() {
        let remove = {
            let entry = &active_sockets[i];
            let sock = sockets.get_mut::<TcpSocket>(entry.handle);
            let local_closed = entry.shared.state.lock().local_closed;
            if local_closed {
                if !sock.is_open() {
                    true
                } else if entry.linger_deadline.is_some_and(|dl| now >= dl) {
                    sock.abort();
                    true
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
        WgEndpoint::Ip(addr) => Ok(vec![*addr]),
        WgEndpoint::Host { host, port } => {
            let addrs: Vec<SocketAddr> = (host.as_str(), *port)
                .to_socket_addrs()
                .map_err(|e| WgError::ResolveFailed(format!("{host}:{port}: {e}")))?
                .filter(|sa| !sa.ip().is_unspecified() && !sa.ip().is_multicast())
                .collect();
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
        match StdUdpSocket::bind(bind_addr) {
            Ok(sock) => return Ok((sock, peer)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(WgError::Io(last_err.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "no endpoint candidates")
    })))
}

fn select_local_ip(config: &WgConfig, remote: IpAddr) -> Option<IpAddr> {
    config
        .addresses
        .iter()
        .find(|c| c.addr.is_ipv4() == remote.is_ipv4())
        .map(|c| c.addr)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{IpCidr, SecretKey, WgConfig, WgEndpoint, WgPeerConfig};

    fn make_peer_pair(mtu: u16) -> (WgTunnel, WgTunnel) {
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

    #[test]
    fn loopback_handshake_and_bidirectional_multi_kb_transfer() {
        let (peer_a, peer_b) = make_peer_pair(1280);

        let payload_len = 128 * 1024 + 321; // > MTU (1280) and > TCP_BUFFER_SIZE (64 KiB)
        let a_to_b: Vec<u8> = (0..payload_len)
            .map(|i| ((i * 31 + 7) & 0xff) as u8)
            .collect();
        let b_to_a: Vec<u8> = (0..payload_len)
            .map(|i| ((i * 17 + 93) & 0xff) as u8)
            .collect();

        let b_expected_rx = a_to_b.clone();
        let b_send = b_to_a.clone();
        let server_handle = thread::spawn(move || {
            let stream = peer_b
                .listen_tcp(2222, Duration::from_secs(5))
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

        server_handle.join().expect("peer B join");
        drop(peer_a);
    }

    #[test]
    fn dial_tcp_rejects_disallowed_ip_fail_closed() {
        let (peer_a, _peer_b) = make_peer_pair(1280);

        let err = peer_a
            .dial_tcp("8.8.8.8:443".parse().unwrap(), Duration::from_secs(1))
            .err()
            .expect("must reject non-allowed IPv4");
        assert!(matches!(err, WgError::AddressNotAllowed(_)));

        let err_v6 = peer_a
            .dial_tcp("[fd00:66::1]:443".parse().unwrap(), Duration::from_secs(1))
            .err()
            .expect("must reject IPv6 without interface v6 address");
        assert!(matches!(err_v6, WgError::AddressNotAllowed(_)));
    }

    #[test]
    fn try_clone_shares_socket_and_drop_tunnel_unblocks_reader() {
        let (peer_a, peer_b) = make_peer_pair(1280);

        let b_thread = thread::spawn(move || {
            let mut s = peer_b
                .listen_tcp(3333, Duration::from_secs(5))
                .expect("accept");
            s.write_all(b"ping").unwrap();
            s.flush().unwrap();
            // Hold stream & tunnel briefly, then drop tunnel to verify reader unblocks cleanly.
            thread::sleep(Duration::from_millis(50));
            drop(s);
            drop(peer_b);
        });

        let s1 = peer_a
            .dial_tcp("10.66.66.1:3333".parse().unwrap(), Duration::from_secs(5))
            .expect("dial");
        let mut s2 = s1.try_clone().expect("try_clone");
        let mut buf = [0u8; 16];
        let n = s2.read(&mut buf).expect("read from cloned handle");
        assert_eq!(&buf[..n], b"ping");

        drop(s1);
        drop(s2);
        b_thread.join().expect("peer B join");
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

        let server = thread::spawn(move || {
            let mut s = peer_b.listen_tcp(4444, Duration::from_secs(5)).unwrap();
            let mut msg = [0u8; 5];
            s.read_exact(&mut msg).unwrap();
            assert_eq!(&msg, b"hello");
            s.write_all(b"world").unwrap();
            s.flush().unwrap();
            s.shutdown(Shutdown::Both).unwrap();
            drop(s);
            drop(peer_b);
        });

        let mut client = peer_a
            .dial_tcp("[fd00:66::1]:4444".parse().unwrap(), Duration::from_secs(5))
            .unwrap();
        client.write_all(b"hello").unwrap();
        client.flush().unwrap();
        let mut reply = [0u8; 5];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"world");

        drop(client);
        server.join().unwrap();
        drop(peer_a);
    }
}
