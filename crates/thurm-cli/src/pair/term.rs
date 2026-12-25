//! The terminal while a pairing code is live: a screen of its own, so a renewed code or a resized
//! window redraws in place, and nothing of the code stays in the scrollback.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::Duration;

use qrcode::{Color, EcLevel, QrCode};

const QUIET: usize = 4;

/// A link as a QR code of half blocks, two modules per line, with the quiet zone a camera needs
/// around it.
pub struct Qr {
    pub text: String,
    pub cols: usize,
    pub rows: usize,
}

impl Qr {
    /// Black on white whatever the terminal's colors. Without `color`, light modules are drawn in
    /// the text color, which is right on a dark background.
    pub fn new(text: &str, color: bool) -> Result<Self, qrcode::types::QrError> {
        let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::L)?;
        let width = code.width();
        let colors = code.to_colors();
        let dark = |x: usize, y: usize| {
            x >= QUIET
                && y >= QUIET
                && x < width + QUIET
                && y < width + QUIET
                && colors[(y - QUIET) * width + (x - QUIET)] == Color::Dark
        };
        let size = width + 2 * QUIET;
        let mut out = String::new();
        for y in (0..size).step_by(2) {
            if color {
                out.push_str("\x1b[30;107m");
            }
            for x in 0..size {
                out.push(match (dark(x, y) == color, dark(x, y + 1) == color) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
            }
            out.push_str(if color { "\x1b[0m\n" } else { "\n" });
        }
        Ok(Self {
            text: out,
            cols: size,
            rows: size.div_ceil(2),
        })
    }

    /// Whether the code and `lines` of text under it are visible at once.
    pub fn fits(&self, size: Size, lines: &[String]) -> bool {
        self.cols <= size.cols && self.rows + wrap(lines, size.cols).len() <= size.rows
    }
}

/// `lines` broken between words to fit `cols`.
pub fn wrap(lines: &[String], cols: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        let mut row = String::new();
        for word in line.split(' ') {
            if !row.is_empty() && row.chars().count() + 1 + word.chars().count() > cols {
                out.push(std::mem::take(&mut row));
            }
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(word);
        }
        out.push(row);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: usize,
    pub rows: usize,
}

pub fn size(fd: BorrowedFd<'_>) -> Option<Size> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) } == 0;
    (ok && ws.ws_col > 0 && ws.ws_row > 0).then(|| Size {
        cols: ws.ws_col.into(),
        rows: ws.ws_row.into(),
    })
}

/// Takes over a terminal until dropped.
pub struct Screen<'a> {
    input: BorrowedFd<'a>,
    output: BorrowedFd<'a>,
    saved: libc::termios,
}

impl<'a> Screen<'a> {
    pub fn open(input: BorrowedFd<'a>, output: BorrowedFd<'a>) -> io::Result<Self> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(input.as_raw_fd(), &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let screen = Self {
            input,
            output,
            saved,
        };
        screen.echo(false)?;
        screen.write("\x1b[?1049h\x1b[?25l")?;
        Ok(screen)
    }

    pub fn size(&self) -> Size {
        size(self.output).unwrap_or(Size { cols: 80, rows: 24 })
    }

    /// Replaces what the screen shows. The cursor stays at the end of `text`.
    pub fn show(&self, text: &str) -> io::Result<()> {
        self.write(&format!("\x1b[H\x1b[2J{text}"))
    }

