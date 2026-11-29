//! Tool length wear: a per-tool Z correction on top of the measured length (`Tool::length_wear`, `+` lifts
//! the tool, `−` cuts deeper).
//!
//! (Diameter wear, `Tool::diameter_wear`, is the interpreter's: a wear-only G41/G42, `(RCNC COMP WEAR)`,
//! offsets the tool-centre path by half of it, taken when that G41/G42 runs. Set here, clamped and logged.)
//!
//! rCAD's rcnc post sends no G43: the tool change measures each tool on the setter and sets work Z from it.
//! So the wear goes in there: every setter touch-off sets work Z as if the tool were `length_wear` longer.
//! G43 H<n> (MDI, other posts) applies length + wear too.
//!
//! A wear change never moves Z under a moving machine. With the machine stopped (no program or routine),
//! it goes into the work Z it set at once. Otherwise it waits: the next setter touch-off takes it, and so do
//! an M6 for the tool that's already loaded (it isn't measured again) and a Cycle Start from idle, both with
//! the machine at rest. G43 takes the wear when it runs.

use gcode::Tool;

use super::{Controller, Mode};

/// The length wear in the work Z offsets now: set by a setter touch-off of `tool`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ZWear {
    pub tool: u32,
    pub wear: f64,
    /// The work offsets (0 = G54) whose Z it went into.
    pub offsets: Vec<usize>,
}

fn signed(v: f64) -> String {
    format!("{v:+.3}")
}

impl Controller {
    /// The tool a setter touch now measures: the one a tool change is loading, else the one in the spindle.
    fn measured_tool(&self) -> u32 {
        self.tool_change.as_ref().map_or(self.loaded_tool, |t| t.view.to)
    }

    fn length_wear(&self, tool: u32) -> f64 {
        self.interp.tools.get(&tool).map_or(0.0, |t| t.length_wear)
    }

    /// A new setter touch-off: the wear in work Z is set again, offset by offset, by `setter_zero_in`.
    pub(crate) fn forget_z_wear(&mut self) {
        self.z_wear = None;
    }

    /// Z zero in work offset `cs` from a setter touch at machine Z `hit`, the setter top at work Z `top`,
    /// with the measured tool's length wear: `+` wear puts Z zero higher, so the tool cuts higher.
    pub(crate) fn setter_zero_in(&mut self, cs: usize, hit: f64, top: f64) {
        let tool = self.measured_tool();
        let wear = self.length_wear(tool);
        self.set_work_axis_in(cs, 2, hit, top - wear);
        match &mut self.z_wear {
            Some(z) if z.tool == tool && z.wear == wear => {
                if !z.offsets.contains(&cs) {
                    z.offsets.push(cs);
                }
            }
            _ => self.z_wear = Some(ZWear { tool, wear, offsets: vec![cs] }),
        }
    }

    /// As `setter_zero_in`, for the active work offset.
    pub(crate) fn setter_zero(&mut self, hit: f64, top: f64) {
        self.setter_zero_in(self.interp.state.coord_system, hit, top);
    }

    /// The tool and length wear the last setter touch-off put into work Z.
    pub(crate) fn z_wear_set(&self) -> Option<(u32, f64)> {
        self.z_wear.as_ref().map(|z| (z.tool, z.wear))
    }

    /// The loaded tool's length wear in work Z now, if its touch-off put one there (0 included).
    pub(super) fn z_wear_in_effect(&self) -> Option<(u32, f64)> {
        self.z_wear.as_ref().filter(|z| z.tool == self.loaded_tool && self.tool_measured).map(|z| (z.tool, z.wear))
    }

    /// The machine is stopped: nothing it does can be moved under it by a new Z zero.
    fn at_rest_for_wear(&self) -> bool {
        matches!(self.mode, Mode::Idle | Mode::EStop | Mode::Disconnected | Mode::Alarm)
    }

    /// Set a tool's wear (mm, `None`: unchanged). Refused outside ±`Tool::WEAR_LIMIT`. Logged.
    pub(super) fn set_tool_wear(&mut self, tool: u32, length: Option<f64>, diameter: Option<f64>) {
        let Some(entry) = self.interp.tools.get(&tool).cloned() else {
            return self.info(format!("T{tool} is not in the tool table: no wear set"));
        };
        let mut t = entry.clone();
        for (what, value, field) in [("length", length, &mut t.length_wear), ("diameter", diameter, &mut t.diameter_wear)] {
            let Some(v) = value else { continue };
            match Tool::check_wear(v) {
                Ok(v) => *field = v,
                Err(e) => return self.info(format!("T{tool} {what} wear refused: {e}")),
            }
        }
        if t == entry {
            return;
        }
        let mut changes = vec![];
        if t.length_wear != entry.length_wear {
            changes.push(format!("length wear {} → {} mm", signed(entry.length_wear), signed(t.length_wear)));
        }
        if t.diameter_wear != entry.diameter_wear {
            changes.push(format!("diameter wear {} → {} mm", signed(entry.diameter_wear), signed(t.diameter_wear)));
        }
        let (z_changed, d_changed) = (t.length_wear != entry.length_wear, t.diameter_wear != entry.diameter_wear);
        self.interp.tools.insert(tool, t);
        let pending = self.z_wear.as_ref().is_some_and(|z| z.tool == tool && z.tool == self.loaded_tool) && !self.at_rest_for_wear();
        let when = if z_changed && (self.interp.state.tlo_tool == Some(tool) || pending) {
            "; it applies at the next tool change, touch-off or G43, never mid-move"
        } else {
            ""
        };
        let d_when = if d_changed { "; diameter wear applies at the next wear-only G41/G42 (RCNC COMP WEAR)" } else { "" };
        self.info(format!("T{tool} {}{when}{d_when}", changes.join(", ")));
        if self.at_rest_for_wear() {
            self.apply_pending_wear();
        }
    }

    /// With the machine at rest: put the loaded tool's wear, as it is now, into the work Z its touch-off set.
    pub(super) fn apply_pending_wear(&mut self) {
        let Some(z) = &self.z_wear else { return };
        if z.tool != self.loaded_tool {
            return;
        }
        let (tool, delta) = (z.tool, self.length_wear(z.tool) - z.wear);
        if delta.abs() < 1e-9 {
            return;
        }
        let offsets = z.offsets.clone();
        for &cs in &offsets {
            let mut coord = self.interp.params.coord_offset(cs);
            coord[2] += delta;
            self.interp.params.set_coord_offset(cs, coord);
        }
        let wear = self.length_wear(tool);
        if let Some(z) = &mut self.z_wear {
            z.wear = wear;
        }
        let names: Vec<String> = offsets.iter().map(|cs| format!("G{}", 54 + cs)).collect();
        self.info(format!("T{tool} length wear {} mm now in effect: Z zero ({}) moved {} mm", signed(wear), names.join(", "), signed(delta)));
    }
}
