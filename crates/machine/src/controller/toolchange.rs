//! Guided tool change at M6: stop the spindle, lift Z, move the bed back,
//! wait for the operator to load the new tool, measure it twice on the tool
//! setter (pausing if the two readings disagree), then go back to where the
//! change started, with the tool tip at the same work height and the spindle
//! as it was.
//!
//! Coolant: off for the whole change, except that a cutting tool's fast search
//! down onto the setter runs with the flood on to wash chips off the setter;
//! it goes off again, and the setter drains (`setter_drain`), before the two
//! slow touches. It stays off after the change: the program's next M7/M8
//! turns it on (rCAD's posts send M9 before every M6 and M8 after it). With a
//! touch probe in the spindle it never comes on.

use std::collections::VecDeque;

use gcode::Axes;

use super::{Controller, Exec, Wait};
use crate::backend::Outputs;
use crate::probing::{self, ProbeSettings, Routine, Step};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChangeStage {
    /// Stopping the spindle and moving to the change position.
    Moving,
    /// At the change position, waiting for the operator to load the tool.
    Loading,
    /// Measuring the new tool on the tool setter.
    Measuring,
    /// The two readings on the setter disagreed: waiting for the operator to
    /// check things and measure again.
    Mismatch,
    /// Tool rack: the tool measured well, but it has moved in its collet since its length was last
    /// accepted: waiting for the operator to accept the new length or stop.
    Slipped,
    /// Going back to where the tool change started.
    Returning,
    /// Tool rack: putting the old tool into its pocket (reverse spin).
    DroppingOff,
    /// Tool rack: checking on the tool setter that the spindle is empty.
    Checking,
    /// Tool rack: threading the new tool's nut on and tightening it.
    PickingUp,
}

/// A change made by the tool rack, for the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoChangeView {
    /// The tool put away, and the one fetched.
    pub drop: Option<u32>,
    pub pick: Option<u32>,
    /// Drop-offs tried so far.
    pub attempt: u32,
    /// Part by hand: the operator takes this tool (it has no pocket) out before the rack's pickup.
    pub hand_out: Option<u32>,
    /// Part by hand: the operator puts this tool (it has no pocket) in after the rack's drop-off.
    pub hand_in: Option<u32>,
    /// The tool put away at the end of the program (it has finished), not at an M6.
    pub at_end: bool,
}

/// What the UI shows while a tool change runs.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolChangeView {
    /// The tool that was in the spindle (0 if not known).
    pub from: u32,
    pub to: u32,
    pub stage: ToolChangeStage,
    /// Whether the new tool will be measured, unless the operator says otherwise.
    pub measure: bool,
    pub return_to_start: bool,
    /// Why the tool change is paused, at `Mismatch`.
    pub problem: Option<String>,
    /// The new tool's stick-out from its setter measurement, once the check is calibrated.
    pub measured_stickout: Option<f64>,
    /// Loading the touch probe: the checks its probing cycles need, all made here, so those
    /// cycles run straight on after the change. Continue waits until they're all done.
    pub checks: Option<ProbeChecksView>,
    /// The tool rack is making this change by itself.
    pub auto: Option<AutoChangeView>,
}

/// The touch probe's checks at its tool change.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeChecksView {
    /// The probe input has been seen on since the change reached the loading stage.
    pub tapped: bool,
    /// Find bores follows: the bores have been cleaned out (`None` when there's no Find bores).
    pub bores: Option<bool>,
    /// Find stock with `VISE=` follows: the saved vise location is still right (`None` without).
    pub vise: Option<bool>,
    /// A Find stock without `VISE=` follows: it still stops for the probe to be jogged over the stock.
    pub jog_over_stock: bool,
    /// The stops before Find bores that the bores check replaces (program lines, 0-based).
    pub bore_stops: Vec<usize>,
}

impl ProbeChecksView {
    /// What's still to do before Continue, if anything.
    pub fn missing(&self) -> Option<&'static str> {
        if !self.tapped {
            Some("Tap the probe's stylus first, so rcnc knows the probe input works")
        } else if self.bores == Some(false) {
            Some("Clean out the bores to be probed, then tick that they're clean")
        } else if self.vise == Some(false) {
            Some("Check the vise hasn't moved since Find vise location, then tick that its location is accurate")
        } else {
            None
        }
    }
}

/// The checks made at the probe's tool change, kept for its probing cycles.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProbeChecks {
    /// The saved vise location was confirmed: Find stock with `VISE=` goes over the stock and probes it.
    pub vise: bool,
    pub bore_stops: Vec<usize>,
}

