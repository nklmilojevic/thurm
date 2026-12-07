//! `thurm-nvim daemon BASE [nvim args]`: runs Neovim, keeps a pane per window, and draws
//! them. One thread owns all state; the others only read (Neovim, helpers, terminals) or run
//! blocking requests to Thurm, and post what happened as a [`Msg`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use rmpv::Value;
use thurm_client::{Client, ConnectOptions};
use thurm_proto::{
    CreatePane, Event, FloatPlace, Layout, LayoutNode, PaneId, PaneSize, Request, Response,
    SplitDir, UiCommand,
};

use crate::cell::{FrameCell, Text};
use crate::grid::{FloatGroup, Model, Rect, WinKind, style_from_get_hl};
use crate::input::{InputEvent, InputParser};
use crate::launch::{self, helper_socket, log_path, nvim_socket};
use crate::nvim::{self, Message, Nvim};
use crate::render::{PaneRenderer, enter_modes, leave_modes};
use crate::view::{PaneView, compose, compose_card};
use crate::{fdpass, helper, layout, tty};

const WINDOWS_LUA: &str = include_str!("windows.lua");

/// How long losing focus waits before Neovim hears of it: moving between our own panes is an
/// out then an in, which shouldn't fire FocusLost and FocusGained.
const FOCUS_OUT_DELAY: Duration = Duration::from_millis(80);

/// How long a focus change of ours keeps the panes' own focus reports from moving Neovim.
/// How long a lone ESC waits for the rest of a sequence split across reads before it counts as
/// the Escape key (with the kitty keyboard protocol, Escape comes as `CSI 27 u` anyway).
const ESCAPE_DELAY: Duration = Duration::from_millis(25);

/// How long Neovim may take to exit on its own before it is hung up on.
const NVIM_EXIT_GRACE: Duration = Duration::from_secs(2);

const OWN_FOCUS_GRACE: Duration = Duration::from_millis(600);

/// How long a Neovim-initiated resize waits for Thurm's `Msg::Resized` before reconciling
/// Neovim back to Thurm's actual PTY size (when clamped or single-pane).
const RESIZE_RECONCILE_DELAY: Duration = Duration::from_millis(150);

const MAX_PENDING_RESIZE_ASKS: usize = 32;

/// How long a card may take to show: its pane is made unseen and shown once it has drawn the
/// picker, which meanwhile shows nowhere. A card not shown by then is given up, and the picker
/// goes back to its pane.
const CARD_OPEN_GRACE: Duration = Duration::from_secs(1);

enum Msg {
    Nvim(Message),
    NvimGone,
    /// A helper connected and sent its terminal.
    Helper {
        id: Option<u32>,
        stream: UnixStream,
        tty: OwnedFd,
    },
    Resized(u32),
    HelperGone(u32),
    Input(u32, Vec<u8>),
    /// Thurm made the pane for our pane `id` (or couldn't).
    Created {
        id: u32,
        pane: Option<PaneId>,
    },
    FocusOutTimer(u64),
    /// A pane's read ended in a lone ESC, this many reads in: if no read came since, it was
    /// the Escape key.
    EscapeTimer(u32, u64),
    /// Card pane `id` was asked for [`CARD_OPEN_GRACE`] ago.
    CardTimer(u32),
    /// Event pushed by `thurmd` (e.g. `Event::NvimSplit`, `Event::NvimOpen`).
    ThurmEvent(Box<Event>),
    /// Reconcile pane `id` back to its PTY size if Thurm did not resize it in time.
    ResizeReconcileTimer(u32, u64),
    /// Immediately reconcile pane `id` back to its PTY size (e.g. ResizeSplit rejected).
    ResizeReconcileNow(u32),
    Signal,
}

/// Blocking requests to Thurm, run on their own thread.
enum ThurmOp {
    Split {
        id: u32,
        command: Vec<String>,
        from: Option<PaneId>,
        dir: SplitDir,
        size: (u16, u16),
    },
    NewTab {
        id: u32,
        command: Vec<String>,
        target: Option<PaneId>,
        size: (u16, u16),
        background: bool,
    },
    Register(Vec<PaneId>),
    Focus(PaneId),
    MoveToNewTab {
        pane: PaneId,
        target: Option<PaneId>,
        background: bool,
    },
    ResizeSplit {
        id: u32,
        pane: PaneId,
        dir: SplitDir,
        delta_cells: i16,
        target_cells: Option<u16>,
    },
    FocusNeighbor {
        pane: PaneId,
        dir: SplitDir,
        count: u32,
    },
    MoveToEdge {
        pane: PaneId,
        dir: SplitDir,
    },
    Swap {
        pane: PaneId,
        count: u32,
    },
    Rotate {
        pane: PaneId,
        reverse: bool,
        count: u32,
    },
    Equalize(PaneId),
    /// The pane of a floating card, not shown yet, its terminal `size`.
    Card {
        id: u32,
        command: Vec<String>,
        anchor: PaneId,
        size: (u16, u16),
    },
    /// A card that has drawn its picker shows, at `place`; in the `background` while Neovim's
    /// focus is elsewhere (its prompt not entered yet), so showing it doesn't enter it.
    ShowCard {
        id: u32,
        pane: PaneId,
        place: FloatPlace,
        background: bool,
    },
    /// A card not shown yet takes its group's size, which grew while it started.
    Resize {
        pane: PaneId,
        size: (u16, u16),
    },
    /// A card given up on.
    Close(PaneId),
    /// A card follows its group.
    Place {
        pane: PaneId,
        place: FloatPlace,
    },
}

/// A pane that is a floating card showing a float group (a picker), not a window.
struct Card {
    /// Its group as last seen; the group it shows is the one sharing a window with it.
    group: FloatGroup,
    /// Where it was last placed, on the editor.
    placed: Rect,
    /// The pane it counts from: the one the editor was sized to when it opened.
    anchor: PaneId,
    /// Shown in Thurm: only once it has drawn its group at its size, so it never opens empty
    /// or drawn at another size.
    shown: bool,
    /// The size asked of Thurm for it before it shows.
    sizing: Option<(u16, u16)>,
}

impl Card {
    fn shows(&self, g: &FloatGroup) -> bool {
        self.group.members.iter().any(|m| g.has_win(m.win))
    }

    /// Neovim's focus is in its group (`current_float`): it shows with the focus; otherwise
    /// (a picker not entered yet) in the background, and takes the focus when Neovim's goes in.
    fn entered(&self, current_float: Option<i64>) -> bool {
        current_float.is_some_and(|w| self.group.has_win(w))
    }
}

/// Which of `groups` each card (`cards`, the groups they showed; `None`: not a card) shows now:
/// the group sharing a window with it, each group to the first card only.
fn assign_groups(cards: &[Option<&FloatGroup>], groups: &[FloatGroup]) -> Vec<Option<usize>> {
    let mut taken = vec![false; groups.len()];
    cards
        .iter()
        .map(|card| {
            let card = (*card)?;
            let i = groups
                .iter()
                .position(|g| card.members.iter().any(|m| g.has_win(m.win)))?;
            (!std::mem::replace(&mut taken[i], true)).then_some(i)
        })
        .collect()
}

/// Which of `groups` gets a card, if any, and whether it is `picker`'s: a picker just reported
/// (its prompt drawn, not entered yet) comes before the float Neovim's focus is in, which may
/// be another picker's, carded already.
fn card_group(
    groups: &[FloatGroup],
    picker: Option<i64>,
    current_float: Option<i64>,
) -> Option<(usize, bool)> {
    let of = |w: Option<i64>| groups.iter().position(|g| w.is_some_and(|w| g.has_win(w)));
    of(picker)
        .map(|i| (i, true))
        .or_else(|| of(current_float).map(|i| (i, false)))
}

/// Where a card goes: its group's cells, counted from `anchor`'s first cell.
fn card_place(anchor: PaneId, r: Rect) -> FloatPlace {
    let (cols, rows) = card_size(r);
    FloatPlace::Cells {
        anchor,
        col: r.col,
        row: r.row,
        cols,
        rows,
    }
}

/// The terminal size of a card showing `r`.
fn card_size(r: Rect) -> (u16, u16) {
    (
        r.cols.clamp(2, u16::MAX as i32) as u16,
        r.rows.clamp(1, u16::MAX as i32) as u16,
    )
}

/// One pane, showing one Neovim window.
struct Pane {
    /// Ours: 0 for the launcher's, then counting up. The helper says it in its hello.
    id: u32,
    /// Thurm's id for it, once known.
    thurm: Option<PaneId>,
    /// The Neovim window it shows; none while waiting for a reopened window.
    win: Option<i64>,
    /// The Neovim tabpage holding `win`.
    tab: Option<i64>,
    /// Original Neovim window ID when waiting for a reopened window (`thurm_reopen_to`).
    reopen_from: Option<i64>,
    /// Its window has had a grid: when the grid goes away, so does the window.
    seen_grid: bool,
    tty: Option<Tty>,
    helper: Option<UnixStream>,
    parser: InputParser,
    renderer: PaneRenderer,
    cols: u16,
    rows: u16,
    focused: bool,
    status: Option<Vec<FrameCell>>,
    /// The window size last asked of Neovim.
    asked_size: Option<(u16, u16)>,
    /// Thurm-driven sizes sent to `thurm_nvim.size` whose echoed `grid_resize` should be suppressed.
    pending_resize_asks: VecDeque<(u16, u16)>,
    /// Last grid size observed from Neovim redraws for `win`.
    observed_grid_size: Option<(u16, u16)>,
    /// When a Neovim-driven resize was sent to Thurm.
    nvim_resize_inflight_at: Option<Instant>,
    /// Monotonic generation for debouncing 150ms resize reconciliation timers.
    resize_gen: u64,
    /// A bracketed paste is under way and Neovim has its first part (`nvim_paste` phase 1).
    pasting: bool,
    /// Reads from its terminal so far, to tell whether one came after a lone ESC.
    reads: u64,
    /// A floating card rather than a window's pane.
    card: Option<Card>,
}

struct Tty {
    file: File,
    saved: Option<libc::termios>,
}

impl Pane {
    fn new(id: u32, win: Option<i64>) -> Pane {
        Pane {
            id,
            thurm: None,
            win,
            tab: None,
            reopen_from: None,
            seen_grid: false,
            tty: None,
            helper: None,
            parser: InputParser::new(),
            renderer: PaneRenderer::new(),
            cols: 80,
            rows: 24,
            focused: false,
            status: None,
            asked_size: None,
            pending_resize_asks: VecDeque::new(),
            observed_grid_size: None,
            nvim_resize_inflight_at: None,
            resize_gen: 0,
            pasting: false,
            reads: 0,
            card: None,
        }
    }

