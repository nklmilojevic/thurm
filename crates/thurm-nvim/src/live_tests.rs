//! `windows.lua` against a real Neovim (skipped when `nvim` isn't on PATH).

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, unbounded};
use rmpv::Value;

use crate::grid::{Model, WinKind};
use crate::nvim::{self, Message, Nvim};

const WINDOWS_LUA: &str = include_str!("windows.lua");

struct Live {
    child: Child,
    nvim: Nvim,
    rx: Receiver<Message>,
    model: Model,
    notes: Vec<(String, Vec<Value>)>,
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Live {
    fn start() -> Option<Live> {
        let dir = std::env::temp_dir().join(format!(
            "tn-live-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("n.sock");
        let nvim_bin = std::env::var_os("THURM_NVIM").unwrap_or_else(|| "nvim".into());
        let child = Command::new(nvim_bin)
            .args(["--clean", "-i", "NONE", "--headless", "--listen"])
            .arg(&sock)
            .env("XDG_STATE_HOME", &dir)
            .env("XDG_DATA_HOME", &dir)
            .env("XDG_CACHE_HOME", &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(12);
        let stream = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("nvim socket: {e}"),
            }
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (tx, rx) = unbounded();
        std::thread::spawn(move || {
            while let Ok(Some(m)) = nvim::read_message(&mut reader) {
                if tx.send(m).is_err() {
                    return;
                }
            }
        });
        Some(Live {
            child,
            nvim: Nvim::new(stream),
            rx,
            model: Model::default(),
            notes: Vec::new(),
            _dir: TempDir(dir),
        })
    }

    /// Sends a request and pumps messages until its answer.
    fn call(&mut self, method: &str, params: Vec<Value>) -> Result<Value, String> {
        let id = self.nvim.request(method, params).unwrap();
        self.nvim.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Message::Response { id: got, result }) if got == id => {
                    return result.map_err(|e| nvim::error_text(&e));
                }
                Ok(m) => self.take(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let status = self.child.try_wait();
                    panic!("nvim disconnected before answering {method} (child={status:?}, notes={:?})", self.notes);
                }
            }
        }
        let status = self.child.try_wait();
        panic!("no answer to {method} (child={status:?}, notes={:?})", self.notes)
    }

    fn take(&mut self, m: Message) {
        match m {
            Message::Notification { method, params } if method == "redraw" => {
                self.model.apply_redraw(&params);
            }
            Message::Notification { method, params } => self.notes.push((method, params)),
            _ => {}
        }
    }

    /// Pumps messages for a while (Neovim's scheduled callbacks and redraws).
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if let Ok(m) = self.rx.recv_timeout(Duration::from_millis(50)) {
                self.take(m);
            }
        }
    }

    fn lua(&mut self, code: &str, args: Vec<Value>) -> Result<Value, String> {
        self.call("nvim_exec_lua", vec![code.into(), Value::Array(args)])
    }

    fn kind(&self, win: i64) -> Option<WinKind> {
        self.model
            .wins
            .values()
            .find(|w| w.win == win)
            .map(|w| w.kind.clone())
    }

    fn note(&self, name: &str) -> Option<&Vec<Value>> {
        self.notes
            .iter()
            .rev()
            .find(|(m, _)| m == name)
            .map(|(_, p)| p)
    }
}

fn setup(live: &mut Live) -> (i64, i64) {
    let opts = Value::Map(
        ["ext_linegrid", "ext_multigrid", "rgb"]
            .iter()
            .map(|k| (Value::from(*k), Value::from(true)))
            .collect(),
    );
    live.call("nvim_ui_attach", vec![40.into(), 12.into(), opts])
        .unwrap();
    let info = live.call("nvim_get_api_info", vec![]).unwrap();
    let chan = info.as_array().unwrap()[0].as_i64().unwrap();
    let r = live
        .lua(WINDOWS_LUA, vec![chan.into(), 40.into(), 10.into()])
        .unwrap();
    let a = r.as_array().unwrap();
    let first = nvim::handle(&a[0]).unwrap();
    let anchor = nvim::handle(&a[1]).unwrap();
    assert!(nvim::handle(&a[2]).is_some(), "setup returns first_tab");
    live.settle();
    (first, anchor)
}

#[test]
fn windows_become_external_and_report_splits() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, anchor) = setup(&mut live);
    assert_ne!(first, anchor);
    assert_eq!(live.kind(first), Some(WinKind::External));
    let grid = live.model.grid_of_win(first).unwrap();
    assert_eq!(
        (live.model.grids[&grid].cols, live.model.grids[&grid].rows),
        (40, 10)
    );
    assert_eq!(
        live.note("thurm_win").and_then(|p| nvim::handle(&p[0])),
        Some(first)
    );

    // :vsplit: a split note (side by side), and an ordinary window to adopt.
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let split = live.note("thurm_split").expect("a split note").clone();
    let new = nvim::handle(&split[0]).unwrap();
    assert_eq!(split[1].as_bool(), Some(true));
    assert_eq!(nvim::handle(&split[3]), Some(first));
    assert_eq!(live.kind(new), Some(WinKind::Ordinary));
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![new.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    assert_eq!(live.kind(new), Some(WinKind::External));

    // Sizing.
    live.lua(
        "thurm_nvim.size(...)",
        vec![new.into(), 30.into(), 7.into()],
    )
    .unwrap();
    live.settle();
    let g = live.model.grid_of_win(new).unwrap();
    assert_eq!(
        (live.model.grids[&g].cols, live.model.grids[&g].rows),
        (30, 7)
    );

    // Statuslines: both windows, as cells.
    let st = live
        .lua(
            "return thurm_nvim.statuslines(...)",
            vec![
                Value::Array(vec![first.into(), new.into()]),
                Value::Array(vec![40.into(), 30.into()]),
            ],
        )
        .unwrap();
    let st = st.as_array().unwrap();
    let text: String = st[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_array().unwrap()[0].as_str().unwrap().to_owned())
        .collect();
    assert!(text.contains("0,0-1"), "{text:?}");
    assert_eq!(st[1].as_array().unwrap().len(), 30);

    // Closing one: its grid goes.
    live.lua("thurm_nvim.close(...)", vec![new.into()]).unwrap();
    live.settle();
    assert_eq!(live.kind(new), None);
}

