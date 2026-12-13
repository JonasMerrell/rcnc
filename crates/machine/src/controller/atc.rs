//! The tool rack's change at M6: put the tool in the spindle into its pocket (reverse spin), check
//! on the tool setter that the spindle is empty, thread the next tool's nut on and tighten it with
//! taps (forward spin), measure it on the setter, and go back to where the change started.
//!
//! Every move is a single-axis feed move; sideways moves happen only at the clearance height, with
//! the spindle stopped. The moves that follow a turning thread keep their feed whatever the feed
//! override says (`Step::FeedTo`). Any failed check stops the spindle, lifts Z to the clearance
//! height and raises an alarm that says what was found; rcnc then no longer claims to know what is
//! in the spindle until the operator says (Tools page).
//!
//! The sequence and its numbers come from the simulator (DMC2 project, `atc-rapid/sim`).

use std::collections::VecDeque;

use super::toolchange::{measure_steps, AutoChangeView, ToolChange, ToolChangeStage, ToolChangeView};
use super::{Controller, Mode, Wait};
use crate::atc::{self, Decision, Pocket, PocketKind};
use crate::probing::{fmt, Routine, Step};

fn then(f: impl FnOnce(&mut Controller, &[f64]) -> Result<Vec<Step>, String> + Send + 'static) -> Step {
    Step::Then(Box::new(f))
}

/// A move at the travel or approach feed: slowed by the feed override, not stopped by the probe
/// input (a wireless probe in the spindle may read touched while it spins or sleeps).
fn go(axis: usize, to: f64, feed: f64) -> Step {
    Step::MoveTo { axis, to, feed, guarded: false }
}

impl Controller {
    /// Whether the rack makes this change (or must refuse it); a change by hand says why first.
    pub(super) fn atc_takes(&mut self, tool: u32) -> bool {
        if !self.config.atc.enabled {
            return false;
        }
        match atc::decide(&self.config.atc, &self.atc, self.loaded_tool, tool) {
            Decision::Auto { .. } | Decision::Refuse(_) => true,
            Decision::Manual(why) => {
                if let Some(why) = why {
                    self.info(format!("Tool rack: {why}"));
                }
                false
            }
        }
    }

    /// Spin the spindle for a change step, whatever tool is in it (the probe too: its pocket's
    /// speeds are its own), or stop it.
    fn atc_spin(&mut self, rpm: f64) {
        let o = &mut self.outputs;
        o.spindle_on = rpm != 0.0;
        o.spindle_ccw = rpm < 0.0;
        o.spindle_rpm = rpm.abs();
        o.spindle_duty = (rpm.abs() / self.config.spindle_max_rpm).clamp(0.0, 1.0);
    }

    /// Stop the spindle, lift Z clear, then fail the change with `why`. Used from inside a step.
    fn atc_fail(&mut self, why: String) -> Result<Vec<Step>, String> {
        if let Some(r) = &mut self.routine {
            r.steps.clear();
        }
        self.atc_spin(0.0);
        let clear = self.atc_clearance();
        let s = &self.config.atc;
        Ok(vec![Step::Wait(s.spin_down), go(2, clear, s.approach_feed), then(move |_, _| Err(why))])
    }

    /// The travel height of this change: the clearance height, or where Z was if higher.
    fn atc_clearance(&self) -> f64 {
        let start = self.tool_change.as_ref().map(|t| t.start[2]).unwrap_or(f64::NEG_INFINITY);
        let z = self.config.atc.clearance_z.max(start);
        self.z_ceiling().map_or(z, |top| z.min(top))
    }

    /// More to say about a failed change by the rack.
    pub(super) fn atc_failure_text(&self, view: &ToolChangeView, e: &str) -> String {
        let Some(auto) = &view.auto else { return e.to_string() };
        let hint = match (view.stage, auto.pick) {
            (ToolChangeStage::Measuring, Some(t)) if e.contains("without touching") => format!(
                " No tool was found on the setter after picking up T{t}: its nut did not thread on, and T{t} is probably still in its pocket."
            ),
            _ => String::new(),
        };
        format!("{e}.{hint} The spindle was stopped. rcnc no longer knows what is in the spindle or that pocket: look, then set the rack right on the Tools page before the next change")
    }

