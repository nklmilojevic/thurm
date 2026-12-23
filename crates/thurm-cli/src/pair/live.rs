//! One-scan pairing in the terminal: the code, the phone's progress, and the question.

use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, TryRecvError};
use thurm_iroh::pair::{HostProgress, HostState, PairEnd, PairHost, PairHostEvent, PairRequest};
use thurm_remote::pairing::PairingPayload;

use super::admit::{Host, Outcome, Registration};
use super::term::{Qr, Screen, wrap};

const TICK: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Allowed {
        device: String,
        outcome: Outcome,
    },
    Declined {
        device: String,
    },
    /// No phone can reach the pairing endpoint: show the code without it.
    Offline,
    Cancelled,
    Failed(String),
}

pub struct Live<'a> {
    pub pairing: &'a PairHost,
    pub events: &'a Receiver<PairHostEvent>,
    pub host: &'a Host<'a>,
    /// What the code carries besides `pair`.
    pub payload: &'a PairingPayload,
    /// How the phone will connect, in one sentence.
    pub reach: &'a str,
    pub stop: &'a AtomicBool,
    pub color: bool,
}

enum Phase {
    /// `link` is empty until the first code.
    Waiting {
        link: String,
        status: String,
    },
    Connected {
        status: String,
    },
    Asking {
        request: u64,
        registration: Registration,
        replace: bool,
    },
}

type R<T> = Result<T, Box<dyn std::error::Error>>;