#[test]
fn close_of_the_last_window_reopens_it_and_quit_quits() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    live.call("nvim_command", vec!["close".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.note("thurm_reopen").and_then(|p| nvim::handle(&p[0])),
        Some(first)
    );
    let reopened: Vec<i64> = live
        .model
        .wins
        .values()
        .filter(|w| w.kind == WinKind::External)
        .map(|w| w.win)
        .collect();
    assert_eq!(reopened.len(), 1);
    assert_ne!(reopened[0], first);

    // :q in the last window quits Neovim.
    // (Input, not a command: Neovim exits rather than answer.)
    live.call("nvim_input", vec![":q<CR>".into()]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = live.child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("nvim didn't quit");
}

#[test]
fn a_split_comes_from_the_window_split_not_the_one_before() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (a, _) = setup(&mut live);
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let b = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![b.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    // To A and back to B: A is now the alternate window, B the current one.
    live.call("nvim_set_current_win", vec![a.into()]).unwrap();
    live.call("nvim_set_current_win", vec![b.into()]).unwrap();
    live.settle();
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let note = live.note("thurm_split").unwrap().clone();
    assert_ne!(nvim::handle(&note[0]), Some(b));
    assert_eq!(nvim::handle(&note[3]), Some(b));
}

#[test]
fn a_refused_quit_leaves_the_window_external() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["unsaved".into()]),
        ],
    )
    .unwrap();
    // E37: no write since last change.
    assert!(live.call("nvim_command", vec!["q".into()]).is_err());
    live.settle();
    assert_eq!(live.kind(first), Some(WinKind::External));
    let g = live.model.grid_of_win(first).unwrap();
    assert_eq!(
        (live.model.grids[&g].cols, live.model.grids[&g].rows),
        (40, 10)
    );
    // And :q! then really quits.
    live.call("nvim_input", vec![":q!<CR>".into()]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = live.child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("nvim didn't quit");
}

#[test]
fn statusline_cells_keep_combining_characters_together() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    live.call(
        "nvim_set_option_value",
        vec!["statusline".into(), "e\u{301}x".into(), Value::Map(vec![])],
    )
    .unwrap();
    let st = live
        .lua(
            "return thurm_nvim.statuslines(...)",
            vec![
                Value::Array(vec![first.into()]),
                Value::Array(vec![10.into()]),
            ],
        )
        .unwrap();
    let cells = st.as_array().unwrap()[0].as_array().unwrap().clone();
    let texts: Vec<String> = cells
        .iter()
        .map(|c| c.as_array().unwrap()[0].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(&texts[..2], ["e\u{301}", "x"]);
    assert_eq!(cells[0].as_array().unwrap()[1].as_u64(), Some(1));
}

/// Ending a session Neovim didn't end itself (its last pane closed) keeps unsaved changes
/// recoverable: a hang-up, as when a terminal closes, never `:qa!`. A `:qa` of its own leaves
/// no swap file behind.
#[test]
fn ending_a_session_keeps_unsaved_changes_recoverable() {
    use crate::daemon::NvimProcess;

    let dir = std::env::temp_dir().join(format!("tn-swap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = TempDir(dir.clone());
    let start = |name: &str| -> Option<(NvimProcess, Nvim, Receiver<Message>)> {
        let sock = dir.join(format!("{name}.sock"));
        let child = Command::new("nvim")
            .args(["--clean", "--headless", "--cmd"])
            .arg(format!("set directory={}//", dir.display()))
            .arg("--listen")
            .arg(&sock)
            .arg(dir.join(format!("{name}.txt")))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(12);
        let stream = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("nvim socket: {e}"),
            }
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (tx, rx) = unbounded();
        std::thread::spawn(move || {
            while let Ok(Some(m)) = nvim::read_message(&mut reader) {
                if tx.send(m).is_err() {
                    return;
                }
            }
        });
        Some((
            NvimProcess {
                child,
                exiting: false,
            },
            Nvim::new(stream),
            rx,
        ))
    };
    let call = |nvim: &mut Nvim, rx: &Receiver<Message>, method: &str, params: Vec<Value>| {
        let id = nvim.request(method, params).unwrap();
        nvim.flush().unwrap();
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).expect("an answer") {
                Message::Response { id: got, result } if got == id => return result,
                _ => {}
            }
        }
    };
    let swaps = |name: &str| {
        std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains(&format!("{name}.txt.sw"))
            })
            .count()
    };

    // The last pane closed with unsaved changes: the swap file stays.
    let Some((process, mut nvim, rx)) = start("hup") else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    call(
        &mut nvim,
        &rx,
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["unsaved".into()]),
        ],
    )
    .unwrap();
    drop(process);
    assert_eq!(swaps("hup"), 1, "the changes must stay recoverable");

    // `:qa!` of its own: no swap file left.
    let (mut process, mut nvim, rx) = start("quit").unwrap();
    call(
        &mut nvim,
        &rx,
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["discarded".into()]),
        ],
    )
    .unwrap();
    nvim.request("nvim_input", vec![":qa!<CR>".into()]).unwrap();
    nvim.flush().unwrap();
    process.exiting = true;
    drop(process);
    assert_eq!(swaps("quit"), 0);
}