    pub(super) fn start_atc_change(&mut self, tool: u32, line: Option<usize>) {
        let _ = line;
        let s = self.config.atc.clone();
        let (drop, pick) = match atc::decide(&s, &self.atc, self.loaded_tool, tool) {
            Decision::Auto { drop, pick } => (drop, pick),
            Decision::Refuse(why) => return self.raise(format!("Tool change to T{tool}: {why}")),
            Decision::Manual(_) => return self.start_tool_change(tool, line),
        };
        let refuse = |c: &mut Controller, why: &str| c.raise(format!("Tool rack, change to T{tool}: {why}"));
        if !self.homed[..3].iter().all(|h| *h) {
            return refuse(self, "home X, Y and Z first: the pockets are in machine coordinates");
        }
        if let Err(e) = s.validate(&self.config) {
            return refuse(self, &e);
        }
        if self.generator.feed_override == 0.0 {
            return refuse(self, "feed override is at 0%");
        }
        let measure = self.config.tool_change_touch_off;
        if (measure || s.verify_dropoff) && self.config.probe.is_none() {
            return refuse(self, "no probe input is configured for the tool setter");
        }
        self.sync_position();
        let start = self.machine_position();
        // Carrying the longest tool over the rack must fit under the top of Z.
        let clear = self.z_ceiling().map_or(s.clearance_z.max(start[2]), |top| s.clearance_z.max(start[2]).min(top));
        if let Some(need) = s.needed_clearance() {
            if clear < need - 1e-6 {
                return refuse(
                    self,
                    &format!(
                        "the travel height Z{} is too low to carry a {} mm tool over the rack (needs Z{}); raise the clearance height, or the rack is too tall for this Z travel",
                        fmt(clear),
                        fmt(s.max_stickout),
                        fmt(need)
                    ),
                );
            }
        }
        let outputs = self.outputs.clone();
        let spinning = outputs.spindle_on;
        self.tool_measured = false;
        self.setter_hit = None;
        self.probe_checks = None;
        self.outputs.spindle_on = false;
        self.outputs.flood = false;
        self.outputs.mist = false;

        let travel = self.config.probing.travel_feed;
        let mut steps = VecDeque::new();
        if spinning {
            steps.push_back(Step::Wait(self.config.spindle_spin_down));
        }
        // Z only ever goes up first.
        steps.push_back(go(2, clear, travel));
        if let Some(p) = drop.and_then(|t| s.pocket(t)).cloned() {
            steps.push_back(then(move |c, _| Ok(c.atc_drop_steps(&p, 0.0))));
        }
        if let Some(p) = pick.and_then(|t| s.pocket(t)).cloned() {
            steps.push_back(then(move |c, _| Ok(c.atc_pick_steps(&p))));
        } else {
            steps.push_back(then(|c, _| {
                c.loaded_tool = 0;
                Ok(vec![])
            }));
        }
        steps.push_back(then(|c, _| c.tool_change_return()));

        let what = match (drop, pick) {
            (Some(a), Some(b)) => format!("T{a} into its pocket, then T{b} out of its pocket"),
            (Some(a), None) => format!("T{a} into its pocket"),
            (None, Some(b)) => format!("T{b} out of its pocket"),
            (None, None) => "nothing to do".into(),
        };
        self.info(format!("Tool rack: {what}"));
        self.tool_change = Some(ToolChange {
            view: ToolChangeView {
                from: self.loaded_tool,
                to: tool,
                stage: ToolChangeStage::Moving,
                measure: measure && pick.is_some(),
                return_to_start: self.config.tool_change.return_to_start,
                problem: None,
                measured_stickout: None,
                checks: None,
                auto: Some(AutoChangeView { drop, pick, attempt: 0 }),
            },
            start,
            z_offset: self.interp.program_offset()[2],
            outputs,
        });
        self.routine = Some(Routine { name: format!("Tool change to T{tool}"), steps, hits: Vec::new() });
        self.routine_move = None;
        self.routine_return = self.mode;
        self.mode = Mode::Probing;
        if let Some(exec) = &mut self.exec {
            exec.wait = Wait::Routine;
        }
        self.routine_step();
    }

    /// Over the pocket at the clearance height, spindle stopped: X, then Y to the approach point,
    /// then in along Y (the move that opens the lid).
    fn atc_over(&self, p: &Pocket) -> Vec<Step> {
        let s = &self.config.atc;
        let travel = self.config.probing.travel_feed;
        vec![go(0, p.x, travel), go(1, p.y + s.approach_dy, travel), go(1, p.y, s.lid_feed)]
    }

    /// The speed check before a hit: the transducer should hear the spindle near `rpm`.
    fn atc_heard_check(&mut self, rpm: f64, what: &'static str) -> Step {
        then(move |c, _| {
            if !c.config.atc.heard_rpm_check {
                return Ok(vec![]);
            }
            match c.heard_rpm.filter(|(_, t)| c.clock.now() - t < 1.0) {
                Some((heard, _)) if (heard - rpm.abs()).abs() > 0.4 * rpm.abs() => {
                    c.atc_fail(format!("the spindle was heard at {heard:.0} rpm before the {what}, not near the {:.0} rpm asked for (stalled, or not running)", rpm.abs()))
                }
                Some(_) => Ok(vec![]),
                None => {
                    c.info(format!("Tool rack: the spindle isn't heard at {:.0} rpm; carrying on without the speed check", rpm.abs()));
                    Ok(vec![])
                }
            }
        })
    }

    /// Put the tool in the spindle into pocket `p`: reverse spin above the lock, plunge the nut down
    /// between the dogs to just above the floor, wait while it unscrews, lift, stop. `raise`: mm
    /// higher than normal (a nut already part unscrewed by a first try hangs lower).
    fn atc_drop_steps(&mut self, p: &Pocket, raise: f64) -> Vec<Step> {
        let s = self.config.atc.clone();
        let l = s.levels(p);
        let r = s.recipe(p.kind).clone();
        let clear = self.atc_clearance();
        let tool = p.tool;
        self.stage(ToolChangeStage::DroppingOff);
        if let Some(a) = self.tool_change.as_mut().and_then(|t| t.view.auto.as_mut()) {
            a.attempt += 1;
        }
        // From here until the check, rcnc doesn't know whether the tool is in the spindle.
        self.loaded_tool = 0;
        self.atc.spindle_tool = 0;
        self.atc.spindle_empty = false;
        self.probe_runout = None;
        self.info(format!("Tool rack: putting T{tool} into its pocket at {:.0} rpm reverse", r.unload_rpm));
        let mut steps = self.atc_over(p);
        steps.push(go(2, l.release_start + raise, s.approach_feed));
        steps.push(then(move |c, _| {
            c.atc_spin(-r.unload_rpm);
            Ok(vec![])
        }));
        steps.push(Step::Wait(s.spin_up));
        steps.push(self.atc_heard_check(r.unload_rpm, "release"));
        // plunge the tight nut between the dogs, wait while it unscrews into the pocket, lift off it
        steps.push(Step::FeedTo { axis: 2, to: l.release_bottom + raise, feed: s.release_feed });
        steps.push(Step::Wait(s.unload_dwell));
        steps.push(Step::FeedTo { axis: 2, to: l.released + raise, feed: s.release_lift_feed });
        steps.push(then(|c, _| {
            c.atc_spin(0.0);
            Ok(vec![])
        }));
        steps.push(go(2, clear, s.approach_feed));
        steps.push(Step::Wait(s.spin_down));
        steps.push(go(1, p.y + s.approach_dy, s.lid_feed));
        let p = p.clone();
        steps.push(then(move |c, _| Ok(c.atc_verify_steps(&p))));
        steps
    }