    /// Shows a question. What was typed before it was asked does not answer it.
    pub fn ask(&self, text: &str) -> io::Result<()> {
        self.echo(true)?;
        // Before the question shows: from then on, what comes in is the answer.
        if unsafe { libc::tcflush(self.input.as_raw_fd(), libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.show(&format!("{text}\x1b[?25h"))
    }

    /// Ends a question.
    pub fn asked(&self) -> io::Result<()> {
        self.echo(false)?;
        self.write("\x1b[?25l")
    }

    /// The line the user entered, if one comes within `wait`. Empty at the end of input, and for a
    /// line too long to be an answer.
    pub fn answer(&self, wait: Duration) -> io::Result<Option<String>> {
        let mut poll = libc::pollfd {
            fd: self.input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
        match unsafe { libc::poll(&mut poll, 1, millis) } {
            0 => return Ok(None),
            n if n < 0 => return interrupted(),
            _ => {}
        }
        let mut line = [0u8; 1024];
        let n = unsafe { libc::read(poll.fd, line.as_mut_ptr().cast(), line.len()) };
        match usize::try_from(n) {
            Ok(n) if n == line.len() && line[n - 1] != b'\n' => Ok(Some(String::new())),
            Ok(n) => Ok(Some(String::from_utf8_lossy(&line[..n]).trim().to_owned())),
            Err(_) => interrupted(),
        }
    }

    fn echo(&self, on: bool) -> io::Result<()> {
        let mut mode = self.saved;
        // Lines and Ctrl-C work as usual. Ctrl-Z would leave the shell on this screen.
        mode.c_lflag |= libc::ICANON | libc::ISIG;
        mode.c_lflag &= !(libc::ECHO | libc::ECHOCTL);
        if on {
            mode.c_lflag |= libc::ECHO;
        }
        mode.c_cc[libc::VSUSP] = libc::_POSIX_VDISABLE;
        if unsafe { libc::tcsetattr(self.input.as_raw_fd(), libc::TCSANOW, &mode) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn write(&self, text: &str) -> io::Result<()> {
        let mut rest = text.as_bytes();
        while !rest.is_empty() {
            let n =
                unsafe { libc::write(self.output.as_raw_fd(), rest.as_ptr().cast(), rest.len()) };
            match usize::try_from(n) {
                Ok(n) => rest = &rest[n..],
                Err(_) => {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }
}

fn interrupted() -> io::Result<Option<String>> {
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::Interrupted {
        Ok(None)
    } else {
        Err(e)
    }
}

impl Drop for Screen<'_> {
    fn drop(&mut self) {
        let _ = self.write("\x1b[?25h\x1b[?1049l");
        unsafe {
            libc::tcflush(self.input.as_raw_fd(), libc::TCIFLUSH);
            libc::tcsetattr(self.input.as_raw_fd(), libc::TCSANOW, &self.saved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(row: &str) -> Vec<char> {
        row.trim_start_matches("\x1b[30;107m")
            .trim_end_matches("\x1b[0m")
            .chars()
            .collect()
    }

    #[test]
    fn a_code_is_square_with_a_quiet_zone() {
        for (color, blank) in [(true, ' '), (false, '█')] {
            let qr = Qr::new("thurm://pair?d=eyJ2IjoxfQ", color).unwrap();
            assert_eq!(qr.text.contains('\x1b'), color);
            let rows: Vec<Vec<char>> = qr.text.lines().map(cells).collect();
            assert_eq!(rows.len(), qr.rows);
            assert_eq!(rows.len(), qr.cols.div_ceil(2));
            assert!(rows.iter().all(|r| r.len() == qr.cols));
            assert!(rows[..2].iter().flatten().all(|&c| c == blank));
            assert!(rows.iter().all(|r| {
                r[..QUIET]
                    .iter()
                    .chain(&r[qr.cols - QUIET..])
                    .all(|&c| c == blank)
            }));
        }
    }

    #[test]
    fn a_code_fits_only_with_its_text() {
        let qr = Qr::new("thurm://pair?d=eyJ2IjoxfQ", true).unwrap();
        let text = ["Scan".to_owned(), "Waiting".to_owned()];
        let size = Size {
            cols: qr.cols,
            rows: qr.rows + 2,
        };
        assert!(qr.fits(size, &text));
        assert!(!qr.fits(
            Size {
                rows: size.rows - 1,
                ..size
            },
            &text
        ));
        assert!(!qr.fits(
            Size {
                cols: size.cols - 1,
                ..size
            },
            &text
        ));
        let wrapped = [
            format!("Scan {}", "x".repeat(qr.cols)),
            "Waiting".to_owned(),
        ];
        assert!(!qr.fits(size, &wrapped));
    }

    #[test]
    fn text_wraps_between_words() {
        let lines = [
            "Allow it? [y/N] ".to_owned(),
            String::new(),
            "abcdefgh ij".into(),
        ];
        assert_eq!(wrap(&lines, 80), lines);
        assert_eq!(
            wrap(&lines, 6),
            ["Allow", "it?", "[y/N] ", "", "abcdefgh", "ij"]
        );
    }

    #[test]
    fn compact_codes_use_alphanumeric_qr_mode() {
        let ep_id = "030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122"
            .parse()
            .unwrap();
        let secret = thurm_iroh::pair::PairSecret::decode("oKGio6SlpqeoqaqrrK2urw").unwrap();
        let ticket = thurm_iroh::pair::PairTicket {
            endpoint_id: ep_id,
            relay_url: Some("https://euw1-1.relay.n0.iroh.link./".into()),
            secret,
        };

        // 7-char name with n0 relay: 146 chars -> version 5 (37 modules + 8 quiet = 45x23).
        let short_name = thurm_remote::pairing::ShortCode::new("studios", ticket.clone())
            .to_link()
            .unwrap();
        assert_eq!(short_name.len(), 146);
        let qr = Qr::new(&short_name, true).unwrap();
        assert_eq!((qr.cols, qr.rows), (45, 23));

        // 20-char name with n0 relay: 167 chars -> version 6 (41 modules + 8 quiet = 49x25).
        let long_name = thurm_remote::pairing::ShortCode::new("studio-workstation-1", ticket)
            .to_link()
            .unwrap();
        assert_eq!(long_name.len(), 167);
        let qr = Qr::new(&long_name, true).unwrap();
        assert_eq!((qr.cols, qr.rows), (49, 25));
    }
}