#[test]
fn a_pickers_prompt_is_reported_before_it_is_drawn() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    setup(&mut live);
    live.notes.clear();
    // As Snacks opens a picker: its prompt in a float it doesn't enter, drawn, entered later.
    live.lua(
        "vim.schedule(function()
           local buf = vim.api.nvim_create_buf(false, true)
           vim.bo[buf].buftype = 'prompt'
           local win = vim.api.nvim_open_win(buf, false, {relative = 'editor', row = 2, col = 4, width = 20, height = 1})
           vim.cmd.redraw()
           vim.defer_fn(function() vim.api.nvim_set_current_win(win) end, 50)
         end)",
        vec![],
    )
    .unwrap();
    // The daemon makes the card when it hears of the prompt: the first redraw that shows it
    // must find it heard of already, or the picker shows in its pane first.
    let deadline = Instant::now() + Duration::from_secs(5);
    let drawn = loop {
        assert!(Instant::now() < deadline, "the prompt never showed");
        let Ok(m) = live.rx.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        live.take(m);
        if let Some(w) = live
            .model
            .wins
            .values()
            .find(|w| matches!(w.kind, WinKind::Float(_)))
        {
            break w.win;
        }
    };
    assert_eq!(
        live.note("thurm_picker").and_then(|p| nvim::handle(&p[0])),
        Some(drawn),
        "drawn before it was reported: {:?}",
        live.notes
    );
    assert!(live.note("thurm_float").is_none());
    // Then it takes the focus.
    live.settle();
    assert_eq!(
        live.note("thurm_float").and_then(|p| nvim::handle(&p[0])),
        Some(drawn)
    );

    // A float that isn't a prompt (a hover, a notification) is no picker.
    live.notes.clear();
    live.lua(
        "local buf = vim.api.nvim_create_buf(false, true)
         vim.api.nvim_open_win(buf, false, {relative = 'editor', row = 5, col = 4, width = 20, height = 1})",
        vec![],
    )
    .unwrap();
    live.settle();
    assert!(live.note("thurm_picker").is_none());
}

#[test]
fn tabnew_and_secondary_tab_close_and_quit_clean_up_anchors() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    let first_tab = live
        .lua("return thurm_nvim.tab_of(...)", vec![first.into()])
        .ok()
        .and_then(|v| nvim::handle(&v))
        .unwrap();
    assert_eq!(
        live.note("thurm_win_tab")
            .and_then(|p| nvim::handle(&p[0]).zip(nvim::handle(&p[1]))),
        Some((first, first_tab))
    );

    // :tabnew emits thurm_win_tab for the new window before adoption, and adopting it creates
    // a new tabpage anchor.
    live.notes.clear();
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let wt = live.note("thurm_win_tab").expect("thurm_win_tab").clone();
    let w2 = nvim::handle(&wt[0]).unwrap();
    let t2 = nvim::handle(&wt[1]).unwrap();
    assert_ne!(w2, first);
    assert_ne!(t2, first_tab);
    assert!(live.note("thurm_split").is_none());
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    assert_eq!(live.kind(w2), Some(WinKind::External));
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(2)
    );

    // :close on the sole external window of the secondary tab closes BOTH w2 and its anchor
    // without emitting thurm_reopen or stranding a scratch anchor tab.
    live.notes.clear();
    live.call("nvim_command", vec!["close".into()]).unwrap();
    live.settle();
    assert!(live.note("thurm_reopen").is_none());
    assert_eq!(live.kind(w2), None);
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );

    // :q on a clean secondary tab closes that tabpage and its anchor cleanly.
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w3 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w3.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call("nvim_command", vec!["q".into()]).unwrap();
    live.settle();
    assert_eq!(live.kind(w3), None);
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );

    // With nohidden + unsaved changes on a secondary tab, :q refuses (E37) and leaves it
    // external, while :q! closes the tabpage and its anchor cleanly.
    live.call("nvim_command", vec!["set nohidden".into()])
        .unwrap();
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w4 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w4.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["dirty".into()]),
        ],
    )
    .unwrap();
    assert!(live.call("nvim_command", vec!["q".into()]).is_err());
    live.settle();
    assert_eq!(live.kind(w4), Some(WinKind::External));
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(2)
    );
    live.call("nvim_command", vec!["q!".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    assert_eq!(live.kind(first), Some(WinKind::External));
}

#[test]
fn move_to_tab_moves_window_cleanly_without_split_or_reopen_notes() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let w2 = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();

    live.notes.clear();
    let moved = live
        .lua("return thurm_nvim.move_to_tab(...)", vec![w2.into()])
        .unwrap();
    live.settle();
    let arr = moved.as_array().expect("move_to_tab returns {win, tab}");
    let new_win = nvim::handle(&arr[0]).unwrap();
    let new_tab = nvim::handle(&arr[1]).unwrap();
    let first_tab = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![first.into()])
            .unwrap(),
    )
    .unwrap();
    assert_ne!(new_win, w2);
    assert_ne!(new_tab, first_tab);
    assert_eq!(live.kind(w2), None);
    assert_eq!(live.kind(new_win), Some(WinKind::External));
    assert_eq!(live.kind(first), Some(WinKind::External));
    assert!(live.note("thurm_split").is_none());
    assert!(live.note("thurm_reopen").is_none());
    assert_eq!(
        live.note("thurm_win_tab")
            .and_then(|p| nvim::handle(&p[0]).zip(nvim::handle(&p[1]))),
        Some((new_win, new_tab))
    );
}

