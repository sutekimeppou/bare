use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::fd::AsFd as _;
use std::time::{Duration, Instant};

use crossterm::terminal::window_size;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::read;
use ratatui::layout::Rect;

use super::input::Wheel;

const REMOVE: &[u8] = b"\x1b]2254;a=r:i=1\x1b\\";
const WHEEL_EASE: Duration = Duration::from_millis(120);
pub const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 120);

#[derive(Default)]
pub struct SmoothScroll {
    supported: bool,
    pub detailed_mouse: Option<bool>,
    cell_height: i64,
    region: Option<Region>,
    animation: Option<Animation>,
    pixel_target: Option<i64>,
    wheel_remainder: i64,
}

struct Region {
    area: Rect,
    position: i64,
    row: usize,
}

pub struct RetainedRow {
    pub area: Rect,
    pub row: usize,
    aligned: i64,
    position: i64,
}

impl RetainedRow {
    pub fn refresh<W: Write>(
        self,
        output: &mut W,
        draw: impl FnOnce(&mut W, Rect, usize) -> io::Result<()>,
    ) -> io::Result<()> {
        // Bring the clipped row into the grid, then return to the exact same
        // viewport. The opposite edge row is retained by Kitty.
        scroll_to(output, self.aligned)?;
        draw(output, self.area, self.row)?;
        scroll_to(output, self.position)
    }
}

struct Animation {
    target: i64,
    steps: VecDeque<WheelStep>,
}

struct WheelStep {
    start: Instant,
    pixels: i64,
}

#[derive(Clone, Copy)]
pub struct FrameStep {
    position: i64,
    pub row: usize,
}

impl SmoothScroll {
    pub fn detect(output: &mut impl Write) -> io::Result<Self> {
        // Keep the startup probe off other terminals and multiplexers. A Kitty
        // terminal name alone does not imply support (older Kitty ignores OSC 2254).
        if !std::env::var("TERM").is_ok_and(|term| term == "xterm-kitty") {
            return Ok(Self::default());
        }

        let mut scroll = Self::default();
        let input = io::stdin();
        let mut fds = [PollFd::new(input.as_fd(), PollFlags::POLLIN)];
        // Don't take over stdin if input is already waiting for Crossterm.
        if poll(&mut fds, PollTimeout::ZERO)? != 0 {
            return Ok(scroll);
        }
        output.write_all(b"\x1b]2254;a=q\x1b\\\x1b[16t\x1b[?5523$p\x1b[c")?;
        output.flush()?;

        let response = read_probe(&input, &mut fds)?;
        scroll.supported = response.split('\x1b').any(|part| {
            part.strip_prefix("]2254;a=q:n=")
                .and_then(|n| n.trim_end_matches('\x07').parse::<u32>().ok())
                .is_some_and(|n| n > 0)
        });
        if scroll.supported {
            scroll.cell_height = response
                .split('\x1b')
                .find_map(|part| {
                    let (height, _) = part.strip_prefix("[6;")?.split_once(';')?;
                    height.parse::<u16>().ok().filter(|&height| height > 0)
                })
                .map_or(0, i64::from);
            if scroll.cell_height > 0 {
                scroll.detailed_mouse = response.split('\x1b').find_map(|part| match part {
                    "[?5523;1$y" => Some(true),
                    "[?5523;2$y" => Some(false),
                    _ => None,
                });
            }
        }
        Ok(scroll)
    }

    pub fn resize(&mut self) {
        if self.supported {
            // Kitty sets the PTY's pixel height to the number of rows times the cell height.
            if let Ok(size) = window_size()
                && size.rows > 0
                && size.height > 0
                && size.height.is_multiple_of(size.rows)
            {
                self.cell_height = i64::from(size.height / size.rows);
            }
            self.region = None;
            self.reset_motion();
        }
    }

    pub fn animate_to(&mut self, row: usize) {
        self.pixel_target = None;
        self.animate_pixels(
            (i64::try_from(row).unwrap_or(i64::MAX)).saturating_mul(self.cell_height),
        );
    }