pub(super) struct ToolChange {
    pub view: ToolChangeView,
    pub(super) start: Axes,
    /// Program Z offset when the change started, to keep the tip's work height on the way back.
    pub(super) z_offset: f64,
    pub(super) outputs: Outputs,
}

impl Controller {
    /// Start a guided tool change from a running program or MDI. The machine
    /// is stopped (M6 waits for motion to finish). `line` is the M6's program line (not in MDI):
    /// loading the touch probe, what follows it up to the next tool change says what to check.
    pub(super) fn start_tool_change(&mut self, tool: u32, line: Option<usize>) {
        let tc = self.config.tool_change.clone();
        // The change position is in machine coordinates: they mean nothing unhomed.
        let change_x = self.config.change_x();
        if !self.config.tool_change_homed(&self.homed) {
            return self.raise("Home the machine before a tool change: its position is in machine coordinates");
        }
        let change_y = self.config.change_y();
        self.sync_position();
        let start = self.machine_position();
        let outputs = self.outputs.clone();
        let spinning = outputs.spindle_on;
        self.tool_measured = false;
        self.setter_hit = None;
        self.probe_checks = None;
        let checks = self.probe_checks_for(tool, line);
        self.outputs.spindle_on = false;
        if (self.outputs.flood || self.outputs.mist) && self.config.probing.is_probe(tool) {
            self.info(format!("Coolant off: T{tool} is a touch probe"));
        }
        self.outputs.flood = false;
        self.outputs.mist = false;

        let feed = self.config.probing.travel_feed;
        let to = |axis, to| Step::MoveTo { axis, to, feed, guarded: true };
        let mut steps = VecDeque::new();
        if spinning {
            steps.push_back(Step::Wait(self.config.spindle_spin_down));
        }
        // Z only ever goes up: to the safe height first, then X and the bed back.
        steps.push_back(to(2, tc.z.max(start[2])));
        if let Some(x) = change_x {
            steps.push_back(to(0, x));
        }
        steps.push_back(to(1, change_y));
        steps.push_back(Step::Then(Box::new(move |c, _| {
            c.stage(ToolChangeStage::Loading);
            match c.probe_prompt() {
                Some(text) => c.info(text),
                None if tool == 0 => c.info("Take the tool out with its collet and nut, leave the spindle empty, then press Continue (or Cycle Start)"),
                None => c.info(format!("Load tool {tool}, then press Continue (or Cycle Start)")),
            }
            Ok(vec![])
        })));
        steps.push_back(Step::Operator);
        steps.push_back(Step::Then(Box::new(|c, _| {
            // T0 is an empty spindle: there is no tool to touch off (the bare spindle nose would hit the setter)
            if !c.tool_change.as_ref().is_some_and(|t| t.view.measure && t.view.to != 0) {
                return Ok(vec![]);
            }
            c.stage(ToolChangeStage::Measuring);
            Ok(measure_steps(c))
        })));
        steps.push_back(Step::Then(Box::new(move |c, _| c.tool_change_return())));

        self.info(format!("Tool change to T{tool} started"));
        self.tool_change = Some(ToolChange {
            view: ToolChangeView {
                from: self.loaded_tool,
                to: tool,
                stage: ToolChangeStage::Moving,
                measure: self.config.tool_change_touch_off && tool != 0,
                return_to_start: tc.return_to_start,
                problem: None,
                measured_stickout: None,
                checks,
                auto: None,
            },
            start,
            z_offset: self.interp.program_offset()[2],
            outputs,
        });
        self.routine = Some(Routine { name: format!("Tool change to T{tool}"), steps, hits: Vec::new() });
        self.routine_move = None;
        self.routine_return = self.mode;
        self.mode = crate::controller::Mode::Probing;
        if let Some(exec) = &mut self.exec {
            exec.wait = Wait::Routine;
        }
        self.routine_step();
    }

    /// Loading the touch probe (by hand) at the M6 on program line `line`: the checks its probing
    /// cycles up to the next tool change need. None for any other tool.
    pub(super) fn probe_checks_for(&self, tool: u32, line: Option<usize>) -> Option<ProbeChecksView> {
        (tool != 0 && tool == self.config.probing.probe_tool).then(|| {
            let seg = line.map(|l| self.interp.probe_segment(l)).unwrap_or_default();
            ProbeChecksView {
                tapped: false,
                bores: seg.find_bores.then_some(false),
                vise: seg.vise.then_some(false),
                jog_over_stock: seg.find_stock && !seg.vise,
                bore_stops: if seg.find_bores { seg.bore_stops } else { vec![] },
            }
        })
    }