#[test]
fn open_file_is_rce_safe_and_split_win_works_in_insert_mode() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);

    let test_dir = live._dir.0.join("files");
    std::fs::create_dir_all(&test_dir).unwrap();
    let pwned = live._dir.0.join("pwned");
    let evil_names = [
        "%evil.txt",
        "#other.txt",
        "pipe|name.txt",
        "-leading-dash.txt",
        "space name.txt",
        "+!touch pwned",
    ];
    for name in evil_names {
        std::fs::write(test_dir.join(name), "alpha\nbeta\ngamma\n").unwrap();
    }

    // Run open_file with relative paths against `cwd`, and special chars without Ex expansion.
    for name in evil_names {
        live.lua(
            "thurm_nvim.open_file(...)",
            vec![
                first.into(),
                name.into(),
                2.into(),
                true.into(),
                false.into(),
                test_dir.display().to_string().into(),
            ],
        )
        .unwrap();
        live.settle();
        let split = live.note("thurm_split").expect("split note").clone();
        let nw = nvim::handle(&split[0]).unwrap();
        assert_eq!(nvim::handle(&split[3]), Some(first));
        live.lua(
            "thurm_nvim.adopt(...)",
            vec![nw.into(), 20.into(), 10.into()],
        )
        .unwrap();
        live.settle();
        let buf_name = live
            .lua(
                "return vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(...))",
                vec![nw.into()],
            )
            .unwrap();
        assert_eq!(
            std::fs::canonicalize(buf_name.as_str().unwrap()).unwrap(),
            std::fs::canonicalize(test_dir.join(name)).unwrap()
        );
        let cursor = live
            .lua("return vim.api.nvim_win_get_cursor(...)", vec![nw.into()])
            .unwrap();
        assert_eq!(cursor.as_array().unwrap()[0].as_i64(), Some(2));
        live.lua("thurm_nvim.close(...)", vec![nw.into()]).unwrap();
        live.settle();
    }
    assert!(!pwned.exists(), "command injection must not occur");
    assert!(!std::path::Path::new("pwned").exists());

    // `~/` expansion occurs BEFORE cwd prepending.
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if let Some(home_dir) = home {
        let rel_under_home = format!(
            ".thurm-nvim-test-{}.txt",
            std::process::id()
        );
        let full_home_file = home_dir.join(&rel_under_home);
        let _ = std::fs::write(&full_home_file, "tilde-one\ntilde-two\n");
        let _remove_home_file = TempDir(full_home_file.clone());
        let tilde_arg = format!("~/{rel_under_home}");
        live.lua(
            "thurm_nvim.open_file(...)",
            vec![
                first.into(),
                tilde_arg.into(),
                2.into(),
                true.into(),
                false.into(),
                test_dir.display().to_string().into(),
            ],
        )
        .unwrap();
        live.settle();
        let nw = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
        let buf_name = live
            .lua(
                "return vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(...))",
                vec![nw.into()],
            )
            .unwrap();
        assert_eq!(
            std::fs::canonicalize(buf_name.as_str().unwrap()).unwrap(),
            std::fs::canonicalize(&full_home_file).unwrap()
        );
        live.lua("thurm_nvim.close(...)", vec![nw.into()]).unwrap();
        live.settle();
    }

    // `split_win` succeeds in Insert mode, overrides `splitright=false`, and preserves `from`.
    live.call("nvim_set_option_value", vec!["splitright".into(), false.into(), Value::Map(vec![])])
        .unwrap();
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let other = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![other.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call("nvim_set_current_win", vec![other.into()]).unwrap();
    live.call("nvim_command", vec!["startinsert".into()]).unwrap();
    live.settle();
    live.notes.clear();
    live.lua(
        "thurm_nvim.split_win(...)",
        vec![first.into(), true.into(), false.into()],
    )
    .unwrap();
    live.settle();
    let sp = live.note("thurm_split").expect("split_win note").clone();
    assert_eq!(sp[1].as_bool(), Some(true));
    assert_eq!(sp[2].as_bool(), Some(false)); // belowright -> first == false
    assert_eq!(nvim::handle(&sp[3]), Some(first));
}