    pub fn wheel(&mut self, wheel: Wheel, max_row: usize) -> Option<(usize, bool)> {
        let region = self.region.as_ref()?;
        let position = self.pixel_target.unwrap_or(region.position);
        let (pixels, ease) = match wheel {
            Wheel::Pixels(pixels) => {
                self.wheel_remainder = 0;
                (pixels, false)
            }
            Wheel::Ticks {
                delta,
                whole_clicks,
            } => {
                // One wheel click is 120 ticks. Carry fractions of a pixel
                // forward so high-resolution wheels don't lose small deltas.
                let scaled = delta * self.cell_height + self.wheel_remainder;
                self.wheel_remainder = scaled % 120;
                (scaled / 120, whole_clicks)
            }
        };
        let max = ((i64::try_from(max_row).unwrap_or(i64::MAX)).saturating_mul(self.cell_height))
            .min(i64::from(i32::MAX));
        let target = (position + pixels).clamp(0, max);
        if (target == 0 && self.wheel_remainder < 0) || (target == max && self.wheel_remainder > 0)
        {
            self.wheel_remainder = 0;
        }
        if target == position {
            return None;
        }

        self.pixel_target = Some(target);
        if ease {
            self.animate_pixels(target);
        } else {
            self.animation = None;
        }
        Some((
            usize::try_from(target / self.cell_height).ok()?,
            target == max,
        ))
    }

    pub fn row_at_pixel(&self, y: i64) -> Option<usize> {
        let region = self.region.as_ref()?;
        let y = y - i64::from(region.area.top()) * self.cell_height;
        let height = i64::from(region.area.height) * self.cell_height;
        (0..height)
            .contains(&y)
            .then(|| usize::try_from((region.position + y) / self.cell_height).unwrap_or_default())
    }

    fn animate_pixels(&mut self, target: i64) {
        let Some(region) = &self.region else { return };
        let previous = self
            .animation
            .as_ref()
            .map_or(region.position, |animation| animation.target);
        if target == previous {
            return;
        }

        // Ease each wheel step independently. A new event adds motion without
        // restarting a tween or changing the speed of steps already in flight.
        let animation = self.animation.get_or_insert_with(|| Animation {
            target: previous,
            steps: VecDeque::new(),
        });
        animation.steps.push_back(WheelStep {
            start: Instant::now(),
            pixels: target - previous,
        });
        animation.target = target;
    }

    pub fn has_region(&self) -> bool {
        self.region.is_some()
    }

    pub fn is_animating(&self) -> bool {
        self.animation.is_some()
    }

    pub fn cancel_animation(&mut self) {
        if self.animation.take().is_some() {
            self.pixel_target = None;
        }
    }

    pub fn hold_position(&mut self) -> Option<usize> {
        let position = self.region.as_ref()?.position;
        self.reset_motion();
        self.pixel_target = Some(position);
        usize::try_from(position / self.cell_height).ok()
    }

    pub fn reset_motion(&mut self) {
        self.animation = None;
        self.pixel_target = None;
        self.wheel_remainder = 0;
    }

    pub fn remove(&mut self, output: &mut impl Write) -> io::Result<()> {
        self.reset_motion();
        if self.region.take().is_some() {
            output.write_all(REMOVE)?;
        }
        Ok(())
    }

