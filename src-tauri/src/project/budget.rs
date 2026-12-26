//! Work limits for reading one project file, so a huge or hostile file can't hang the scan.
//!
//! The parsers take a [`Budget`] and call [`Budget::ok`] in their loops. Each call is one
//! step. It turns false for good when the file has used [`MAX_STEPS`] steps (the main limit:
//! the same file always stops at the same place, however busy the machine is), when the scan
//! was cancelled, or, as a last resort, after [`WALL_LIMIT`] of wall-clock time. The scan
//! then reports the file as too complex (steps or a size limit),
//! as timed out (with a retry), or stops (cancelled). The parsers also have their own size
//! limits (expansion length, YAML nodes, expression depth), which are what stop the
//! exponential cases.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Steps one file may take. The largest legitimate files measured (250 KB `.env` full of
/// `${VAR}` references: about 5 000 steps; 250 KB `database.yml` of merged anchors: about
/// 27 000) take a small fraction of it.
pub const MAX_STEPS: u64 = 1_000_000;

/// Wall-clock fallback for one file. Only a machine under heavy load gets near it.
pub const WALL_LIMIT: Duration = Duration::from_secs(2);

/// Calls between two looks at the clock and the cancel flag.
const CHECK_EVERY: u64 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    /// Over [`MAX_STEPS`] or a parser's own size limit: the same every time.
    TooComplex,
    /// Over [`WALL_LIMIT`]: may pass on a retry.
    TimeUp,
}

pub struct Budget<'a> {
    cancel: &'a AtomicBool,
    deadline: Instant,
    max_steps: u64,
    steps: Cell<u64>,
    stop: Cell<Option<Stop>>,
}

static NEVER: AtomicBool = AtomicBool::new(false);

impl<'a> Budget<'a> {
    pub fn new(cancel: &'a AtomicBool, limit: Duration) -> Self {
        Self::with_steps(cancel, limit, MAX_STEPS)
    }

    pub fn with_steps(cancel: &'a AtomicBool, limit: Duration, max_steps: u64) -> Self {
        Budget {
            cancel,
            deadline: Instant::now() + limit,
            max_steps,
            steps: Cell::new(0),
            stop: Cell::new(None),
        }
    }

    /// For a parser called on its own (tests, pasted text): the step and time limits only.
    pub fn standalone() -> Budget<'static> {
        Budget::new(&NEVER, WALL_LIMIT)
    }

    /// False once the parse should stop (and from then on).
    pub fn ok(&self) -> bool {
        if self.stop.get().is_some() {
            return false;
        }
        let n = self.steps.get().saturating_add(1);
        self.steps.set(n);
        if n > self.max_steps {
            self.stop.set(Some(Stop::TooComplex));
            return false;
        }
        if n.is_multiple_of(CHECK_EVERY) {
            if self.cancel.load(Ordering::Relaxed) {
                self.stop.set(Some(Stop::Cancelled));
                return false;
            }
            if Instant::now() > self.deadline {
                self.stop.set(Some(Stop::TimeUp));
                return false;
            }
        }
        true
    }

    /// Why the parse stopped, if it did.
    pub fn stopped(&self) -> Option<Stop> {
        self.stop.get()
    }

    /// Makes the parse stop (a size limit was reached).
    pub fn give_up(&self) {
        if self.stop.get().is_none() {
            self.stop.set(Some(Stop::TooComplex));
        }
    }

    /// Steps used so far.
    pub fn steps(&self) -> u64 {
        self.steps.get()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn stops_on_cancel_and_time() {
        let c = AtomicBool::new(false);
        let b = Budget::new(&c, Duration::from_secs(60));
        assert!((0..1000).all(|_| b.ok()));
        c.store(true, Ordering::Relaxed);
        assert!(!(0..CHECK_EVERY).all(|_| b.ok()));
        assert_eq!(b.stopped(), Some(Stop::Cancelled));
        let b = Budget::new(&NEVER, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(2));
        assert!(!(0..CHECK_EVERY).all(|_| b.ok()));
        assert_eq!(b.stopped(), Some(Stop::TimeUp));
        assert!(!b.ok());
    }

    #[test]
    fn the_step_limit_is_deterministic() {
        let run = || {
            let b = Budget::with_steps(&NEVER, Duration::from_secs(60), 10_000);
            let n = (0..20_000).take_while(|_| b.ok()).count();
            (n, b.stopped())
        };
        assert_eq!(run(), (10_000, Some(Stop::TooComplex)));
        assert_eq!(run(), run());
    }
}
