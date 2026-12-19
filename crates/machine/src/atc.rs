//! Automatic tool change with a nut-spinner rack (RapidChange style): a row of pockets, each holding
//! one ER collet nut with its collet and tool. A pocket stops the nut turning, and the spindle's own
//! rotation screws the nut off (reverse) or on (forward). Tightening comes from the rotor's inertia
//! meeting the pocket's stop, not from motor torque: the nut is threaded on in one fast pass while
//! the pocket's dogs hold it, and the rotor stops against the seated nut.
//!
//! This module holds the settings, what rcnc remembers about the rack (which tool is in the spindle,
//! which pockets are full), and the geometry of a change as a list of moves, which the controller
//! runs and the preview draws. The default numbers are the ones proven on the DMC2's printed test
//! pocket (2026-11-27/28): pickup in one pass at 3000 rpm with Z at 0.9 x the thread's speed, release
//! by plunging the tight nut between the dogs in reverse. See `docs/atc-nut-spinner.md`.
//!
//! Heights are relative to a pocket's **seat**: the machine Z of the spindle at which a fully
//! screwed-on nut's bottom face just rests on the pocket's floor.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::config::MachineConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PocketKind {
    /// A cutter.
    #[default]
    Tool,
    /// The touch probe: threaded on gently, no taps, and a slower release.
    Probe,
}

/// One pocket of the rack and the tool that lives in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pocket {
    /// The tool number that lives here.
    pub tool: u32,
    /// Machine X and Y of the pocket's axis.
    pub x: f64,
    pub y: f64,
    /// Machine Z of the spindle with a fully screwed-on nut resting on the pocket's floor.
    pub seat_z: f64,
    pub kind: PocketKind,
    /// Its position is a guess ("Add a pocket" stepped it along from the last one) until it is taught
    /// or typed in. Only shown on the ATC page; left out of the file when false, so older files load
    /// as they were.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub guessed: bool,
}

impl Default for Pocket {
    fn default() -> Self {
        Pocket { tool: 0, x: 0.0, y: 0.0, seat_z: 0.0, kind: PocketKind::Tool, guessed: false }
    }
}

impl Pocket {
    /// Its position has been taught (or typed in): not a guess, and not left at the machine origin.
    pub fn taught(&self) -> bool {
        !self.guessed && (self.x, self.y, self.seat_z) != (0.0, 0.0, 0.0)
    }
}

/// Speeds for one kind of pocket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Recipe {
    /// Forward rpm while the nut threads on. With no taps this pass also tightens it.
    pub start_rpm: f64,
    /// Forward rpm of the extra tightening taps, if any.
    pub load_rpm: f64,
    /// Reverse rpm of the release.
    pub unload_rpm: f64,
    /// Extra tightening taps after the nut has threaded on (0: the one pass is all).
    pub taps: u32,
}

impl Default for Recipe {
    fn default() -> Self {
        // DMC2 test 7 / test 10: one pass at 3000 rpm was "as tight as with wrenches" (no torque
        // measured); taps after a slow thread-on did not tighten because the spinning nut rides on
        // top of the dogs.
        Recipe { start_rpm: 3000.0, load_rpm: 3000.0, unload_rpm: 3000.0, taps: 0 }
    }
}

/// The automatic tool change. Off until a rack is set up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AtcSettings {
    /// M6 changes tools in the rack by itself when both tools have a pocket.
    pub enabled: bool,
    /// At a program's own M2/M30, a tool with a pocket is put away (as `M6 T0`), so the next program
    /// starts with the spindle empty and its first tool comes from the rack.
    pub put_away_at_end: bool,
    pub pockets: Vec<Pocket>,
    /// Lowest machine Z to travel to, from and along the rack at (Z is raised to it, never lowered).
    /// It must carry the longest tool over the rack: see `needed_clearance`.
    pub clearance_z: f64,
    /// The longest a tool (or the probe) sticks out below the nut, for the clearance check.
    pub max_stickout: f64,
    /// Where the spindle comes in from, relative to a pocket's Y (signed, mm): it first goes to the
    /// pocket's X at this Y offset, then feeds in along Y. The rack's lid is opened by this move.
    pub approach_dy: f64,
    /// Feed of that last move in along Y and back out, mm/min.
    pub lid_feed: f64,
    /// Feed of the move down over a pocket, mm/min.
    pub approach_feed: f64,
    /// Thread pitch of the collet nut, mm (ER20: 1.5).
    pub pitch: f64,
    /// From the threads first touching to the nut fully on, mm (turns x pitch).
    pub thread_length: f64,
    /// The spindle starts this far above the point where the threads touch.
    pub thread_start_gap: f64,
    /// Threading on ends this far below the seat (the nut pressed into the pocket's sprung floor).
    pub engage_depth: f64,
    /// How far the pocket's sprung floor (the lock ring) can be pushed down. Threading on and the
    /// release must stay inside it.
    pub ring_travel: f64,
    /// How far the pocket's lock stands above its floor.
    pub lock_height: f64,
    /// A tap (and the release) brings the nut's bottom this far below the top of the lock.
    pub tap_below_top: f64,
    /// Lift between taps, from the tap height.
    pub tap_retract: f64,
    /// The release starts the spindle with the nut's bottom this far above the top of the lock.
    pub release_start_gap: f64,
    /// The release plunge stops with the (still tight) nut's bottom this far above the pocket floor.
    pub release_floor_gap: f64,
    /// Feed of the release plunge, mm/min. Fast, so the nut's corners get well down between the
    /// dogs before the first one hits.
    pub release_feed: f64,
    /// Lift after the release, from the bottom of the plunge, with the spindle still in reverse.
    pub unload_lift: f64,
    /// Feed of that lift, mm/min.
    pub release_lift_feed: f64,
    /// Z feed while a nut threads on or off, as a share of pitch x rpm. Under 1: the spindle
    /// follows a little slower than the thread moves the nut.
    pub feed_ratio: f64,
    /// Speeds for cutters and for the touch probe.
    pub tool: Recipe,
    pub probe: Recipe,
    /// Wait at the top of a tap for the rotor to get back to speed, seconds.
    pub tap_top_dwell: f64,
    /// Wait at the bottom of a tap and after threading on, seconds.
    pub tap_bottom_dwell: f64,
    /// Wait at the bottom of the release plunge while the nut unscrews into the pocket, seconds.
    pub unload_dwell: f64,
    /// Wait for the spindle to reach a change speed from rest, seconds (the VFD's ramp to ~2000 rpm).
    pub spin_up: f64,
    /// Wait for the spindle to stop from a change speed, seconds.
    pub spin_down: f64,
    /// No change speed may be set above this (the pocket's lock is damaged by faster hits).
    pub max_rpm: f64,
    /// After a drop-off, check on the tool setter that the spindle is empty.
    pub verify_dropoff: bool,
    /// That check searches this far below where the tool's tip touched when it was picked up.
    pub empty_check_depth: f64,
    /// Drop-offs tried again when the check still finds the tool.
    pub retries: u32,
    /// A tool picked up and measured this much longer or shorter than the length last accepted for it has
    /// moved in its collet: the change stops until the operator accepts the new length (mm).
    pub slip_limit: f64,
    /// Stop a change if the spindle is not heard near the commanded speed just before a release or
    /// a tap (needs the vibration transducer to hear ~1500 rpm: off until that is confirmed).
    pub heard_rpm_check: bool,
}

