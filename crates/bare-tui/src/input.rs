use std::collections::VecDeque;
use std::io::{self, stdin};
use std::os::fd::OwnedFd;
use std::time::Duration;

use crossterm::event::{
    Event, EventStream, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use futures_util::StreamExt as _;
use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::{read, ttyname};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::{Instant, sleep_until};

pub enum Input {
    Legacy(EventStream),
    Detailed(KittyInput),
}

pub enum InputEvent {
    Terminal(Event),
    Mouse { event: MouseEvent, pixel_y: i64 },
    Wheel(Wheel),
}

#[derive(Clone, Copy)]
pub enum Wheel {
    Pixels(i64),
    Ticks { delta: i64, whole_clicks: bool },
}

impl Input {
    pub async fn next(&mut self) -> io::Result<Option<InputEvent>> {
        match self {
            Self::Legacy(stream) => stream
                .next()
                .await
                .transpose()
                .map(|event| event.map(InputEvent::Terminal)),
            Self::Detailed(input) => input.next().await,
        }
    }
}

pub struct KittyInput {
    fd: AsyncFd<OwnedFd>,
    resize: Signal,
    sequence: Vec<u8>,
    events: VecDeque<InputEvent>,
    escape_deadline: Option<Instant>,
}

impl KittyInput {
    pub fn open() -> io::Result<Self> {
        // Open the terminal independently so O_NONBLOCK does not change stdin's flags.
        let path = ttyname(stdin())?;
        let fd = open(
            &path,
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        // SAFETY: AsyncFd owns this OwnedFd; nothing closes or replaces it while registered.
        let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        Ok(Self {
            fd,
            resize: signal(SignalKind::window_change())?,
            sequence: Vec::new(),
            events: VecDeque::new(),
            escape_deadline: None,
        })
    }

    async fn next(&mut self) -> io::Result<Option<InputEvent>> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }

            let mut buffer = [0; 4096];
            tokio::select! {
                _ = self.resize.recv() => {
                    let (columns, rows) = crossterm::terminal::size()?;
                    return Ok(Some(InputEvent::Terminal(Event::Resize(columns, rows))));
                }
                () = async { sleep_until(self.escape_deadline.expect("guarded escape deadline")).await }, if self.escape_deadline.is_some() => {
                    self.sequence.clear();
                    self.escape_deadline = None;
                    return Ok(Some(InputEvent::Terminal(Event::Key(KeyCode::Esc.into()))));
                }
                result = self.fd.async_io(Interest::READABLE, |fd| read_retry(fd, &mut buffer)) => {
                    let len = result?;
                    if len == 0 {
                        return Ok(None);
                    }
                    self.drain_input(&mut buffer, len)?;
                }
            }
        }
    }

    fn drain_input(&mut self, buffer: &mut [u8], mut len: usize) -> io::Result<()> {
        let mut drained = 0;
        loop {
            for &byte in &buffer[..len] {
                self.push(byte);
            }

            drained += len;
            // Coalesce wheel reports across read boundaries. Bound the batch
            // so a large paste cannot keep the event loop busy indefinitely.
            if drained >= 64 * 1024 {
                return Ok(());
            }
            len = match self
                .fd
                .try_io(Interest::READABLE, |fd| read_retry(fd, buffer))
            {
                Ok(0) => return Ok(()),
                Ok(len) => len,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            };
        }
    }

    fn push(&mut self, byte: u8) {
        self.sequence.push(byte);
        self.escape_deadline = None;
        if self.sequence == b"\x1b" {
            // Kitty sends an unambiguous CSI for Escape, but accept a bare
            // Escape too without splitting a fragmented escape sequence.
            self.escape_deadline = Some(Instant::now() + Duration::from_millis(25));
            return;
        }

        if self.sequence.starts_with(b"\x1b[200~") && !self.sequence.ends_with(b"\x1b[201~") {
            return;
        }
        if self.sequence.starts_with(b"\x1b[>") {
            if self.sequence.len() == 3 || !(0x40..=0x7e).contains(&byte) {
                // A detailed report has at most a few dozen integer fields.
                if self.sequence.len() > 1024 {
                    self.sequence.clear();
                }
                return;
            }
            if let Some(event) = detailed_mouse(&self.sequence) {
                self.push_event(event);
            }
        } else {
            match terminput::Event::parse_from(&self.sequence) {
                Ok(Some(event)) => {
                    if let Ok(event) = terminput_crossterm::to_crossterm(event) {
                        self.events.push_back(InputEvent::Terminal(event));
                    }
                }
                Ok(None) => return,
                Err(_) => {
                    // An unknown or incomplete control sequence should not consume the
                    // Escape that begins the next input event.
                    self.sequence.clear();
                    if byte == b'\x1b' {
                        self.push(byte);
                    }
                    return;
                }
            }
        }
        self.sequence.clear();
    }

    fn push_event(&mut self, event: InputEvent) {
        match (self.events.back_mut(), &event) {
            (
                Some(InputEvent::Wheel(Wheel::Pixels(total))),
                InputEvent::Wheel(Wheel::Pixels(delta)),
            ) if total.signum() == delta.signum() => *total = total.saturating_add(*delta),
            (
                Some(InputEvent::Wheel(Wheel::Ticks {
                    delta: total,
                    whole_clicks,
                })),
                InputEvent::Wheel(Wheel::Ticks {
                    delta,
                    whole_clicks: incoming,
                }),
            ) if total.signum() == delta.signum() && whole_clicks == incoming => {
                *total = total.saturating_add(*delta);
            }
            (
                Some(InputEvent::Mouse {
                    event:
                        MouseEvent {
                            kind: MouseEventKind::Moved,
                            ..
                        },
                    ..
                }),
                InputEvent::Mouse {
                    event:
                        MouseEvent {
                            kind: MouseEventKind::Moved,
                            ..
                        },
                    ..
                },
            ) => {
                if let Some(back) = self.events.back_mut() {
                    *back = event;
                }
            }
            _ => self.events.push_back(event),
        }
    }
}