    /// After a drop-off: check on the tool setter that the spindle is empty, and try again or stop if not.
    fn atc_verify_steps(&mut self, p: &Pocket) -> Vec<Step> {
        let s = self.config.atc.clone();
        let tool = p.tool;
        let done = move |c: &mut Controller| {
            c.atc.in_pocket.insert(tool);
            c.atc.spindle_empty = true;
            c.atc.spindle_tool = 0;
        };
        if !s.verify_dropoff {
            done(self);
            self.info(format!("Tool rack: T{tool} put away (not checked: the empty-spindle check is off)"));
            return vec![];
        }
        let setter = self.config.probing.setter.clone();
        // Search down to a little below where this tool's tip touched at its pickup; without that,
        // to just above where the nut's face would meet the setter.
        let reference = self.atc.setter_hit.get(&tool).copied();
        let floor = match (reference, self.config.tool_change.empty_touch_z) {
            (Some(hit), Some(face)) => (hit - s.empty_check_depth).max(face + 1.0),
            (Some(hit), None) => hit - s.empty_check_depth,
            (None, Some(face)) => face + 1.0,
            (None, None) => {
                done(self);
                self.info(format!(
                    "Tool rack: T{tool} put away, but the spindle can't be checked empty: T{tool} was never measured here and the stick-out check isn't calibrated (Tools page)"
                ));
                return vec![];
            }
        };
        self.stage(ToolChangeStage::Checking);
        let ps = self.config.probing.clone();
        let travel_z = setter.travel_z.max(floor + 1.0);
        let p = p.clone();
        vec![
            go(0, setter.x, ps.travel_feed),
            go(1, setter.y, ps.travel_feed),
            go(2, travel_z, ps.travel_feed),
            Step::Seek { axis: 2, by: floor - travel_z, feed: ps.fast_feed },
            then(move |c, hits| {
                let hit = hits.last().copied().unwrap_or(f64::NAN);
                let up = go(2, c.atc_clearance(), c.config.probing.travel_feed);
                if hit.is_nan() {
                    done(c);
                    c.info(format!("Tool rack: T{tool} is in its pocket; the spindle is empty"));
                    return Ok(vec![up]);
                }
                // Still there. How much lower its tip is than at pickup is how far the nut unscrewed.
                let lower = reference.map(|r| hit - r);
                let tries = c.tool_change.as_ref().and_then(|t| t.view.auto.as_ref()).map_or(1, |a| a.attempt);
                let s = &c.config.atc;
                match lower {
                    Some(d) if tries <= s.retries && d > -0.5 && d <= s.thread_length + 1.0 => {
                        c.info(format!(
                            "Tool rack: T{tool} is still in the spindle after the release ({} mm lower than at pickup); trying once more, that much higher",
                            fmt(d.max(0.0))
                        ));
                        let mut steps = vec![up];
                        steps.extend(c.atc_drop_steps(&p, d.max(0.0)));
                        Ok(steps)
                    }
                    _ => c.atc_fail(format!(
                        "T{tool} is still in the spindle after {tries} release{}: the setter was touched at machine Z{}{}",
                        if tries == 1 { "" } else { "s" },
                        fmt(hit),
                        lower.map(|d| format!(", {} mm lower than at pickup", fmt(d))).unwrap_or_default()
                    )),
                }
            }),
        ]
    }

    /// Fetch the tool in pocket `p`: thread the nut on at the start speed while Z follows the
    /// thread down, then tap it tight, lift clear, and measure it on the tool setter.
    fn atc_pick_steps(&mut self, p: &Pocket) -> Vec<Step> {
        let s = self.config.atc.clone();
        let l = s.levels(p);
        let r = s.recipe(p.kind).clone();
        let clear = self.atc_clearance();
        let tool = p.tool;
        self.stage(ToolChangeStage::PickingUp);
        self.loaded_tool = 0;
        self.atc.spindle_tool = 0;
        self.atc.spindle_empty = false;
        let probe = p.kind == PocketKind::Probe;
        self.info(format!(
            "Tool rack: picking up T{tool}{}: {} at {:.0} rpm{}",
            if probe { " (the touch probe)" } else { "" },
            if r.taps == 0 { "thread on and tighten in one pass" } else { "thread on" },
            r.start_rpm,
            if r.taps == 0 { String::new() } else { format!(", {} tap{} at {:.0} rpm", r.taps, if r.taps == 1 { "" } else { "s" }, r.load_rpm) }
        ));
        let mut steps = self.atc_over(p);
        steps.push(go(2, l.thread_start, s.approach_feed));
        steps.push(then(move |c, _| {
            c.atc_spin(r.start_rpm);
            Ok(vec![])
        }));
        steps.push(Step::Wait(s.spin_up));
        steps.push(Step::FeedTo { axis: 2, to: l.seated, feed: s.thread_feed(r.start_rpm) });
        steps.push(Step::Wait(s.tap_bottom_dwell));
        let f = s.thread_feed(r.load_rpm);
        for i in 0..r.taps {
            steps.push(Step::FeedTo { axis: 2, to: l.above_lock, feed: f });
            let mut wait = s.tap_top_dwell;
            if i == 0 {
                steps.push(then(move |c, _| {
                    c.atc_spin(r.load_rpm);
                    Ok(vec![])
                }));
                // the drive's ramp from the thread-on speed to the tap speed
                wait += s.spin_up * ((r.load_rpm - r.start_rpm).abs() / r.load_rpm.max(1.0)).clamp(0.0, 1.0);
            }
            steps.push(Step::Wait(wait));
            steps.push(self.atc_heard_check(r.load_rpm, "tap"));
            steps.push(Step::FeedTo { axis: 2, to: l.tap, feed: f });
            steps.push(Step::Wait(s.tap_bottom_dwell));
        }
        steps.push(then(|c, _| {
            c.atc_spin(0.0);
            Ok(vec![])
        }));
        steps.push(go(2, clear, s.approach_feed));
        steps.push(Step::Wait(s.spin_down));
        steps.push(go(1, p.y + s.approach_dy, s.lid_feed));
        steps.push(then(move |c, _| {
            let measure = c.tool_change.as_ref().is_some_and(|t| t.view.measure);
            if !measure {
                // nothing checks that the nut threaded on
                let _ = c.atc_picked(tool, None);
                c.info(format!("Tool rack: T{tool} picked up but not measured: nothing has checked that it is in the spindle"));
                return Ok(vec![]);
            }
            c.stage(ToolChangeStage::Measuring);
            let mut steps = measure_steps(c);
            steps.push(then(move |c, _| {
                let hit = c.setter_hit;
                Ok(c.atc_picked(tool, hit))
            }));
            Ok(steps)
        }));
        steps
    }