impl Default for AtcSettings {
    fn default() -> Self {
        AtcSettings {
            enabled: false,
            // Jonas, 2026-12-14: "drop off the tool into the atc at the end of a program so it's ready to go"
            put_away_at_end: true,
            pockets: Vec::new(),
            clearance_z: 0.0,
            max_stickout: 35.0,
            // +Y of the pocket: the DMC2's rack is at the low-Y end of the table's travel (about 15 mm
            // from it), so the spindle can only come in from the +Y side, which is also the move that
            // lets the striker open the lid. (-45 sent Y towards its end stop on the first try.)
            approach_dy: 45.0,
            lid_feed: 1500.0,
            approach_feed: 1500.0,
            pitch: 1.5,
            // ~3.5 turns, read off photos of the DMC2's spindle nose (not measured)
            thread_length: 5.5,
            thread_start_gap: 3.0,
            engage_depth: 3.0,
            ring_travel: 7.0,
            // rev G lock ring: dogs 12 mm tall
            lock_height: 12.0,
            tap_below_top: 2.5,
            tap_retract: 5.0,
            release_start_gap: 2.0,
            release_floor_gap: 2.0,
            release_feed: 6000.0,
            unload_lift: 15.0,
            release_lift_feed: 3000.0,
            feed_ratio: 0.9,
            tool: Recipe::default(),
            // Gentle: a probe's electronics see a 600 rpm seat, not a 3000 rpm stop. Never tried.
            probe: Recipe { start_rpm: 600.0, load_rpm: 600.0, unload_rpm: 1000.0, taps: 0 },
            tap_top_dwell: 0.25,
            tap_bottom_dwell: 0.1,
            unload_dwell: 0.4,
            spin_up: 2.0,
            spin_down: 3.0,
            max_rpm: 3500.0,
            verify_dropoff: true,
            empty_check_depth: 4.0,
            retries: 1,
            slip_limit: 0.3,
            heard_rpm_check: false,
        }
    }
}

/// The Z heights of one pocket's change, machine coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Levels {
    /// Threads `thread_start_gap` apart: where a pickup starts the spindle.
    pub thread_start: f64,
    /// End of threading on.
    pub seated: f64,
    /// Bottom of a tap and of the release.
    pub tap: f64,
    /// Top of a tap.
    pub above_lock: f64,
    /// Where a drop-off starts the spindle: the tight nut just above the lock.
    pub release_start: f64,
    /// Bottom of the release plunge.
    pub release_bottom: f64,
    /// End of the release lift.
    pub released: f64,
}

impl AtcSettings {
    pub fn pocket(&self, tool: u32) -> Option<&Pocket> {
        if tool == 0 {
            return None;
        }
        self.pockets.iter().find(|p| p.tool == tool)
    }

    pub fn recipe(&self, kind: PocketKind) -> &Recipe {
        match kind {
            PocketKind::Tool => &self.tool,
            PocketKind::Probe => &self.probe,
        }
    }

    pub fn levels(&self, p: &Pocket) -> Levels {
        let tap = p.seat_z + self.lock_height - self.tap_below_top;
        Levels {
            thread_start: p.seat_z + self.thread_length + self.thread_start_gap,
            seated: p.seat_z - self.engage_depth,
            tap,
            above_lock: tap + self.tap_retract,
            release_start: p.seat_z + self.lock_height + self.release_start_gap,
            release_bottom: p.seat_z + self.release_floor_gap,
            released: p.seat_z + self.release_floor_gap + self.unload_lift,
        }
    }

