//! One foreground reader owns the tty and the page cursor for the whole attachment.
use std::io::{self, IsTerminal, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thurm_client::{Client, ClientError};

use crate::escape_resume_display as safe;

const HELP: &str = "Type a message or use /stop, /answer TEXT, /confirm, /quit.";
const CLEAR: &str = "\r\x1b[2K";

struct Terminal {
    saved: libc::termios,
    signals: Vec<signal_hook::SigId>,
}

impl Terminal {
    fn enter(stop: &Arc<AtomicBool>) -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(io::Error::other("chat attach requires a terminal"));
        }
        let mut saved = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut terminal = Self {
            saved,
            signals: vec![],
        };
        for signal in [
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGTSTP,
        ] {
            terminal
                .signals
                .push(signal_hook::flag::register(signal, stop.clone())?);
        }
        let mut mode = saved;
        unsafe { libc::cfmakeraw(&mut mode) };
        mode.c_oflag = saved.c_oflag;
        if unsafe { libc::tcflush(0, libc::TCIFLUSH) } != 0
            || unsafe { libc::tcsetattr(0, libc::TCSANOW, &mode) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        io::stdout().write_all(b"\x1b[?2004h")?;
        Ok(terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = io::stdout().write_all(b"\r\x1b[2K\x1b[?2004l\n");
        // Discard typeahead, including anything after /quit, before returning to a shell.
        unsafe {
            libc::tcflush(0, libc::TCIFLUSH);
            libc::tcsetattr(0, libc::TCSANOW, &self.saved);
        }
        for signal in self.signals.drain(..) {
            signal_hook::low_level::unregister(signal);
        }
    }
}

#[derive(Default)]
struct View {
    after: u64,
    turn: String,
    status: String,
    pending: Value,
    confirmation: Option<Value>,
}

impl View {
    fn page(
        &mut self,
        id: &str,
        page: &Value,
        out: &mut impl Write,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let thread = &page["thread"];
        if thread["id"] != id {
            return Err("wrong chat thread".into());
        }
        let turn = thread["turn_id"].as_str().ok_or("missing turn")?;
        let status = thread["status"].as_str().ok_or("missing status")?;
        let events = page["events"].as_array().ok_or("missing events")?;
        if page["reset"] == true {
            self.after = 0;
            writeln!(out, "\n[History reset. Showing retained messages.]")?;
        }
        let mut streaming = false;
        for event in events {
            let seq = event["seq"]
                .as_u64()
                .filter(|seq| *seq > self.after)
                .ok_or("invalid event sequence")?;
            self.after = seq;
            let kind = event["kind"].as_str().ok_or("missing event kind")?;
            let text = event["text"].as_str().ok_or("missing event text")?;
            if kind != "delta" || !streaming {
                if streaming {
                    writeln!(out)?;
                }
                write!(
                    out,
                    "[{}] ",
                    if kind == "delta" {
                        "assistant".into()
                    } else {
                        safe(kind)
                    }
                )?;
            }
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    write!(out, "\n  ")?;
                }
                write!(out, "{}", safe(line))?;
            }
            streaming = kind == "delta";
            if !streaming {
                writeln!(out)?;
            }
        }
        if streaming {
            writeln!(out)?;
        }
        if page["more"] == true {
            if events.is_empty() {
                return Err("empty continuation page".into());
            }
            return Ok(true);
        }
        let pending = &page["pending"];
        if self.turn != turn || self.pending != *pending || self.status != status {
            if self.confirmation.take().is_some() {
                writeln!(out, "Decision changed. Answer discarded.")?;
            }
            self.turn = turn.into();
            self.status = status.into();
            self.pending = pending.clone();
            writeln!(out, "Turn {} · {}", safe(turn), safe(status))?;
            if !pending.is_null() {
                let decision = pending["data"]["decision_id"]
                    .as_str()
                    .ok_or("missing decision ID")?;
                if pending["turn_id"] != turn || decision.is_empty() {
                    return Err("invalid pending decision".into());
                }
                writeln!(
                    out,
                    "Decision {} · {}\nChoices {} · /answer TEXT",
                    safe(decision),
                    safe(pending["text"].as_str().ok_or("missing question")?),
                    safe(&pending["data"]["choices"].to_string())
                )?;
            }
        }
        Ok(false)
    }

    fn command(&mut self, line: &str) -> Result<Value, String> {
        let confirmation = self.confirmation.take();
        if line == "/confirm" {
            return confirmation.ok_or_else(|| "No current answer to confirm.".into());
        }
        if let Some(answer) = line.strip_prefix("/answer ") {
            if self.pending.is_null() {
                return Err("No decision pending.".into());
            }
            if answer.trim().is_empty() || answer.len() > 4096 {
                return Err("Expected an answer up to 4 KiB.".into());
            }
            let decision = &self.pending["data"]["decision_id"];
            self.confirmation = Some(
                json!({"op":"respond","turn_id":self.turn,"decision_id":decision,"answer":answer}),
            );
            return Err(format!(
                "Answer {} for decision {}? Type /confirm to send. Any other line cancels.",
                safe(&json!(answer).to_string()),
                safe(&decision.to_string())
            ));
        }
        if line == "/stop" {
            return Ok(json!({"op":"interrupt","turn_id":self.turn}));
        }
        if line.starts_with('/') {
            return Err(HELP.into());
        }
        if !self.pending.is_null() {
            return Err("Use /answer TEXT for the pending decision.".into());
        }
        Ok(json!({"op":"submit","text":line,"expected_turn_id":self.turn}))
    }
}

