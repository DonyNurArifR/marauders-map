//! Time budget of one extraction (PLAN 4.12.1). Owner: rust-extract.
//!
//! One [`Budget`] is made per `extract` call and shared by every field, so the
//! number of fields does not multiply the time a page can take. Matching and
//! text collection call [`Budget::check`] between bounded steps.

use std::time::{Duration, Instant};

use crate::error::Error;

/// Wall-clock time one extraction may spend after the page is parsed. Debug
/// builds are many times slower than release, so tests inject their own budget.
pub(crate) const DEFAULT_BUDGET: Duration = Duration::from_secs(2);

/// The budget of one extraction.
#[derive(Debug)]
pub(crate) struct Budget(Clock);

#[derive(Debug)]
enum Clock {
    Wall {
        start: Instant,
        limit: Duration,
    },
    /// Allows a fixed number of checks, so tests do not depend on speed.
    #[cfg(test)]
    Checks(std::cell::Cell<u64>),
}

impl Budget {
    /// A budget of `limit` wall-clock time, starting now.
    pub(crate) fn new(limit: Duration) -> Self {
        Self(Clock::Wall {
            start: Instant::now(),
            limit,
        })
    }

    /// A budget that passes `n` checks and fails every later one.
    #[cfg(test)]
    pub(crate) fn checks(n: u64) -> Self {
        Self(Clock::Checks(std::cell::Cell::new(n)))
    }

    /// # Errors
    /// [`Error::Extraction`] once the budget is used up.
    pub(crate) fn check(&self) -> Result<(), Error> {
        match &self.0 {
            Clock::Wall { start, limit } => {
                if start.elapsed() < *limit {
                    return Ok(());
                }
                Err(Error::Extraction(format!(
                    "extraction exceeded its time budget of {} ms",
                    limit.as_millis()
                )))
            }
            #[cfg(test)]
            Clock::Checks(left) => match left.get().checked_sub(1) {
                Some(rest) => {
                    left.set(rest);
                    Ok(())
                }
                None => Err(Error::Extraction(
                    "extraction exceeded its time budget of test checks".to_owned(),
                )),
            },
        }
    }
}
