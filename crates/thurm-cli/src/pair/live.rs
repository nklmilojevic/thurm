//! One-scan pairing in the terminal: the code, the phone's progress, and the question.

use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, TryRecvError};
use thurm_iroh::pair::PairTicket;
use thurm_iroh::pair::{HostProgress, HostState, PairEnd, PairHost, PairHostEvent, PairRequest};
use thurm_remote::pairing::{PairingIroh, PairingPayload, ShortCode};

use super::admit::{Host, Outcome, Registration};
use super::term::{Qr, Screen, wrap};

const TICK: Duration = Duration::from_millis(50);
/// How long a second device with the code is looked for after a phone was added.
const WATCH: Duration = Duration::from_secs(2);
const RELAY_REFUSED: &str =
    "Your relay does not let pairing in, so only this step uses Iroh's public relays.";
pub const TAILSCALE_STAYS: &str = "Tailscale access cannot be removed here.";

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Allowed {
        device: String,
        outcome: Box<Outcome>,
    },
    /// Added, then taken back because another device had the code too. `Err` says what is left.
    Removed {
        device: String,
        /// It keeps the access it had before.
        earlier: bool,
        result: Result<(), String>,
    },
    Declined {
        device: String,
    },
    /// No phone can reach the pairing endpoint: show the code without it. `refused` when that is
    /// because the user's relay does not let it in.
    Offline {
        refused: bool,
    },
    Cancelled,
    Failed(String),
}

pub struct Live<'a> {
    pub pairing: &'a PairHost,
    pub events: &'a Receiver<PairHostEvent>,
    pub host: Host<'a>,
    /// What the phone gets when it connects.
    pub payload: PairingPayload,
    /// The host's Iroh address, each time it changes. `None` when a phone cannot reach it.
    pub moved: &'a Receiver<Option<PairingIroh>>,
    /// How the phone will connect, in one sentence, with Iroh or without.
    pub reach: &'a dyn Fn(bool) -> String,
    pub stop: &'a AtomicBool,
    pub color: bool,
    /// The user's relay refused the pairing endpoint, so the code uses public ones.
    pub relay_refused: bool,
}

enum Phase {
    /// There is no ticket until the first code.
    Waiting {
        ticket: Option<PairTicket>,
        status: String,
    },
    Connected {
        status: String,
    },
    Asking {
        request: PairRequest,
        registration: Registration,
        replace: bool,
    },
    /// The phone asked while no route works. The user is asked once one does.
    Held(PairRequest),
}

type R<T> = Result<T, Box<dyn std::error::Error>>;