#[derive(Default)]
struct Input {
    bytes: Vec<u8>,
    escape: Vec<u8>,
    paste: bool,
    invalid: bool,
    stale: bool,
}

impl Input {
    fn push(&mut self, byte: u8) -> Option<Result<String, &'static str>> {
        if byte == 27 || !self.escape.is_empty() {
            self.escape.push(byte);
            match self.escape.as_slice() {
                b"\x1b[200~" => self.paste = true,
                b"\x1b[201~" => self.paste = false,
                b"\x1b" | b"\x1b[" | b"\x1bO" => return None,
                seq if seq.len() < 16 && (0x20..=0x3f).contains(&byte) => return None,
                _ => {}
            }
            self.escape.clear();
            return None;
        }
        match byte {
            b'\n' | b'\r' if !self.paste => {
                let input = std::mem::take(self);
                return Some(if input.invalid {
                    Err("Line discarded. Limit is 32 KiB.")
                } else if input.stale && input.bytes.starts_with(b"/") && input.bytes != b"/quit" {
                    Err("Turn or decision changed. Re-enter the command.")
                } else {
                    String::from_utf8(input.bytes).map_err(|_| "Invalid UTF-8. Line discarded.")
                });
            }
            21 if !self.paste => *self = Self::default(),
            8 | 127 if !self.paste => while self.bytes.pop().is_some_and(|b| b & 0xc0 == 0x80) {},
            _ if self.bytes.len() >= 32768 => self.invalid = true,
            b'\r' | b'\n' | b'\t' => self.bytes.push(b' '),
            32..=126 | 128.. => self.bytes.push(byte),
            _ => {}
        }
        None
    }

    fn prompt(&self, out: &mut impl Write) -> io::Result<()> {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut size) };
        let width = usize::from(size.ws_col).saturating_sub(6);
        let text = safe(&String::from_utf8_lossy(&self.bytes));
        let start = text.ceil_char_boundary(text.len().saturating_sub(width));
        write!(
            out,
            "{CLEAR}> {}{}",
            if start > 0 { "..." } else { "" },
            &text[start..]
        )?;
        out.flush()
    }
}

pub(super) fn run(client: &Client, id: &str) -> crate::R {
    let stop = Arc::new(AtomicBool::new(false));
    let _terminal = Terminal::enter(&stop)?;
    let subscription = super::uuid()?;
    let result = session(client, id, &subscription, &stop);
    let unsubscribe = super::wire_request(
        client,
        &json!({"op":"unsubscribe","subscription_id":subscription}),
    )?;
    let _ = client.request_timeout(unsubscribe, Some(Duration::from_millis(150)));
    result.map_err(|e| safe(&e.to_string()).into())
}

