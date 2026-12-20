//! Glitch filter for the probe / tool-setter input.
//!
//! The motion board stops a probe move by itself, on the first sample of the
//! probe input it sees active: rcnc can't filter that inside the board. What
//! rcnc can do is refuse to *count* the stop until the input has read active
//! continuously for a while once the axis is at rest. A real touch keeps the
//! stylus pressed, so the input stays on; a noise spike that stopped the board
//! early is gone by then, and the move carries on from where it stopped (see
//! `Controller::probe_settle`).
//!
//! The trip position is where the stable run of active readings began: the
//! position the board stopped at. The confirm time is spent standing still, so
//! it adds nothing to the reading (no offset to correct, at any feed).
//!
//! rcnc reads the board's inputs about every 25 ms, so a confirm time shorter
//! than that is met by a single reading. The default asks for more than two
//! fresh readings in a row.

/// Default time the probe input must read active, at rest, before a touch counts, in ms.
pub const DEFAULT_CONFIRM_MS: f64 = 60.0;
/// Default number of glitches one probe move may ride through before it fails.
pub const DEFAULT_MAX_GLITCHES: u32 = 5;

/// What the filter made of one reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trip {
    /// Input off, and no run of active readings going on.
    Clear,
    /// Input on, not yet for long enough.
    Pending,
    /// Input on for the whole confirm time: a real touch, at `at`, first seen at time `since`.
    Tripped { at: i64, since: f64 },
    /// Input went off again before the confirm time: a glitch that began at
    /// position `at` and time `t`, and lasted `lasted` seconds as far as the
    /// readings show.
    Glitch { at: i64, t: f64, lasted: f64 },
}

/// Debounces the probe input: a trip counts only once the input has read
/// active in every sample for `window` seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TripFilter {
    /// Seconds the input must stay active. 0: the first active reading counts.
    pub window: f64,
    /// The run of active readings going on: its first reading's time and position.
    run: Option<(f64, i64)>,
}

impl TripFilter {
    pub fn new(window: f64) -> Self {
        TripFilter { window: window.max(0.0), run: None }
    }

    /// From a confirm time in milliseconds.
    pub fn from_ms(ms: f64) -> Self {
        Self::new(if ms.is_finite() { ms / 1000.0 } else { 0.0 })
    }

    /// One reading of the input at time `t` (s) with the axis at `pos`.
    pub fn sample(&mut self, t: f64, active: bool, pos: i64) -> Trip {
        match (active, self.run) {
            (false, None) => Trip::Clear,
            (false, Some((t0, at))) => {
                self.run = None;
                Trip::Glitch { at, t: t0, lasted: t - t0 }
            }
            (true, _) => {
                let (t0, at) = *self.run.get_or_insert((t, pos));
                if t - t0 >= self.window - 1e-9 {
                    Trip::Tripped { at, since: t0 }
                } else {
                    Trip::Pending
                }
            }
        }
    }

    /// Forget any run going on (the move was resent or ended).
    pub fn reset(&mut self) {
        self.run = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_glitch_shorter_than_the_window_is_ignored() {
        let mut f = TripFilter::from_ms(2.0);
        assert_eq!(f.sample(0.0000, false, 100), Trip::Clear);
        assert_eq!(f.sample(0.0005, true, 99), Trip::Pending);
        assert_eq!(f.sample(0.0010, true, 98), Trip::Pending);
        match f.sample(0.0015, false, 97) {
            Trip::Glitch { at, t, lasted } => {
                assert_eq!(at, 99, "where the glitch began");
                assert!((t - 0.0005).abs() < 1e-12 && (lasted - 0.001).abs() < 1e-12);
            }
            other => panic!("{other:?}"),
        }
        // the filter starts afresh after a glitch
        assert_eq!(f.sample(0.0020, false, 96), Trip::Clear);
    }

    #[test]
    fn a_stable_trip_is_accepted_at_its_first_active_sample() {
        let mut f = TripFilter::from_ms(2.0);
        f.sample(0.0, false, 100);
        // a glitch first: its position must not become the trip position
        assert_eq!(f.sample(0.0005, true, 99), Trip::Pending);
        assert!(matches!(f.sample(0.0010, false, 98), Trip::Glitch { at: 99, .. }));
        // then the real touch at 95, held (the axis creeps on while the samples come in)
        assert_eq!(f.sample(0.0030, true, 95), Trip::Pending);
        assert_eq!(f.sample(0.0040, true, 94), Trip::Pending);
        assert_eq!(f.sample(0.0050, true, 93), Trip::Tripped { at: 95, since: 0.0030 });
        // and it stays tripped, still at the first active sample
        assert_eq!(f.sample(0.0090, true, 93), Trip::Tripped { at: 95, since: 0.0030 });
    }

    #[test]
    fn a_zero_window_trips_on_the_first_active_sample() {
        let mut f = TripFilter::new(0.0);
        assert_eq!(f.sample(1.0, true, 7), Trip::Tripped { at: 7, since: 1.0 });
        let mut f = TripFilter::from_ms(f64::NAN);
        assert_eq!(f.window, 0.0);
        assert_eq!(f.sample(1.0, true, 7), Trip::Tripped { at: 7, since: 1.0 });
    }

    #[test]
    fn reset_forgets_a_run() {
        let mut f = TripFilter::from_ms(10.0);
        assert_eq!(f.sample(0.0, true, 5), Trip::Pending);
        f.reset();
        assert_eq!(f.sample(0.001, false, 5), Trip::Clear);
    }
}