    fn view(&self, current: bool) -> PaneView<'_> {
        PaneView {
            cols: self.cols,
            rows: self.rows,
            grid: None,
            current,
            status: self.status.as_deref(),
            skip: &[],
        }
    }

    /// Gives the terminal back as it was, and hangs up the helper, which closes the pane.
    fn release(&mut self) {
        if let Some(mut t) = self.tty.take() {
            let mut out = Vec::new();
            leave_modes(&mut out);
            let _ = t.file.write_all(&out);
            if let Some(saved) = t.saved {
                tty::restore(t.file.as_raw_fd(), &saved);
            }
        }
        if let Some(h) = self.helper.take() {
            let _ = h.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// What a pending Neovim request was for.
enum Pending {
    UiAttach,
    ApiInfo,
    Setup,
    Statuslines(Vec<u32>),
    TabMove(u32),
    Ignore,
}

struct PendingTabMove {
    pane_id: u32,
    old_win: i64,
}

pub struct Daemon {
    tx: Sender<Msg>,
    nvim: Nvim,
    model: Model,
    panes: Vec<Pane>,
    next_id: u32,
    pending: HashMap<u32, Pending>,
    ready: bool,
    anchors: HashSet<i64>,
    /// Neovim's current window, as last reported.
    current: i64,
    /// Window -> Neovim tabpage handle.
    win_tabs: HashMap<i64, i64>,
    /// Ordinary windows asked to become external.
    asked: HashSet<i64>,
    /// Windows closing to reopen (`:close` of the last one): their pane waits for the new one.
    reopening: HashSet<i64>,
    /// Mapping from reopened window ID -> original window ID (`thurm_reopen_to`).
    reopen_to: HashMap<i64, i64>,
    /// New windows and where Neovim put them: (side by side, before, split from).
    splits: HashMap<i64, (bool, bool, i64)>,
    statuslines_wanted: bool,
    statuslines_in_flight: bool,
    editor_size: (u16, u16),
    ui_focused: bool,
    focus_gen: u64,
    /// A Thurm focus change of ours, and when: until it lands, focus reports are stale.
    own_focus: Option<(PaneId, Instant)>,
    /// A `make_current(win)` call awaiting Neovim's echoed `thurm_win(win)`.
    suppressed_win_echo: Option<(i64, Instant)>,
    /// In-flight `<C-w>T` tab move for a pane, keeping its `PaneId` across window rebinding.
    pending_tab_move: Option<PendingTabMove>,
    /// The float Neovim's focus is in (a picker's input), if any: its group gets a card.
    current_float: Option<i64>,
    /// A picker's prompt, shown before the picker takes the focus (Snacks draws its windows
    /// first): its group gets a card from its first draw, so it never shows in its pane.
    picker: Option<i64>,
    /// Windows of groups no card could be made for (an older app): drawn in their pane.
    no_card: HashSet<i64>,
    /// The pane the editor is sized to: the last window pane current. It shows the message
    /// grid and the editor's floats, also while a card has the focus.
    editor_pane: u32,
    thurm_ops: Option<Sender<ThurmOp>>,
    /// Neovim closed our connection: it is exiting on its own.
    nvim_exiting: bool,
    exe: PathBuf,
    socket: PathBuf,
}

pub fn run(dir: &Path, nvim_args: &[String]) -> io::Result<()> {
    unsafe { libc::setsid() };
    let result = serve(dir, nvim_args);
    if let Err(e) = &result {
        log::error!("{e}");
    }
    let _ = std::fs::remove_file(helper_socket(dir));
    let _ = std::fs::remove_file(nvim_socket(dir));
    // The log stays when something went wrong, for the user to read.
    if result.is_ok() {
        let _ = std::fs::remove_file(log_path(dir));
        let _ = std::fs::remove_dir(dir);
    }
    result
}

/// Neovim, ended however the daemon ends.
///
/// Unless it is exiting on its own (`:qa`, which closes our connection while it still writes
/// files), it is hung up on, as when the terminal it runs in closes: it keeps the swap files of
/// changed buffers, for `:recover`, rather than lose the changes. One exiting on its own gets a
/// moment first: a hang-up then would keep swap files of a clean exit.
pub(crate) struct NvimProcess {
    pub(crate) child: Child,
    pub(crate) exiting: bool,
}

impl Drop for NvimProcess {
    fn drop(&mut self) {
        if self.exiting {
            let deadline = Instant::now() + NVIM_EXIT_GRACE;
            while Instant::now() < deadline {
                if let Ok(Some(_)) = self.child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        unsafe { libc::kill(self.child.id() as i32, libc::SIGHUP) };
        let _ = self.child.wait();
    }
}

fn serve(dir: &Path, nvim_args: &[String]) -> io::Result<()> {
    // `dir` is the launcher's fresh private directory; refuse anything else.
    if !thurm_config::private_dir_ok(dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not private", dir.display()),
        ));
    }
    let socket = helper_socket(dir);
    let listener = UnixListener::bind(&socket)?;
    // Ready: the launcher becomes our first helper.
    io::stdout().write_all(b"r")?;
    io::stdout().flush()?;
    let devnull = File::open("/dev/null")?;
    unsafe { libc::dup2(devnull.as_raw_fd(), libc::STDOUT_FILENO) };

    let (tx, rx) = unbounded();
    {
        let tx = tx.clone();
        std::thread::spawn(move || accept_helpers(listener, tx));
    }
    {
        let (sig_r, sig_w) = UnixStream::pair()?;
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            signal_hook::low_level::pipe::register(s, sig_w.try_clone()?)?;
        }
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 8];
            if (&sig_r).read(&mut b).unwrap_or(0) > 0 {
                let _ = tx.send(Msg::Signal);
            }
        });
    }

    // The launcher's pane, before anything else: Neovim starts at its size.
    let first = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Msg::Helper {
            id: None,
            stream,
            tty,
        }) => (stream, tty),
        _ => return Err(io::Error::other("the launcher's pane never connected")),
    };

    let nvim_sock = nvim_socket(dir);
    let mut nvim_process = NvimProcess {
        child: spawn_nvim(&nvim_sock, nvim_args)?,
        exiting: false,
    };
    let (nvim, reader) = connect_retry(&nvim_sock, Duration::from_secs(10))?;
    {
        let tx = tx.clone();
        std::thread::spawn(move || read_nvim(reader, tx));
    }

    let mut d = Daemon::new(tx.clone(), nvim, std::env::current_exe()?, socket);
    d.thurm_ops = start_thurm(tx.clone());
    let mut launcher = Pane::new(0, None);
    launcher.thurm = std::env::var(thurm_proto::ENV_PANE_ID)
        .ok()
        .and_then(|v| v.parse().ok());
    launcher.focused = true;
    d.panes.push(launcher);
    d.attach_tty(0, first.0, first.1);

    // However it ends, every terminal goes back as it was (Neovim goes with `nvim_process`).
    let result = d.start().and_then(|()| d.run_loop(&rx));
    for p in &mut d.panes {
        p.release();
    }
    nvim_process.exiting = d.nvim_exiting;
    result
}

fn spawn_nvim(socket: &Path, args: &[String]) -> io::Result<Child> {
    let _ = std::fs::remove_file(socket);
    let nvim = std::env::var_os("THURM_NVIM").unwrap_or_else(|| "nvim".into());
    Command::new(nvim)
        .arg("--headless")
        .arg("--listen")
        .arg(socket)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
}

fn connect_retry(socket: &Path, within: Duration) -> io::Result<(Nvim, BufReader<UnixStream>)> {
    let deadline = Instant::now() + within;
    loop {
        match Nvim::connect(socket) {
            Ok(c) => return Ok(c),
            Err(e) if Instant::now() > deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn read_nvim(mut reader: BufReader<UnixStream>, tx: Sender<Msg>) {
    loop {
        match nvim::read_message(&mut reader) {
            Ok(Some(m)) => {
                if tx.send(Msg::Nvim(m)).is_err() {
                    return;
                }
            }
            Ok(None) | Err(_) => {
                let _ = tx.send(Msg::NvimGone);
                return;
            }
        }
    }
}

fn accept_helpers(listener: UnixListener, tx: Sender<Msg>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        // Only this user's helpers: the socket is in a private directory, but be sure.
        if !thurm_config::peer_is_same_user(&stream) {
            log::warn!("a helper of another user");
            continue;
        }
        let mut buf = [0u8; 32];
        let Ok((n, Some(fd))) = fdpass::recv(&stream, &mut buf) else {
            continue;
        };
        let Ok(id) = helper::parse_hello(&buf[..n]) else {
            log::warn!("a helper sent no hello");
            continue;
        };
        if tx
            .send(Msg::Helper {
                id,
                stream,
                tty: fd,
            })
            .is_err()
        {
            return;
        }
    }
}

/// Connects to Thurm and runs its requests on a thread of their own.
fn start_thurm(tx: Sender<Msg>) -> Option<Sender<ThurmOp>> {
    let tx_ev = tx.clone();
    let client = match Client::connect(
        ConnectOptions {
            client_name: "thurm-nvim",
            ..Default::default()
        },
        move |ev| {
            let _ = tx_ev.send(Msg::ThurmEvent(Box::new(ev)));
        },
        || {},
    ) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("no Thurm daemon: {e}");
            return None;
        }
    };
    let (ops_tx, ops_rx) = unbounded::<ThurmOp>();
    std::thread::spawn(move || {
        for op in ops_rx {
            match op {
                ThurmOp::Split {
                    id,
                    command,
                    from,
                    dir,
                    size,
                } => {
                    let pane = split(&client, command, from, dir, size);
                    let _ = tx.send(Msg::Created { id, pane });
                }
                ThurmOp::NewTab {
                    id,
                    command,
                    target,
                    size,
                    background,
                } => {
                    let pane = new_tab(&client, command, target, size, background);
                    let _ = tx.send(Msg::Created { id, pane });
                }
                ThurmOp::Register(panes) => {
                    if let Err(e) = client.request(Request::NvimRegister { panes }) {
                        log::warn!("nvim register: {e}");
                    }
                }
                ThurmOp::Focus(pane) => {
                    if let Err(e) = client.request(Request::Ui(UiCommand::Focus { pane })) {
                        log::warn!("focus {pane}: {e}");
                    }
                }
                ThurmOp::MoveToNewTab {
                    pane,
                    target,
                    background,
                } => {
                    if client
                        .request(Request::Ui(UiCommand::MoveToNewTab {
                            pane,
                            target,
                            background,
                        }))
                        .is_err()
                    {
                        let _ = client.request(Request::Ui(UiCommand::NewTab {
                            pane,
                            new_window: false,
                        }));
                    }
                }
                ThurmOp::ResizeSplit {
                    id,
                    pane,
                    dir,
                    delta_cells,
                    target_cells,
                } => {
                    if let Err(e) = client.request(Request::Ui(UiCommand::ResizeSplit {
                        pane,
                        dir,
                        delta_cells,
                        target_cells,
                    })) {
                        log::debug!("resize split {pane}: {e}");
                        let _ = tx.send(Msg::ResizeReconcileNow(id));
                    }
                }
                ThurmOp::FocusNeighbor { pane, dir, count } => {
                    if let Some(root) = fetch_tab_root(&client, pane) {
                        let mut cur = pane;
                        for _ in 0..count.clamp(1, 16) {
                            let Some(next) = layout::neighbor(&root, cur, dir) else {
                                break;
                            };
                            cur = next;
                        }
                        if cur != pane
                            && let Err(e) =
                                client.request(Request::Ui(UiCommand::Focus { pane: cur }))
                        {
                            log::warn!("focus neighbor {cur}: {e}");
                        }
                    }
                }
                ThurmOp::MoveToEdge { pane, dir } => {
                    if client
                        .request(Request::Ui(UiCommand::MovePaneToEdge { pane, dir }))
                        .is_err()
                        && let Some(root) = fetch_tab_root(&client, pane)
                        && let Some(target) = layout::edge_fallback_target(&root, pane, dir)
                    {
                        let _ = client.request(Request::Ui(UiCommand::MovePane {
                            pane,
                            target,
                            dir,
                            percent: None,
                        }));
                    }
                }
                ThurmOp::Swap { pane, count } => {
                    if let Some(root) = fetch_tab_root(&client, pane)
                        && let Some(target) = layout::swap_target(&root, pane, count)
                    {
                        let _ = client.request(Request::Ui(UiCommand::SwapPanes {
                            a: pane,
                            b: target,
                        }));
                    }
                }
                ThurmOp::Rotate {
                    pane,
                    reverse,
                    count,
                } => {
                    if let Some(root) = fetch_tab_root(&client, pane) {
                        let n = layout::ordered_panes(&root).len();
                        if n >= 2 {
                            let steps = (count.max(1) as usize) % n;
                            let pairs = layout::rotate_swaps(&root, reverse);
                            for _ in 0..steps {
                                for &(a, b) in &pairs {
                                    let _ = client
                                        .request(Request::Ui(UiCommand::SwapPanes { a, b }));
                                }
                            }
                        }
                    }
                }
                ThurmOp::Equalize(pane) => {
                    if let Err(e) = client.request(Request::Ui(UiCommand::Equalize { pane })) {
                        log::warn!("equalize {pane}: {e}");
                    }
                }
                ThurmOp::Card {
                    id,
                    command,
                    anchor,
                    size,
                } => {
                    let pane = card(&client, command, anchor, size);
                    let _ = tx.send(Msg::Created { id, pane });
                }
                ThurmOp::ShowCard {
                    id,
                    pane,
                    place,
                    background,
                } => {
                    let open = UiCommand::OpenFloatingAt {
                        pane,
                        target: place.anchor(),
                        place,
                        background,
                    };
                    if let Err(e) = client.request(Request::Ui(open)) {
                        // An app too old for cards: the group stays drawn in its pane.
                        log::warn!("showing card {pane}: {e}");
                        let _ = client.request(Request::ClosePane { pane });
                        let _ = tx.send(Msg::Created { id, pane: None });
                    }
                }
                ThurmOp::Resize { pane, size } => {
                    let size = PaneSize {
                        cols: size.0,
                        rows: size.1,
                        ..PaneSize::default()
                    };
                    if let Err(e) = client.request(Request::Resize { pane, size }) {
                        log::warn!("sizing card {pane}: {e}");
                    }
                }
                ThurmOp::Close(pane) => {
                    let _ = client.request(Request::ClosePane { pane });
                }
                ThurmOp::Place { pane, place } => {
                    let cmd = UiCommand::PlaceFloating { pane, place };
                    if let Err(e) = client.request(Request::Ui(cmd)) {
                        log::warn!("placing card {pane}: {e}");
                    }
                }
            }
        }
    });
    Some(ops_tx)
}