fn session(client: &Client, id: &str, subscription: &str, stop: &AtomicBool) -> crate::R {
    let mut view = View::default();
    let mut input = Input::default();
    let mut parked: Option<Vec<u8>> = None;
    let mut out = io::stdout().lock();
    writeln!(out, "Chat {} · {HELP}", safe(id))?;
    let mut next = Instant::now();
    let mut buf = [0u8; 4096];
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() >= next {
            let req = json!({"op":"page","thread_id":id,"after":view.after,"limit":100,"subscription_id":subscription});
            let page = super::request(client, req, None)?;
            let mut output = Vec::new();
            if !input.bytes.is_empty()
                && (page["thread"]["turn_id"] != view.turn || page["pending"] != view.pending)
            {
                input.stale = true;
            }
            let more = view.page(id, &page, &mut output)?;
            if view.pending.is_null()
                && input.bytes.is_empty()
                && !input.paste
                && input.escape.is_empty()
                && !input.invalid
                && let Some(draft) = parked.take()
            {
                input.bytes = draft;
                writeln!(output, "Draft restored. Press Enter to submit.")?;
                unsafe { libc::tcflush(0, libc::TCIFLUSH) };
            }
            if !output.is_empty() {
                write!(out, "{CLEAR}")?;
                out.write_all(&output)?;
                input.prompt(&mut out)?;
            }
            if more {
                continue;
            }
            next = Instant::now() + Duration::from_millis(400);
        }
        let mut fd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        match unsafe { libc::poll(&mut fd, 1, 100) } {
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
            -1 => return Err(io::Error::last_os_error().into()),
            0 => continue,
            _ => {}
        }
        // Read directly so a buffered stdin reader cannot hide bytes from poll.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if n == 0 {
            break;
        }
        for &byte in &buf[..n as usize] {
            if matches!(byte, 3 | 4) {
                return Ok(std::process::ExitCode::SUCCESS);
            }
            let Some(line) = input.push(byte) else {
                continue;
            };
            write!(out, "{CLEAR}")?;
            let line = match line {
                Ok(line) => line,
                Err(e) => {
                    view.confirmation = None;
                    writeln!(out, "{e}")?;
                    continue;
                }
            };
            if line == "/quit" {
                return Ok(std::process::ExitCode::SUCCESS);
            }
            if line.trim().is_empty() {
                view.confirmation = None;
                continue;
            }
            match view.command(&line) {
                Ok(mut body) => {
                    body["thread_id"] = json!(id);
                    super::envelope(&mut body, None)?;
                    let req = super::wire_request(client, &body)?;
                    next = Instant::now();
                    match client.request_timeout(req, Some(Duration::from_secs(30))) {
                        Ok(reply) => {
                            super::decode(reply)?;
                        }
                        Err(ClientError::Daemon(e)) => {
                            writeln!(out, "{}", safe(&e))?;
                            if body["op"] == "submit" {
                                input.bytes = line.into_bytes();
                                // Require a fresh Enter before retrying the restored draft.
                                unsafe { libc::tcflush(0, libc::TCIFLUSH) };
                                break;
                            }
                        }
                        Err(e) => {
                            return Err(format!(
                                "{e}. Delivery uncertain. Check the conversation before resending."
                            )
                            .into());
                        }
                    }
                }
                Err(message) => {
                    writeln!(out, "{message}")?;
                    if !view.pending.is_null() && !line.starts_with('/') {
                        if parked.is_none() {
                            parked = Some(line.into_bytes());
                            writeln!(out, "Draft saved until the decision clears.")?;
                        } else {
                            input.bytes = line.into_bytes();
                            writeln!(out, "A draft is already saved. Ctrl-U clears this line.")?;
                        }
                        unsafe { libc::tcflush(0, libc::TCIFLUSH) };
                        break;
                    }
                    if view.confirmation.is_some() {
                        unsafe { libc::tcflush(0, libc::TCIFLUSH) };
                        break;
                    }
                }
            }
        }
        input.prompt(&mut out)?;
    }
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_is_bound_to_the_displayed_decision_and_turn() {
        let mut view = View::default();
        let mut page = json!({"thread":{"id":"t","turn_id":"a","status":"waiting"},"events":[],
            "pending":{"turn_id":"a","text":"Continue?","data":{"decision_id":"a-1","choices":["yes","no"]}}});
        view.page("t", &page, &mut io::sink()).unwrap();
        assert!(view.command("yes").is_err());
        assert!(view.command("/answer yes").is_err());
        page["pending"]["data"]["decision_id"] = json!("a-2");
        view.page("t", &page, &mut io::sink()).unwrap();
        assert!(view.command("/confirm").is_err());
        assert!(view.command("/answer no").is_err());
        view.page("t", &page, &mut io::sink()).unwrap();
        assert_eq!(
            view.command("/confirm").unwrap(),
            json!({"op":"respond","turn_id":"a","decision_id":"a-2","answer":"no"})
        );
        assert!(view.command("/confirm").is_err());
        page["pending"] = Value::Null;
        page["thread"] = json!({"id":"t","turn_id":"b","status":"running"});
        view.page("t", &page, &mut io::sink()).unwrap();
        assert_eq!(
            view.command("/stop").unwrap(),
            json!({"op":"interrupt","turn_id":"b"})
        );
    }

    #[test]
    fn history_and_decisions_cannot_control_the_terminal() {
        let bad = "\x1b]52;c;test\x07\r\u{9b}2J\u{202e}";
        let mut view = View::default();
        let mut out = vec![];
        let page = json!({"thread":{"id":"t","turn_id":bad,"status":bad},
          "pending":{"turn_id":bad,"text":bad,"data":{"decision_id":bad,"choices":[bad]}},
          "events":[{"seq":4,"kind":bad,"text":bad},{"seq":5,"kind":"delta","text":"Hello"},
          {"seq":6,"kind":"delta","text":" world"}],"reset":true});
        view.page("t", &page, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("[assistant] Hello world"));
        assert!(
            text.chars()
                .all(|c| c == '\n' || !crate::resume_display_escaped(c))
        );
        assert_eq!(view.after, 6);
    }

    #[test]
    fn pasted_newlines_and_oversize_lines_never_submit_fragments() {
        let mut input = Input::default();
        let mut parked: Option<Vec<u8>> = None;
        for &b in b"\x1b[200~hello\n/stop\x1b[201~" {
            assert!(input.push(b).is_none());
        }
        assert_eq!(input.push(13), Some(Ok("hello /stop".into())));
        for _ in 0..33000 {
            assert!(input.push(b'x').is_none());
        }
        assert!(input.push(13).unwrap().is_err());
        assert_eq!(input.push(13), Some(Ok(String::new())));
    }
}