    /// Z feed (mm/min) that follows a thread turning at `rpm`.
    pub fn thread_feed(&self, rpm: f64) -> f64 {
        self.feed_ratio * self.pitch * rpm
    }

    /// The lowest travel Z that carries the longest tool over every pocket's lock.
    pub fn needed_clearance(&self) -> Option<f64> {
        self.pockets.iter().map(|p| p.seat_z + self.lock_height + self.max_stickout + 3.0).reduce(f64::max)
    }

    /// Why these settings can't be used, if they can't. Only checked when the changer is on.
    pub fn validate(&self, config: &MachineConfig) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        let positive = |name: &str, v: f64| if v.is_finite() && v > 0.0 { Ok(()) } else { Err(format!("tool rack: {name} must be more than 0")) };
        // A pocket with tool number 0 is not in use (taught, but no tool lives there yet).
        if !self.pockets.iter().any(|p| p.tool != 0) {
            return Err("tool rack: it is on but no pocket has a tool number".into());
        }
        let mut seen = BTreeSet::new();
        for p in self.pockets.iter().filter(|p| p.tool != 0) {
            if !seen.insert(p.tool) {
                return Err(format!("tool rack: T{} has two pockets", p.tool));
            }
            if ![p.x, p.y, p.seat_z].iter().all(|v| v.is_finite()) {
                return Err(format!("tool rack: T{}'s pocket position is not a number", p.tool));
            }
        }
        for (name, v) in [
            ("thread pitch", self.pitch),
            ("thread length", self.thread_length),
            ("lock height", self.lock_height),
            ("tap lift", self.tap_retract),
            ("release lift", self.unload_lift),
            ("release plunge feed", self.release_feed),
            ("release lift feed", self.release_lift_feed),
            ("ring travel", self.ring_travel),
            ("release start gap", self.release_start_gap),
            ("lid feed", self.lid_feed),
            ("approach feed", self.approach_feed),
            ("top speed", self.max_rpm),
        ] {
            positive(name, v)?;
        }
        if !(self.thread_start_gap >= 0.0 && self.engage_depth >= 0.0 && self.tap_below_top > 0.0) {
            return Err("tool rack: the thread start gap and engage depth can't be negative, and a tap must reach into the lock".into());
        }
        if self.tap_below_top >= self.lock_height {
            return Err("tool rack: a tap may not reach the pocket's floor (tap depth below the lock's top must be less than the lock height)".into());
        }
        if self.tap_retract <= self.tap_below_top {
            return Err("tool rack: the lift between taps must clear the lock (more than the tap's depth below its top)".into());
        }
        if !(self.release_floor_gap >= 0.0 && self.release_floor_gap < self.lock_height) {
            return Err("tool rack: the release must stop above the pocket floor and below the top of the lock".into());
        }
        if self.engage_depth >= self.ring_travel {
            return Err("tool rack: threading on would push the pocket's ring past its travel (engage depth must be less than the ring travel)".into());
        }
        // the nut unscrews downwards at the bottom of the release: the floor gap plus the ring's travel must take it
        if self.thread_length > self.release_floor_gap + self.ring_travel {
            return Err("tool rack: the nut can't unscrew at the bottom of the release (thread length is more than the floor gap plus the ring travel)".into());
        }
        // Z must be able to follow the thread and do the plunge
        let z_max = config.axes[2].max_velocity * 60.0;
        for (name, feed) in [("thread-on", self.thread_feed(self.tool.start_rpm)), ("probe thread-on", self.thread_feed(self.probe.start_rpm)), ("release plunge", self.release_feed), ("release lift", self.release_lift_feed)] {
            if feed > z_max + 1e-6 {
                return Err(format!("tool rack: the {name} feed {feed:.0} mm/min is more than Z can do ({z_max:.0})"));
            }
        }
        if self.unload_lift < self.thread_length {
            return Err("tool rack: the release lift must be at least the thread length, or the nut is still on when the spindle leaves".into());
        }
        if !(0.3..=1.0).contains(&self.feed_ratio) {
            return Err("tool rack: the thread feed share must be between 0.3 and 1 (over 1 the spindle outruns the nut)".into());
        }
        for (what, r) in [("cutter", &self.tool), ("probe", &self.probe)] {
            for (name, rpm) in [("thread-on", r.start_rpm), ("tap", r.load_rpm), ("release", r.unload_rpm)] {
                if !(rpm.is_finite() && rpm >= 100.0) {
                    return Err(format!("tool rack: the {what} {name} speed must be at least 100 rpm"));
                }
                if rpm > self.max_rpm {
                    return Err(format!("tool rack: the {what} {name} speed {rpm:.0} rpm is over the rack's top speed {:.0}", self.max_rpm));
                }
            }
            if r.taps > 5 {
                return Err(format!("tool rack: {} taps is more than 5 (more only wear the pocket)", r.taps));
            }
        }
        for v in [self.tap_top_dwell, self.tap_bottom_dwell, self.unload_dwell, self.spin_up, self.spin_down] {
            if !(v >= 0.0) {
                return Err("tool rack: waits can't be negative".into());
            }
        }
        if !config.spindle_reversible {
            return Err("tool rack: the release needs the spindle to run in reverse; wire the reverse output and tick \"Spindle can run in reverse\"".into());
        }
        if self.pockets.iter().any(|p| p.kind == PocketKind::Probe) && config.probing.probe_tool != 0 {
            if let Some(p) = self.pockets.iter().find(|p| (p.kind == PocketKind::Probe) != (p.tool == config.probing.probe_tool)) {
                return Err(format!("tool rack: T{}'s pocket kind doesn't match the touch probe's tool number T{}", p.tool, config.probing.probe_tool));
            }
        }
        // The approach point may not be past a home switch (a wrong sign of the approach offset).
        let y = &config.axes[1];
        for p in &self.pockets {
            let a = p.y + self.approach_dy;
            if (y.home_positive && (a > y.home_position || p.y > y.home_position)) || (!y.home_positive && (a < y.home_position || p.y < y.home_position)) {
                return Err(format!("tool rack: T{}'s pocket or its approach point (Y {a:.1}) is past the Y home switch; check the approach offset's sign", p.tool));
            }
            if config.soft_limits {
                let l = self.levels(p);
                for pos in [[p.x, a, self.clearance_z], [p.x, p.y, l.seated]] {
                    if let Some(i) = (0..3).find(|&i| pos[i] < config.axes[i].soft_min - 1e-6 || pos[i] > config.axes[i].soft_max + 1e-6) {
                        return Err(format!("tool rack: T{}'s pocket is outside the {} soft limits", p.tool, gcode::AXIS_LETTERS[i]));
                    }
                }
            }
        }
        Ok(())
    }
}

