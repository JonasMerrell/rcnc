//! Homing Z on the tool setter with the bare spindle nose (see [`crate::setterhome`]): the controller's side.

use super::{Controller, Mode};
use crate::probing::{self, Routine, Step};
use crate::setterhome;

/// The controller's state for homing Z on the setter.
#[derive(Debug, Default)]
pub(super) struct ZHome {
    /// Y and X are homing first; then Z homes on the setter.
    pub pending: bool,
    /// The "Z has no top limit" warning was given for this unhomed spell.
    pub warned_jog: bool,
}

impl Controller {
    /// The share of the jog speed a jog of `axis` runs at: slow for Z while it homes on the setter and
    /// isn't homed, since nothing then stops it at the top of its travel.
    pub(super) fn unhomed_jog_share(&mut self, axis: usize, positive: bool) -> f64 {
        if axis != 2 || !self.config.z_homes_on_setter() || self.homed[2] {
            self.z_home.warned_jog = false;
            return 1.0;
        }
        if positive && !self.z_home.warned_jog {
            self.z_home.warned_jog = true;
            self.info(format!(
                "Warning: Z isn't homed and has no home sensor, so nothing stops it at the top of its travel. It jogs at {:.0}% speed until it is homed: watch the spindle and stop short of the top",
                self.config.setter_home.unhomed_jog * 100.0
            ));
        }
        self.config.setter_home.unhomed_jog
    }

    /// Home Y and X, then Z on the setter with the bare nose. The operator says the spindle is up clear
    /// and bare. Refused, with nothing moved, unless everything it needs is there.
    pub(super) fn start_setter_home(&mut self) {
        let check = if self.config.z_homes_on_setter() {
            setterhome::nose_reference(&self.config).and_then(|_| self.setter_touch_check())
        } else {
            Err("Z homes on its sensor (Settings: Z homes on the tool setter)".into())
        };
        if let Err(e) = check {
            return self.info(format!("Home Z on the setter refused: {e}"));
        }
        self.info("Home Z on the tool setter with the bare spindle nose: homing Y and X first");
        if let Some(t) = &mut self.home_test {
            t.running = false;
        }
        let first = setterhome::sensor_axes_first(&self.config);
        if first.is_empty() {
            return self.setter_touch(false);
        }
        self.z_home.pending = true;
        self.home = first.into();
        self.mode = Mode::Homing;
        self.home_phase = super::HomePhase::Seek;
        self.home_move();
    }

    /// With the machine homed and the spindle bare: touch the nose off and keep it as `nose_z`.
    pub(super) fn start_nose_capture(&mut self) {
        let check = if self.homed[..3].iter().all(|h| *h) {
            self.setter_touch_check()
        } else {
            Err("home the machine first (for the first capture: home X and Y, then Set Z here, docs/z-home-on-setter.md)".into())
        };
        if let Err(e) = check {
            return self.info(format!("Capture the bare nose's setter touch refused: {e}"));
        }
        self.setter_touch(true);
    }

    /// What every setter touch with an unknown or bare spindle needs.
    fn setter_touch_check(&self) -> Result<(), String> {
        if !self.is_ready() {
            return Err("the machine must be idle and out of reset".into());
        }
        if self.generator.feed_override == 0.0 {
            return Err("the feed override is at 0%".into());
        }
        let Some(probe) = self.config.probe else {
            return Err("no probe / tool setter input is configured".into());
        };
        if probe.is_active(self.status.inputs) {
            return Err("the tool setter (probe input) is already on: check it isn't pressed".into());
        }
        if self.outputs.spindle_on {
            return Err("the spindle is running".into());
        }
        if self.outputs.flood || self.outputs.mist {
            return Err("the coolant is on".into());
        }
        let tool = if self.loaded_tool != 0 { self.loaded_tool } else { self.atc.spindle_tool };
        if tool != 0 {
            return Err(format!(
                "rcnc has T{tool} in the spindle. Put it away first (T0 M6, with the machine homed), or take it out by hand and set the spindle Empty (Tools page)"
            ));
        }
        Ok(())
    }