#[test]
fn wincmd_expr_keymaps_relay_in_tiled_windows_and_fallback_in_floats() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    live.lua(
        "vim.api.nvim_buf_set_lines(0, 0, -1, false, {'l1', 'l2', 'l3', 'l4', 'l5'})",
        vec![],
    )
    .unwrap();
    live.notes.clear();

    // Tiled window: <C-w>l, 42<C-w>| + j (must not leak count 42 to j), <C-w>_, 2<C-w>x, <C-w>R, <C-w>=, <C-w>T.
    live.call("nvim_input", vec!["<C-w>l42<C-w>|j<C-w>_2<C-w>x<C-w>R<C-w>=<C-w>T".into()])
        .unwrap();
    live.settle();

    let wincmds: Vec<(String, String, i64, i64)> = live
        .notes
        .iter()
        .filter(|(m, _)| m == "thurm_wincmd")
        .map(|(_, p)| {
            (
                p[0].as_str().unwrap_or("").to_owned(),
                p[1].as_str().unwrap_or("").to_owned(),
                nvim::handle(&p[2]).unwrap_or(0),
                p[3].as_i64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        wincmds,
        vec![
            ("focus".into(), "l".into(), first, 0),
            ("resize".into(), "h".into(), first, 42),
            ("resize".into(), "v".into(), first, 0),
            ("swap".into(), "".into(), first, 2),
            ("rotate".into(), "rev".into(), first, 0),
            ("equalize".into(), "".into(), first, 0),
            ("tab".into(), "".into(), first, 0),
        ]
    );
    // `j` moved only 1 line (from line 1 to line 2), proving `42` did NOT leak.
    let cur_row = live
        .lua("return vim.api.nvim_win_get_cursor(0)[1]", vec![])
        .unwrap()
        .as_i64();
    assert_eq!(cur_row, Some(2));

    // Inside a floating window, <C-w> keymaps fall back to native Neovim behavior without emitting thurm_wincmd.
    live.notes.clear();
    live.lua(
        "local b1 = vim.api.nvim_create_buf(false, true)
         local f1 = vim.api.nvim_open_win(b1, true, {relative='editor', row=1, col=1, width=10, height=5})
         vim.api.nvim_set_current_win(f1)",
        vec![],
    )
    .unwrap();
    live.settle();
    live.notes.clear();
    live.call("nvim_input", vec!["<C-w>l".into()]).unwrap();
    live.settle();
    assert!(live.note("thurm_wincmd").is_none());
}

#[test]
fn tabclose_and_tabonly_preserve_other_tabs_external_splits() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    let t1 = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![first.into()])
            .unwrap(),
    )
    .unwrap();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab1_a".into()]),
        ],
    )
    .unwrap();

    // Tab 1 gets a second external split window `w1b` with its own buffer.
    live.call("nvim_command", vec!["vnew".into()]).unwrap();
    live.settle();
    let w1b = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w1b.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab1_b".into()]),
        ],
    )
    .unwrap();
    assert_eq!(live.kind(first), Some(WinKind::External));
    assert_eq!(live.kind(w1b), Some(WinKind::External));

    // Tab 2 (`:tabnew`) gets 1 external window `w2`.
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w2 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab2_only".into()]),
        ],
    )
    .unwrap();
    assert_eq!(live.kind(w2), Some(WinKind::External));
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(2)
    );

    let external_tab1_lines = |live: &mut Live| -> Vec<(i64, String, Option<i64>)> {
        let res = live
            .lua(
                "local out = {}
                 for _, w in ipairs(vim.api.nvim_list_wins()) do
                   if vim.api.nvim_win_get_config(w).external then
                     local b = vim.api.nvim_win_get_buf(w)
                     local l = vim.api.nvim_buf_get_lines(b, 0, 1, false)[1] or ''
                     table.insert(out, {w, l, thurm_nvim.tab_of(w)})
                   end
                 end
                 return out",
                vec![],
            )
            .unwrap();
        res.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let a = row.as_array().unwrap();
                (
                    nvim::handle(&a[0]).unwrap(),
                    a[1].as_str().unwrap().to_owned(),
                    nvim::handle(&a[2]),
                )
            })
            .collect()
    };

    // Executing :tabclose on Tab 2 must close ONLY Tab 2 (`w2` + its anchor) and keep BOTH
    // Tab 1 splits (`tab1_a` and `tab1_b`) external in `t1` with deterministic `thurm_reopen_to`.
    live.notes.clear();
    live.call("nvim_command", vec!["tabclose".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    assert_eq!(live.kind(w2), None);
    let after_tabclose = external_tab1_lines(&mut live);
    assert_eq!(
        after_tabclose.len(),
        2,
        "both Tab 1 splits survive: {after_tabclose:?}"
    );
    assert!(
        after_tabclose
            .iter()
            .any(|(_, l, t)| l == "tab1_a" && *t == Some(t1))
    );
    assert!(
        after_tabclose
            .iter()
            .any(|(_, l, t)| l == "tab1_b" && *t == Some(t1))
    );
    assert!(!after_tabclose.iter().any(|(_, l, _)| l == "tab2_only"));
    let tab1_win = after_tabclose[0].0;

    // Open Tab 3 (`w3`), switch focus back to Tab 1, and run :tabonly from Tab 1:
    // `w3` and Tab 3 must close cleanly while both Tab 1 splits stay external in `t1`.
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w3 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w3.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab3_only".into()]),
        ],
    )
    .unwrap();
    live.lua("thurm_nvim.focus_win(...)", vec![tab1_win.into()])
        .unwrap();
    live.settle();
    live.call("nvim_command", vec!["tabonly".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    assert_eq!(live.kind(w3), None);
    let after_tabonly = external_tab1_lines(&mut live);
    assert_eq!(
        after_tabonly.len(),
        2,
        "both Tab 1 splits survive :tabonly: {after_tabonly:?}"
    );
    assert!(
        after_tabonly
            .iter()
            .any(|(_, l, t)| l == "tab1_a" && *t == Some(t1))
    );
    assert!(
        after_tabonly
            .iter()
            .any(|(_, l, t)| l == "tab1_b" && *t == Some(t1))
    );
    assert!(!after_tabonly.iter().any(|(_, l, _)| l == "tab3_only"));
}

#[test]
fn tabclose_dirty_tab_returns_e37_without_hanging_and_bang_closes() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    let t1 = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![first.into()])
            .unwrap(),
    )
    .unwrap();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab1_a".into()]),
        ],
    )
    .unwrap();
    live.call("nvim_command", vec!["vnew".into()]).unwrap();
    live.settle();
    let w1b = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w1b.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab1_b".into()]),
        ],
    )
    .unwrap();

    // Open Tab 2 with a dirty buffer under `set nohidden`.
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w2 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    let t2 = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![w2.into()])
            .unwrap(),
    )
    .unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call("nvim_command", vec!["set nohidden".into()])
        .unwrap();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["dirty_nohidden".into()]),
        ],
    )
    .unwrap();

    let call_bounded = |live: &mut Live, cmd: &str| -> Result<Value, String> {
        let id = live.nvim.request("nvim_command", vec![cmd.into()]).unwrap();
        live.nvim.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match live.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Message::Response { id: got, result }) if got == id => {
                    return result.map_err(|e| nvim::error_text(&e));
                }
                Ok(m) => live.take(m),
                Err(_) => {}
            }
        }
        panic!("{cmd} hung / wedged Neovim");
    };

    let external_snapshot = |live: &mut Live| -> Vec<(String, bool, Option<i64>)> {
        let res = live
            .lua(
                "local out = {}
                 for _, w in ipairs(vim.api.nvim_list_wins()) do
                   if vim.api.nvim_win_get_config(w).external then
                     local b = vim.api.nvim_win_get_buf(w)
                     local l = vim.api.nvim_buf_get_lines(b, 0, 1, false)[1] or ''
                     table.insert(out, {l, vim.bo[b].modified, thurm_nvim.tab_of(w)})
                   end
                 end
                 return out",
                vec![],
            )
            .unwrap();
        res.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let a = row.as_array().unwrap();
                (
                    a[0].as_str().unwrap().to_owned(),
                    a[1].as_bool().unwrap(),
                    nvim::handle(&a[2]),
                )
            })
            .collect()
    };

    // `:tabclose` on dirty Tab 2 fails cleanly with E37 without wedging Neovim.
    let err = call_bounded(&mut live, "tabclose").unwrap_err();
    assert!(err.contains("E37"), "expected E37, got: {err}");
    live.settle();
    assert_eq!(
        live.lua("return vim.api.nvim_get_mode().mode", vec![])
            .unwrap()
            .as_str(),
        Some("n")
    );
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(2)
    );
    let snap = external_snapshot(&mut live);
    assert_eq!(snap.len(), 3, "all 3 windows survive aborted :tabclose: {snap:?}");
    assert!(snap.iter().any(|(l, _, t)| l == "tab1_a" && *t == Some(t1)));
    assert!(snap.iter().any(|(l, _, t)| l == "tab1_b" && *t == Some(t1)));
    assert!(snap.iter().any(|(l, m, t)| l == "dirty_nohidden" && *m && *t == Some(t2)));

    // `:tabclose!` succeeds cleanly and preserves Tab 1.
    call_bounded(&mut live, "tabclose!").unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    let snap_after = external_snapshot(&mut live);
    assert_eq!(snap_after.len(), 2);

    // Same under `set hidden` + `bufhidden=delete` in Tab 3.
    live.call("nvim_command", vec!["set hidden".into()]).unwrap();
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w3 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    let t3 = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![w3.into()])
            .unwrap(),
    )
    .unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w3.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.lua("vim.bo[0].bufhidden = 'delete'", vec![]).unwrap();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["dirty_bh_delete".into()]),
        ],
    )
    .unwrap();
    let err2 = call_bounded(&mut live, "tabclose").unwrap_err();
    assert!(err2.contains("E37"), "expected E37, got: {err2}");
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(2)
    );
    let snap2 = external_snapshot(&mut live);
    assert!(snap2.iter().any(|(l, m, t)| l == "dirty_bh_delete" && *m && *t == Some(t3)));

    call_bounded(&mut live, "tabclose!").unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    assert_eq!(external_snapshot(&mut live).len(), 2);
}