    /// T`tool` is in the spindle: found on the setter at machine Z `hit`, if it was measured. Its length is
    /// compared with the one last accepted for it; when it has moved in its collet by more than the limit,
    /// the steps returned wait for the operator before the change carries on.
    fn atc_picked(&mut self, tool: u32, hit: Option<f64>) -> Vec<Step> {
        self.atc.in_pocket.remove(&tool);
        self.atc.spindle_tool = tool;
        self.atc.spindle_empty = false;
        if tool == self.config.probing.probe_tool && tool != 0 {
            self.info("Tool rack: the touch probe was clamped afresh: its ball's offset from the spindle axis has changed; calibrate the probe (or let the next probing cycle measure its runout) before precise probing");
        }
        let Some(hit) = hit else { return vec![] };
        self.atc.setter_hit.insert(tool, hit);
        let sticks = self.stickout_at(hit).map(|s| format!(", sticks out {} mm", fmt(s))).unwrap_or_default();
        let Some(accepted) = self.atc.length_ref.get(&tool).copied() else {
            self.atc.length_ref.insert(tool, hit);
            self.info(format!("Tool rack: T{tool} measured for the first time here{sticks}: later pickups are compared with this length"));
            return vec![];
        };
        // a longer tool touches the setter with the spindle higher
        let d = hit - accepted;
        let how = format!("{} mm {}", fmt(d.abs()), if d > 0.0 { "longer" } else { "shorter" });
        let limit = self.config.atc.slip_limit;
        if d.abs() <= limit {
            self.info(format!("Tool rack: T{tool} measured{sticks}; {how} than the length accepted for it"));
            return vec![];
        }
        let e = format!(
            "T{tool} is {how} than the length accepted for it (limit {} mm){sticks}: it has moved in its collet, or was changed. Z zero already uses the new length. Check the tool, then accept the new length to carry on, or stop.",
            fmt(limit)
        );
        self.info(format!("Tool rack paused: {e}"));
        self.stage(ToolChangeStage::Slipped);
        self.set_problem(Some(e));
        vec![
            Step::Operator,
            then(move |c, _| {
                c.set_problem(None);
                c.atc.length_ref.insert(tool, hit);
                c.info(format!("Tool rack: T{tool}'s new length accepted"));
                Ok(vec![])
            }),
        ]
    }

    /// The operator says what is in the spindle.
    pub(super) fn atc_set_spindle(&mut self, tool: u32, empty: bool) {
        if !(self.is_ready() || matches!(self.mode, Mode::EStop | Mode::Alarm | Mode::Disconnected)) || self.tool_change.is_some() {
            return self.info("The rack can only be corrected while the machine is idle");
        }
        if tool != self.loaded_tool {
            self.probe_runout = None;
            self.tool_measured = false;
            self.setter_hit = None;
        }
        self.loaded_tool = tool;
        self.atc.spindle_tool = tool;
        self.atc.spindle_empty = tool == 0 && empty;
        if tool != 0 {
            self.atc.in_pocket.remove(&tool);
        }
        self.report(match (tool, empty) {
            (0, true) => "Tool rack: the spindle is empty".to_string(),
            (0, false) => "Tool rack: what is in the spindle is not known".to_string(),
            (t, _) => format!("Tool rack: T{t} is in the spindle"),
        });
    }