fn split(
    client: &Arc<Client>,
    command: Vec<String>,
    from: Option<PaneId>,
    dir: SplitDir,
    size: (u16, u16),
) -> Option<PaneId> {
    let created = client.request(Request::CreatePane(CreatePane {
        command: Some(command),
        size: PaneSize {
            cols: size.0,
            rows: size.1,
            ..PaneSize::default()
        },
        inherit_cwd_from: from,
        ..Default::default()
    }));
    let pane = match created {
        Ok(Response::PaneCreated { pane }) => pane,
        other => {
            log::warn!("creating a pane: {other:?}");
            return None;
        }
    };
    let open = UiCommand::Open {
        pane,
        split: Some(dir),
        target: from,
        new_window: false,
        percent: Some(50),
        background: true,
    };
    if client.request(Request::Ui(open)).is_err() {
        // An app from before `Open`: the plain split.
        if let Err(e) = client.request(Request::Ui(UiCommand::Split {
            target: from,
            pane,
            dir,
        })) {
            // Shown nowhere (no app window, say): it would only hold the window unseen. The
            // caller closes the window when it hears there is no pane.
            log::warn!("showing pane {pane}: {e}");
            let _ = client.request(Request::ClosePane { pane });
            return None;
        }
    }
    Some(pane)
}

fn new_tab(
    client: &Arc<Client>,
    command: Vec<String>,
    target: Option<PaneId>,
    size: (u16, u16),
    background: bool,
) -> Option<PaneId> {
    let created = client.request(Request::CreatePane(CreatePane {
        command: Some(command),
        size: PaneSize {
            cols: size.0,
            rows: size.1,
            ..PaneSize::default()
        },
        inherit_cwd_from: target,
        ..Default::default()
    }));
    let pane = match created {
        Ok(Response::PaneCreated { pane }) => pane,
        other => {
            log::warn!("creating a tab pane: {other:?}");
            return None;
        }
    };
    let open = UiCommand::Open {
        pane,
        split: None,
        target,
        new_window: false,
        percent: None,
        background,
    };
    if client.request(Request::Ui(open)).is_err()
        && let Err(e) = client.request(Request::Ui(UiCommand::NewTab {
            pane,
            new_window: false,
        }))
    {
        log::warn!("showing tab pane {pane}: {e}");
        let _ = client.request(Request::ClosePane { pane });
        return None;
    }
    Some(pane)
}

fn fetch_tab_root(client: &Arc<Client>, pane: PaneId) -> Option<LayoutNode> {
    let Ok(Response::Layout(Some(json))) = client.request(Request::GetLayout) else {
        return None;
    };
    let Ok(layout) = serde_json::from_str::<Layout>(&json) else {
        return None;
    };
    layout.tab_of(pane).map(|t| t.root.clone())
}

/// The pane of a floating card running `command`, shown nowhere yet: it shows once it has
/// drawn its group ([`ThurmOp::ShowCard`]).
fn card(
    client: &Arc<Client>,
    command: Vec<String>,
    anchor: PaneId,
    size: (u16, u16),
) -> Option<PaneId> {
    match client.request(Request::CreatePane(CreatePane {
        command: Some(command),
        size: PaneSize {
            cols: size.0,
            rows: size.1,
            ..PaneSize::default()
        },
        inherit_cwd_from: Some(anchor),
        ..Default::default()
    })) {
        Ok(Response::PaneCreated { pane }) => Some(pane),
        other => {
            log::warn!("creating a card: {other:?}");
            None
        }
    }
}

impl Daemon {
    fn new(tx: Sender<Msg>, nvim: Nvim, exe: PathBuf, socket: PathBuf) -> Daemon {
        Daemon {
            tx,
            nvim,
            model: Model::default(),
            panes: Vec::new(),
            next_id: 1,
            pending: HashMap::new(),
            ready: false,
            anchors: HashSet::new(),
            current: 0,
            win_tabs: HashMap::new(),
            asked: HashSet::new(),
            reopening: HashSet::new(),
            reopen_to: HashMap::new(),
            splits: HashMap::new(),
            statuslines_wanted: false,
            statuslines_in_flight: false,
            editor_size: (0, 0),
            ui_focused: true,
            focus_gen: 0,
            own_focus: None,
            suppressed_win_echo: None,
            pending_tab_move: None,
            current_float: None,
            picker: None,
            no_card: HashSet::new(),
            editor_pane: 0,
            thurm_ops: None,
            nvim_exiting: false,
            exe,
            socket,
        }
    }

    fn start(&mut self) -> io::Result<()> {
        self.register_nvim_panes();
        let (cols, rows) = self
            .panes
            .first()
            .map(|p| (p.cols, p.rows))
            .unwrap_or((80, 24));
        self.editor_size = (cols, rows);
        let opts = Value::Map(
            ["ext_linegrid", "ext_multigrid", "rgb", "ext_termcolors"]
                .iter()
                .map(|k| (Value::from(*k), Value::from(true)))
                .collect(),
        );
        self.request(
            "nvim_ui_attach",
            vec![cols.into(), rows.into(), opts],
            Pending::UiAttach,
        )?;
        self.request("nvim_get_api_info", vec![], Pending::ApiInfo)?;
        self.nvim.flush()
    }

    fn request(&mut self, method: &str, params: Vec<Value>, what: Pending) -> io::Result<()> {
        let id = self.nvim.request(method, params)?;
        if !matches!(what, Pending::Ignore) {
            self.pending.insert(id, what);
        }
        Ok(())
    }

    fn lua(&mut self, code: &str, args: Vec<Value>, what: Pending) -> io::Result<()> {
        self.request("nvim_exec_lua", vec![code.into(), Value::Array(args)], what)
    }

