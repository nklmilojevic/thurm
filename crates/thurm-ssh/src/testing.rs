//! An in-process ssh server for tests: it runs exec requests with the local `sh`, runs shells
//! as a local `sh` (without a terminal), and forwards streamlocal channels to local sockets.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
use russh::keys::{HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, Msg, Session as ServerSession};
use russh::{Channel, ChannelId, MethodKind, MethodSet};

use crate::{DeviceKey, Target, public_key};

/// A device key in memory.
pub struct TestKey(SigningKey);

impl TestKey {
    pub fn new(seed: u8) -> Arc<TestKey> {
        Arc::new(TestKey(SigningKey::from_slice(&[seed; 32]).unwrap()))
    }
}

impl DeviceKey for TestKey {
    fn public_sec1(&self) -> Vec<u8> {
        self.0
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec()
    }

    fn sign(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        let sig: Signature = self.0.sign(data);
        Ok(sig.to_bytes().to_vec())
    }
}

/// The test server's host key.
pub fn host_key() -> PrivateKey {
    PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair::from_seed(&[7; 32])),
        "test host",
    )
    .unwrap()
}

/// An unencrypted Ed25519 `(PublicKey, OpenSSH PEM)` pair for tests.
pub fn ed25519_keypair(seed: [u8; 32]) -> (PublicKey, String) {
    let pk = PrivateKey::new(KeypairData::Ed25519(Ed25519Keypair::from_seed(&seed)), "test").unwrap();
    let pem = pk
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap()
        .to_string();
    (pk.public_key().clone(), pem)
}

#[derive(Clone)]
struct Server {
    allowed: PublicKey,
    /// Each running shell's input.
    shells: Arc<Mutex<HashMap<ChannelId, std::process::ChildStdin>>>,
    /// What the client asked for: the terminal type and every size (pty, then window changes).
    sizes: Arc<Mutex<Vec<(String, u32, u32)>>>,
    /// Each ended shell's exit code.
    exits: Arc<Mutex<Vec<i32>>>,
    opts: Options,
}

/// Interactive `keyboard-interactive` check-URL simulation for [`Options::check_url_kbi`].
#[derive(Clone, Default)]
pub struct CheckUrlKbi {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<(String, bool)>,
    pub approve: bool,
    pub delay: Duration,
}

/// Interactive `keyboard-interactive` challenge simulation for [`Options::kbi_challenge`].
#[derive(Clone, Default)]
pub struct KbiChallenge {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<(String, bool)>,
    pub expected_answers: Vec<String>,
}

/// How a [`serve_with`] server differs from [`serve`]'s.
#[derive(Clone, Default)]
pub struct Options {
    /// Refuse terminals (sshd's `PermitTTY no`).
    pub no_pty: bool,
    /// A script each shell runs first (what a login shell's profile would print), then it
    /// reads commands as usual.
    pub shell_init: Option<String>,
    /// Close an ended shell's channel without its exit status (a dropped connection, to the
    /// client).
    pub no_exit_status: bool,
    /// Accept SSH `"none"` authentication.
    pub accept_none: bool,
    /// Reject all `publickey` authentication attempts.
    pub reject_publickey: bool,
    /// Additional accepted public keys (e.g. imported Ed25519/ECDSA keys).
    pub allowed_public_keys: Vec<PublicKey>,
    /// Optional accepted password for `password` authentication.
    pub password: Option<String>,
    /// Optional SSH `USERAUTH_BANNER` sent on first auth attempt.
    pub auth_banner: Option<String>,
    /// Optional `keyboard-interactive` flow simulating Tailscale SSH check mode.
    pub check_url_kbi: Option<CheckUrlKbi>,
    /// Optional `keyboard-interactive` prompt/answer challenge (e.g. PAM or 2FA).
    pub kbi_challenge: Option<KbiChallenge>,
    /// Stub `thurm remote-info` and `thurmd --daemonize --socket` exec probes so `connect` /
    /// `connect_fd` can reach a test daemon socket without requiring an installed binary.
    pub stub_remote_daemon: bool,
    /// Optional server SSH compression preference list override.
    pub compression: Option<Vec<russh::compression::Name>>,
}

impl server::Handler for Server {
    type Error = russh::Error;