    /// The prompt to load the touch probe, with the checks still to make, or None for another tool.
    pub(super) fn probe_prompt(&self) -> Option<String> {
        let t = self.tool_change.as_ref()?;
        let k = t.view.checks.as_ref()?;
        let mut v = vec!["tap the stylus"];
        if k.bores.is_some() {
            v.push("clean out the bores");
        }
        if k.vise.is_some() {
            v.push("check the vise location");
        }
        Some(format!("Load the touch probe (T{}), {}, then press Continue (or Cycle Start)", t.view.to, v.join(", ")))
    }

    pub(super) fn stage(&mut self, stage: ToolChangeStage) {
        if let Some(t) = &mut self.tool_change {
            t.view.stage = stage;
        }
    }

    /// The operator has loaded the tool, or checked things after readings that disagreed.
    pub(super) fn tool_change_continue(&mut self, measure: Option<bool>) {
        let Some(t) = &mut self.tool_change else { return };
        if !self.routine_waiting || !matches!(t.view.stage, ToolChangeStage::Loading | ToolChangeStage::Mismatch | ToolChangeStage::Slipped) {
            return;
        }
        #[cfg(test)]
        if let Some(k) = t.view.checks.as_mut().filter(|_| self.test_operator_checks) {
            k.tapped = true;
            k.bores = k.bores.map(|_| true);
            k.vise = k.vise.map(|_| true);
        }
        if t.view.stage == ToolChangeStage::Loading {
            if let Some(why) = t.view.checks.as_ref().and_then(|k| k.missing()) {
                return self.info(why);
            }
        }
        if let Some(m) = measure {
            t.view.measure = m;
        }
        self.routine_waiting = false;
        self.routine_step();
    }

    /// The operator ticked (or unticked) the probe's checks.
    pub(super) fn tool_change_checks(&mut self, bores: bool, vise: bool) {
        let Some(k) = self.tool_change.as_mut().filter(|t| t.view.stage == ToolChangeStage::Loading).and_then(|t| t.view.checks.as_mut()) else {
            return;
        };
        if let Some(b) = &mut k.bores {
            *b = bores;
        }
        if let Some(v) = &mut k.vise {
            *v = vise;
        }
    }

    /// Note a tap on the stylus while the probe's tool change waits for one.
    pub(super) fn tool_change_watch(&mut self) {
        let touching = self.config.probe.is_some_and(|p| p.is_active(self.status.inputs));
        let Some(t) = &mut self.tool_change else { return };
        if !touching || t.view.stage != ToolChangeStage::Loading {
            return;
        }
        if let Some(k) = t.view.checks.as_mut().filter(|k| !k.tapped) {
            k.tapped = true;
            self.info("Probe input works");
        }
    }

    pub(super) fn set_problem(&mut self, problem: Option<String>) {
        if let Some(t) = &mut self.tool_change {
            t.view.problem = problem;
        }
    }