    pub fn prepare(
        &mut self,
        output: &mut impl Write,
        area: Rect,
        target: usize,
        max_row: usize,
        enabled: bool,
        changed_from: Option<usize>,
    ) -> io::Result<(usize, Option<RetainedRow>)> {
        let height = self.cell_height;
        let aligned = (i64::try_from(target).unwrap_or(i64::MAX)).saturating_mul(height);
        if height == 0 || area.is_empty() || !enabled || aligned > i64::from(i32::MAX) {
            self.remove(output)?;
            return Ok((target, None));
        }

        // Reset when the requested row changes or when the transcript shrinks
        // past the current pixel position.
        let max_position = (i64::try_from(max_row).unwrap_or(i64::MAX)).saturating_mul(height);
        if self.pixel_target.is_some_and(|position| {
            position / height != i64::try_from(target).unwrap_or(i64::MAX)
                || position > max_position
        }) {
            self.reset_motion();
        }
        let goal = self.pixel_target.unwrap_or(aligned);
        let restart = self.region.as_ref().is_none_or(|region| {
            region.area != area
                || (!self.is_animating() && region.position != goal)
                || self
                    .animation
                    .as_ref()
                    .is_some_and(|animation| animation.target != goal)
        });
        if restart {
            self.reset_motion();
            write!(
                output,
                "\x1b]2254;a=d:i=1:x={}:y={}:w={}:h={}:P={aligned}\x1b\\",
                area.x + 1,
                area.y + 1,
                area.width,
                area.height,
            )?;
            self.region = Some(Region {
                area,
                position: aligned,
                row: target,
            });
            return Ok((target, None));
        }

        let region = self.region.as_ref().expect("prepared scroll region");
        let retained = changed_from.and_then(|first| {
            let grid_position = i64::try_from(region.row).unwrap_or(i64::MAX) * height;
            let (row, y, aligned) = match region.position.cmp(&grid_position) {
                std::cmp::Ordering::Less => (
                    region.row.checked_sub(1)?,
                    area.top(),
                    grid_position - height,
                ),
                std::cmp::Ordering::Greater => (
                    region.row + usize::from(area.height),
                    area.bottom() - 1,
                    grid_position + height,
                ),
                std::cmp::Ordering::Equal => return None,
            };
            (first <= row).then_some(RetainedRow {
                area: Rect::new(area.x, y, area.width, 1),
                row,
                aligned,
                position: region.position,
            })
        });
        Ok((region.row, retained))
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "Easing interpolates rounded pixel offsets bounded by terminal coordinates"
    )]
    pub fn next_step(&mut self) -> Option<FrameStep> {
        let region = self.region.as_ref()?;
        let position = if let Some(animation) = &mut self.animation {
            let now = Instant::now();
            // Once all remaining motion is below half a pixel, no later
            // frame can do useful work until another wheel step arrives.
            let mut remaining_magnitude = 0.0;
            let remaining = animation
                .steps
                .iter()
                .map(|step| {
                    let t = (1.0 - (now - step.start).as_secs_f64() / WHEEL_EASE.as_secs_f64())
                        .max(0.0);
                    // Start with some velocity and ease to rest. Pure cubic
                    // ease-out moves too much on the first frame of one click.
                    let remaining = step.pixels as f64 * t * t * (2.0 - t);
                    remaining_magnitude += remaining.abs();
                    remaining
                })
                .sum::<f64>();
            while animation
                .steps
                .front()
                .is_some_and(|step| now - step.start >= WHEEL_EASE)
            {
                animation.steps.pop_front();
            }
            if remaining_magnitude < 0.5 {
                animation.steps.clear();
            }
            animation.target - remaining.round() as i64
        } else {
            self.pixel_target?
        };
        if position == region.position {
            self.finish_animation();
            return None;
        }

        // Kitty brings in the next row before the first pixel of that row is visible.
        let height = self.cell_height;
        let row = if position > region.position {
            (position + height - 1) / height
        } else {
            position / height
        };
        let row = usize::try_from(row).ok()?;
        Some(FrameStep { position, row })
    }

    pub fn apply_step(&mut self, output: &mut impl Write, step: FrameStep) -> io::Result<()> {
        scroll_to(output, step.position)?;
        let region = self.region.as_mut().expect("active scroll animation");
        region.position = step.position;
        region.row = step.row;
        self.finish_animation();
        Ok(())
    }

    fn finish_animation(&mut self) {
        if self
            .animation
            .as_ref()
            .is_some_and(|animation| animation.steps.is_empty())
        {
            self.animation = None;
        }
    }
}

fn scroll_to(output: &mut impl Write, position: i64) -> io::Result<()> {
    write!(output, "\x1b]2254;a=s:i=1:P={position}\x1b\\")
}

fn read_probe(input: &io::Stdin, fds: &mut [PollFd<'_>]) -> io::Result<String> {
    let deadline = Instant::now() + Duration::from_millis(80);
    let mut response = Vec::new();
    let mut byte = [0];
    while response.len() < 256 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::ZERO);
        match poll(fds, timeout) {
            Ok(0) => break,
            Err(Errno::EINTR) => continue,
            result => {
                result?;
            }
        }
        match read(input, &mut byte) {
            Ok(0) => break,
            Ok(_) => response.push(byte[0]),
            Err(Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        }

        // Primary device attributes is the last reply. Stop at its final byte
        // rather than consuming another read's worth of keyboard input.
        if byte[0] == b'c'
            && let Some(start) = response.iter().rposition(|&ch| ch == 0x1b)
            && response[start..].starts_with(b"\x1b[?")
        {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&response).into_owned())
}