#[test]
fn tabclose_clean_tab_succeeds_while_other_tab_is_dirty_nohidden() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    let t1 = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![first.into()])
            .unwrap(),
    )
    .unwrap();
    live.call("nvim_command", vec!["set nohidden".into()])
        .unwrap();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab1_dirty_a".into()]),
        ],
    )
    .unwrap();
    live.call("nvim_command", vec!["vnew".into()]).unwrap();
    live.settle();
    let w1b = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w1b.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab1_dirty_b".into()]),
        ],
    )
    .unwrap();

    // Clean Tab 2 must close cleanly without spurious E445 from Tab 1's dirty buffers.
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w2 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call("nvim_command", vec!["tabclose".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    let res = live
        .lua(
            "local out = {}
             for _, w in ipairs(vim.api.nvim_list_wins()) do
               if vim.api.nvim_win_get_config(w).external then
                 local b = vim.api.nvim_win_get_buf(w)
                 local l = vim.api.nvim_buf_get_lines(b, 0, 1, false)[1] or ''
                 table.insert(out, {l, vim.bo[b].modified, thurm_nvim.tab_of(w)})
               end
             end
             return out",
            vec![],
        )
        .unwrap();
    let rows: Vec<_> = res
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let a = row.as_array().unwrap();
            (
                a[0].as_str().unwrap().to_owned(),
                a[1].as_bool().unwrap(),
                nvim::handle(&a[2]),
            )
        })
        .collect();
    assert_eq!(rows.len(), 2, "both dirty Tab 1 splits survive: {rows:?}");
    assert!(rows.iter().any(|(l, m, t)| l == "tab1_dirty_a" && *m && *t == Some(t1)));
    assert!(rows.iter().any(|(l, m, t)| l == "tab1_dirty_b" && *m && *t == Some(t1)));
}