/// What rcnc remembers about the rack between runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AtcState {
    /// The tool in the spindle when rcnc last knew (0: not known).
    pub spindle_tool: u32,
    /// The spindle is known to hold nothing (no nut on it).
    pub spindle_empty: bool,
    /// Tools that are in their pockets.
    pub in_pocket: BTreeSet<u32>,
    /// Machine Z each tool's tip touched the setter at, at its last pickup.
    pub setter_hit: BTreeMap<u32, f64>,
    /// Machine Z each tool's tip touched the setter at when its length was last accepted (its first
    /// pickup, or the operator's OK after it moved): what later pickups are compared with, so a slow
    /// creep adds up instead of hiding inside each pickup's own small change.
    pub length_ref: BTreeMap<u32, f64>,
}

/// What M6 does with the rack.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Put `drop` away (if any), then fetch `pick` (if any).
    Auto { drop: Option<u32>, pick: Option<u32> },
    /// The tool in the spindle (`out`) has no pocket: the operator takes it out at the change
    /// position, leaving the spindle empty, then the rack fetches `pick`.
    HandOut { out: u32, pick: u32 },
    /// The wanted tool (`load`) has no pocket: the rack puts `drop` away, then the operator puts
    /// `load` in at the change position.
    HandIn { drop: u32, load: u32 },
    /// Change by hand as before; why, if it's worth saying.
    Manual(Option<String>),
    /// Nothing can be done safely.
    Refuse(String),
}

/// Decide how to change from the tool in the spindle (`loaded`, 0: not known) to `to` (0: none).
///
/// A tool without a pocket (the touch probe, say) is changed half by hand, half by the rack: going
/// from it to a tool in the rack, the operator takes it out and the rack fetches the next one
/// ([`Decision::HandOut`]); going from a rack tool to it, the rack puts its tool away and the operator
/// puts it in ([`Decision::HandIn`]).
pub fn decide(s: &AtcSettings, state: &AtcState, loaded: u32, to: u32) -> Decision {
    if !s.enabled {
        return Decision::Manual(None);
    }
    let empty = state.spindle_empty && loaded == 0;
    let want = s.pocket(to);
    let have = s.pocket(loaded);
    if to == 0 {
        return match have {
            Some(_) if state.in_pocket.contains(&loaded) => Decision::Refuse(format!("T{loaded}'s pocket is marked full, so T{loaded} can't be put away; correct the rack on the ATC page")),
            Some(_) => Decision::Auto { drop: Some(loaded), pick: None },
            None if empty => Decision::Manual(None),
            None => Decision::Manual(Some("the tool in the spindle has no pocket: take it out by hand".into())),
        };
    }
    let Some(_) = want else {
        // the rack can still put away the tool in the spindle, if that one has a pocket
        return match have {
            Some(_) if loaded != 0 && state.in_pocket.contains(&loaded) => Decision::Manual(Some(format!(
                "T{to} has no pocket, and T{loaded} (in the spindle) has its pocket marked full so the rack can't put it away: change by hand"
            ))),
            Some(_) if loaded != 0 => Decision::HandIn { drop: loaded, load: to },
            _ => Decision::Manual(Some(format!("T{to} has no pocket in the rack: change by hand"))),
        };
    };
    if !state.in_pocket.contains(&to) {
        return Decision::Manual(Some(format!("T{to} is not in its pocket (the rack has it marked empty): load it by hand, or correct the rack on the ATC page")));
    }
    if empty {
        return Decision::Auto { drop: None, pick: Some(to) };
    }
    if loaded == 0 {
        return Decision::Manual(Some("rcnc doesn't know what is in the spindle: change by hand this once, or say what's in it on the ATC page".into()));
    }
    match have {
        None => Decision::HandOut { out: loaded, pick: to },
        Some(_) if state.in_pocket.contains(&loaded) => Decision::Refuse(format!(
            "T{loaded} is in the spindle but its pocket is marked full; correct the rack on the ATC page before changing tools"
        )),
        Some(_) => Decision::Auto { drop: Some(loaded), pick: Some(to) },
    }
}