    pub(super) fn tool_change_return(&mut self) -> Result<Vec<Step>, String> {
        let Some(t) = &self.tool_change else { return Ok(vec![]) };
        let (start, z_offset, outputs) = (t.start, t.z_offset, t.outputs.clone());
        let view = t.view.clone();
        if self.loaded_tool != view.to {
            // the probe's offset from the spindle axis changes when it's taken out
            self.probe_runout = None;
        }
        self.loaded_tool = view.to;
        if view.auto.is_none() {
            // changed by hand: the new tool is in the spindle, not in a pocket; a change to T0 by hand
            // leaves the spindle empty (the operator took the tool out), so the rack can pick up next
            self.atc.spindle_tool = view.to;
            self.atc.spindle_empty = view.to == 0;
            self.atc.in_pocket.remove(&view.to);
        }
        if view.to == 0 {
            self.info("The spindle is empty");
        } else {
            self.info(format!("Tool {} loaded", view.to));
        }
        // the probe's checks, for its probing cycles up to the next tool change
        self.probe_checks = view.checks.as_ref().map(|k| ProbeChecks { vise: k.vise == Some(true), bore_stops: k.bore_stops.clone() });
        // The program carries on expecting the spindle as it was, whether or
        // not the tool goes back to where it started. Never start the spindle
        // with the touch probe in it. The coolant stays off until the program
        // asks for it again.
        let probe = self.config.probing.is_probe(view.to);
        if probe && outputs.spindle_on {
            self.info("The touch probe is loaded: the spindle stays off");
        }
        if outputs.flood || outputs.mist {
            self.info(if probe {
                "The touch probe is loaded: the coolant stays off"
            } else {
                "Coolant stays off after the tool change: the program's next M7/M8 turns it on"
            });
        }
        let spin = outputs.spindle_on && !probe;
        let restore = Step::Then(Box::new(move |c, _| {
            c.outputs.spindle_on = spin;
            c.outputs.spindle_ccw = outputs.spindle_ccw;
            c.outputs.spindle_duty = outputs.spindle_duty;
            c.outputs.spindle_rpm = outputs.spindle_rpm;
            c.outputs.flood = false;
            c.outputs.mist = false;
            Ok(if spin { vec![Step::Wait(c.spin_up_wait(c.outputs.spindle_rpm))] } else { vec![] })
        }));
        if !view.return_to_start {
            return Ok(vec![restore]);
        }
        self.stage(ToolChangeStage::Returning);
        let tc = self.config.tool_change.clone();
        let feed = self.config.probing.travel_feed;
        let to = |axis, to| Step::MoveTo { axis, to, feed, guarded: true };
        let pos = self.machine_position();
        let mut steps = vec![to(2, tc.z.max(pos[2])), to(0, start[0]), to(1, start[1]), restore];
        if view.measure {
            // Same work Z as before: a longer tool stops higher, so it can't hit
            // the part. Never lower than where the change began, though: with a
            // stale Z zero the same work Z can be down in the part or the setter.
            let z = start[2] - z_offset + self.interp.program_offset()[2];
            if z >= start[2] - 1e-6 {
                steps.push(to(2, z));
            } else {
                self.info("Staying at the safe height: going back to the same work Z would go lower than where the change began");
            }
        } else if view.to != 0 {
            // An unmeasured tool may be longer than the last: stay at the safe
            // height and let the program's own moves bring it down.
            self.info("The new tool wasn't measured: staying at the safe height");
        }
        Ok(steps)
    }

    /// The tool change routine ended; let the program carry on, or stop it.
    pub(super) fn end_tool_change(&mut self, result: &Result<(), String>) {
        let Some(change) = self.tool_change.take() else { return };
        // however it ended (a failed touch on the setter too): no coolant
        self.outputs.flood = false;
        self.outputs.mist = false;
        match result {
            Ok(()) => {
                if let Some(Exec { wait: wait @ Wait::Routine, .. }) = &mut self.exec {
                    *wait = Wait::None;
                }
            }
            // Don't carry on cutting with an unmeasured tool or from the wrong place.
            Err(e) => {
                let e = self.atc_failure_text(&change.view, e);
                self.raise(format!("Tool change failed: {e}"))
            }
        }
    }
}

/// Measure the tool on the setter (`slow_touches` slow touches). If the
/// readings agree, set work Z from their median (see `probing::slow_reading`); if not, lift off the setter and wait for the operator
/// to check things, then measure again.
///
/// A cutting tool's fast search down onto the setter runs with the flood
/// coolant on (`setter_coolant`) to wash chips off it; the coolant goes off at
/// the touch, then the setter drains for `setter_drain` s before the slow
/// touches. A touch probe's passes are all dry.
pub(super) fn measure_steps(c: &Controller) -> Vec<Step> {
    let s = c.config.probing.clone();
    let tool = c.tool_change.as_ref().map_or(c.loaded_tool, |t| t.view.to);
    let tc = &c.config.tool_change;
    let wash = tc.setter_coolant && !s.is_probe(tool);
    let drain = tc.setter_drain.max(0.0);
    let mut steps = probing::setter_approach(&s);
    if wash {
        steps.push(Step::Then(Box::new(|c, _| {
            // the interlock again, in case the tool in the spindle changed meanwhile
            if !c.probe_in_spindle() {
                c.outputs.flood = true;
                c.info("Coolant on: washing the tool setter for the fast touch");
            }
            Ok(vec![])
        })));
    }
    steps.push(probing::setter_fast(&s));
    if wash {
        steps.push(Step::Then(Box::new(|c, _| {
            c.outputs.flood = false;
            c.outputs.mist = false;
            c.info("Coolant off for the slow touches");
            Ok(vec![])
        })));
    }
    steps.push(probing::setter_back_off(&s));
    if wash && drain > 0.0 {
        // off the setter, so it drains from under the tip too
        steps.push(Step::Wait(drain));
    }
    steps.extend(probing::setter_slow(&s));
    steps.push(Step::Then(Box::new(move |c, hits| match probing::setter_reading(c, &s, hits) {
        Ok(hit) => match c.stickout_problem(hit) {
            None => Ok(probing::touch_off(c, &s, hit)),
            Some(e) => Ok(mismatch(c, &s, e)),
        },
        Err(e) => Ok(mismatch(c, &s, e)),
    })));
    steps
}