    async fn authentication_banner(&mut self) -> Result<Option<String>, Self::Error> {
        Ok(self.opts.auth_banner.clone())
    }

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        if self.opts.accept_none {
            return Ok(Auth::Accept);
        }
        if self.opts.check_url_kbi.is_some()
            || self.opts.password.is_some()
            || self.opts.kbi_challenge.is_some()
        {
            let mut methods = Vec::new();
            if !self.opts.reject_publickey {
                methods.push(MethodKind::PublicKey);
            }
            if self.opts.password.is_some() {
                methods.push(MethodKind::Password);
            }
            if self.opts.check_url_kbi.is_some() || self.opts.kbi_challenge.is_some() {
                methods.push(MethodKind::KeyboardInteractive);
            }
            return Ok(Auth::Reject {
                proceed_with_methods: Some(MethodSet::from(methods.as_slice())),
                partial_success: false,
            });
        }
        Ok(Auth::reject())
    }

    async fn auth_publickey(
        &mut self,
        _: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if self.opts.reject_publickey {
            return Ok(Auth::reject());
        }
        let data = key.public_key.key_data();
        let accepted = data == self.allowed.key_data()
            || self
                .opts
                .allowed_public_keys
                .iter()
                .any(|k| k.key_data() == data);
        Ok(if accepted {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(match &self.opts.password {
            Some(expected) if expected == password => Auth::Accept,
            _ => Auth::reject(),
        })
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _: &str,
        _: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if let Some(kbi) = self.opts.check_url_kbi.clone() {
            if response.is_none() {
                let prompts: Vec<(Cow<'static, str>, bool)> = kbi
                    .prompts
                    .into_iter()
                    .map(|(p, echo)| (Cow::Owned(p), echo))
                    .collect();
                return Ok(Auth::Partial {
                    name: Cow::Owned(kbi.name),
                    instructions: Cow::Owned(kbi.instructions),
                    prompts: Cow::Owned(prompts),
                });
            }
            if !kbi.delay.is_zero() {
                tokio::time::sleep(kbi.delay).await;
            }
            return Ok(if kbi.approve {
                Auth::Accept
            } else {
                Auth::reject()
            });
        }
        if let Some(ch) = self.opts.kbi_challenge.clone() {
            let Some(resp) = response else {
                let prompts: Vec<(Cow<'static, str>, bool)> = ch
                    .prompts
                    .into_iter()
                    .map(|(p, echo)| (Cow::Owned(p), echo))
                    .collect();
                return Ok(Auth::Partial {
                    name: Cow::Owned(ch.name),
                    instructions: Cow::Owned(ch.instructions),
                    prompts: Cow::Owned(prompts),
                });
            };
            let answers: Vec<String> = resp
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .collect();
            return Ok(if answers == ch.expected_answers {
                Auth::Accept
            } else {
                Auth::reject()
            });
        }
        Ok(Auth::reject())
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        if self.opts.stub_remote_daemon
            && (cmd.contains("thurm remote-info") || cmd.contains("--daemonize --socket"))
        {
            session.channel_success(channel)?;
            if cmd.contains("thurm remote-info") {
                session.data(channel, b"os=Linux\narch=x86_64\nhome=/tmp\n".to_vec())?;
            }
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
            return Ok(());
        }
        session.channel_success(channel)?;
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap();
        session.data(channel, out.stdout)?;
        session.extended_data(channel, 1, out.stderr)?;
        session.exit_status_request(channel, out.status.code().unwrap_or(255) as u32)?;
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(russh::Pty, u32)],
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        if self.opts.no_pty {
            session.channel_failure(channel)?;
            return Ok(());
        }
        self.sizes.lock().unwrap().push((term.into(), cols, rows));
        session.channel_success(channel)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        _: ChannelId,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        self.sizes.lock().unwrap().push(("".into(), cols, rows));
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        use std::io::Read as _;
        use std::process::{Command, Stdio};
        session.channel_success(channel)?;
        let mut sh = Command::new("/bin/sh");
        if let Some(init) = &self.opts.shell_init {
            sh.args(["-c", &format!("{init}\nexec /bin/sh")]);
        }
        let mut child = sh
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.shells
            .lock()
            .unwrap()
            .insert(channel, child.stdin.take().unwrap());
        let handle = session.handle();
        let exits = self.exits.clone();
        let send_status = !self.opts.no_exit_status;
        let mut stdout = child.stdout.take().unwrap();
        tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = stdout.read(&mut buf) {
                let data = buf[..n].to_vec();
                let h = handle.clone();
                let _ = tokio::runtime::Handle::current()
                    .block_on(async move { h.data(channel, data).await });
            }
            let code = child.wait().map(|s| s.code().unwrap_or(255)).unwrap_or(255);
            exits.lock().unwrap().push(code);
            tokio::runtime::Handle::current().block_on(async move {
                if send_status {
                    let _ = handle.exit_status_request(channel, code as u32).await;
                }
                let _ = handle.eof(channel).await;
                let _ = handle.close(channel).await;
            });
        });
        Ok(())
    }

    /// The client is done with the shell: its input ends, so it exits.
    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        self.shells.lock().unwrap().remove(&channel);
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        self.shells.lock().unwrap().remove(&channel);
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        if let Some(stdin) = self.shells.lock().unwrap().get_mut(&channel) {
            let _ = stdin.write_all(data);
        }
        Ok(())
    }

    async fn channel_open_direct_streamlocal(
        &mut self,
        channel: Channel<Msg>,
        socket_path: &str,
        reply: server::ChannelOpenHandle,
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        let Ok(mut local) = tokio::net::UnixStream::connect(socket_path).await else {
            reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let mut channel = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut local, &mut channel).await;
        });
        Ok(())
    }
}