impl Decision {
    /// What the rack and rcnc's picture of it look like after this change to `to` (a check before a
    /// program starts, or the preview): `loaded` becomes the tool in the spindle.
    pub fn follow(&self, state: &mut AtcState, loaded: &mut u32, to: u32) {
        match *self {
            Decision::Auto { drop, pick } => {
                if let Some(t) = drop {
                    state.in_pocket.insert(t);
                }
                if let Some(t) = pick {
                    state.in_pocket.remove(&t);
                }
                *loaded = pick.unwrap_or(0);
                state.spindle_empty = pick.is_none();
            }
            Decision::HandOut { pick, .. } => {
                state.in_pocket.remove(&pick);
                *loaded = pick;
                state.spindle_empty = false;
            }
            Decision::HandIn { drop, load } => {
                state.in_pocket.insert(drop);
                *loaded = load;
                state.spindle_empty = false;
            }
            Decision::Manual(_) => {
                // a change to T0 by hand leaves the spindle empty
                *loaded = to;
                state.spindle_empty = to == 0;
                state.in_pocket.remove(&to);
            }
            Decision::Refuse(_) => {}
        }
    }

    /// The rack's part of the change: (tool put away, tool fetched).
    pub fn rack_part(&self) -> (Option<u32>, Option<u32>) {
        match *self {
            Decision::Auto { drop, pick } => (drop, pick),
            Decision::HandOut { pick, .. } => (None, Some(pick)),
            Decision::HandIn { drop, .. } => (Some(drop), None),
            Decision::Manual(_) | Decision::Refuse(_) => (None, None),
        }
    }

    /// For a change that is part by hand, part by the rack: what each does, in order.
    pub fn mixed_text(&self) -> Option<String> {
        match *self {
            Decision::HandOut { out, pick } => Some(format!("T{out} out by hand, then T{pick} from the rack")),
            Decision::HandIn { drop, load } => Some(format!("T{drop} into the rack, then T{load} in by hand")),
            _ => None,
        }
    }
}

/// The T and M words of one program line (comments dropped), in order: (letter, value). A plain
/// reading, good enough to check a program before it starts.
fn tm_words(line: &str) -> Vec<(u8, u32)> {
    let mut code = String::new();
    let mut depth = 0;
    for ch in line.chars() {
        match ch {
            ';' if depth == 0 => break,
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            _ if depth == 0 => code.push(ch.to_ascii_uppercase()),
            _ => {}
        }
    }
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'T' || c == b'M' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b' ') {
                j += 1;
            }
            let digits: String = code[start..j].chars().filter(|d| d.is_ascii_digit()).collect();
            let followed_by_point = j < bytes.len() && bytes[j] == b'.';
            if let (Ok(v), false) = (digits.parse::<u32>(), followed_by_point) {
                out.push((c, v));
            }
            i = j.max(start);
        } else {
            i += 1;
        }
    }
    out
}

/// The tool changes a program asks for, in order: (line, 0-based; tool). A plain reading of the
/// text (the T word on the M6 line, or the last one before it), good enough to check a program
/// before it starts; subprograms and macros are not followed.
pub fn tool_changes(text: &str) -> Vec<(usize, u32)> {
    let mut out = Vec::new();
    let mut selected: Option<u32> = None;
    for (n, line) in text.lines().enumerate() {
        let mut m6 = false;
        for (c, v) in tm_words(line) {
            match (c, v) {
                (b'T', t) => selected = Some(t),
                (b'M', 6) => m6 = true,
                _ => {}
            }
        }
        if let (true, Some(t)) = (m6, selected) {
            out.push((n, t));
        }
    }
    out
}

/// The line (0-based) of the program's first M2 or M30, if it has one: where it ends by itself.
pub fn program_end(text: &str) -> Option<usize> {
    text.lines().position(|line| tm_words(line).iter().any(|w| matches!(w, (b'M', 2 | 30))))
}

/// What a program's tool changes come to with the rack as it stands.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProgramChanges {
    /// Changes the rack makes by itself.
    pub auto: usize,
    /// Changes made half by hand, half by the rack: (line, 0-based; tool; what is done how).
    pub mixed: Vec<(usize, u32, String)>,
    /// Changes left wholly to the operator: (line, tool, why).
    pub hand: Vec<(usize, u32, String)>,
    /// The tool put away by the rack at the program's M2/M30 (line, tool), with "put the tool away at
    /// the end of a program" on.
    pub put_away: Option<(usize, u32)>,
}

impl ProgramChanges {
    /// One line for the log or the ATC page, if the rack has anything to do with this program.
    pub fn summary(&self) -> Option<String> {
        if self.auto == 0 && self.mixed.is_empty() && self.hand.is_empty() && self.put_away.is_none() {
            return None;
        }
        let list = |v: &[(usize, u32, String)]| v.iter().map(|(line, tool, _)| format!("T{tool} (line {})", line + 1)).collect::<Vec<_>>().join(", ");
        let mut out = format!("{} tool change{} by the rack", self.auto, if self.auto == 1 { "" } else { "s" });
        if !self.mixed.is_empty() {
            out += &format!("; part by hand, part by the rack: {}", list(&self.mixed));
        }
        if !self.hand.is_empty() {
            out += &format!("; by hand: {}", list(&self.hand));
        }
        if let Some((line, tool)) = self.put_away {
            out += &format!("; T{tool} put away at the end (line {})", line + 1);
        }
        Some(out)
    }
}