    fn run_loop(&mut self, rx: &Receiver<Msg>) -> io::Result<()> {
        loop {
            let msg = rx
                .recv()
                .map_err(|_| io::Error::other("all senders gone"))?;
            match self.handle(msg) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e) => return Err(e),
            }
            // Everything already waiting before drawing.
            while let Ok(msg) = rx.try_recv() {
                if !self.handle(msg)? {
                    return Ok(());
                }
            }
            self.nvim.flush()?;
            if self
                .panes
                .iter()
                .all(|p| p.card.is_some() || (p.win.is_none() && p.tty.is_none()))
                && self.ready
            {
                return Ok(());
            }
        }
    }

    /// Handles one message; false to stop.
    fn handle(&mut self, msg: Msg) -> io::Result<bool> {
        match msg {
            Msg::Nvim(m) => self.on_nvim(m)?,
            Msg::NvimGone => {
                self.nvim_exiting = true;
                return Ok(false);
            }
            Msg::Signal => return Ok(false),
            Msg::Helper { id, stream, tty } => {
                let id = id.unwrap_or(0);
                if self.panes.iter().any(|p| p.id == id && p.tty.is_none()) {
                    self.attach_tty(id, stream, tty);
                    self.size_windows()?;
                    self.draw_all();
                    self.show_card(id);
                } else {
                    log::warn!("a helper nobody asked for: {id}");
                }
            }
            Msg::Resized(id) => {
                if let Some(p) = self.pane_mut(id)
                    && let Some(t) = &p.tty
                    && let Some((c, r)) = tty::size(&t.file)
                {
                    p.cols = c;
                    p.rows = r;
                    p.nvim_resize_inflight_at = None;
                    p.renderer.invalidate();
                }
                self.size_windows()?;
                self.size_editor()?;
                self.draw_all();
                self.show_card(id);
            }
            Msg::HelperGone(id) => return self.pane_gone(id),
            Msg::Input(id, bytes) => self.on_input(id, &bytes)?,
            Msg::Created { id, pane } => match pane {
                Some(t) => {
                    let current = self.current;
                    let Some(p) = self.pane_mut(id) else {
                        // A card given up on meanwhile.
                        if let Some(ops) = &self.thurm_ops {
                            let _ = ops.send(ThurmOp::Close(t));
                        }
                        return Ok(true);
                    };
                    p.thurm = Some(t);
                    if p.card.is_some() {
                        self.show_card(id);
                        return Ok(true);
                    }
                    let focus_now = p.win == Some(current) && !p.focused;
                    self.register_nvim_panes();
                    // Its window became current before Thurm made the pane (`:vsplit`).
                    if focus_now
                        && let Some(ops) = &self.thurm_ops
                    {
                        self.own_focus = Some((t, Instant::now()));
                        let _ = ops.send(ThurmOp::Focus(t));
                    }
                }
                None => {
                    // No pane for it: close the window rather than leave it unseen. A card
                    // that couldn't open leaves its group drawn in its pane, for good.
                    if let Some(i) = self.panes.iter().position(|p| p.id == id) {
                        let mut p = self.panes.remove(i);
                        p.release();
                        if let Some(c) = &p.card {
                            self.no_card.extend(c.group.members.iter().map(|m| m.win));
                        }
                        if let Some(w) = p.win {
                            self.lua("thurm_nvim.close(...)", vec![w.into()], Pending::Ignore)?;
                        }
                        self.draw_all();
                    }
                }
            },
            Msg::EscapeTimer(id, reads) => {
                let Some(p) = self.pane_mut(id) else {
                    return Ok(true);
                };
                if p.reads == reads {
                    let events = p.parser.flush_escape();
                    self.input_events(id, events)?;
                }
            }
            Msg::CardTimer(id) => {
                let Some(i) = self
                    .panes
                    .iter()
                    .position(|p| p.id == id && p.card.as_ref().is_some_and(|c| !c.shown))
                else {
                    return Ok(true);
                };
                log::warn!("card {id} didn't come up: its floats go back to their pane");
                let mut p = self.panes.remove(i);
                p.release();
                if let Some(c) = &p.card {
                    self.no_card.extend(c.group.members.iter().map(|m| m.win));
                }
                if let (Some(t), Some(ops)) = (p.thurm, &self.thurm_ops) {
                    let _ = ops.send(ThurmOp::Close(t));
                }
                self.draw_all();
            }
            Msg::FocusOutTimer(generation) => {
                if generation == self.focus_gen
                    && !self.panes.iter().any(|p| p.focused)
                    && self.ui_focused
                {
                    self.ui_focused = false;
                    self.request("nvim_ui_set_focus", vec![false.into()], Pending::Ignore)?;
                }
            }
            Msg::ThurmEvent(ev) => self.handle_thurm_event(*ev)?,
            Msg::ResizeReconcileTimer(id, generation) => {
                if let Some(p) = self.pane_mut(id)
                    && p.resize_gen == generation
                    && p.nvim_resize_inflight_at.is_some()
                {
                    p.nvim_resize_inflight_at = None;
                    p.asked_size = None;
                    self.size_windows()?;
                }
            }
            Msg::ResizeReconcileNow(id) => {
                if let Some(p) = self.pane_mut(id)
                    && p.nvim_resize_inflight_at.is_some()
                {
                    p.nvim_resize_inflight_at = None;
                    p.asked_size = None;
                    self.size_windows()?;
                }
            }
        }
        Ok(true)
    }

    fn pane_mut(&mut self, id: u32) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    fn attach_tty(&mut self, id: u32, stream: UnixStream, fd: OwnedFd) {
        let file = File::from(fd);
        let saved = tty::make_raw(file.as_raw_fd()).ok();
        let size = tty::size(&file);
        let reader = file.try_clone();
        let helper_reader = stream.try_clone();
        let Some(p) = self.pane_mut(id) else { return };
        if let Some((c, r)) = size {
            p.cols = c;
            p.rows = r;
        }
        let mut out = Vec::new();
        enter_modes(&mut out);
        let mut file = file;
        let _ = file.write_all(&out);
        p.renderer.invalidate();
        p.tty = Some(Tty { file, saved });
        p.helper = Some(stream);
        if let Ok(mut r) = reader {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if tx.send(Msg::Input(id, buf[..n].to_vec())).is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
        if let Ok(mut h) = helper_reader {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let mut b = [0u8; 16];
                loop {
                    match h.read(&mut b) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(Msg::HelperGone(id));
                            return;
                        }
                        Ok(n) => {
                            if b[..n].contains(&helper::RESIZED) {
                                let _ = tx.send(Msg::Resized(id));
                            }
                        }
                    }
                }
            });
        }
    }

    fn on_nvim(&mut self, m: Message) -> io::Result<()> {
        match m {
            Message::Notification { method, params } => match method.as_str() {
                "redraw" => {
                    if self.model.apply_redraw(&params) {
                        self.after_flush()?;
                    }
                }
                "thurm_anchor" => {
                    let win = params.first().and_then(nvim::handle).unwrap_or(0);
                    let active = params.get(1).and_then(Value::as_bool).unwrap_or(true);
                    if win != 0 {
                        if active {
                            self.anchors.insert(win);
                        } else {
                            self.anchors.remove(&win);
                        }
                    }
                }
                "thurm_win_tab" => {
                    let win = params.first().and_then(nvim::handle).unwrap_or(0);
                    let tab = params.get(1).and_then(nvim::handle).unwrap_or(0);
                    if win != 0 && tab != 0 {
                        self.win_tabs.insert(win, tab);
                        if let Some(p) = self.panes.iter_mut().find(|p| p.win == Some(win)) {
                            p.tab = Some(tab);
                        }
                    }
                }
                "thurm_split" => {
                    let win = params.first().and_then(nvim::handle).unwrap_or(0);
                    let side = params.get(1).and_then(Value::as_bool).unwrap_or(true);
                    let before = params.get(2).and_then(Value::as_bool).unwrap_or(false);
                    let from = params.get(3).and_then(nvim::handle).unwrap_or(0);
                    if let Some(tab) = params.get(4).and_then(nvim::handle) {
                        self.win_tabs.insert(win, tab);
                    }
                    self.splits.insert(win, (side, before, from));
                }
                "thurm_wincmd" => {
                    let action = params.first().and_then(Value::as_str).unwrap_or("");
                    let dir = params.get(1).and_then(Value::as_str).unwrap_or("");
                    let win = params.get(2).and_then(nvim::handle).unwrap_or(0);
                    let count = params.get(3).and_then(Value::as_i64).unwrap_or(0);
                    self.handle_wincmd(action, dir, win, count)?;
                }
                "thurm_win" => {
                    let win = params.first().and_then(nvim::handle).unwrap_or(0);
                    self.current_float = None;
                    self.picker = None;
                    self.current_changed(win)?;
                }
                "thurm_picker" => {
                    self.picker = params.first().and_then(nvim::handle);
                }
                "thurm_float" => {
                    let win = params.first().and_then(nvim::handle).unwrap_or(0);
                    self.current_float = Some(win);
                    self.reconcile_cards()?;
                    self.focus_card_of(win);
                }
                "thurm_reopen" => {
                    if let Some(w) = params.first().and_then(nvim::handle) {
                        let root = self.reopen_to.get(&w).copied().unwrap_or(w);
                        self.reopening.insert(root);
                    }
                }
                "thurm_reopen_to" => {
                    if let (Some(old_w), Some(new_w)) = (
                        params.first().and_then(nvim::handle),
                        params.get(1).and_then(nvim::handle),
                    ) {
                        let root = self.reopen_to.remove(&old_w).unwrap_or(old_w);
                        self.reopen_to.insert(new_w, root);
                        if let Some(tab) = params.get(2).and_then(nvim::handle) {
                            self.win_tabs.insert(new_w, tab);
                        }
                    }
                }
                "thurm_reopen_cancel" => {
                    if let Some(w) = params.first().and_then(nvim::handle) {
                        self.reopening.remove(&w);
                        if let Some(i) = self
                            .panes
                            .iter()
                            .position(|p| p.win.is_none() && p.reopen_from == Some(w))
                        {
                            let mut p = self.panes.remove(i);
                            p.release();
                        }
                    }
                }
                _ => {}
            },
            Message::Response { id, result } => {
                let Some(what) = self.pending.remove(&id) else {
                    if let Err(e) = result {
                        log::warn!("Neovim: {}", nvim::error_text(&e));
                    }
                    return Ok(());
                };
                let result = match result {
                    Ok(v) => v,
                    // Without the UI or windows.lua there is nothing to show: give up, and the
                    // terminals go back as they were.
                    Err(e)
                        if matches!(
                            what,
                            Pending::UiAttach | Pending::ApiInfo | Pending::Setup
                        ) =>
                    {
                        return Err(io::Error::other(format!(
                            "setting up Neovim: {}",
                            nvim::error_text(&e)
                        )));
                    }
                    Err(e) => {
                        log::warn!("Neovim: {}", nvim::error_text(&e));
                        match what {
                            Pending::Statuslines(_) => self.statuslines_in_flight = false,
                            Pending::TabMove(_) => {
                                self.pending_tab_move = None;
                                self.reconcile()?;
                            }
                            _ => {}
                        }
                        return Ok(());
                    }
                };
                match what {
                    Pending::ApiInfo => {
                        let chan = result
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let (cols, rows) = self.editor_size;
                        let text_rows = rows.saturating_sub(1).max(1);
                        self.lua(
                            WINDOWS_LUA,
                            vec![chan.into(), cols.into(), text_rows.into()],
                            Pending::Setup,
                        )?;
                    }
                    Pending::Setup => {
                        let a = result.as_array().cloned().unwrap_or_default();
                        let first = a.first().and_then(nvim::handle).unwrap_or(0);
                        if let Some(anchor) = a.get(1).and_then(nvim::handle) {
                            self.anchors.insert(anchor);
                        }
                        let first_tab = a.get(2).and_then(nvim::handle);
                        if let Some(tab) = first_tab {
                            self.win_tabs.insert(first, tab);
                        }
                        self.current = first;
                        if let Some(p) = self.pane_mut(0) {
                            p.win = Some(first);
                            p.tab = first_tab;
                        }
                        self.asked.insert(first);
                        self.ready = true;
                        self.register_nvim_panes();
                        self.reconcile()?;
                        self.draw_all();
                    }
                    Pending::TabMove(id) => {
                        let pending = self.pending_tab_move.take();
                        if let Some(a) = result.as_array()
                            && let (Some(new_win), Some(new_tab)) =
                                (a.first().and_then(nvim::handle), a.get(1).and_then(nvim::handle))
                        {
                            if let Some(old) = pending {
                                self.win_tabs.remove(&old.old_win);
                                self.splits.remove(&old.old_win);
                                self.asked.remove(&old.old_win);
                            }
                            self.win_tabs.insert(new_win, new_tab);
                            let seen_grid = self.model.grid_of_win(new_win).is_some();
                            let thurm = if let Some(p) = self.pane_mut(id) {
                                p.win = Some(new_win);
                                p.tab = Some(new_tab);
                                p.seen_grid = seen_grid;
                                p.asked_size = None;
                                p.observed_grid_size = None;
                                p.pending_resize_asks.clear();
                                p.nvim_resize_inflight_at = None;
                                p.thurm
                            } else {
                                None
                            };
                            self.current = new_win;
                            self.editor_pane = id;
                            if let (Some(t), Some(ops)) = (thurm, &self.thurm_ops) {
                                self.own_focus = Some((t, Instant::now()));
                                let _ = ops.send(ThurmOp::MoveToNewTab {
                                    pane: t,
                                    target: Some(t),
                                    background: false,
                                });
                            }
                            self.reconcile()?;
                            self.size_editor()?;
                            self.draw_all();
                        } else {
                            self.reconcile()?;
                        }
                    }
                    Pending::Statuslines(ids) => {
                        self.statuslines_in_flight = false;
                        self.set_statuslines(&ids, &result)?;
                        if std::mem::take(&mut self.statuslines_wanted) {
                            self.ask_statuslines()?;
                        }
                    }
                    Pending::UiAttach | Pending::Ignore => {}
                }
            }
            Message::Request { id, method, .. } => {
                self.nvim
                    .refuse(id, &format!("thurm-nvim serves no requests ({method})"))?;
            }
        }
        Ok(())
    }

    fn after_flush(&mut self) -> io::Result<()> {
        if self.ready {
            self.reconcile()?;
            self.detect_nvim_resizes();
            self.reconcile_cards()?;
            if self.statuslines_in_flight {
                self.statuslines_wanted = true;
            } else {
                self.ask_statuslines()?;
            }
        }
        self.draw_all();
        Ok(())
    }

    /// Cards follow their float groups: placed again when a group moves or resizes, closed when
    /// it goes; and the group Neovim's focus is in (a picker taking it) gets a card.
    fn reconcile_cards(&mut self) -> io::Result<()> {
        let groups = self.model.float_groups();
        let mut gone = Vec::new();
        let mut places = Vec::new();
        // Each group to one card (should two cards ever show one group, the first keeps it and
        // the other goes, without closing any window).
        let shown: Vec<Option<&FloatGroup>> = self
            .panes
            .iter()
            .map(|p| p.card.as_ref().map(|c| &c.group))
            .collect();
        let owners = assign_groups(&shown, &groups);
        for (p, owner) in self.panes.iter_mut().zip(owners) {
            let Some(card) = &mut p.card else { continue };
            match owner {
                Some(i) => {
                    let g = &groups[i];
                    card.group = g.clone();
                    if card.shown
                        && g.rect != card.placed
                        && let Some(t) = p.thurm
                    {
                        card.placed = g.rect;
                        places.push((t, card_place(card.anchor, g.rect)));
                    }
                }
                None => gone.push(p.id),
            }
        }
        for id in gone {
            if let Some(i) = self.panes.iter().position(|p| p.id == id) {
                let mut p = self.panes.remove(i);
                p.release();
            }
        }
        if let Some(ops) = &self.thurm_ops {
            for (pane, place) in places {
                let _ = ops.send(ThurmOp::Place { pane, place });
            }
        }
        let Some((i, of_picker)) = card_group(&groups, self.picker, self.current_float) else {
            return Ok(());
        };
        if of_picker {
            self.picker = None;
        }
        let group = groups.into_iter().nth(i).expect("a group card_group found");
        let shown = self
            .panes
            .iter()
            .any(|p| p.card.as_ref().is_some_and(|c| c.shows(&group)));
        let refused = group.members.iter().any(|m| self.no_card.contains(&m.win));
        let anchor = self
            .panes
            .iter()
            .find(|p| p.id == self.editor_pane)
            .and_then(|p| p.thurm);
        let (Some(anchor), Some(ops), false, false) = (anchor, &self.thurm_ops, shown, refused)
        else {
            return Ok(());
        };
        let id = self.next_id;
        self.next_id += 1;
        let mut pane = Pane::new(id, None);
        let size = card_size(group.rect);
        pane.card = Some(Card {
            placed: group.rect,
            group,
            anchor,
            shown: false,
            sizing: None,
        });
        let command = vec![
            self.exe.display().to_string(),
            launch::PANE.into(),
            self.socket.display().to_string(),
            id.to_string(),
        ];
        let _ = ops.send(ThurmOp::Card {
            id,
            command,
            anchor,
            size,
        });
        self.panes.push(pane);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(CARD_OPEN_GRACE);
            let _ = tx.send(Msg::CardTimer(id));
        });
        Ok(())
    }

    /// Shows card pane `id` once Thurm has made it and it has drawn its group at the group's
    /// size (asking for that size first if the group grew), where the group is now.
    fn show_card(&mut self, id: u32) {
        let Some(p) = self.panes.iter_mut().find(|p| p.id == id) else {
            return;
        };
        let (Some(card), Some(pane), true, Some(ops)) =
            (&mut p.card, p.thurm, p.tty.is_some(), &self.thurm_ops)
        else {
            return;
        };
        if card.shown {
            return;
        }
        let size = card_size(card.group.rect);
        if (p.cols, p.rows) != size {
            if card.sizing != Some(size) {
                card.sizing = Some(size);
                let _ = ops.send(ThurmOp::Resize { pane, size });
            }
            return;
        }
        card.shown = true;
        card.placed = card.group.rect;
        let place = card_place(card.anchor, card.group.rect);
        // Not entered yet (a picker reported before it takes the focus): shown without the
        // focus, which `focus_card_of` hands it when Neovim's focus goes in.
        let background = !card.entered(self.current_float);
        if !background {
            self.own_focus = Some((pane, Instant::now()));
        }
        let _ = ops.send(ThurmOp::ShowCard {
            id,
            pane,
            place,
            background,
        });
    }

    /// Neovim's focus went into float `win`: into the card showing it, if there is one.
    fn focus_card_of(&mut self, win: i64) {
        let card = self.panes.iter().find(|p| {
            p.card
                .as_ref()
                .is_some_and(|c| c.shown && c.group.has_win(win))
        });
        if let (Some(p), Some(ops)) = (card, &self.thurm_ops)
            && !p.focused
            && let Some(t) = p.thurm
            && !matches!(self.own_focus, Some((o, at)) if o == t && at.elapsed() < OWN_FOCUS_GRACE)
        {
            self.own_focus = Some((t, Instant::now()));
            let _ = ops.send(ThurmOp::Focus(t));
        }
    }

    /// The floats shown in cards, which their panes leave out: from the moment a card is asked
    /// for, so a picker doesn't show in its pane first. A card that fails or doesn't come up
    /// within [`CARD_OPEN_GRACE`] is dropped, and its pane draws them again.
    fn carded_grids(&self) -> Vec<u64> {
        self.panes
            .iter()
            .filter_map(|p| p.card.as_ref())
            .flat_map(|c| c.group.grids())
            .collect()
    }

    /// Gives new windows panes, and lets panes of closed windows go.
    fn reconcile(&mut self) -> io::Result<()> {
        // Windows that went away.
        let mut gone = Vec::new();
        for p in &mut self.panes {
            if self
                .pending_tab_move
                .as_ref()
                .is_some_and(|m| m.pane_id == p.id)
            {
                continue;
            }
            let Some(w) = p.win else { continue };
            match self.model.grid_of_win(w) {
                Some(_) => p.seen_grid = true,
                None if p.seen_grid => gone.push(p.id),
                None => {}
            }
        }
        for id in gone {
            let Some(i) = self.panes.iter().position(|p| p.id == id) else {
                continue;
            };
            let w = self.panes[i].win;
            if let Some(w) = w
                && self.reopening.remove(&w)
            {
                self.win_tabs.remove(&w);
                self.panes[i].win = None;
                self.panes[i].reopen_from = Some(w);
                self.panes[i].tab = None;
                self.panes[i].seen_grid = false;
                self.panes[i].asked_size = None;
                self.panes[i].observed_grid_size = None;
                self.panes[i].pending_resize_asks.clear();
                self.panes[i].nvim_resize_inflight_at = None;
                continue;
            }
            if let Some(w) = w {
                self.win_tabs.remove(&w);
            }
            let mut p = self.panes.remove(i);
            p.release();
        }
        let live: HashSet<i64> = self.model.wins.values().map(|w| w.win).collect();
        self.asked.retain(|w| live.contains(w));
        self.splits.retain(|w, _| live.contains(w));

        let wins: Vec<(i64, WinKind)> = self
            .model
            .wins
            .values()
            .map(|w| (w.win, w.kind.clone()))
            .collect();
        for (win, kind) in wins {
            match kind {
                WinKind::Ordinary if !self.anchors.contains(&win) && self.asked.insert(win) => {
                    let (c, r) = self.new_window_size(win);
                    self.lua(
                        "thurm_nvim.adopt(...)",
                        vec![win.into(), c.into(), r.into()],
                        Pending::Ignore,
                    )?;
                }
                WinKind::External if !self.panes.iter().any(|p| p.win == Some(win)) => {
                    if self.pending_tab_move.is_some() {
                        continue;
                    }
                    let target_old = self.reopen_to.remove(&win);
                    let reopened = if let Some(old_w) = target_old {
                        self.panes.iter_mut().find(|p| {
                            p.win.is_none()
                                && p.tty.is_some()
                                && p.card.is_none()
                                && p.reopen_from == Some(old_w)
                        })
                    } else {
                        self.panes
                            .iter_mut()
                            .find(|p| p.win.is_none() && p.tty.is_some() && p.card.is_none())
                    };
                    if let Some(p) = reopened {
                        p.win = Some(win);
                        p.reopen_from = None;
                        p.tab = self.win_tabs.get(&win).copied();
                        p.asked_size = None;
                        p.observed_grid_size = None;
                        p.pending_resize_asks.clear();
                        p.nvim_resize_inflight_at = None;
                    } else {
                        self.new_pane(win);
                    }
                }
                _ => {}
            }
        }
        self.size_windows()
    }

    fn has_other_pane_in_tab(&self, win: i64, tab: Option<i64>) -> bool {
        let Some(t) = tab else {
            return false;
        };
        self.panes
            .iter()
            .any(|p| p.card.is_none() && p.tab == Some(t) && p.win.is_some() && p.win != Some(win))
    }

    /// A guess at a new window's size until its pane says: full size for a fresh tab, or half
    /// the pane it splits within the same tab.
    fn new_window_size(&self, win: i64) -> (u16, u16) {
        let tab = self.win_tabs.get(&win).copied();
        let same_tab = self.has_other_pane_in_tab(win, tab);
        let (side, _, from) = self.splits.get(&win).copied().unwrap_or((true, false, 0));
        let p = self
            .panes
            .iter()
            .find(|p| p.win == Some(from) && from != 0)
            .or_else(|| self.current_pane())
            .or(self.panes.first());
        let (c, r) = p
            .map(|p| (p.cols, p.view(false).text_rows()))
            .unwrap_or((80, 22));
        if !same_tab {
            return (c.max(1), r.max(1));
        }
        if side {
            ((c / 2).max(1), r.max(1))
        } else {
            (c.max(1), (r / 2).max(1))
        }
    }

    fn new_pane(&mut self, win: i64) {
        let id = self.next_id;
        self.next_id += 1;
        let tab = self.win_tabs.get(&win).copied();
        let same_tab = self.has_other_pane_in_tab(win, tab);
        let (side, before, from_win) = self.splits.get(&win).copied().unwrap_or((true, false, 0));
        let size = self.new_window_size(win);
        let mut pane = Pane::new(id, Some(win));
        pane.tab = tab;
        let command = vec![
            self.exe.display().to_string(),
            launch::PANE.into(),
            self.socket.display().to_string(),
            id.to_string(),
        ];
        if same_tab {
            let from = self
                .panes
                .iter()
                .find(|p| {
                    p.card.is_none() && p.win == Some(from_win) && from_win != 0 && p.tab == tab
                })
                .or_else(|| {
                    self.panes
                        .iter()
                        .find(|p| p.card.is_none() && p.tab == tab && p.win.is_some())
                })
                .or_else(|| self.current_pane())
                .and_then(|p| p.thurm);
            let dir = match (side, before) {
                (true, false) => SplitDir::Right,
                (true, true) => SplitDir::Left,
                (false, false) => SplitDir::Down,
                (false, true) => SplitDir::Up,
            };
            self.panes.push(pane);
            match &self.thurm_ops {
                Some(ops) => {
                    let _ = ops.send(ThurmOp::Split {
                        id,
                        command,
                        from,
                        dir,
                        size: (size.0, size.1 + 2),
                    });
                }
                None => {
                    let _ = self.tx.send(Msg::Created { id, pane: None });
                }
            }
        } else {
            let target = self
                .current_pane()
                .and_then(|p| p.thurm)
                .or_else(|| {
                    self.panes
                        .iter()
                        .find(|p| p.card.is_none())
                        .and_then(|p| p.thurm)
                });
            let background = win != self.current;
            self.panes.push(pane);
            match &self.thurm_ops {
                Some(ops) => {
                    let _ = ops.send(ThurmOp::NewTab {
                        id,
                        command,
                        target,
                        size: (size.0, size.1 + 2),
                        background,
                    });
                }
                None => {
                    let _ = self.tx.send(Msg::Created { id, pane: None });
                }
            }
        }
    }

    fn current_pane(&self) -> Option<&Pane> {
        self.panes.iter().find(|p| p.win == Some(self.current))
    }

    /// Asks Neovim to size each window to its pane.
    fn size_windows(&mut self) -> io::Result<()> {
        let mut asks = Vec::new();
        for p in &mut self.panes {
            let (Some(w), Some(_)) = (p.win, &p.tty) else {
                continue;
            };
            let size = (p.cols, p.view(false).text_rows());
            if p.asked_size != Some(size)
                && let Some(g) = self.model.grid_of_win(w)
            {
                p.asked_size = Some(size);
                let already_at_size = self
                    .model
                    .grids
                    .get(&g)
                    .is_some_and(|grid| (grid.cols, grid.rows) == size);
                if !already_at_size {
                    if p.pending_resize_asks.len() >= MAX_PENDING_RESIZE_ASKS {
                        p.pending_resize_asks.pop_front();
                    }
                    p.pending_resize_asks.push_back(size);
                    asks.push((w, size));
                }
            }
        }
        for (w, (c, r)) in asks {
            self.lua(
                "thurm_nvim.size(...)",
                vec![w.into(), c.into(), r.into()],
                Pending::Ignore,
            )?;
        }
        Ok(())
    }

    fn detect_nvim_resizes(&mut self) {
        let mut ops_to_send = Vec::new();
        let mut timers = Vec::new();
        for p in &mut self.panes {
            if p.card.is_some() {
                continue;
            }
            let (Some(w), Some(_)) = (p.win, &p.tty) else {
                continue;
            };
            let Some(grid_size) = self
                .model
                .grid_of_win(w)
                .and_then(|g| self.model.grids.get(&g))
                .map(|g| (g.cols, g.rows))
            else {
                continue;
            };
            if p.observed_grid_size == Some(grid_size) {
                continue;
            }
            let prev_observed = p.observed_grid_size;
            p.observed_grid_size = Some(grid_size);

            let Some((old_c, old_r)) = p.asked_size else {
                continue;
            };
            if prev_observed.is_none() {
                continue;
            }
            if grid_size == (old_c, old_r) {
                if let Some(pos) = p.pending_resize_asks.iter().position(|&s| s == grid_size) {
                    p.pending_resize_asks.drain(..=pos);
                }
                continue;
            }
            if let Some(pos) = p.pending_resize_asks.iter().position(|&s| s == grid_size) {
                p.pending_resize_asks.drain(..=pos);
                p.asked_size = Some(grid_size);
                continue;
            }
            let dc =
                (grid_size.0 as i32 - old_c as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let dr =
                (grid_size.1 as i32 - old_r as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            p.asked_size = Some(grid_size);
            if let Some(thurm_pane) = p.thurm {
                p.nvim_resize_inflight_at = Some(Instant::now());
                p.resize_gen = p.resize_gen.wrapping_add(1);
                let generation = p.resize_gen;
                if dc != 0 {
                    ops_to_send.push(ThurmOp::ResizeSplit {
                        id: p.id,
                        pane: thurm_pane,
                        dir: SplitDir::Right,
                        delta_cells: dc,
                        target_cells: None,
                    });
                }
                if dr != 0 {
                    ops_to_send.push(ThurmOp::ResizeSplit {
                        id: p.id,
                        pane: thurm_pane,
                        dir: SplitDir::Down,
                        delta_cells: dr,
                        target_cells: None,
                    });
                }
                if dc != 0 || dr != 0 {
                    timers.push((p.id, generation));
                }
            }
        }
        if let Some(ops) = &self.thurm_ops {
            for op in ops_to_send {
                let _ = ops.send(op);
            }
        }
        for (id, generation) in timers {
            self.schedule_resize_reconcile(id, generation);
        }
    }

    fn schedule_resize_reconcile(&self, id: u32, generation: u64) {
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new()
            .name("nvim-resize-timer".into())
            .spawn(move || {
                std::thread::sleep(RESIZE_RECONCILE_DELAY);
                let _ = tx.send(Msg::ResizeReconcileTimer(id, generation));
            });
    }

    fn register_nvim_panes(&self) {
        let panes: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|p| p.card.is_none())
            .filter_map(|p| p.thurm)
            .collect();
        if !panes.is_empty()
            && let Some(ops) = &self.thurm_ops
        {
            let _ = ops.send(ThurmOp::Register(panes));
        }
    }

    fn handle_thurm_event(&mut self, ev: Event) -> io::Result<()> {
        match ev {
            Event::NvimSplit { pane, dir } => {
                if let Some(win) = self
                    .panes
                    .iter()
                    .find(|p| p.card.is_none() && p.thurm == Some(pane))
                    .and_then(|p| p.win)
                {
                    let (vertical, before) = match dir {
                        SplitDir::Right => (true, false),
                        SplitDir::Left => (true, true),
                        SplitDir::Down => (false, false),
                        SplitDir::Up => (false, true),
                    };
                    self.lua(
                        "thurm_nvim.split_win(...)",
                        vec![win.into(), vertical.into(), before.into()],
                        Pending::Ignore,
                    )?;
                }
            }
            Event::NvimOpen {
                pane,
                path,
                line,
                dir,
                cwd,
            } => {
                if thurm_proto::validate_nvim_open_path(&path).is_err()
                    || line == Some(0)
                    || cwd
                        .as_deref()
                        .is_some_and(|c| thurm_proto::validate_nvim_open_cwd(c).is_err())
                {
                    log::warn!("ignoring invalid NvimOpen payload");
                    return Ok(());
                }
                if let Some(win) = self
                    .panes
                    .iter()
                    .find(|p| p.card.is_none() && p.thurm == Some(pane))
                    .and_then(|p| p.win)
                {
                    let (vertical, before) = match dir {
                        SplitDir::Right => (true, false),
                        SplitDir::Left => (true, true),
                        SplitDir::Down => (false, false),
                        SplitDir::Up => (false, true),
                    };
                    let line_val = line.map(|l| Value::from(l as i64)).unwrap_or(Value::Nil);
                    let cwd_val = cwd.map(Value::from).unwrap_or(Value::Nil);
                    self.lua(
                        "thurm_nvim.open_file(...)",
                        vec![
                            win.into(),
                            path.into(),
                            line_val,
                            vertical.into(),
                            before.into(),
                            cwd_val,
                        ],
                        Pending::Ignore,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_wincmd(&mut self, action: &str, dir: &str, win: i64, count: i64) -> io::Result<()> {
        let Some(p) = self
            .panes
            .iter_mut()
            .find(|p| p.card.is_none() && p.win == Some(win))
        else {
            return Ok(());
        };
        let pane_id = p.id;
        let tab = p.tab;
        let Some(thurm_pane) = p.thurm else {
            return Ok(());
        };
        let parse_dir = |s: &str| match s {
            "h" | "H" => Some(SplitDir::Left),
            "j" | "J" => Some(SplitDir::Down),
            "k" | "K" => Some(SplitDir::Up),
            "l" | "L" => Some(SplitDir::Right),
            _ => None,
        };
        match action {
            "focus" => {
                if let (Some(d), Some(ops)) = (parse_dir(dir), &self.thurm_ops) {
                    let _ = ops.send(ThurmOp::FocusNeighbor {
                        pane: thurm_pane,
                        dir: d,
                        count: count.max(0).min(u32::MAX as i64) as u32,
                    });
                }
            }
            "move" => {
                if let (Some(d), Some(ops)) = (parse_dir(dir), &self.thurm_ops) {
                    let _ = ops.send(ThurmOp::MoveToEdge {
                        pane: thurm_pane,
                        dir: d,
                    });
                }
            }
            "resize" => {
                let d = if dir == "h" {
                    SplitDir::Right
                } else {
                    SplitDir::Down
                };
                let target_cells = Some(if count > 0 {
                    count.min(u16::MAX as i64) as u16
                } else {
                    u16::MAX
                });
                p.nvim_resize_inflight_at = Some(Instant::now());
                p.resize_gen = p.resize_gen.wrapping_add(1);
                let generation = p.resize_gen;
                if let Some(ops) = &self.thurm_ops {
                    let _ = ops.send(ThurmOp::ResizeSplit {
                        id: pane_id,
                        pane: thurm_pane,
                        dir: d,
                        delta_cells: 0,
                        target_cells,
                    });
                    self.schedule_resize_reconcile(pane_id, generation);
                }
            }
            "swap" => {
                if let Some(ops) = &self.thurm_ops {
                    let _ = ops.send(ThurmOp::Swap {
                        pane: thurm_pane,
                        count: count.max(0).min(u32::MAX as i64) as u32,
                    });
                }
            }
            "rotate" => {
                if let Some(ops) = &self.thurm_ops {
                    let _ = ops.send(ThurmOp::Rotate {
                        pane: thurm_pane,
                        reverse: dir == "rev" || dir == "R",
                        count: count.clamp(1, 64) as u32,
                    });
                }
            }
            "equalize" => {
                if let Some(ops) = &self.thurm_ops {
                    let _ = ops.send(ThurmOp::Equalize(thurm_pane));
                }
            }
            "tab"
                if tab.is_some()
                    && self.has_other_pane_in_tab(win, tab)
                    && self.pending_tab_move.is_none() =>
            {
                self.pending_tab_move = Some(PendingTabMove {
                    pane_id,
                    old_win: win,
                });
                self.lua(
                    "return thurm_nvim.move_to_tab(...)",
                    vec![win.into()],
                    Pending::TabMove(pane_id),
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The editor (and so the message grid and editor floats) takes the current pane's size.
    fn size_editor(&mut self) -> io::Result<()> {
        let Some(size) = self
            .current_pane()
            .filter(|p| p.tty.is_some())
            .map(|p| (p.cols, p.rows))
        else {
            return Ok(());
        };
        if size != self.editor_size {
            self.editor_size = size;
            self.request(
                "nvim_ui_try_resize",
                vec![size.0.into(), size.1.into()],
                Pending::Ignore,
            )?;
        }
        Ok(())
    }

    fn current_changed(&mut self, win: i64) -> io::Result<()> {
        let suppressed = matches!(
            self.suppressed_win_echo,
            Some((w, at)) if w == win && at.elapsed() < OWN_FOCUS_GRACE
        );
        if suppressed {
            self.suppressed_win_echo = None;
        }
        self.current = win;
        if let Some(id) = self.current_pane().map(|p| p.id) {
            self.editor_pane = id;
        }
        self.size_editor()?;
        if !suppressed {
            let target = self
                .current_pane()
                .and_then(|p| if p.focused { None } else { p.thurm });
            if let (Some(t), Some(ops)) = (target, &self.thurm_ops) {
                self.own_focus = Some((t, Instant::now()));
                let _ = ops.send(ThurmOp::Focus(t));
            }
        }
        self.draw_all();
        Ok(())
    }

    fn ask_statuslines(&mut self) -> io::Result<()> {
        let shown: Vec<(u32, i64, u16)> = self
            .panes
            .iter()
            .filter_map(|p| Some((p.id, p.win?, p.cols)))
            .collect();
        if shown.is_empty() {
            return Ok(());
        }
        let wins = shown.iter().map(|(_, w, _)| Value::from(*w)).collect();
        let widths = shown.iter().map(|(_, _, c)| Value::from(*c)).collect();
        self.statuslines_in_flight = true;
        self.lua(
            "return thurm_nvim.statuslines(...)",
            vec![Value::Array(wins), Value::Array(widths)],
            Pending::Statuslines(shown.iter().map(|(id, _, _)| *id).collect()),
        )
    }

    fn set_statuslines(&mut self, ids: &[u32], result: &Value) -> io::Result<()> {
        let Some(all) = result.as_array() else {
            return Ok(());
        };
        let mut changed = false;
        for (id, v) in ids.iter().zip(all) {
            let cells = v.as_array().map(|cells| {
                let mut out = Vec::new();
                for c in cells {
                    let Some(parts) = c.as_array() else { continue };
                    let text = parts.first().and_then(Value::as_str).unwrap_or(" ");
                    let width = parts
                        .get(1)
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .clamp(1, 2) as u8;
                    let attrs = match parts.get(2) {
                        Some(Value::Map(m)) => style_from_get_hl(m),
                        _ => Default::default(),
                    };
                    let style = self.model.styles.resolve_style(attrs);
                    // Text from a file can hold control characters: shown as Neovim shows
                    // them, never sent to the terminal.
                    if let Some(shown) = crate::cell::visible_control(text) {
                        for ch in shown.chars() {
                            out.push(FrameCell {
                                text: Text::new(ch.encode_utf8(&mut [0; 4])),
                                width: 1,
                                style,
                            });
                        }
                        continue;
                    }
                    out.push(FrameCell {
                        text: Text::new(text),
                        width,
                        style,
                    });
                    if width == 2 {
                        out.push(FrameCell {
                            text: Text::EMPTY,
                            width: 0,
                            style,
                        });
                    }
                }
                out
            });
            if let Some(p) = self.pane_mut(*id)
                && p.status != cells
            {
                let had = p.status.is_some();
                changed |= had != cells.is_some();
                p.status = cells;
            }
        }
        if changed {
            self.size_windows()?;
        }
        self.draw_all();
        Ok(())
    }

    fn on_input(&mut self, id: u32, bytes: &[u8]) -> io::Result<()> {
        let tx = self.tx.clone();
        let Some(p) = self.pane_mut(id) else {
            return Ok(());
        };
        p.reads += 1;
        let events = p.parser.feed(bytes);
        if p.parser.pending_escape() {
            // Wait a moment for the rest of a sequence; nothing more and it was Escape.
            let reads = p.reads;
            std::thread::spawn(move || {
                std::thread::sleep(ESCAPE_DELAY);
                let _ = tx.send(Msg::EscapeTimer(id, reads));
            });
        }
        self.input_events(id, events)
    }

    fn input_events(&mut self, id: u32, events: Vec<InputEvent>) -> io::Result<()> {
        let Some(p) = self.pane_mut(id) else {
            return Ok(());
        };
        let (win, rows) = (p.win, p.view(false).text_rows());
        let grid = win.and_then(|w| self.model.grid_of_win(w));
        for ev in events {
            match ev {
                InputEvent::FocusIn => self.focus_report(id, true)?,
                InputEvent::FocusOut => self.focus_report(id, false)?,
                InputEvent::Keys(keys) => {
                    self.make_current(win)?;
                    self.request("nvim_input", vec![keys.into()], Pending::Ignore)?;
                }
                InputEvent::PasteStart => {
                    if let Some(p) = self.pane_mut(id) {
                        p.pasting = false;
                    }
                }
                // One paste, however many reads it took: phase 1, then 2s, then 3.
                InputEvent::Paste(text) => {
                    self.make_current(win)?;
                    let Some(p) = self.pane_mut(id) else { continue };
                    let phase = if std::mem::replace(&mut p.pasting, true) {
                        2
                    } else {
                        1
                    };
                    self.request(
                        "nvim_paste",
                        vec![text.into(), true.into(), phase.into()],
                        Pending::Ignore,
                    )?;
                }
                InputEvent::PasteEnd => {
                    let Some(p) = self.pane_mut(id) else { continue };
                    if std::mem::take(&mut p.pasting) {
                        self.request(
                            "nvim_paste",
                            vec!["".into(), true.into(), 3.into()],
                            Pending::Ignore,
                        )?;
                    }
                }
                InputEvent::Mouse(m) => {
                    if let Some((g, row, col)) = self.card_hit(id, m.row as i32, m.col as i32) {
                        self.request(
                            "nvim_input_mouse",
                            vec![
                                m.button.into(),
                                m.action.into(),
                                m.modifier.into(),
                                g.into(),
                                row.into(),
                                col.into(),
                            ],
                            Pending::Ignore,
                        )?;
                        continue;
                    }
                    let Some(g) = grid else { continue };
                    if m.row >= rows {
                        continue;
                    }
                    let (g, row, col) = self.hit(g, m.row as i32, m.col as i32);
                    self.request(
                        "nvim_input_mouse",
                        vec![
                            m.button.into(),
                            m.action.into(),
                            m.modifier.into(),
                            g.into(),
                            row.into(),
                            col.into(),
                        ],
                        Pending::Ignore,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// The grid under (`row`, `col`) of window grid `g`: the topmost float there, else `g`;
    /// and the cell in it.
    fn hit(&self, g: u64, row: i32, col: i32) -> (u64, i32, i32) {
        for (fg, at) in self.model.floats_on(g).into_iter().rev() {
            let Some(f) = self.model.grids.get(&fg) else {
                continue;
            };
            let (r, c) = (row - at.row, col - at.col);
            if r >= 0 && c >= 0 && r < f.rows as i32 && c < f.cols as i32 {
                return (fg, r, c);
            }
        }
        (g, row, col)
    }

    /// In card pane `id`: the grid under (`row`, `col`), topmost first, and the cell in it.
    fn card_hit(&self, id: u32, row: i32, col: i32) -> Option<(u64, i32, i32)> {
        let card = self.panes.iter().find(|p| p.id == id)?.card.as_ref()?;
        let mut members = card.group.members.clone();
        members.sort_by_key(|m| std::cmp::Reverse(m.order()));
        let (r, c) = (row + card.group.rect.row, col + card.group.rect.col);
        members
            .iter()
            .find(|m| {
                r >= m.rect.row
                    && c >= m.rect.col
                    && r < m.rect.row + m.rect.rows
                    && c < m.rect.col + m.rect.cols
            })
            .map(|m| (m.grid, r - m.rect.row, c - m.rect.col))
    }

    /// Typing into a pane whose window isn't current: it is now.
    fn make_current(&mut self, win: Option<i64>) -> io::Result<()> {
        if let Some(w) = win
            && w != self.current
        {
            self.suppressed_win_echo = Some((w, Instant::now()));
            self.current = w;
            if let Some(id) = self.current_pane().map(|p| p.id) {
                self.editor_pane = id;
            }
            self.lua("thurm_nvim.focus_win(...)", vec![w.into()], Pending::Ignore)?;
        }
        Ok(())
    }

    fn focus_report(&mut self, id: u32, focused: bool) -> io::Result<()> {
        let Some(p) = self.pane_mut(id) else {
            return Ok(());
        };
        p.focused = focused;
        let (thurm, win) = (p.thurm, p.win);
        if focused {
            if !self.ui_focused {
                self.ui_focused = true;
                self.request("nvim_ui_set_focus", vec![true.into()], Pending::Ignore)?;
            }
            // Our own focus change still landing: reports from other panes are stale.
            let stale = matches!(self.own_focus, Some((t, at)) if Some(t) != thurm && at.elapsed() < OWN_FOCUS_GRACE);
            if Some(thurm).flatten().is_some()
                && self.own_focus.is_some_and(|(t, _)| Some(t) == thurm)
            {
                self.own_focus = None;
            }
            if !stale {
                // Into a card: its group's input, unless Neovim's focus is in the group already.
                let current_float = self.current_float;
                let card_target = self
                    .panes
                    .iter()
                    .find(|p| p.id == id)
                    .and_then(|p| p.card.as_ref())
                    .and_then(|c| {
                        let inside = current_float.is_some_and(|w| c.group.has_win(w));
                        if inside { None } else { c.group.focus_target() }
                    });
                match card_target {
                    Some(w) => {
                        self.current_float = Some(w);
                        self.request("nvim_set_current_win", vec![w.into()], Pending::Ignore)?;
                    }
                    None => self.make_current(win)?,
                }
                self.size_editor()?;
                self.draw_all();
            }
        } else {
            self.focus_gen += 1;
            let generation = self.focus_gen;
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(FOCUS_OUT_DELAY);
                let _ = tx.send(Msg::FocusOutTimer(generation));
            });
        }
        Ok(())
    }

    /// A pane's helper hung up (the pane closed): its window closes. The last one ends the
    /// session (false), as closing the terminal Neovim runs in would: Neovim is hung up on and
    /// keeps the swap files of unsaved changes. Never `:qa!`, which would throw them away.
    fn pane_gone(&mut self, id: u32) -> io::Result<bool> {
        let Some(i) = self.panes.iter().position(|p| p.id == id) else {
            return Ok(true);
        };
        let mut p = self.panes.remove(i);
        p.release();
        // A card closed by hand closes its picker: the windows taking the focus (its input and
        // list) go, and the picker takes the rest with it. A popup that only touched it (a
        // notification) is left alone, and back in its pane.
        if let Some(card) = &p.card {
            for m in card.group.members.iter().filter(|m| m.focusable) {
                self.lua("thurm_nvim.close(...)", vec![m.win.into()], Pending::Ignore)?;
            }
            self.draw_all();
            return Ok(true);
        }
        if self
            .panes
            .iter()
            .all(|p| p.card.is_some() || (p.tty.is_none() && p.win.is_none()))
        {
            return Ok(false);
        }
        if let Some(w) = p.win {
            self.win_tabs.remove(&w);
            self.lua("thurm_nvim.close(...)", vec![w.into()], Pending::Ignore)?;
        }
        Ok(true)
    }

    fn draw_all(&mut self) {
        let skip = self.carded_grids();
        for i in 0..self.panes.len() {
            let p = &self.panes[i];
            if p.tty.is_none() {
                continue;
            }
            let frame = match &p.card {
                Some(card) => compose_card(&self.model, p.cols, p.rows, &card.group),
                None => {
                    let mut view = p.view(p.id == self.editor_pane);
                    view.grid = p.win.and_then(|w| self.model.grid_of_win(w));
                    view.skip = &skip;
                    compose(&self.model, &view)
                }
            };
            let p = &mut self.panes[i];
            let mut out = Vec::new();
            p.renderer.draw(&frame, &mut out);
            if let Some(t) = &mut p.tty
                && t.file.write_all(&out).is_err()
            {
                let _ = self.tx.send(Msg::HelperGone(p.id));
            }
        }
        self.model.clear_pending_scrolls();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::Member;

    fn group(wins: &[i64]) -> FloatGroup {
        let rect = Rect {
            row: 0,
            col: 0,
            rows: 1,
            cols: 2,
        };
        FloatGroup {
            tops: wins.iter().map(|w| *w as u64).collect(),
            members: wins
                .iter()
                .map(|&win| Member {
                    grid: win as u64,
                    win,
                    rect,
                    focusable: true,
                    zindex: 50,
                    compindex: 0,
                })
                .collect(),
            rect,
        }
    }

    #[test]
    fn an_unentered_pickers_card_shows_in_the_background() {
        let card = Card {
            group: group(&[1, 2]),
            placed: group(&[1, 2]).rect,
            anchor: 1,
            shown: false,
            sizing: None,
        };
        // Reported before Neovim enters it: showing it mustn't take the focus.
        assert!(!card.entered(None));
        assert!(!card.entered(Some(7)));
        // Neovim's focus is in it already.
        assert!(card.entered(Some(2)));
    }

    #[test]
    fn a_new_picker_gets_its_card_before_the_focused_one() {
        let groups = [group(&[1]), group(&[2])];
        // A second picker reported while Neovim's focus is still in the first.
        assert_eq!(card_group(&groups, Some(2), Some(1)), Some((1, true)));
        // Not drawn yet: the focused float's group, and the report waits.
        assert_eq!(card_group(&groups, Some(9), Some(1)), Some((0, false)));
        assert_eq!(card_group(&groups, None, Some(2)), Some((1, false)));
        assert_eq!(card_group(&groups, None, None), None);
    }

    #[test]
    fn a_merged_group_goes_to_one_card() {
        let (a, b) = (group(&[1]), group(&[2]));
        // Two cards showing one group: the first keeps it.
        let merged = [group(&[1, 2])];
        assert_eq!(
            assign_groups(&[Some(&a), None, Some(&b)], &merged),
            vec![Some(0), None, None]
        );
        // Apart, each keeps its own; a card whose group is gone shows nothing.
        let apart = [group(&[2]), group(&[1])];
        assert_eq!(
            assign_groups(&[Some(&a), Some(&b)], &apart),
            vec![Some(1), Some(0)]
        );
        assert_eq!(assign_groups(&[Some(&group(&[9]))], &apart), vec![None]);
    }

    fn test_daemon() -> (Daemon, Receiver<Msg>, Receiver<ThurmOp>, UnixStream) {
        let (tx, rx) = unbounded();
        let (ops_tx, ops_rx) = unbounded();
        let (a, b) = UnixStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        let mut d = Daemon::new(
            tx,
            Nvim::new(a),
            PathBuf::from("thurm-nvim"),
            PathBuf::from("/tmp/s"),
        );
        d.thurm_ops = Some(ops_tx);
        d.ready = true;
        (d, rx, ops_rx, b)
    }

    fn dummy_tty() -> Tty {
        Tty {
            file: File::open("/dev/null").unwrap(),
            saved: None,
        }
    }

    fn ev(name: &str, args: Vec<Value>) -> Value {
        Value::Array(vec![name.into(), Value::Array(args)])
    }

    fn flush_ev() -> Value {
        Value::Array(vec!["flush".into(), Value::Array(vec![])])
    }

    #[test]
    fn new_window_size_full_for_new_tab_and_halved_for_same_tab_split() {
        let (mut d, _rx, _ops, _sock) = test_daemon();
        let mut p0 = Pane::new(0, Some(1000));
        p0.tab = Some(1);
        p0.thurm = Some(10);
        p0.cols = 80;
        p0.rows = 24;
        d.panes.push(p0);
        d.current = 1000;

        // Fresh tab gets full (cols, text_rows).
        d.win_tabs.insert(1001, 2);
        assert_eq!(d.new_window_size(1001), (80, 23));

        // Same tab split halves along the split axis.
        d.win_tabs.insert(1002, 1);
        d.splits.insert(1002, (true, false, 1000));
        assert_eq!(d.new_window_size(1002), (40, 23));

        d.win_tabs.insert(1003, 1);
        d.splits.insert(1003, (false, false, 1000));
        assert_eq!(d.new_window_size(1003), (80, 11));
    }

    #[test]
    fn resize_echo_suppression_and_nvim_resize_delta_relay() {
        let (mut d, _rx, ops_rx, _sock) = test_daemon();
        let mut p0 = Pane::new(0, Some(1000));
        p0.tab = Some(1);
        p0.thurm = Some(10);
        p0.cols = 40;
        p0.rows = 21; // text_rows = 20
        d.panes.push(p0);
        d.current = 1000;

        // No tty / asked_size yet -> grid_resize must not emit ResizeSplit.
        d.model.apply_redraw(&[
            ev("grid_resize", vec![2.into(), 30.into(), 15.into()]),
            ev("win_external_pos", vec![2.into(), 1000.into()]),
            flush_ev(),
        ]);
        d.detect_nvim_resizes();
        assert!(ops_rx.try_recv().is_err());

        // Attach tty and let size_windows ask (40, 20).
        d.panes[0].tty = Some(dummy_tty());
        d.size_windows().unwrap();
        assert_eq!(d.panes[0].asked_size, Some((40, 20)));
        assert!(d.panes[0].pending_resize_asks.contains(&(40, 20)));

        // First observation sets baseline without emitting ResizeSplit.
        d.detect_nvim_resizes();
        assert!(ops_rx.try_recv().is_err());

        // Thurm-driven echoed grid_resize to (40, 20) is suppressed.
        d.model.apply_redraw(&[
            ev("grid_resize", vec![2.into(), 40.into(), 20.into()]),
            flush_ev(),
        ]);
        d.detect_nvim_resizes();
        assert!(d.panes[0].pending_resize_asks.is_empty());
        assert!(ops_rx.try_recv().is_err());

        // Neovim-driven resize to (46, 20) emits ResizeSplit(+6) once.
        d.model.apply_redraw(&[
            ev("grid_resize", vec![2.into(), 46.into(), 20.into()]),
            flush_ev(),
        ]);
        d.detect_nvim_resizes();
        match ops_rx.try_recv().unwrap() {
            ThurmOp::ResizeSplit {
                pane,
                dir,
                delta_cells,
                target_cells,
                ..
            } => {
                assert_eq!((pane, dir, delta_cells, target_cells), (10, SplitDir::Right, 6, None));
            }
            _ => panic!("expected ResizeSplit"),
        }
        assert!(ops_rx.try_recv().is_err());

        // <C-w>| and 30<C-w>_ emit target_cells directly.
        d.handle_wincmd("resize", "h", 1000, 0).unwrap();
        d.handle_wincmd("resize", "v", 1000, 30).unwrap();
        match ops_rx.try_recv().unwrap() {
            ThurmOp::ResizeSplit {
                dir,
                delta_cells,
                target_cells,
                ..
            } => assert_eq!((dir, delta_cells, target_cells), (SplitDir::Right, 0, Some(u16::MAX))),
            _ => panic!("expected ResizeSplit"),
        }
        match ops_rx.try_recv().unwrap() {
            ThurmOp::ResizeSplit {
                dir,
                delta_cells,
                target_cells,
                ..
            } => assert_eq!((dir, delta_cells, target_cells), (SplitDir::Down, 0, Some(30))),
            _ => panic!("expected ResizeSplit"),
        }
    }

    #[test]
    fn focus_echo_suppression_updates_state_without_bouncing_focus() {
        let (mut d, _rx, ops_rx, _sock) = test_daemon();
        let mut p0 = Pane::new(0, Some(1000));
        p0.thurm = Some(10);
        p0.focused = false;
        let mut p1 = Pane::new(1, Some(1001));
        p1.thurm = Some(20);
        p1.focused = false;
        d.panes.push(p0);
        d.panes.push(p1);
        d.current = 1000;
        d.editor_pane = 0;

        // Thurm-driven FocusIn -> make_current(1001) sets suppressed_win_echo.
        d.make_current(Some(1001)).unwrap();
        assert_eq!(d.current, 1001);
        assert_eq!(d.editor_pane, 1);

        // Echoed thurm_win(1001) updates state cleanly while suppressing ThurmOp::Focus.
        d.current_changed(1001).unwrap();
        assert_eq!(d.current, 1001);
        assert_eq!(d.editor_pane, 1);
        assert!(ops_rx.try_recv().is_err());

        // Neovim-initiated switch to 1000 (not focused in Thurm) emits ThurmOp::Focus(10).
        d.current_changed(1000).unwrap();
        assert_eq!(d.current, 1000);
        assert_eq!(d.editor_pane, 0);
        assert!(matches!(ops_rx.try_recv(), Ok(ThurmOp::Focus(10))));

        // Already-focused pane never emits ThurmOp::Focus.
        d.panes[1].focused = true;
        d.current_changed(1001).unwrap();
        assert!(ops_rx.try_recv().is_err());
    }

    #[test]
    fn nvim_split_and_open_route_safely_and_reject_invalid_paths() {
        let (mut d, _rx, _ops, mut sock) = test_daemon();
        let mut p0 = Pane::new(0, Some(1000));
        p0.thurm = Some(10);
        d.panes.push(p0);

        // Control chars rejected defensively.
        d.handle_thurm_event(Event::NvimOpen {
            pane: 10,
            path: "bad\npath".into(),
            line: Some(1),
            dir: SplitDir::Right,
            cwd: None,
        })
        .unwrap();
        d.nvim.flush().unwrap();
        let err = nvim::read_message(&mut sock).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        // Valid NvimSplit and NvimOpen with special filename pass structured args.
        d.handle_thurm_event(Event::NvimSplit {
            pane: 10,
            dir: SplitDir::Left,
        })
        .unwrap();
        d.handle_thurm_event(Event::NvimOpen {
            pane: 10,
            path: "+!touch pwned".into(),
            line: Some(7),
            dir: SplitDir::Right,
            cwd: Some("~/work".into()),
        })
        .unwrap();
        d.nvim.flush().unwrap();
        let Message::Request {
            method: m1_method,
            params: m1_params,
            ..
        } = nvim::read_message(&mut sock).unwrap().unwrap()
        else {
            panic!("expected NvimSplit Message::Request")
        };
        assert_eq!(m1_method, "nvim_exec_lua");
        assert_eq!(
            m1_params,
            vec![
                Value::from("thurm_nvim.split_win(...)"),
                Value::Array(vec![Value::from(1000), Value::from(true), Value::from(true)]),
            ]
        );

        let Message::Request {
            method: m2_method,
            params: m2_params,
            ..
        } = nvim::read_message(&mut sock).unwrap().unwrap()
        else {
            panic!("expected NvimOpen Message::Request")
        };
        assert_eq!(m2_method, "nvim_exec_lua");
        assert_eq!(m2_params[0].as_str(), Some("thurm_nvim.open_file(...)"));
        let args = m2_params[1].as_array().expect("open_file args array");
        assert_eq!(args[0].as_i64(), Some(1000));
        assert_eq!(args[1].as_str(), Some("+!touch pwned"));
        assert_eq!(args[2].as_i64(), Some(7));
        assert_eq!(args[3].as_bool(), Some(true));
        assert_eq!(args[4].as_bool(), Some(false));
        assert_eq!(args[5].as_str(), Some("~/work"));
    }

    #[test]
    fn multi_window_reopen_to_rebinds_each_pane_to_its_exact_origin() {
        let (mut d, _rx, ops_rx, _sock) = test_daemon();
        let mut p0 = Pane::new(0, Some(1000));
        p0.tab = Some(1);
        p0.thurm = Some(10);
        p0.tty = Some(dummy_tty());
        p0.seen_grid = true;
        let mut p1 = Pane::new(1, Some(1003));
        p1.tab = Some(1);
        p1.thurm = Some(20);
        p1.tty = Some(dummy_tty());
        p1.seen_grid = true;
        d.panes.push(p0);
        d.panes.push(p1);
        d.win_tabs.insert(1000, 1);
        d.win_tabs.insert(1003, 1);

        // Both windows close & reopen across :tabclose on Tab 2.
        d.on_nvim(Message::Notification {
            method: "thurm_reopen".into(),
            params: vec![1000.into()],
        })
        .unwrap();
        d.on_nvim(Message::Notification {
            method: "thurm_reopen".into(),
            params: vec![1003.into()],
        })
        .unwrap();
        d.on_nvim(Message::Notification {
            method: "thurm_reopen_to".into(),
            params: vec![1000.into(), 1007.into(), 1.into()],
        })
        .unwrap();
        d.on_nvim(Message::Notification {
            method: "thurm_reopen_to".into(),
            params: vec![1003.into(), 1006.into(), 1.into()],
        })
        .unwrap();

        // Redraw removes old windows 1000/1003 and opens 1006/1007 in reverse order.
        d.model.apply_redraw(&[
            ev("grid_resize", vec![10.into(), 40.into(), 20.into()]),
            ev("grid_resize", vec![11.into(), 40.into(), 20.into()]),
            ev("win_external_pos", vec![10.into(), 1006.into()]),
            ev("win_external_pos", vec![11.into(), 1007.into()]),
            flush_ev(),
        ]);
        d.reconcile().unwrap();

        assert_eq!(d.panes.len(), 2);
        assert_eq!((d.panes[0].thurm, d.panes[0].win, d.panes[0].tab), (Some(10), Some(1007), Some(1)));
        assert_eq!((d.panes[1].thurm, d.panes[1].win, d.panes[1].tab), (Some(20), Some(1006), Some(1)));
        assert!(ops_rx.try_recv().is_err(), "no duplicate panes created");
    }
}