impl Live<'_> {
    /// Runs until the phone is added or refused, or the user leaves. Restores the terminal.
    pub fn run(&self, input: BorrowedFd<'_>, output: BorrowedFd<'_>) -> R<End> {
        let screen = Screen::open(input, output)?;
        let mut size = screen.size();
        let mut phase = Phase::Waiting {
            link: String::new(),
            status: "Preparing a code…".into(),
        };
        self.draw(&screen, &phase)?;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(End::Cancelled);
            }
            let asking = matches!(phase, Phase::Asking { .. });
            let event = if asking {
                self.events.try_recv()
            } else {
                self.events.recv_timeout(TICK).map_err(|e| match e {
                    RecvTimeoutError::Timeout => TryRecvError::Empty,
                    RecvTimeoutError::Disconnected => TryRecvError::Disconnected,
                })
            };
            match event {
                Ok(event) => {
                    if asking {
                        screen.asked()?;
                    }
                    match self.on(event, phase)? {
                        Ok(next) => phase = next,
                        Err(end) => return Ok(end),
                    }
                    self.draw(&screen, &phase)?;
                    continue;
                }
                Err(TryRecvError::Disconnected) => return Ok(broken()),
                Err(TryRecvError::Empty) => {}
            }
            let Phase::Asking {
                request,
                registration,
                replace,
            } = &phase
            else {
                if size != screen.size() {
                    size = screen.size();
                    self.draw(&screen, &phase)?;
                }
                continue;
            };
            let Some(answer) = screen.answer(TICK)? else {
                continue;
            };
            screen.asked()?;
            let device = registration.device.clone();
            if !matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes") {
                self.pairing.decline(*request);
                return Ok(End::Declined { device });
            }
            if self.stop.load(Ordering::Relaxed) {
                return Ok(End::Cancelled);
            }
            if self.pairing.approve(*request) {
                screen.show(&format!("Adding {device}…"))?;
                return Ok(self.add(registration, *replace));
            }
            // The event that voided the request says what happened.
            phase = Phase::Connected {
                status: format!("{device} left before it was added."),
            };
            self.draw(&screen, &phase)?;
        }
    }

    fn on(&self, event: PairHostEvent, phase: Phase) -> R<Result<Phase, End>> {
        Ok(match event {
            PairHostEvent::Code { ticket, .. } => {
                let status = match phase {
                    Phase::Waiting { link, status } if !link.is_empty() => status,
                    Phase::Connected { status } => status,
                    _ => "Waiting for your iPhone or iPad. Ctrl-C cancels.".into(),
                };
                let payload = PairingPayload {
                    pair: Some(ticket),
                    ..self.payload.clone()
                };
                Ok(Phase::Waiting {
                    link: payload.to_link()?,
                    status,
                })
            }
            PairHostEvent::Connected => Ok(Phase::Connected {
                status: "Continue on your iPhone or iPad. Ctrl-C cancels.".into(),
            }),
            PairHostEvent::Request(request) => self.asked(&request),
            // A new code follows, and shows this with it.
            PairHostEvent::Disconnected => Ok(Phase::Connected {
                status: "The phone left before it was added. Scan again, or Ctrl-C cancels.".into(),
            }),
            PairHostEvent::Ended(PairEnd::Offline) => Err(End::Offline),
            PairHostEvent::Ended(PairEnd::TwoDevices) => Err(End::Failed(
                "Two devices used this code, so neither was added. Run `thurm pair` for a new one."
                    .into(),
            )),
            PairHostEvent::Ended(PairEnd::Broken) => Err(broken()),
        })
    }

    fn asked(&self, request: &PairRequest) -> Result<Phase, End> {
        let refuse = |why: &str| {
            self.pairing.fail(why.to_owned());
            End::Failed(why.to_owned())
        };
        let registration = Registration::parse(&request.registration).ok_or_else(|| {
            refuse("The phone sent a registration this Thurm does not understand. Update Thurm on both.")
        })?;
        if !self.host.usable(&registration) {
            return Err(refuse(
                "The phone sent no key for the ways this host can be reached. Update the app and pair again.",
            ));
        }
        let taken = self.host.taken(&registration).any();
        let device = &registration.device;
        if taken && !request.replace {
            let status = format!(
                "Another device here is named {device}. Choose what to do on your phone. Ctrl-C cancels."
            );
            // False when the phone just left, which its own event reports.
            self.pairing
                .name_taken(request.id, self.host.free_name(device));
            return Ok(Phase::Connected { status });
        }
        self.pairing.ask(request.id);
        Ok(Phase::Asking {
            request: request.id,
            registration,
            replace: taken,
        })
    }

    fn add(&self, registration: &Registration, replace: bool) -> End {
        let progress = |state, message| HostProgress {
            host: self.host.name.clone(),
            state,
            message,
        };
        self.pairing.progress(progress(HostState::Adding, None));
        let outcome = self.host.admit(registration, replace);
        self.pairing
            .done(vec![progress(outcome.state, outcome.message.clone())]);
        End::Allowed {
            device: registration.device.clone(),
            outcome,
        }
    }

    fn draw(&self, screen: &Screen<'_>, phase: &Phase) -> R<()> {
        let size = screen.size();
        let text = |lines: &[String]| wrap(lines, size.cols).join("\n");
        match phase {
            Phase::Waiting { link, status } if !link.is_empty() => {
                let qr = Qr::new(link, self.color)?;
                let lines = [
                    "Scan this with the Thurm app on your iPhone or iPad.".to_owned(),
                    self.reach.to_owned(),
                    status.clone(),
                ];
                if qr.fits(size, &lines) {
                    screen.show(&format!("{}{}", qr.text, text(&lines)))?;
                } else {
                    let why = format!(
                        "This window is too small for the QR code, which needs {} columns and {} rows. Enlarge the window or make its text smaller, or open this link on your iPhone or iPad:",
                        qr.cols,
                        qr.rows + wrap(&lines, qr.cols).len()
                    );
                    // Not wrapped, so that it copies as one line.
                    screen.show(&format!(
                        "{}\n\n{link}\n\n{}",
                        text(&[why]),
                        text(&lines[1..])
                    ))?;
                }
            }
            Phase::Waiting { status, .. } | Phase::Connected { status } => {
                screen.show(&text(std::slice::from_ref(status)))?;
            }
            Phase::Asking {
                registration,
                replace,
                ..
            } => {
                let device = &registration.device;
                let what = if *replace {
                    format!(
                        "{device} replaces the other device with that name, which loses access."
                    )
                } else {
                    format!("{device} wants to connect to this host and control its terminals.")
                };
                let question = format!("Allow {device} to use this host? [y/N] ");
                screen.ask(&text(&[what, String::new(), question]))?;
            }
        }
        Ok(())
    }
}

fn broken() -> End {
    End::Failed("Pairing stopped working. Run `thurm pair` again.".into())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