    /// The operator says whether a tool is in its pocket.
    pub(super) fn atc_set_pocket(&mut self, tool: u32, full: bool) {
        if !(self.is_ready() || matches!(self.mode, Mode::EStop | Mode::Alarm | Mode::Disconnected)) || self.tool_change.is_some() {
            return self.info("The rack can only be corrected while the machine is idle");
        }
        if self.config.atc.pocket(tool).is_none() {
            return self.info(format!("T{tool} has no pocket"));
        }
        if full && self.loaded_tool == tool {
            return self.info(format!("T{tool} is in the spindle, so its pocket is empty; say what is in the spindle first"));
        }
        if full {
            self.atc.in_pocket.insert(tool);
        } else {
            self.atc.in_pocket.remove(&tool);
        }
        self.report(format!("Tool rack: T{tool}'s pocket is {}", if full { "full" } else { "empty" }));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::atc::{AtcSettings, Pocket, PocketKind};
    use crate::controller::{Command, Controller, Mode, ToolChangeStage};
    use crate::sim::{homed_position, ManualClock, SimRack, Simulator};
    use crate::MachineConfig;

    /// The simulated DMC2 with a three-pocket rack near the Y home end: T1 and T2 (cutters) and
    /// T99 (the probe). Pocket seats 60 mm up; the setter is the simulator's table at 30 mm.
    fn rack_config() -> MachineConfig {
        let mut c = crate::sim::dmc2_sim_config();
        let world = Simulator::new(Arc::new(ManualClock::default())).world;
        let at = |axis: usize, mm: f64| homed_position(&c, &world, axis, mm);
        let pocket = |tool, x: f64, kind| Pocket { tool, x: at(0, x), y: at(1, 250.0), seat_z: at(2, 60.0), kind };
        let atc = AtcSettings {
            enabled: true,
            pockets: vec![pocket(1, 100.0, PocketKind::Tool), pocket(2, 140.0, PocketKind::Tool), pocket(99, 60.0, PocketKind::Probe)],
            clearance_z: at(2, 125.0),
            // near the Y home end: approached from below
            approach_dy: -45.0,
            ..Default::default()
        };
        c.atc = atc;
        c.spindle_reversible = true;
        c.validate().unwrap();
        c
    }

    /// Homed, with `tools` (number, mm longer than the probe point) in their pockets and `held` in the spindle.
    fn setup(tools: &[(u32, f64)], held: Option<(u32, f64)>, tweak: impl FnOnce(&mut SimRack)) -> (Controller, Arc<ManualClock>, Arc<Mutex<SimRack>>) {
        let clock = Arc::new(ManualClock::default());
        let config = rack_config();
        let mut sim = Simulator::new(clock.clone());
        let rack = sim.add_rack(&config, tools);
        {
            let mut r = rack.lock().unwrap();
            r.held = held.map(|(number, mm)| crate::sim::SimTool { number, length: (mm * 200.0) as i64, unscrewed: 0 });
            tweak(&mut r);
        }
        let mut c = Controller::new(config, Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run(&mut c, &clock, 600.0, |c| c.mode() == Mode::Idle);
        assert_eq!(c.snapshot().homed[..3], [true; 3]);
        for (t, _) in tools {
            c.handle(Command::AtcSetPocket { tool: *t, full: true });
        }
        match held {
            Some((t, _)) => c.handle(Command::AtcSetSpindle { tool: t, empty: false }),
            None => c.handle(Command::AtcSetSpindle { tool: 0, empty: true }),
        }
        (c, clock, rack)
    }

    fn run(c: &mut Controller, clock: &ManualClock, max_seconds: f64, done: impl Fn(&Controller) -> bool) {
        let mut t = 0.0;
        loop {
            clock.advance(0.005);
            c.update();
            t += 0.005;
            if done(c) {
                return;
            }
            assert!(t < max_seconds, "still {:?} after {max_seconds}s: {:?}", c.mode(), c.snapshot().log);
        }
    }

    fn run_program(c: &mut Controller, clock: &ManualClock, text: &str) {
        c.handle(Command::Load { name: "t".into(), text: text.into() });
        c.handle(Command::CycleStart);
        run(c, clock, 900.0, |c| matches!(c.mode(), Mode::Idle | Mode::Alarm));
    }

    fn logged(c: &Controller, what: &str) -> bool {
        c.snapshot().log.iter().any(|l| l.contains(what))
    }

    #[test]
    fn a_program_changes_tools_in_the_rack_by_itself() {
        let (mut c, clock, rack) = setup(&[(1, 5.0), (2, 12.0), (99, 20.0)], None, |_| {});
        run_program(&mut c, &clock, "T1 M6\nG0 Z100\nT2 M6\nG0 Z100\nT1 M6\nG0 Z100\nM30");
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
        assert!(logged(&c, "Program finished"), "{:?}", s.log);
        let r = rack.lock().unwrap();
        assert!(r.crashes.is_empty(), "{:?}", r.crashes);
        let ev: Vec<&str> = r.events.iter().map(|e| e.as_str()).collect();
        assert_eq!(
            ev,
            [
                "T1 threaded on at 3000 rpm",
                "T1 released into pocket 0 at 3000 rpm",
                "T2 threaded on at 3000 rpm",
                "T2 released into pocket 1 at 3000 rpm",
                "T1 threaded on at 3000 rpm",
            ]
        );
        assert_eq!(r.taps, 0);
        assert_eq!(r.held.map(|t| t.number), Some(1));
        assert!(r.max_rpm <= 3000.0);
        // rcnc's own picture of the rack agrees
        assert_eq!(s.loaded_tool, 1);
        assert_eq!(s.atc.spindle_tool, 1);
        assert!(!s.atc.spindle_empty);
        assert_eq!(s.atc.in_pocket.iter().copied().collect::<Vec<_>>(), [2, 99]);
        // every pickup was measured twice on the setter and zeroed Z; every drop-off was checked
        assert_eq!(s.log.iter().filter(|l| l.contains("Tool touched off")).count(), 3, "{:?}", s.log);
        assert_eq!(s.log.iter().filter(|l| l.contains("is in its pocket; the spindle is empty")).count(), 2, "{:?}", s.log);
        assert!(s.tool_measured);
        // work Z100 is 100 less the setter top's height above where T1's tip touched
        let top = c.config.probing.setter.top();
        let (t1, t2) = (s.atc.setter_hit[&1], s.atc.setter_hit[&2]);
        assert!((t2 - t1 - 7.0).abs() < 0.02, "T2 is 7 mm longer than T1: {t1} {t2}");
        assert!((s.machine[2] - (t1 + 100.0 - top)).abs() < 0.02, "{:?} top {top}", s.machine);
        assert!(logged(&c, "T1 measured; 0.000 mm"), "{:?}", s.log);
    }

    #[test]
    fn extra_taps_can_still_be_asked_for() {
        let (mut c, clock, rack) = setup(&[(1, 5.0)], None, |_| {});
        c.config.atc.tool = machine_recipe(600.0, 1500.0, 1800.0, 2);
        run_program(&mut c, &clock, "T1 M6\nT0 M6\nM30");
        assert_eq!(c.mode(), Mode::Idle, "{:?}", c.snapshot().log);
        let r = rack.lock().unwrap();
        assert!(r.crashes.is_empty(), "{:?}", r.crashes);
        assert_eq!(r.events, ["T1 threaded on at 600 rpm", "tap on T1 at 1500 rpm", "tap on T1 at 1500 rpm", "T1 released into pocket 0 at 1800 rpm"]);
    }

    fn machine_recipe(start_rpm: f64, load_rpm: f64, unload_rpm: f64, taps: u32) -> crate::atc::Recipe {
        crate::atc::Recipe { start_rpm, load_rpm, unload_rpm, taps }
    }

    #[test]
    fn the_spindle_only_turns_over_a_pocket_and_never_moves_sideways_low() {
        let (mut c, clock, rack) = setup(&[(1, 5.0), (2, 12.0)], None, |_| {});
        c.handle(Command::Load { name: "t".into(), text: "T1 M6\nT2 M6\nM30".into() });
        c.handle(Command::CycleStart);
        let clear = c.config.atc.clearance_z;
        let pockets: Vec<[f64; 2]> = c.config.atc.pockets.iter().map(|p| [p.x, p.y]).collect();
        let setter = [c.config.probing.setter.x, c.config.probing.setter.y];
        let mut last = c.snapshot().machine;
        let mut t = 0.0;
        while !matches!(c.mode(), Mode::Idle | Mode::Alarm) {
            clock.advance(0.005);
            c.update();
            t += 0.005;
            assert!(t < 900.0);
            let s = c.snapshot();
            if s.tool_change.is_none() {
                last = s.machine;
                continue;
            }
            let p = s.machine;
            let near = |q: &[f64; 2]| (p[0] - q[0]).abs() < 0.01 && (p[1] - q[1]).abs() < 0.01;
            let over_pocket = pockets.iter().any(near);
            if s.rpm > 0.0 && s.spindle != gcode::Spindle::Off {
                assert!(over_pocket, "spindle on at {p:?}");
            }
            let sideways = (p[0] - last[0]).abs() > 1e-6 || (p[1] - last[1]).abs() > 1e-6;
            if sideways && !near(&setter) {
                assert!(p[2] >= clear - 0.01 || s.tool_change.as_ref().is_some_and(|t| matches!(t.stage, ToolChangeStage::Returning | ToolChangeStage::Measuring | ToolChangeStage::Checking)), "sideways at Z{} (clearance {clear}) in {:?}", p[2], s.tool_change.map(|t| t.stage));
            }
            last = p;
        }
        assert_eq!(c.mode(), Mode::Idle, "{:?}", c.snapshot().log);
        assert!(rack.lock().unwrap().crashes.is_empty());
    }

    #[test]
    fn a_release_that_fails_is_found_on_the_setter_and_tried_again() {
        // the first release only unscrews the nut 3 mm
        let (mut c, clock, rack) = setup(&[(1, 5.0), (2, 12.0)], None, |r| r.stuck.push_back(600));
        run_program(&mut c, &clock, "T1 M6\nT2 M6\nM30");
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
        assert!(logged(&c, "T1 is still in the spindle after the release (3.000 mm lower than at pickup); trying once more"), "{:?}", s.log);
        let r = rack.lock().unwrap();
        assert!(r.crashes.is_empty(), "{:?}", r.crashes);
        assert!(r.events.iter().any(|e| e == "release of T1 failed part way"));
        assert!(r.events.iter().any(|e| e.starts_with("T1 released into pocket 0")));
        assert_eq!(r.held.map(|t| t.number), Some(2));
        assert_eq!(s.loaded_tool, 2);
    }

    #[test]
    fn a_tool_that_will_not_release_stops_the_change_with_the_spindle_off_and_z_up() {
        let (mut c, clock, rack) = setup(&[(1, 5.0), (2, 12.0)], None, |r| r.stuck.extend([400, 400, 400]));
        run_program(&mut c, &clock, "T1 M6\nG0 Z100\nM3 S9000\nG1 X5 F500\nT2 M6\nM30");
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm, "{:?}", s.log);
        let alarm = s.alarm.unwrap();
        assert!(alarm.contains("T1 is still in the spindle after 2 releases"), "{alarm}");
        assert!(alarm.contains("set the rack right on the Tools page"), "{alarm}");
        assert_eq!(s.spindle, gcode::Spindle::Off);
        assert!((s.machine[2] - c.config.atc.clearance_z).abs() < 0.01, "{:?}", s.machine);
        // rcnc no longer claims to know what's in the spindle, and T2 was never touched
        assert_eq!(s.loaded_tool, 0);
        assert!(!s.atc.spindle_empty);
        assert!(s.atc.in_pocket.contains(&2) && !s.atc.in_pocket.contains(&1));
        let r = rack.lock().unwrap();
        assert!(r.crashes.is_empty(), "{:?}", r.crashes);
        assert_eq!(r.held.map(|t| t.number), Some(1));
        // the next change is by hand until the operator says what is where
        drop(r);
        c.handle(Command::Reset);
        c.handle(Command::Mdi("T2 M6".into()));
        run(&mut c, &clock, 200.0, |c| c.snapshot().tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        assert!(c.snapshot().tool_change.unwrap().auto.is_none());
        assert!(logged(&c, "rcnc doesn't know what is in the spindle"));
    }

    #[test]
    fn a_nut_that_does_not_thread_on_is_caught_by_the_setter() {
        let (mut c, clock, rack) = setup(&[(1, 5.0)], None, |r| r.no_thread = 1);
        run_program(&mut c, &clock, "T1 M6\nG0 Z100\nM30");
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm, "{:?}", s.log);
        let alarm = s.alarm.unwrap();
        assert!(alarm.contains("No tool was found on the setter after picking up T1"), "{alarm}");
        assert_eq!(s.spindle, gcode::Spindle::Off);
        assert_eq!(s.loaded_tool, 0);
        assert!(!s.atc.spindle_empty, "not known");
        assert!(rack.lock().unwrap().crashes.is_empty());
    }

    #[test]
    fn the_rack_refuses_what_it_cannot_do_safely() {
        // not homed
        let clock = Arc::new(ManualClock::default());
        let config = rack_config();
        let mut c = Controller::new(config, Box::new(Simulator::new(clock.clone())), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::AtcSetPocket { tool: 1, full: true });
        c.handle(Command::AtcSetSpindle { tool: 0, empty: true });
        c.handle(Command::Mdi("T1 M6".into()));
        run(&mut c, &clock, 5.0, |c| c.mode() != Mode::Running);
        assert!(c.snapshot().alarm.unwrap().contains("home X, Y and Z first"));

        // the tool in the spindle has its pocket marked full: never drive a nut onto a nut
        let (mut c, clock, rack) = setup(&[(2, 12.0)], Some((1, 5.0)), |_| {});
        c.atc.in_pocket.insert(1);
        c.handle(Command::Mdi("T2 M6".into()));
        run(&mut c, &clock, 5.0, |c| c.mode() != Mode::Running);
        assert!(c.snapshot().alarm.unwrap().contains("its pocket is marked full"), "{:?}", c.snapshot().alarm);
        assert!(rack.lock().unwrap().events.is_empty());

        // a rack too tall for the Z travel with the longest tool
        let (mut c, clock, _) = setup(&[(1, 5.0)], None, |_| {});
        let mut config = c.config.clone();
        config.atc.max_stickout = 120.0;
        c.handle(Command::SetConfig(Box::new(config)));
        c.handle(Command::Mdi("T1 M6".into()));
        run(&mut c, &clock, 5.0, |c| c.mode() != Mode::Running);
        assert!(c.snapshot().alarm.unwrap().contains("too low to carry a 120.000 mm tool"), "{:?}", c.snapshot().alarm);
    }

    #[test]
    fn a_tool_without_a_pocket_is_changed_by_hand_as_before() {
        let (mut c, clock, rack) = setup(&[(2, 12.0)], Some((1, 5.0)), |_| {});
        c.handle(Command::Mdi("T7 M6".into()));
        run(&mut c, &clock, 200.0, |c| c.snapshot().tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        let tc = c.snapshot().tool_change.unwrap();
        assert!(tc.auto.is_none());
        assert!(logged(&c, "T7 has no pocket in the rack: change by hand"));
        assert!(rack.lock().unwrap().events.is_empty());
        // (the operator swaps T1 for T7 by hand)
        rack.lock().unwrap().held = Some(crate::sim::SimTool { number: 7, length: 1000, unscrewed: 0 });
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run(&mut c, &clock, 300.0, |c| c.mode() == Mode::Idle);
        let s = c.snapshot();
        assert_eq!(s.loaded_tool, 7);
        assert_eq!(s.atc.spindle_tool, 7);
        // T1 went out by hand: it is not in its pocket
        assert!(!s.atc.in_pocket.contains(&1));
    }

    #[test]
    fn t0_by_hand_leaves_the_spindle_empty_and_the_rack_takes_the_next_tool() {
        // A tool with no pocket (the probe in the ATC sampler's programs) loaded by hand, then T0 by
        // hand: the spindle is empty, so the next tool comes from the rack, not by hand. T0 is never
        // touched off: there is nothing on the spindle to measure.
        let (mut c, clock, rack) = setup(&[(1, 5.0)], None, |_| {});
        c.handle(Command::Load { name: "t".into(), text: "T7 M6\nG0 Z100\nT0 M6\nG0 Z100\nT1 M6\nG0 Z100\nM30".into() });
        c.handle(Command::CycleStart);
        let loading = |to: u32| move |c: &Controller| c.snapshot().tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading && t.to == to);
        run(&mut c, &clock, 200.0, loading(7));
        rack.lock().unwrap().held = Some(crate::sim::SimTool { number: 7, length: 1000, unscrewed: 0 });
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run(&mut c, &clock, 300.0, loading(0));
        let tc = c.snapshot().tool_change.unwrap();
        assert!(tc.auto.is_none() && !tc.measure, "T0 by hand, not measured: {tc:?}");
        rack.lock().unwrap().held = None;
        // even if the operator asks for a measurement, the empty spindle is not touched off
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run(&mut c, &clock, 900.0, |c| matches!(c.mode(), Mode::Idle | Mode::Alarm));
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
        assert!(logged(&c, "Program finished"), "{:?}", s.log);
        let r = rack.lock().unwrap();
        assert_eq!(r.events, ["T1 threaded on at 3000 rpm"], "{:?}", s.log);
        assert!(r.crashes.is_empty(), "{:?}", r.crashes);
        assert_eq!(s.atc.spindle_tool, 1);
        assert_eq!(s.log.iter().filter(|l| l.contains("Tool touched off")).count(), 2, "T7 and T1 only: {:?}", s.log);
        assert!(!logged(&c, "rcnc doesn't know what is in the spindle"));
    }

    #[test]
    fn the_probe_is_changed_gently_and_t0_empties_the_spindle() {
        let (mut c, clock, rack) = setup(&[(1, 5.0), (99, 20.0)], None, |_| {});
        run_program(&mut c, &clock, "T99 M6\nM30");
        assert_eq!(c.mode(), Mode::Idle, "{:?}", c.snapshot().log);
        {
            let r = rack.lock().unwrap();
            assert_eq!(r.events, ["T99 threaded on at 600 rpm"]);
            assert_eq!(r.taps, 0);
            assert!(r.max_rpm <= 600.0, "{}", r.max_rpm);
        }
        assert_eq!(c.snapshot().loaded_tool, 99);
        assert!(logged(&c, "the touch probe was clamped afresh"));
        // the spindle still won't start with the probe in it
        c.handle(Command::Mdi("M3 S9000".into()));
        run(&mut c, &clock, 5.0, |c| c.mode() != Mode::Running);
        assert!(c.snapshot().alarm.unwrap().contains("touch probe"));
        c.handle(Command::Reset);
        // T0: put it away and leave the spindle empty
        c.handle(Command::Mdi("T0 M6".into()));
        run(&mut c, &clock, 300.0, |c| matches!(c.mode(), Mode::Idle | Mode::Alarm));
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
        let r = rack.lock().unwrap();
        assert_eq!(r.events.last().unwrap(), "T99 released into pocket 2 at 1000 rpm");
        assert!(r.max_rpm <= 1000.0);
        assert!(r.held.is_none() && r.crashes.is_empty());
        assert!(s.atc.spindle_empty && s.loaded_tool == 0);
        assert!(s.atc.in_pocket.contains(&99));
    }

    #[test]
    fn the_feed_override_does_not_slow_the_moves_that_follow_the_thread() {
        // time from the release starting its spin to the end of the change's drop-off, at 100% and 20%:
        // the thread moves take as long either way, only the travel moves slow down
        let time = |over: f64| -> (f64, f64) {
            let (mut c, clock, rack) = setup(&[(2, 12.0)], Some((1, 5.0)), |_| {});
            c.handle(Command::SetFeedOverride(over));
            c.handle(Command::Mdi("T0 M6".into()));
            let (mut t, mut down, mut up) = (0.0, None, None);
            let l = c.config.atc.levels(&c.config.atc.pockets[0]);
            while !matches!(c.mode(), Mode::Idle | Mode::Alarm) {
                clock.advance(0.005);
                c.update();
                t += 0.005;
                let s = c.snapshot();
                if s.spindle == gcode::Spindle::Ccw && s.machine[2] < l.release_start - 0.01 && down.is_none() {
                    down = Some(t);
                }
                if down.is_some() && up.is_none() && s.machine[2] >= l.released - 0.01 {
                    up = Some(t);
                }
                assert!(t < 900.0);
            }
            assert_eq!(c.mode(), Mode::Idle, "{:?}", c.snapshot().log);
            assert!(rack.lock().unwrap().events.iter().any(|e| e.starts_with("T1 released")));
            (up.unwrap() - down.unwrap(), t)
        };
        let (thread_full, total_full) = time(1.0);
        let (thread_slow, total_slow) = time(0.2);
        // 12 mm down at 6000 mm/min, 0.4 s wait, 15 mm up at 3000: about 0.85 s
        assert!((thread_full - 0.85_f64).abs() < 0.15, "{thread_full}");
        assert!((thread_slow - thread_full).abs() < 0.05, "{thread_slow} vs {thread_full}");
        assert!(total_slow > 1.5 * total_full);
    }

    #[test]
    fn the_rack_is_remembered_between_runs() {
        let dir = std::env::temp_dir().join(format!("rcnc-atc-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let (mut c, clock, _) = setup(&[(1, 5.0), (2, 12.0)], None, |_| {});
            c.persist_to(dir.clone());
            c.handle(Command::AtcSetPocket { tool: 1, full: true });
            c.handle(Command::AtcSetPocket { tool: 2, full: true });
            c.handle(Command::AtcSetSpindle { tool: 0, empty: true });
            run_program(&mut c, &clock, "T2 M6\nM30");
            assert_eq!(c.mode(), Mode::Idle, "{:?}", c.snapshot().log);
            c.shut_down();
            c.wait_for_saves();
        }
        let clock = Arc::new(ManualClock::default());
        let mut c = Controller::new(rack_config(), Box::new(Simulator::new(clock.clone())), clock);
        c.persist_to(dir.clone());
        let s = c.snapshot();
        assert_eq!(s.loaded_tool, 2);
        assert_eq!(s.atc.in_pocket.iter().copied().collect::<Vec<_>>(), [1]);
        assert!(s.atc.setter_hit.contains_key(&2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tool_that_moved_in_its_collet_stops_the_change() {
        let (mut c, clock, rack) = setup(&[(1, 5.0), (2, 12.0)], None, |_| {});
        run_program(&mut c, &clock, "T1 M6\nT2 M6\nM30");
        assert!(logged(&c, "T1 measured for the first time here"), "{:?}", c.snapshot().log);
        // parked, T1 slips half a millimetre up into its collet
        {
            let mut r = rack.lock().unwrap();
            let t = r.pockets.iter_mut().filter_map(|p| p.tool.as_mut()).find(|t| t.number == 1).expect("T1 is in its pocket");
            t.length -= 100;
        }
        let slipped = |c: &Controller| c.snapshot().tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Slipped);
        c.handle(Command::Load { name: "t".into(), text: "T1 M6\nM30".into() });
        c.handle(Command::CycleStart);
        run(&mut c, &clock, 900.0, |c| (slipped(c) && c.routine_waiting) || matches!(c.mode(), Mode::Idle | Mode::Alarm));
        let s = c.snapshot();
        let t = s.tool_change.clone().expect("the change waits for the operator");
        assert_eq!(t.stage, ToolChangeStage::Slipped, "{:?}", s.log);
        assert!(t.problem.as_ref().unwrap().contains("T1 is 0.500 mm shorter than the length accepted for it"), "{:?}", t.problem);
        // the tool is in the spindle, and its old length is still the accepted one
        assert_eq!(s.atc.spindle_tool, 1);
        let before = s.atc.length_ref[&1];
        c.handle(Command::ToolChangeContinue { measure: None });
        run(&mut c, &clock, 900.0, |c| matches!(c.mode(), Mode::Idle | Mode::Alarm));
        let s = c.snapshot();
        assert!(logged(&c, "T1's new length accepted") && logged(&c, "Program finished"), "{:?}", s.log);
        assert!((s.atc.length_ref[&1] - (before - 0.5)).abs() < 0.02, "{:?}", s.atc.length_ref);

        // at the accepted length again: no stop
        run_program(&mut c, &clock, "T2 M6\nT1 M6\nM30");
        assert!(logged(&c, "than the length accepted for it") && c.mode() == Mode::Idle, "{:?}", c.snapshot().log);
        assert!(rack.lock().unwrap().crashes.is_empty());
    }

    #[test]
    fn the_empty_collet_touch_gives_each_tool_its_true_stickout() {
        use crate::probing::ProbeJob;
        // a nut with an empty collet, screwed on by hand: the simulator's "tool" of no length
        let (mut c, clock, rack) = setup(&[(1, 5.0), (2, 12.0)], Some((50, 0.0)), |_| {});
        c.handle(Command::Probe(ProbeJob::EmptyCollet));
        run(&mut c, &clock, 300.0, |c| c.mode() == Mode::Idle);
        // taken off again by hand
        rack.lock().unwrap().held = None;
        c.handle(Command::AtcSetSpindle { tool: 0, empty: true });
        let empty = c.snapshot().config.tool_change.empty_touch_z.unwrap_or_else(|| panic!("{:?}", c.snapshot().log));
        assert!(logged(&c, "Stick-out calibrated"), "{:?}", c.snapshot().log);
        run_program(&mut c, &clock, "T1 M6\nT2 M6\nM30");
        let s = c.snapshot();
        assert!(logged(&c, "T1 measured for the first time here, sticks out 5.0"), "{:?}", s.log);
        assert!((s.atc.setter_hit[&2] - empty - 12.0).abs() < 0.02, "{:?} {empty}", s.atc.setter_hit);

        // with T2 in the spindle the same touch is refused: nothing empty touches as high as a tool did
        c.handle(Command::Probe(ProbeJob::EmptyCollet));
        run(&mut c, &clock, 300.0, |c| !matches!(c.mode(), Mode::Probing));
        assert!(logged(&c, "Is a tool still in the collet?"), "{:?}", c.snapshot().log);
        assert_eq!(c.snapshot().config.tool_change.empty_touch_z, Some(empty));
    }
}
