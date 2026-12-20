//! Homing Z on the tool setter with the bare spindle nose, for a machine whose Z home sensor has failed.
//!
//! With Z's `home_method` set to `tool_setter` (see `docs/z-home-on-setter.md`):
//!
//! 1. the operator jogs Z up clear (Z jogs slowly while it isn't homed: nothing stops it at the top) and
//!    takes everything out of the spindle: no tool, no collet, no nut;
//! 2. Y and X home on their sensors;
//! 3. the spindle goes over the setter, `offset` off its centre so the setter's cap lands on the nose's
//!    flat face and not in the collet taper, and Z searches down slowly, at most Z's whole travel;
//! 4. the usual slow setter touches find where the nose trips the setter;
//! 5. Z is set so that touch reads `nose_z`, and the top of Z is limited again at the old home position.
//!
//! `nose_z` is captured once, with Z homed another way (see [`SetterTouch::EmptyCollet`]).

use serde::{Deserialize, Serialize};

use crate::config::{AxisConfig, MachineConfig};

/// Settings for homing Z on the tool setter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SetterHomeSettings {
    /// Machine Z at which the bare spindle nose trips the setter at `offset`. None until captured.
    pub nose_z: Option<f64>,
    /// Where the nose touches, from the setter's centre (X, Y mm): far enough out that the setter's cap
    /// meets the nose's flat face, not the collet taper's mouth.
    pub offset: [f64; 2],
    /// Feed of the search down onto the setter, mm/min. Slow: Z's position isn't known, so the search
    /// may start anywhere up to Z's whole travel above the setter.
    pub search_feed: f64,
    /// Z's jog speed while it isn't homed, as a share of the normal jog speed: nothing stops it at the top.
    pub unhomed_jog: f64,
}

impl Default for SetterHomeSettings {
    fn default() -> Self {
        // ER20 nose: taper mouth about Ø21, nut thread M25x1.5, so the flat face is the ring from about
        // r 10.5 to r 12.5. A Ø10 setter cap centred 11.5 out lies across that ring (not measured: see the
        // docs). +Y: away from the front edge, where the rack's pockets stand in line with the setter.
        SetterHomeSettings { nose_z: None, offset: [0.0, 11.5], search_feed: 200.0, unhomed_jog: 0.15 }
    }
}

/// What touches the setter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetterTouch {
    /// The bare spindle nose, `offset` off the setter's centre: the normal setter home.
    Nose,
    /// The collet nut with an empty collet, on the setter's centre, set to read
    /// `tool_change.empty_touch_z`: only to home Z once so that `nose_z` can be captured.
    EmptyCollet,
}

impl SetterTouch {
    pub fn what(self) -> &'static str {
        match self {
            SetterTouch::Nose => "the bare spindle nose",
            SetterTouch::EmptyCollet => "the collet nut with an empty collet",
        }
    }

    /// Machine X, Y over the setter for this touch.
    pub fn xy(self, c: &MachineConfig) -> [f64; 2] {
        let s = &c.probing.setter;
        match self {
            SetterTouch::Nose => [s.x + c.setter_home.offset[0], s.y + c.setter_home.offset[1]],
            SetterTouch::EmptyCollet => [s.x, s.y],
        }
    }

    /// The machine Z this touch must read once Z is homed, or why there is none.
    pub fn reference(self, c: &MachineConfig) -> Result<f64, String> {
        match self {
            SetterTouch::Nose => c.setter_home.nose_z.ok_or_else(|| {
                "the bare nose's setter touch (setter_home.nose_z) hasn't been captured yet: see docs/z-home-on-setter.md".to_string()
            }),
            SetterTouch::EmptyCollet => c.tool_change.empty_touch_z.ok_or_else(|| {
                "the empty collet's setter touch (tool_change.empty_touch_z) was never calibrated".to_string()
            }),
        }
    }
}