impl Live<'_> {
    /// Runs until the phone is added or refused, or the user leaves. Restores the terminal.
    pub fn run(mut self, input: BorrowedFd<'_>, output: BorrowedFd<'_>) -> R<End> {
        // Before the first short code, which leaves it out.
        if !self.pairing.offer(0, serde_json::to_value(&self.payload)?) {
            return Err("the pairing details of this host are too long to send".into());
        }
        let screen = Screen::open(input, output)?;
        let mut size = screen.size();
        let mut phase = preparing();
        self.draw(&screen, &phase)?;
        // The phone left, and what follows is not known yet: it may be back at once.
        let mut left = false;
        // Whether each offer had Iroh, by its id, and whether the phone's one did.
        let mut offers = vec![self.payload.iroh.is_some()];
        let mut given = false;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(End::Cancelled);
            }
            if let Some(iroh) = self.moved.try_iter().last() {
                self.payload.iroh = iroh;
                // With no route, the last offer stays: it works again when Iroh is back.
                if self.reachable()
                    && self
                        .pairing
                        .offer(offers.len() as u64, serde_json::to_value(&self.payload)?)
                {
                    offers.push(self.payload.iroh.is_some());
                }
                self.host.iroh = given && self.payload.iroh.is_some();
                let held = matches!(phase, Phase::Held(_));
                phase = match phase {
                    Phase::Asking { request, .. } if !self.reachable() => {
                        screen.asked()?;
                        Phase::Held(request)
                    }
                    Phase::Held(request) if self.reachable() => match self.asked(request) {
                        Ok(next) => next,
                        Err(end) => return Ok(end),
                    },
                    other => other,
                };
                // Drawing a question again would discard an answer being typed.
                if !matches!(phase, Phase::Asking { .. }) || held {
                    self.draw(&screen, &phase)?;
                }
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
                    left = matches!(event, PairHostEvent::Disconnected);
                    if let PairHostEvent::Code { relay_refused, .. } = &event {
                        self.relay_refused = *relay_refused;
                    }
                    if let PairHostEvent::Connected { offer } = &event {
                        given = offer
                            .and_then(|id| offers.get(usize::try_from(id).ok()?))
                            .is_some_and(|iroh| *iroh);
                        self.host.iroh = given && self.payload.iroh.is_some();
                    }
                    match self.on(event, phase)? {
                        Ok(next) => phase = next,
                        Err(end) => return Ok(end),
                    }
                    if !left {
                        self.draw(&screen, &phase)?;
                    }
                    continue;
                }
                Err(TryRecvError::Disconnected) => return Ok(broken()),
                Err(TryRecvError::Empty) => {}
            }
            if std::mem::take(&mut left) {
                self.draw(&screen, &phase)?;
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
            let (request, device) = (request.id, registration.device.clone());
            if !yes(&answer) {
                if self.pairing.decline(request) {
                    return Ok(End::Declined { device });
                }
            } else if self.stop.load(Ordering::Relaxed) {
                return Ok(End::Cancelled);
            } else if self.pairing.approve(request) {
                screen.show(&format!("Adding {device}…"))?;
                let outcome = self.add(request, registration, *replace);
                return self.watch(&screen, device, outcome);
            }
            // The event that voided the request says what happened.
            phase = Phase::Connected {
                status: format!("{device} left before you answered."),
            };
            self.draw(&screen, &phase)?;
        }
    }

    fn on(&self, event: PairHostEvent, phase: Phase) -> R<Result<Phase, End>> {
        Ok(match event {
            PairHostEvent::Code { ticket, .. } => {
                let status = match phase {
                    Phase::Waiting {
                        ticket: Some(_),
                        status,
                    } => status,
                    Phase::Connected { status } => status,
                    _ => "Waiting for your iPhone or iPad. Ctrl-C cancels.".into(),
                };
                Ok(Phase::Waiting {
                    ticket: Some(ticket),
                    status,
                })
            }
            PairHostEvent::Withdrawn => Ok(preparing()),
            PairHostEvent::Connected { .. } => Ok(Phase::Connected {
                status: "Continue on your iPhone or iPad. Ctrl-C cancels.".into(),
            }),
            PairHostEvent::Request(request) if self.reachable() => self.asked(request),
            PairHostEvent::Request(request) => Ok(Phase::Held(request)),
            PairHostEvent::SecondDevice => Ok(phase),
            PairHostEvent::Disconnected => Ok(Phase::Connected {
                status: "The phone left before it was added. Open Thurm on it to continue, or scan again. Ctrl-C cancels."
                    .into(),
            }),
            PairHostEvent::Ended(PairEnd::Offline) => Err(End::Offline { refused: false }),
            PairHostEvent::Ended(PairEnd::Refused) => Err(End::Offline { refused: true }),
            PairHostEvent::Ended(PairEnd::TwoDevices) => Err(End::Failed(
                "Two devices used this code, so neither was added. Run `thurm pair` for a new one."
                    .into(),
            )),
            PairHostEvent::Ended(PairEnd::Broken) => Err(broken()),
        })
    }

    /// Whether a phone has any way to this host now.
    fn reachable(&self) -> bool {
        self.host.tailnet || self.host.ssh || self.payload.iroh.is_some()
    }

    fn asked(&self, request: PairRequest) -> Result<Phase, End> {
        let refuse = |why: &str| {
            self.pairing.fail(request.id, why.to_owned());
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
        let taken = self
            .host
            .taken(&registration)
            .map_err(|e| refuse(&format!("The Thurm daemon does not answer: {e}")))?
            .any();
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
            request,
            registration,
            replace: taken,
        })
    }

    fn add(&self, request: u64, registration: &Registration, replace: bool) -> Outcome {
        let progress = |state, message| HostProgress {
            host: self.host.name.clone(),
            state,
            message,
        };
        self.pairing
            .progress(request, progress(HostState::Adding, None));
        let mut outcome = self.host.admit(registration, replace);
        if self.relay_refused
            && outcome.iroh_saved
            && let Some(peer) = &registration.peer
        {
            outcome.notes.push(format!(
                "Your relay refused the pairing, so check that it lets this phone in. If it has an allowlist of Iroh IDs, this one must be on it:\n{peer}"
            ));
        }
        self.pairing.done(
            request,
            vec![progress(outcome.state, outcome.message.clone())],
        );
        outcome
    }

    /// Shows how it went. When a second device had the code, the phone just added may not be the
    /// user's, so asks whether to keep what it got.
    fn watch(&self, screen: &Screen<'_>, device: String, mut outcome: Outcome) -> R<End> {
        let cols = screen.size().cols;
        screen.show(&wrap(&[outcome.summary(&device)], cols).join("\n"))?;
        let until = Instant::now() + WATCH;
        let second = loop {
            if self.stop.load(Ordering::Relaxed) || Instant::now() >= until {
                break false;
            }
            match self.events.recv_timeout(TICK) {
                Ok(PairHostEvent::SecondDevice) => break true,
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break false,
            }
        };
        if !second {
            return Ok(End::Allowed {
                device,
                outcome: outcome.into(),
            });
        }
        if !outcome.added.any() {
            outcome.notes.push(format!(
                "Another device scanned this code too. This pairing gave {device} no new access."
            ));
            return Ok(End::Allowed {
                device,
                outcome: outcome.into(),
            });
        }
        let earlier = outcome.added.earlier;
        let mut why = format!(
            "Another device scanned this code too. If {device} is not your iPhone or iPad, remove it: it can control this host's terminals."
        );
        if self.host.tailnet {
            why.push(' ');
            why.push_str(TAILSCALE_STAYS);
        }
        let question = if earlier {
            format!("Remove what this pairing added for {device}? [y/N] ")
        } else {
            format!("Remove {device}? [y/N] ")
        };
        let question = [why, String::new(), question];
        screen.ask(&wrap(&question, cols).join("\n"))?;
        while !self.stop.load(Ordering::Relaxed) {
            let Some(answer) = screen.answer(TICK)? else {
                continue;
            };
            if yes(&answer) {
                let result = self.host.remove(&device, &outcome.added);
                return Ok(End::Removed {
                    device,
                    earlier,
                    result,
                });
            }
            break;
        }
        Ok(End::Allowed {
            device,
            outcome: outcome.into(),
        })
    }

    fn draw(&self, screen: &Screen<'_>, phase: &Phase) -> R<()> {
        let size = screen.size();
        let text = |lines: &[String]| wrap(lines, size.cols).join("\n");
        match phase {
            _ if !self.reachable() => {
                let why = "No phone can reach this host right now: Iroh is down, and `thurm iroh status` says more. Pairing continues here by itself once it is back. Ctrl-C cancels.";
                screen.show(&text(&[why.to_owned()]))?;
            }
            // Only until the phase is settled.
            Phase::Held(_) => {}
            Phase::Waiting {
                ticket: Some(ticket),
                status,
            } => {
                let code = ShortCode::new(&self.payload.name, ticket.clone()).to_link()?;
                let qr = Qr::new(&code, self.color)?;
                let mut lines = vec![
                    "Scan this with the Thurm app (older app: `thurm pair --link`).".to_owned(),
                    (self.reach)(self.payload.iroh.is_some()),
                ];
                if self.relay_refused {
                    lines.push(RELAY_REFUSED.to_owned());
                }
                lines.push(status.clone());
                if qr.fits(size, &lines) {
                    screen.show(&format!("{}{}", qr.text, text(&lines)))?;
                } else {
                    let why = format!(
                        "This window is too small for the QR code, which needs {} columns and {} rows. Enlarge the window or make its text smaller, or open the link below on your iPhone or iPad. If the app asks for an update, `thurm pair --link` gives a link for older apps.",
                        qr.cols,
                        qr.rows + wrap(&lines, qr.cols).len()
                    );
                    // Last, so that a very small window still shows it, and not wrapped, so that it
                    // copies as one line.
                    screen.show(&format!(
                        "{}\n\n{}\n\n{code}",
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

fn yes(answer: &str) -> bool {
    matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes")
}

fn preparing() -> Phase {
    Phase::Waiting {
        ticket: None,
        status: "Preparing a code…".into(),
    }
}

fn broken() -> End {
    End::Failed("Pairing stopped working. Run `thurm pair` again.".into())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