    /// Over the setter, search down slowly for it with the bare nose, measure the touch, then set Z from
    /// it (`capture`: keep it as the bare nose's touch instead). Y and X are homed.
    pub(super) fn setter_touch(&mut self, capture: bool) {
        let a = self.config.axes[2].clone();
        let s = self.config.probing.clone();
        let was_homed = self.homed[2];
        let mut steps = Vec::new();
        let from = if was_homed {
            // up to the setter's travel height first, never down
            let up = s.setter.travel_z.max(self.machine_position()[2]);
            steps.push(probing::guarded_to(&s, 2, up));
            up
        } else {
            // Z is somewhere at or below the top of its travel: count from the top, so the search covers
            // the whole travel and nothing reads above the old home position
            let mut pos = self.status.position;
            pos[2] = (a.home_position * a.steps_per_unit).round() as i64;
            if let Err(e) = self.backend.set_position(pos) {
                return self.raise(format!("Home Z on the setter failed: {e}"));
            }
            self.status.position = pos;
            self.sync_position();
            a.home_position
        };
        let search = setterhome::search_distance(&a, from);
        let [x, y] = setterhome::nose_xy(&self.config);
        let feed = self.config.setter_home.search_feed;
        self.info(format!(
            "Setter touch with the bare spindle nose: over X{x:.3} Y{y:.3}, then down at {feed:.0} mm/min, at most {search:.1} mm"
        ));
        steps.push(probing::guarded_to(&s, 0, x));
        steps.push(probing::guarded_to(&s, 1, y));
        steps.push(Step::Probe { axis: 2, by: -search, feed, record: false });
        steps.push(probing::setter_back_off(&s));
        steps.extend(probing::setter_slow(&s));
        let travel = (s.setter.travel_z, s.travel_feed);
        steps.push(Step::Then(Box::new(move |c, hits| {
            let hit = probing::setter_reading(c, &s, hits)?;
            if capture {
                c.keep_nose_z(hit)?;
            } else {
                c.set_z_from_setter(hit, was_homed)?;
            }
            let to = travel.0.max(c.machine_position()[2]);
            Ok(vec![Step::MoveTo { axis: 2, to, feed: travel.1, guarded: false }])
        })));
        let name = if capture { "Capture the bare nose's setter touch" } else { "Home Z on the setter" };
        self.routine = Some(Routine { name: name.into(), steps: steps.into(), hits: Vec::new() });
        self.routine_move = None;
        self.routine_return = Mode::Idle;
        self.mode = Mode::Probing;
        self.routine_step();
    }

    /// The setter was touched at `hit` (machine Z as counted so far): move Z's counter so the touch
    /// reads its reference, and Z is homed.
    fn set_z_from_setter(&mut self, hit: f64, was_homed: bool) -> Result<(), String> {
        let reference = setterhome::nose_reference(&self.config)?;
        let shift = self.shift_z(reference, hit)?;
        let counted = if was_homed { format!("by the last home ({shift:+.3} mm off)") } else { "counting from the top of Z".into() };
        self.info(format!(
            "Z homed on the tool setter: the bare spindle nose touched at Z{hit:.4} {counted}; its reference is Z{reference:.4}, so Z's counter moved {shift:+.4} mm. Top of Z limited at Z{:.3}",
            self.config.axes[2].home_position,
        ));
        Ok(())
    }

    /// Move Z's counter so what reads `now` reads `reference`, and Z counts as homed with its top
    /// limited where the sensor home left it. Returns the shift, mm.
    fn shift_z(&mut self, reference: f64, now: f64) -> Result<f64, String> {
        let a = self.config.axes[2].clone();
        let d = setterhome::shift_steps(reference, now, a.steps_per_unit);
        let mut pos = self.status.position;
        pos[2] += d;
        self.backend.set_position(pos).map_err(|e| format!("could not set Z: {e}"))?;
        self.status.position = pos;
        self.sync_position();
        self.homed[2] = true;
        self.z_home.warned_jog = false;
        if a.home_positive {
            self.z_top = Some(a.home_position);
        }
        Ok(d as f64 / a.steps_per_unit)
    }

    /// "Set Z here": the operator has jogged Z by hand to a known machine Z `z` (for the first capture of
    /// `nose_z`). Z counts as homed from it: as good as that height, and nothing checks it.
    pub(super) fn set_z_here(&mut self, z: f64) {
        let check = if !self.config.z_homes_on_setter() {
            Err("Z homes on its sensor".to_string())
        } else if !self.is_ready() {
            Err("the machine must be idle and out of reset".into())
        } else {
            setterhome::check_set_z_here(&self.config.axes[2], z)
        };
        if let Err(e) = check {
            return self.info(format!("Set Z here refused: {e}"));
        }
        let now = self.machine_position()[2];
        let was = if self.homed[2] { format!(" (it read Z{now:.3})") } else { String::new() };
        match self.shift_z(z, now) {
            Ok(_) => self.info(format!(
                "Z set by hand: the spindle is at machine Z{z:.3} now{was}. Z counts as homed, only as well as that height was found. Next: Capture the bare nose's touch"
            )),
            Err(e) => self.raise(format!("Set Z here failed: {e}")),
        }
    }