/// The nose's touch point must be no closer to any rack pocket than the setter's centre is, so the
/// offset never takes the spindle nearer the rack than measuring a tool does.
pub fn offset_clear_of_rack(c: &MachineConfig) -> Result<(), String> {
    let s = &c.probing.setter;
    let at = SetterTouch::Nose.xy(c);
    for p in &c.atc.pockets {
        let centre = (p.x - s.x).hypot(p.y - s.y);
        let touch = (p.x - at[0]).hypot(p.y - at[1]);
        if touch < centre - 1e-6 {
            return Err(format!(
                "the setter homing offset ({:+.1}, {:+.1}) takes the spindle {:.1} mm closer to T{}'s pocket: point it away from the rack",
                c.setter_home.offset[0],
                c.setter_home.offset[1],
                centre - touch,
                p.tool
            ));
        }
    }
    Ok(())
}

/// Steps Z's counter moves by so a touch at `hit` reads `reference` instead.
pub fn shift_steps(reference: f64, hit: f64, steps_per_unit: f64) -> i64 {
    ((reference - hit) * steps_per_unit).round() as i64
}

/// How far down Z searches for the setter from machine Z `from`: to the bottom of its travel.
pub fn search_distance(a: &AxisConfig, from: f64) -> f64 {
    (from - a.soft_min.min(a.home_position)).max(0.0)
}

/// The axes homed on their sensors before Z goes to the setter: the homing order without Z.
pub fn sensor_axes_first(c: &MachineConfig) -> Vec<usize> {
    c.home_order
        .iter()
        .copied()
        .filter(|&a| a != 2 && c.axes.get(a).is_some_and(|x| x.enabled && x.home_switch().is_some()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HomeMethod;

    #[test]
    fn shift_lands_the_touch_on_the_reference() {
        let d = shift_steps(-118.4, -127.0, 200.0);
        assert_eq!(d, 1720);
        assert!((-127.0 + d as f64 / 200.0 - -118.4).abs() < 1e-9);
        assert_eq!(shift_steps(-50.0, -50.0, 200.0), 0);
        assert_eq!(shift_steps(-50.0, -49.995, 200.0), -1);
    }

    #[test]
    fn search_covers_the_whole_travel() {
        let c = MachineConfig::dmc2();
        // from the top (old home position +8) to the bottom of the soft limits (-130)
        assert!((search_distance(&c.axes[2], 8.0) - 138.0).abs() < 1e-9);
        assert_eq!(search_distance(&c.axes[2], -200.0), 0.0);
    }

    #[test]
    fn y_and_x_home_first() {
        let mut c = MachineConfig::dmc2();
        c.axes[2].home_method = HomeMethod::ToolSetter;
        assert_eq!(sensor_axes_first(&c), vec![1, 0]);
    }

    #[test]
    fn the_nose_touches_off_centre_the_collet_on_centre() {
        let mut c = MachineConfig::dmc2();
        assert_eq!(SetterTouch::Nose.xy(&c), [-5.0, 300.5]);
        assert_eq!(SetterTouch::EmptyCollet.xy(&c), [-5.0, 289.0]);
        assert!(SetterTouch::Nose.reference(&c).is_err());
        c.setter_home.nose_z = Some(-118.0);
        assert_eq!(SetterTouch::Nose.reference(&c), Ok(-118.0));
        c.tool_change.empty_touch_z = Some(-107.4);
        assert_eq!(SetterTouch::EmptyCollet.reference(&c), Ok(-107.4));
    }

    #[test]
    fn the_offset_never_leans_towards_the_rack() {
        let mut c = MachineConfig::dmc2();
        // a pocket in line with the setter along the front edge, 50 mm to its right
        c.atc.pockets.push(crate::atc::Pocket { tool: 1, x: 45.0, y: 289.0, ..Default::default() });
        assert!(offset_clear_of_rack(&c).is_ok(), "+Y goes past the pocket's side, no closer");
        c.setter_home.offset = [11.5, 0.0];
        assert!(offset_clear_of_rack(&c).unwrap_err().contains("T1's pocket"));
        c.setter_home.offset = [-11.5, 0.0];
        assert!(offset_clear_of_rack(&c).is_ok());
    }
}