/// Lift off the setter and wait for the operator to check things, then measure again.
fn mismatch(c: &mut Controller, s: &ProbeSettings, e: String) -> Vec<Step> {
    c.info(format!("Tool change paused: {e}"));
    c.stage(ToolChangeStage::Mismatch);
    c.set_problem(Some(e));
    let up = s.setter.travel_z.max(c.machine_position()[2]);
    vec![
        Step::MoveTo { axis: 2, to: up, feed: s.travel_feed, guarded: false },
        Step::Operator,
        Step::Then(Box::new(|c, _| {
            c.set_problem(None);
            c.stage(ToolChangeStage::Measuring);
            c.info("Measuring the tool again");
            Ok(measure_steps(c))
        })),
    ]
}

impl Controller {
    /// The tool's tip touched the setter at machine Z `hit`: remember it, and with the nut face calibrated,
    /// check its stick-out against the program's (the simulation assumed it). Why it's wrong, if it is.
    fn stickout_problem(&mut self, hit: f64) -> Option<String> {
        let to = self.tool_change.as_ref()?.view.to;
        self.last_setter_hit = Some((to, hit));
        let measured = self.stickout_at(hit)?;
        let expected = self.interp.tools.get(&to).map(|t| t.stickout).filter(|s| *s > 0.0);
        if let Some(t) = &mut self.tool_change {
            t.view.measured_stickout = Some(measured);
        }
        let Some(expected) = expected else {
            self.info(format!("T{to} stick-out measured {measured:.1} mm (the program gives none)"));
            return None;
        };
        self.info(format!("T{to} stick-out measured {measured:.1} mm (program expects {expected:.1})"));
        let tol = self.config.tool_change.stickout_tolerance;
        ((measured - expected).abs() > tol).then(|| {
            format!(
                "T{to} sticks out {measured:.1} mm, the program expects {expected:.1} (more than {tol:.1} off): the simulation's tool bend and holder clearance assumed {expected:.1}. Set the stick-out, then Continue to measure again."
            )
        })
    }

    /// The rack's longest tool below the nut (its setting).
    pub(crate) fn longest_stickout(&self) -> f64 {
        self.config.atc.max_stickout
    }

    /// The stick-out of a tool whose tip touched the setter at machine Z `hit`: how much higher that is than
    /// the empty collet's touch. None until that is calibrated.
    pub(crate) fn stickout_at(&self, hit: f64) -> Option<f64> {
        self.config.tool_change.empty_touch_z.map(|empty| hit - empty)
    }

    /// The collet nut with an empty collet in it touched the setter at machine Z `hit`: every tool's
    /// stick-out is measured from there. Refused when a tool measured before touched lower than that,
    /// which an empty collet can't do: something is still in the collet.
    pub(crate) fn calibrate_empty_touch(&mut self, hit: f64) -> Result<(), String> {
        let lower = self.atc.setter_hit.iter().map(|(t, h)| (*t, *h)).chain(self.last_setter_hit).filter(|(_, h)| *h <= hit + 0.5).min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((t, h)) = lower {
            return Err(format!(
                "The setter was touched at machine Z{}, but T{t} touched it at Z{}: an empty collet touches lower than any tool. Is a tool still in the collet? Not calibrated.",
                probing::fmt(hit),
                probing::fmt(h)
            ));
        }
        self.config.tool_change.empty_touch_z = Some(hit);
        self.report(format!("Stick-out calibrated: the empty collet touches the setter at machine Z{}. Tools measured from now on report their true stick-out", probing::fmt(hit)));
        Ok(())
    }

    /// The tool last measured on the setter has exactly `stickout` mm out of the collet nut: calibrate the
    /// stick-out check from it.
    pub(super) fn calibrate_stickout(&mut self, stickout: f64) {
        let Some((tool, hit)) = self.last_setter_hit else {
            return self.info("Measure a tool on the setter first (a tool change), then calibrate the stick-out check with it");
        };
        if !(stickout > 0.0) {
            return self.info("The stick-out must be more than zero");
        }
        // a tool touches the setter its stick-out higher than the empty collet does
        self.config.tool_change.empty_touch_z = Some(hit - stickout);
        self.report(format!("Stick-out check calibrated from T{tool} at {stickout:.1} mm: tools measured from now on report their stick-out"));
    }
}