    /// Keep `hit` as the bare nose's setter touch.
    fn keep_nose_z(&mut self, hit: f64) -> Result<(), String> {
        // the nose sits higher in the nut than the empty collet's face: it touches lower
        if let Some(e) = self.config.tool_change.empty_touch_z.filter(|e| hit > e - 0.5) {
            return Err(format!(
                "the setter was touched at Z{hit:.4}, not below the empty collet's Z{e:.4}: is a nut or collet still on the nose? Not kept"
            ));
        }
        let bottom = self.config.axes[2].soft_min + crate::config::SETTER_HOME_MARGIN;
        if hit < bottom {
            return Err(format!("the nose touched at Z{hit:.4}, too close to the bottom of Z's travel (Z{bottom:.1} at the lowest). Not kept"));
        }
        let was = self.config.setter_home.nose_z.map(|z| format!(" (was Z{z:.4}: {:+.4} mm)", hit - z)).unwrap_or_default();
        self.config.setter_home.nose_z = Some(hit);
        self.info(format!("Bare nose's setter touch kept: machine Z{hit:.4}{was}. Z homes on it from now on"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::{Command, Controller, Mode};
    use crate::config::{HomeMethod, MachineConfig};
        use crate::sim::{ManualClock, Simulator};

    fn run_until_idle(c: &mut Controller, clock: &ManualClock, max_seconds: f64) {
        let mut t = 0.0;
        loop {
            clock.advance(0.005);
            c.update();
            t += 0.005;
            if matches!(c.mode(), Mode::Idle | Mode::Alarm) {
                return;
            }
            assert!(t < max_seconds, "still {:?} after {max_seconds}s: {:?}", c.mode(), c.snapshot().log);
        }
    }

    /// The simulator with its setter plane 60 mm under the top of Z's travel (about machine Z-59 once
    /// Z is homed on its sensor). It trips anywhere in X/Y, so the offset doesn't change the height.
    fn sim_with_setter(clock: &Arc<ManualClock>) -> Simulator {
        let mut sim = Simulator::new(clock.clone());
        sim.world.probe_z = sim.world.travel[2] - 68 * 200;
        sim
    }

    fn connect(config: MachineConfig, sim: Simulator, clock: &Arc<ManualClock>) -> Controller {
        let mut c = Controller::new(config, Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        assert_eq!(c.mode(), Mode::Idle);
        c
    }

    fn config() -> MachineConfig {
        let mut config = MachineConfig::dmc2();
        // inside the simulator's travel
        config.probing.setter.x = 100.0;
        config.probing.setter.y = 400.0;
        config
    }

    fn log_has(c: &Controller, what: &str) -> bool {
        c.snapshot().log.iter().any(|l| l.contains(what))
    }

    /// Where the bare nose trips the setter with Z homed on its (working) sensor: the capture.
    fn captured_with_the_sensor() -> f64 {
        let clock = Arc::new(ManualClock::default());
        let mut c = connect(config(), sim_with_setter(&clock), &clock);
        c.handle(Command::CaptureNoseZ);
        assert!(log_has(&c, "home the machine first"));
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 200.0);
        c.handle(Command::CaptureNoseZ);
        run_until_idle(&mut c, &clock, 200.0);
        let z = c.config.setter_home.nose_z.unwrap_or_else(|| panic!("{:?}", c.snapshot().log));
        assert!((-60.0..-58.0).contains(&z), "{z}");
        z
    }

    #[test]
    fn z_homes_on_the_bare_nose_where_the_sensor_put_it() {
        let nose = captured_with_the_sensor();
        let mut config = config();
        config.axes[2].home_method = HomeMethod::ToolSetter;
        let clock = Arc::new(ManualClock::default());
        let mut c = connect(config.clone(), sim_with_setter(&clock), &clock);
        // nothing captured yet: refused, nothing moves
        c.handle(Command::HomeZOnSetter);
        assert_eq!(c.mode(), Mode::Idle);
        assert!(log_has(&c, "hasn't been captured yet"));
        c.config.setter_home.nose_z = Some(nose);
        // the plain Home leaves Z alone and says how to home it
        c.handle(Command::Home(Some(2)));
        assert_eq!(c.mode(), Mode::Idle);
        assert!(log_has(&c, "Home Z on the setter, with the spindle up clear and bare"));
        // a tool in the spindle (by rcnc's record): refused
        c.atc.spindle_tool = 3;
        c.handle(Command::HomeZOnSetter);
        assert_eq!(c.mode(), Mode::Idle);
        assert!(log_has(&c, "rcnc has T3 in the spindle"));
        c.atc.spindle_tool = 0;

        c.handle(Command::HomeZOnSetter);
        assert_eq!(c.mode(), Mode::Homing);
        run_until_idle(&mut c, &clock, 300.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?} {:?}", s.alarm, s.log);
        assert_eq!(s.homed[..3], [true; 3]);
        // Y homed, then X, then the setter, off its centre by the offset
        let at = |what: &str| s.log.iter().position(|l| l.starts_with(what)).unwrap_or_else(|| panic!("no {what:?}: {:?}", s.log));
        assert!(at("Y homed") < at("X homed") && at("X homed") < at("Setter touch with the bare spindle nose: over X100.000 Y411.500"));
        assert!(at("Setter touch with") < at("Z homed on the tool setter"));
        assert_eq!(c.z_ceiling(), Some(8.0));
        // touched again with Z homed: the same machine Z as with the sensor, to a step
        c.handle(Command::CaptureNoseZ);
        run_until_idle(&mut c, &clock, 200.0);
        assert!((c.config.setter_home.nose_z.unwrap() - nose).abs() <= 0.0051, "{:?}", c.snapshot().log);
        // and homing again says how far Z was off
        c.handle(Command::HomeZOnSetter);
        run_until_idle(&mut c, &clock, 300.0);
        assert!(log_has(&c, "by the last home ("), "{:?}", c.snapshot().log);
    }

    #[test]
    fn set_z_here_then_capture_the_first_time() {
        let mut config = config();
        config.axes[2].home_method = HomeMethod::ToolSetter;
        let clock = Arc::new(ManualClock::default());
        let mut c = connect(config, sim_with_setter(&clock), &clock);
        // X and Y home on their sensors as ever; Z stays unhomed
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 200.0);
        assert_eq!(c.homed[..3], [true, true, false]);
        c.handle(Command::CaptureNoseZ);
        assert!(log_has(&c, "Set Z here"));
        // outside Z's travel: refused
        c.handle(Command::SetZHere(20.0));
        assert!(!c.homed[2] && log_has(&c, "Set Z here refused"));
        // wherever the sim's Z sits, say it is at Z-10
        let counted = c.machine_position()[2];
        c.handle(Command::SetZHere(-10.0));
        assert!(c.homed[2], "{:?}", c.snapshot().log);
        assert_eq!(c.z_ceiling(), Some(8.0));
        c.handle(Command::CaptureNoseZ);
        run_until_idle(&mut c, &clock, 200.0);
        let got = c.config.setter_home.nose_z.unwrap_or_else(|| panic!("{:?}", c.snapshot().log));
        assert!(log_has(&c, "Z set by hand: the spindle is at machine Z-10.000"));
        assert!(got < -10.0 && got > -130.0, "{got} (Z was counted at {counted})");
        // and from then on Z homes on it, to a step or two
        c.handle(Command::HomeZOnSetter);
        run_until_idle(&mut c, &clock, 300.0);
        assert!(log_has(&c, "by the last home (+0.00") || log_has(&c, "by the last home (-0.00"), "{:?}", c.snapshot().log);
    }

    #[test]
    fn a_dead_z_sensor_blocks_nothing() {
        let mut config = config();
        config.axes[2].home_method = HomeMethod::ToolSetter;
        config.setter_home.nose_z = Some(-59.0);
        let clock = Arc::new(ManualClock::default());
        let mut sim = sim_with_setter(&clock);
        // the dead sensor reads on all the time
        sim.stuck_inputs.push(config.axes[2].home_input.unwrap());
        let mut c = connect(config, sim, &clock);
        c.handle(Command::HomeZOnSetter);
        run_until_idle(&mut c, &clock, 300.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?} {:?}", s.alarm, s.log);
        assert!(s.homed[2]);
    }

    #[test]
    fn unhomed_z_jogs_slowly_with_a_warning() {
        let mut config = config();
        config.axes[2].home_method = HomeMethod::ToolSetter;
        let clock = Arc::new(ManualClock::default());
        let mut c = connect(config.clone(), sim_with_setter(&clock), &clock);
        assert!((c.unhomed_jog_share(2, true) - config.setter_home.unhomed_jog).abs() < 1e-12);
        assert!(log_has(&c, "nothing stops it at the top"));
        assert_eq!(c.unhomed_jog_share(0, true), 1.0);
        c.homed[2] = true;
        assert_eq!(c.unhomed_jog_share(2, true), 1.0);
        // a sensor-homed Z jogs as ever
        let clock = Arc::new(ManualClock::default());
        let mut c = connect(MachineConfig::dmc2(), sim_with_setter(&clock), &clock);
        assert_eq!(c.unhomed_jog_share(2, true), 1.0);
    }
}