fn read_retry(fd: &OwnedFd, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match read(fd, buffer) {
            Err(Errno::EINTR) => {}
            result => return result.map_err(Into::into),
        }
    }
}

fn detailed_mouse(sequence: &[u8]) -> Option<InputEvent> {
    let body = std::str::from_utf8(sequence.strip_prefix(b"\x1b[>")?.strip_suffix(b"M")?).ok()?;
    let mut fields = body.split(';');
    let kind = magnitude(fields.next()?)?;
    let column = u16::try_from(magnitude(fields.next()?)?.checked_sub(1)?).ok()?;
    let row = u16::try_from(magnitude(fields.next()?)?.checked_sub(1)?).ok()?;
    let _pixel_x = fields.next()?;
    let pixel_y = signed(fields.next()?)?;
    let buttons = magnitude(fields.next()?)?;
    let modifiers = u8::try_from(magnitude(fields.next()?)?.checked_sub(1)?).ok()?;
    // Kitty and Crossterm put Alt and Ctrl in opposite bit positions.
    let modifiers = KeyModifiers::from_bits_truncate(
        (modifiers & !6) | ((modifiers & 2) << 1) | ((modifiers & 4) >> 1),
    );
    let _timestamp = fields.next()?;

    let kind = match kind {
        1 => MouseEventKind::Down(mouse_button(magnitude(fields.next()?)?)?),
        2 => MouseEventKind::Up(mouse_button(magnitude(fields.next()?)?)?),
        3 if buttons & 1 != 0 => MouseEventKind::Drag(MouseButton::Left),
        3 => MouseEventKind::Moved,
        4 => {
            let _horizontal = fields.next()?;
            let delta = signed(fields.next()?)?;
            let wheel = match magnitude(fields.next()?)? {
                1 => Wheel::Ticks {
                    delta,
                    whole_clicks: delta % 120 == 0,
                },
                2 => Wheel::Pixels(delta),
                _ => return None,
            };
            // Use the reported direction and every nonzero delta, including
            // momentum. Phase-only and horizontal reports have zero vertical motion.
            return (delta != 0).then_some(InputEvent::Wheel(wheel));
        }
        _ => return None,
    };

    Some(InputEvent::Mouse {
        event: MouseEvent {
            kind,
            column,
            row,
            modifiers,
        },
        pixel_y,
    })
}

fn magnitude(field: &str) -> Option<u32> {
    field.split(':').next()?.parse().ok()
}

fn signed(field: &str) -> Option<i64> {
    let (number, negative) = field.split_once(':').unwrap_or((field, "0"));
    let number = i64::from(number.parse::<u32>().ok()?);
    match negative.split(':').next()? {
        "0" => Some(number),
        "1" => Some(-number),
        _ => None,
    }
}

fn mouse_button(number: u32) -> Option<MouseButton> {
    match number {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::Right),
        _ => None,
    }
}