/// What a program's tool changes come to with the rack as it stands: how many the rack makes, the
/// ones part by hand, and the ones left to do by hand. An error if one of them would be refused.
///
/// `end`: the line of the program's M2/M30, if it reaches one ([`program_end`]): with "put the tool
/// away at the end of a program" on, the tool in the spindle there goes back into its pocket.
pub fn check_program(s: &AtcSettings, state: &AtcState, loaded: u32, changes: &[(usize, u32)], end: Option<usize>) -> Result<ProgramChanges, String> {
    let mut state = state.clone();
    let mut loaded = loaded;
    let mut out = ProgramChanges::default();
    for &(line, tool) in changes {
        if tool != 0 && tool == loaded {
            continue;
        }
        let d = decide(s, &state, loaded, tool);
        match &d {
            Decision::Auto { .. } => out.auto += 1,
            Decision::HandOut { .. } | Decision::HandIn { .. } => out.mixed.push((line, tool, d.mixed_text().unwrap_or_default())),
            Decision::Manual(why) => out.hand.push((line, tool, why.clone().unwrap_or_default())),
            Decision::Refuse(why) => return Err(format!("line {}: tool change to T{tool}: {why}", line + 1)),
        }
        d.follow(&mut state, &mut loaded, tool);
    }
    if let Some(line) = end {
        out.put_away = put_away_at_end(s, &state, loaded).map(|t| (line, t));
    }
    Ok(out)
}

/// The tool the rack puts away at a program's own end, if any: with the rack and the setting on, the
/// tool in the spindle when it has a pocket the rack can put it into. A tool with no pocket (the probe),
/// an unknown spindle, or anything the rack would refuse: nothing, it stays in the spindle.
pub fn put_away_at_end(s: &AtcSettings, state: &AtcState, loaded: u32) -> Option<u32> {
    if !s.enabled || !s.put_away_at_end || loaded == 0 {
        return None;
    }
    match decide(s, state, loaded, 0) {
        Decision::Auto { drop: Some(t), pick: None } => Some(t),
        _ => None,
    }
}

/// One move of a change, for the preview and for checking: machine X, Y, Z of its end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanMove {
    pub to: [f64; 3],
    /// mm/min.
    pub feed: f64,
    /// The spindle's speed during the move: positive forward, negative reverse, 0 stopped.
    pub rpm: f64,
}