#[test]
fn tabclose_and_bang_preserve_shared_dirty_buffer_in_surviving_tab() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    let t1 = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![first.into()])
            .unwrap(),
    )
    .unwrap();
    live.call("nvim_command", vec!["set nohidden".into()])
        .unwrap();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["shared_dirty".into()]),
        ],
    )
    .unwrap();
    let shared_buf = live
        .lua("return vim.api.nvim_win_get_buf(...)", vec![first.into()])
        .unwrap();

    // Open Tab 2 (`w2`) sharing `shared_buf` (lower win ID than a later Tab 1 window!).
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w2 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.lua(
        "vim.api.nvim_win_set_buf(...)",
        vec![w2.into(), shared_buf.clone()],
    )
    .unwrap();

    // Create a second window in Tab 1 (`w1_hi`) with a HIGHER win ID than `w2` sharing `shared_buf`,
    // and close `first` so Tab 1's window ID > Tab 2's window ID (exact Challenger repro order!).
    live.lua("thurm_nvim.focus_win(...)", vec![first.into()])
        .unwrap();
    live.settle();
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let w1_hi = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    assert!(w1_hi > w2, "w1_hi ({w1_hi}) must have higher win ID than w2 ({w2})");
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w1_hi.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.lua("thurm_nvim.close(...)", vec![first.into()]).unwrap();
    live.settle();

    // First verify `:tabclose` (no `!`) on Tab 2 succeeds cleanly because `shared_buf` is still
    // shown in Tab 1, and preserves `shared_buf` in Tab 1!
    live.lua("thurm_nvim.focus_win(...)", vec![w2.into()])
        .unwrap();
    live.settle();
    live.call("nvim_command", vec!["tabclose".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    let check_tab1 = |live: &mut Live| {
        let info = live
            .lua(
                "local out = {}
                 for _, w in ipairs(vim.api.nvim_list_wins()) do
                   if vim.api.nvim_win_get_config(w).external then
                     local b = vim.api.nvim_win_get_buf(w)
                     table.insert(out, {
                       b,
                       vim.api.nvim_buf_get_lines(b, 0, 1, false)[1] or '',
                       vim.bo[b].modified,
                       thurm_nvim.tab_of(w),
                     })
                   end
                 end
                 return out",
                vec![],
            )
            .unwrap();
        let rows = info.as_array().unwrap();
        assert_eq!(rows.len(), 1, "Tab 1 has 1 external window: {rows:?}");
        let r = rows[0].as_array().unwrap();
        assert_eq!(r[0], shared_buf);
        assert_eq!(r[1].as_str(), Some("shared_dirty"));
        assert_eq!(r[2].as_bool(), Some(true));
        assert_eq!(nvim::handle(&r[3]), Some(t1));
    };
    check_tab1(&mut live);

    // Now test `:tabclose!` with the exact lower-win-ID closing Tab 2 (`w2_b`) vs higher-win-ID
    // surviving Tab 1 (`w1_hi2`): `:tabclose!` must NOT delete `shared_buf`!
    let cur_tab1_win = nvim::handle(
        &live
            .lua("return vim.api.nvim_get_current_win()", vec![])
            .unwrap(),
    )
    .unwrap();
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w2_b = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2_b.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.lua(
        "vim.api.nvim_win_set_buf(...)",
        vec![w2_b.into(), shared_buf.clone()],
    )
    .unwrap();

    live.lua("thurm_nvim.focus_win(...)", vec![cur_tab1_win.into()])
        .unwrap();
    live.settle();
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let w1_hi2 = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    assert!(w1_hi2 > w2_b);
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w1_hi2.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.lua("thurm_nvim.close(...)", vec![cur_tab1_win.into()])
        .unwrap();
    live.settle();

    live.lua("thurm_nvim.focus_win(...)", vec![w2_b.into()])
        .unwrap();
    live.settle();
    live.call("nvim_command", vec!["tabclose!".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    check_tab1(&mut live);
}

#[test]
fn background_tab_close_does_not_steal_focus_in_active_tab() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (_first, _) = setup(&mut live);

    // Tab 1 has two splits: `first` and `w1b`.
    live.call("nvim_command", vec!["vsplit".into()]).unwrap();
    live.settle();
    let w1b = nvim::handle(&live.note("thurm_split").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w1b.into(), 20.into(), 10.into()],
    )
    .unwrap();
    live.settle();

    // Tab 2 has `w2`.
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w2 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();

    // Switch back to Tab 1 and focus `w1b` (the second split, not `first`).
    live.lua("thurm_nvim.focus_win(...)", vec![w1b.into()])
        .unwrap();
    live.settle();
    assert_eq!(
        nvim::handle(&live.lua("return vim.api.nvim_get_current_win()", vec![]).unwrap()),
        Some(w1b)
    );

    // Closing background Tab 2's window `w2` must close Tab 2 and NOT steal focus from `w1b`
    // to `first`.
    live.lua("thurm_nvim.close(...)", vec![w2.into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    assert_eq!(live.kind(w2), None);
    assert_eq!(
        nvim::handle(&live.lua("return vim.api.nvim_get_current_win()", vec![]).unwrap()),
        Some(w1b)
    );
}

#[test]
fn tabonly_e37_preserves_dirty_background_tab_and_bang_closes_without_ghost_split() {
    let Some(mut live) = Live::start() else {
        eprintln!("no nvim on PATH: skipped");
        return;
    };
    let (first, _) = setup(&mut live);
    let t1 = nvim::handle(
        &live
            .lua("return thurm_nvim.tab_of(...)", vec![first.into()])
            .unwrap(),
    )
    .unwrap();
    live.call("nvim_command", vec!["set nohidden".into()])
        .unwrap();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab1_clean".into()]),
        ],
    )
    .unwrap();
    live.call("nvim_set_option_value", vec![
        "modified".into(),
        false.into(),
        Value::Map(vec![("buf".into(), 0.into())]),
    ])
    .unwrap();

    // Background Tab 2 has a dirty nohidden buffer.
    live.call("nvim_command", vec!["tabnew".into()]).unwrap();
    live.settle();
    let w2 = nvim::handle(&live.note("thurm_win_tab").unwrap()[0]).unwrap();
    live.lua(
        "thurm_nvim.adopt(...)",
        vec![w2.into(), 40.into(), 10.into()],
    )
    .unwrap();
    live.settle();
    live.call(
        "nvim_buf_set_lines",
        vec![
            0.into(),
            0.into(),
            (-1).into(),
            false.into(),
            Value::Array(vec!["tab2_dirty".into()]),
        ],
    )
    .unwrap();
    let b2 = nvim::handle(&live.lua("return vim.api.nvim_get_current_buf()", vec![]).unwrap())
        .unwrap();

    // Focus Tab 1 (`first`), then run `:tabonly`: must abort cleanly with E37 and preserve both tabs.
    live.lua("thurm_nvim.focus_win(...)", vec![first.into()])
        .unwrap();
    live.settle();
    let err = live
        .call("nvim_command", vec!["tabonly".into()])
        .expect_err("plain :tabonly on dirty nohidden background tab must fail with E37");
    assert!(err.contains("E37"), "expected E37, got: {err}");
    live.settle();
    let mode = live.call("nvim_get_mode", vec![]).unwrap();
    assert_eq!(mode["blocking"].as_bool(), Some(false));
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(2)
    );
    assert_eq!(live.kind(first), Some(WinKind::External));
    assert_eq!(live.kind(w2), Some(WinKind::External));

    // `:tabonly!` force-closes background Tab 2 cleanly with NO ghost split left in Tab 1.
    live.call("nvim_command", vec!["tabonly!".into()]).unwrap();
    live.settle();
    assert_eq!(
        live.lua("return #vim.api.nvim_list_tabpages()", vec![])
            .unwrap()
            .as_i64(),
        Some(1)
    );
    assert_eq!(live.kind(w2), None);
    let ext_wins = live
        .lua(
            "local out = {}
             for _, w in ipairs(vim.api.nvim_list_wins()) do
               if vim.api.nvim_win_get_config(w).external then
                 local b = vim.api.nvim_win_get_buf(w)
                 local l = vim.api.nvim_buf_get_lines(b, 0, 1, false)[1] or ''
                 table.insert(out, {w, l, thurm_nvim.tab_of(w)})
               end
             end
             return out",
            vec![],
        )
        .unwrap();
    let rows = ext_wins.as_array().unwrap();
    assert_eq!(rows.len(), 1, "no ghost split may remain in Tab 1: {rows:?}");
    let row = rows[0].as_array().unwrap();
    assert_eq!(nvim::handle(&row[0]), Some(first));
    assert_eq!(row[1].as_str(), Some("tab1_clean"));
    assert_eq!(nvim::handle(&row[2]), Some(t1));
    assert_eq!(
        live.lua("return vim.api.nvim_buf_is_valid(...)", vec![b2.into()])
            .unwrap()
            .as_bool(),
        Some(false)
    );
}