/// An ssh server on a local port accepting `device`; its runtime lives as long as the value.
pub struct TestServer {
    pub port: u16,
    /// The terminal type and every size clients asked for (pty, then window changes).
    pub sizes: Arc<Mutex<Vec<(String, u32, u32)>>>,
    /// Each ended shell's exit code.
    pub exits: Arc<Mutex<Vec<i32>>>,
    allowed: PublicKey,
    opts: Options,
    config: Arc<server::Config>,
    _rt: tokio::runtime::Runtime,
}

impl TestServer {
    /// Opens a fresh `UnixStream::pair()`, spawns the SSH server on the server end, and returns
    /// the client end as an [`OwnedFd`](std::os::fd::OwnedFd) for `connect_fd` tests.
    pub fn connect_socketpair(&self) -> std::os::fd::OwnedFd {
        let (client_end, server_end) = std::os::unix::net::UnixStream::pair().unwrap();
        server_end.set_nonblocking(true).unwrap();
        let _guard = self._rt.enter();
        let server_stream = tokio::net::UnixStream::from_std(server_end).unwrap();
        let handler = Server {
            allowed: self.allowed.clone(),
            shells: Default::default(),
            sizes: self.sizes.clone(),
            exits: self.exits.clone(),
            opts: self.opts.clone(),
        };
        let config = self.config.clone();
        self._rt.spawn(async move {
            if let Ok(running) = server::run_stream(config, server_stream, handler).await {
                let _ = running.await;
            }
        });
        client_end.into()
    }
}

pub fn serve(device: &TestKey) -> TestServer {
    serve_with(device, Options::default())
}

/// Like [`serve`], as `opts` say.
pub fn serve_with(device: &TestKey, opts: Options) -> TestServer {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let allowed = public_key(device).unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let seen = sizes.clone();
    let exits = Arc::new(Mutex::new(Vec::new()));
    let ended = exits.clone();
    let preferred = match &opts.compression {
        Some(list) => russh::Preferred {
            compression: Cow::Owned(list.clone()),
            ..russh::Preferred::DEFAULT
        },
        None => russh::Preferred::DEFAULT,
    };
    let mut config = server::Config::default();
    config.keys = vec![host_key()];
    config.auth_rejection_time = Duration::from_millis(10);
    config.nodelay = true;
    config.preferred = preferred;
    let config = Arc::new(config);
    let server_allowed = allowed.clone();
    let server_opts = opts.clone();
    let server_config = config.clone();
    rt.spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let handler = Server {
                allowed: server_allowed.clone(),
                shells: Default::default(),
                sizes: seen.clone(),
                exits: ended.clone(),
                opts: server_opts.clone(),
            };
            let config = server_config.clone();
            tokio::spawn(async move {
                if let Ok(running) = server::run_stream(config, tcp, handler).await {
                    let _ = running.await;
                }
            });
        }
    });
    TestServer {
        port,
        sizes,
        exits,
        allowed,
        opts,
        config,
        _rt: rt,
    }
}

/// A target for `server`, with its host key trusted.
pub fn target(server: &TestServer) -> Target {
    Target {
        host: "127.0.0.1".into(),
        port: server.port,
        user: "me".into(),
        host_keys: vec![
            host_key()
                .public_key()
                .fingerprint(HashAlg::Sha256)
                .to_string(),
        ],
        socket: None,
        allow_tailscale_ssh: false,
        ssh_compression: None,
        wireguard: None,
    }
}