/// The moves of a change from `start` (machine): to the rack at the clearance height, the drop-off,
/// the pickup, and back up. Trips to the tool setter are not included. `travel_feed` in mm/min.
pub fn plan(s: &AtcSettings, drop: Option<u32>, pick: Option<u32>, start: [f64; 3], travel_feed: f64) -> Vec<PlanMove> {
    let mut out = Vec::new();
    let mut pos = start;
    let mut go = |axis: usize, to: f64, feed: f64, rpm: f64, out: &mut Vec<PlanMove>| {
        if (pos[axis] - to).abs() > 1e-9 {
            pos[axis] = to;
            out.push(PlanMove { to: pos, feed, rpm });
        }
    };
    let clear = s.clearance_z.max(start[2]);
    go(2, clear, travel_feed, 0.0, &mut out);
    if let Some(p) = drop.and_then(|t| s.pocket(t)) {
        let l = s.levels(p);
        let r = s.recipe(p.kind);
        go(0, p.x, travel_feed, 0.0, &mut out);
        go(1, p.y + s.approach_dy, travel_feed, 0.0, &mut out);
        go(1, p.y, s.lid_feed, 0.0, &mut out);
        go(2, l.release_start, s.approach_feed, 0.0, &mut out);
        go(2, l.release_bottom, s.release_feed, -r.unload_rpm, &mut out);
        go(2, l.released, s.release_lift_feed, -r.unload_rpm, &mut out);
        go(2, clear, s.approach_feed, 0.0, &mut out);
        go(1, p.y + s.approach_dy, s.lid_feed, 0.0, &mut out);
    }
    if let Some(p) = pick.and_then(|t| s.pocket(t)) {
        let l = s.levels(p);
        let r = s.recipe(p.kind);
        go(0, p.x, travel_feed, 0.0, &mut out);
        go(1, p.y + s.approach_dy, travel_feed, 0.0, &mut out);
        go(1, p.y, s.lid_feed, 0.0, &mut out);
        go(2, l.thread_start, s.approach_feed, 0.0, &mut out);
        go(2, l.seated, s.thread_feed(r.start_rpm), r.start_rpm, &mut out);
        for _ in 0..r.taps {
            let f = s.thread_feed(r.load_rpm);
            go(2, l.above_lock, f, r.load_rpm, &mut out);
            go(2, l.tap, f, r.load_rpm, &mut out);
        }
        go(2, clear, s.approach_feed, 0.0, &mut out);
        go(1, p.y + s.approach_dy, s.lid_feed, 0.0, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn rack() -> AtcSettings {
        AtcSettings {
            enabled: true,
            clearance_z: 0.0,
            // this test rack is near the Y home switch (512), so it is approached from below
            approach_dy: -45.0,
            pockets: vec![
                Pocket { tool: 1, x: 100.0, y: 500.0, seat_z: -80.0, kind: PocketKind::Tool, guessed: false },
                Pocket { tool: 2, x: 140.0, y: 500.0, seat_z: -80.0, kind: PocketKind::Tool, guessed: false },
                Pocket { tool: 99, x: 60.0, y: 500.0, seat_z: -50.0, kind: PocketKind::Probe, guessed: false },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn a_pocket_from_an_older_file_loads_as_taught_and_saves_the_same() {
        let old = r#"{"tool":3,"x":150.0,"y":20.0,"seat_z":-80.0,"kind":"Tool"}"#;
        let p: Pocket = serde_json::from_str(old).unwrap();
        assert!(p.taught() && !p.guessed);
        assert_eq!(serde_json::to_string(&p).unwrap(), old);
        // a stepped-along guess is not taught, nor is one left at the origin
        assert!(!Pocket { guessed: true, ..p.clone() }.taught());
        assert!(!Pocket::default().taught());
        let guess = serde_json::to_string(&Pocket { guessed: true, ..p }).unwrap();
        assert!(guess.contains(r#""guessed":true"#));
    }

    #[test]
    fn levels_follow_the_proven_sequence() {
        let s = rack();
        let l = s.levels(&s.pockets[0]);
        // pickup: 3 mm above the threads touching (5.5 above the seat), to 3 mm below the seat
        assert_eq!(l.thread_start, -71.5);
        assert_eq!(l.seated, -83.0);
        // release: nut 2 mm above the 12 mm lock, plunge to 2 mm above the floor, lift 15
        assert_eq!(l.release_start, -66.0);
        assert_eq!(l.release_bottom, -78.0);
        assert_eq!(l.released, -63.0);
        // 0.9 x 1.5 mm x rpm: test 7's F4050 at 3000 rpm
        assert!((s.thread_feed(3000.0) - 4050.0).abs() < 1e-9);
    }

    #[test]
    fn decides_between_the_rack_and_a_change_by_hand() {
        let s = rack();
        let mut st = AtcState { in_pocket: [1, 2, 99].into(), spindle_empty: true, ..Default::default() };
        assert_eq!(decide(&s, &st, 0, 1), Decision::Auto { drop: None, pick: Some(1) });
        st.in_pocket.remove(&1);
        st.spindle_empty = false;
        assert_eq!(decide(&s, &st, 1, 2), Decision::Auto { drop: Some(1), pick: Some(2) });
        assert_eq!(decide(&s, &st, 1, 0), Decision::Auto { drop: Some(1), pick: None });
        // a tool with no pocket: the rack does its half, the operator the other
        assert_eq!(decide(&s, &st, 1, 7), Decision::HandIn { drop: 1, load: 7 });
        assert_eq!(decide(&s, &st, 7, 2), Decision::HandOut { out: 7, pick: 2 });
        // no pocket either side, or nothing known about the spindle: wholly by hand
        assert!(matches!(decide(&s, &st, 7, 8), Decision::Manual(Some(_))));
        assert!(matches!(decide(&s, &st, 0, 7), Decision::Manual(Some(_))));
        // the wanted rack tool isn't in its pocket: by hand, as before
        assert!(matches!(decide(&s, &st, 7, 1), Decision::Manual(Some(_))));
        // not known what's in the spindle: by hand
        assert!(matches!(decide(&s, &st, 0, 2), Decision::Manual(Some(_))));
        // the wanted tool isn't in its pocket
        assert!(matches!(decide(&s, &st, 2, 1), Decision::Manual(Some(_))));
        // its own pocket is marked full: something is wrong, don't drive a nut onto a nut
        st.in_pocket.insert(1);
        assert!(matches!(decide(&s, &st, 1, 2), Decision::Refuse(_)));
        // ...and to a tool with no pocket the rack can't put it away: by hand, as before
        assert!(matches!(decide(&s, &st, 1, 7), Decision::Manual(Some(_))));
        let off = AtcSettings { enabled: false, ..rack() };
        assert_eq!(decide(&off, &st, 1, 2), Decision::Manual(None));
    }

    #[test]
    fn a_plan_never_moves_sideways_below_the_clearance_height() {
        let s = rack();
        let moves = plan(&s, Some(1), Some(2), [10.0, 300.0, -40.0], 3000.0);
        let mut pos = [10.0, 300.0, -40.0];
        for m in &moves {
            let sideways = m.to[0] != pos[0] || m.to[1] != pos[1];
            if sideways {
                assert!(pos[2] >= s.clearance_z - 1e-9 && m.to[2] == pos[2], "sideways at Z {}", pos[2]);
            }
            // the spindle only turns while moving in Z over a pocket
            if m.rpm != 0.0 {
                assert!(!sideways);
            }
            pos = m.to;
        }
        // reverse over pocket 1, forward over pocket 2
        assert!(moves.iter().any(|m| m.rpm < 0.0 && m.to[0] == 100.0));
        assert!(moves.iter().any(|m| m.rpm > 0.0 && m.to[0] == 140.0));
        assert!(!moves.iter().any(|m| m.rpm < 0.0 && m.to[0] == 140.0));
        // no taps: one forward descent
        assert_eq!(moves.iter().filter(|m| m.rpm > 0.0 && m.to[2] < -70.0).count(), 1);
        // with taps asked for, each is one more
        let mut tapped = rack();
        tapped.tool.taps = 2;
        let moves = plan(&tapped, Some(1), Some(2), [10.0, 300.0, -40.0], 3000.0);
        assert_eq!(moves.iter().filter(|m| m.rpm > 0.0 && m.to[2] < -70.0).count(), 3);
    }

    #[test]
    fn reads_a_programs_tool_changes_and_checks_them_against_the_rack() {
        let text = "(T9 is in a comment M6)\nT1 M6\nG1 X5 F100 ; T8 M6\nT2\nM06\nG0 X1.6 M3\nM6 T7\nt1 m6\nM60\nT0 M6";
        let changes = tool_changes(text);
        assert_eq!(changes, [(1, 1), (4, 2), (6, 7), (7, 1), (9, 0)]);
        let s = rack();
        let st = AtcState { in_pocket: [1, 2, 99].into(), spindle_empty: true, ..Default::default() };
        let p = check_program(&s, &st, 0, &changes, None).unwrap();
        // T1 and T2 by the rack; T2 into the rack and T7 in by hand; T7 out by hand and T1 from the
        // rack; T0 puts T1 away
        assert_eq!(p.auto, 3);
        assert_eq!(p.mixed.iter().map(|h| (h.0, h.1)).collect::<Vec<_>>(), [(6, 7), (7, 1)]);
        assert!(p.hand.is_empty());
        assert_eq!(p.mixed[0].2, "T2 into the rack, then T7 in by hand");
        assert_eq!(p.mixed[1].2, "T7 out by hand, then T1 from the rack");
        // the probe to a rack tool and back, then T0 with the probe in: by hand
        let p = check_program(&s, &AtcState { in_pocket: [1, 2].into(), spindle_empty: true, ..Default::default() }, 0, &[(0, 7), (1, 1), (2, 7), (3, 0)], None).unwrap();
        assert_eq!((p.auto, p.mixed.len()), (0, 2));
        assert_eq!(p.hand.iter().map(|h| (h.0, h.1)).collect::<Vec<_>>(), [(0, 7), (3, 0)]);
        // T1 both in the spindle and marked in its pocket: refused before the program starts
        let bad = AtcState { in_pocket: [1, 2].into(), ..Default::default() };
        assert!(check_program(&s, &bad, 1, &changes[1..], None).unwrap_err().contains("line 5"));
    }

    #[test]
    fn the_tool_in_the_spindle_at_the_end_is_put_away_if_it_has_a_pocket() {
        let text = "T1 M6\nG0 X0 ; M30 in a comment\n(M2 here too)\nT2 M6\nM30\nM2";
        assert_eq!(program_end(text), Some(4));
        assert_eq!(program_end("T1 M6\nG0 X0\nM300"), None);
        let s = rack();
        let st = AtcState { in_pocket: [1, 2].into(), spindle_empty: true, ..Default::default() };
        let p = check_program(&s, &st, 0, &tool_changes(text), program_end(text)).unwrap();
        assert_eq!((p.auto, p.put_away), (2, Some((4, 2))));
        assert!(p.summary().unwrap().ends_with("; T2 put away at the end (line 5)"), "{:?}", p.summary());
        // no M2/M30, the setting off, or the probe (no pocket) in the spindle at the end: nothing
        assert_eq!(check_program(&s, &st, 0, &[(0, 1)], None).unwrap().put_away, None);
        let off = AtcSettings { put_away_at_end: false, ..rack() };
        assert_eq!(check_program(&off, &st, 0, &[(0, 1)], Some(1)).unwrap().put_away, None);
        assert_eq!(check_program(&s, &st, 0, &[(0, 1), (1, 7)], Some(2)).unwrap().put_away, None);
        // nothing known about the spindle, or its tool's pocket marked full: left alone
        let unknown = AtcState { in_pocket: [1, 2].into(), ..Default::default() };
        assert_eq!(put_away_at_end(&s, &unknown, 0), None);
        assert_eq!(put_away_at_end(&s, &AtcState { in_pocket: [1].into(), ..Default::default() }, 1), None);
        assert_eq!(put_away_at_end(&s, &AtcState::default(), 1), Some(1));
        // on unless switched off, and an old machine.json without the key gets it on too
        assert!(AtcSettings::default().put_away_at_end);
        let old: AtcSettings = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(old.put_away_at_end);
    }

    #[test]
    fn settings_are_checked() {
        let mut c = MachineConfig::dmc2();
        c.spindle_reversible = true;
        let s = rack();
        s.validate(&c).unwrap();
        let mut bad = s.clone();
        bad.tool.load_rpm = 4000.0;
        assert!(bad.validate(&c).unwrap_err().contains("top speed"));
        let mut bad = s.clone();
        bad.approach_dy = 45.0;
        assert!(bad.validate(&c).unwrap_err().contains("home switch"));
        // a pocket without a tool number is simply not used
        let mut spare = s.clone();
        spare.pockets.push(Pocket { tool: 0, x: 180.0, ..spare.pockets[0].clone() });
        spare.pockets.push(Pocket { tool: 0, x: 220.0, ..spare.pockets[0].clone() });
        spare.validate(&c).unwrap();
        assert!(spare.pocket(0).is_none());
        let mut none = s.clone();
        none.pockets.iter_mut().for_each(|p| p.tool = 0);
        assert!(none.validate(&c).unwrap_err().contains("no pocket has a tool number"));
        let mut bad = s.clone();
        bad.pockets[1].tool = 1;
        assert!(bad.validate(&c).unwrap_err().contains("two pockets"));
        let mut bad = s.clone();
        bad.feed_ratio = 1.2;
        assert!(bad.validate(&c).is_err());
        let mut bad = s.clone();
        bad.engage_depth = 7.5;
        assert!(bad.validate(&c).unwrap_err().contains("ring"));
        let mut bad = s.clone();
        bad.release_feed = 60000.0;
        assert!(bad.validate(&c).unwrap_err().contains("more than Z can do"));
        c.spindle_reversible = false;
        assert!(s.validate(&c).unwrap_err().contains("reverse"));
        // off: nothing is checked
        AtcSettings::default().validate(&c).unwrap();
    }
}
