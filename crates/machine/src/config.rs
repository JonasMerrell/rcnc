//! Machine configuration: axes, inputs, homing, spindle.

use gcode::Axes;
use serde::{Deserialize, Serialize};

/// A board input pin and the level that means "active".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Input {
    pub pin: u8,
    pub active_low: bool,
}

impl Input {
    pub const fn new(pin: u8, active_low: bool) -> Self {
        Input { pin, active_low }
    }

    /// Whether this input is active given the board's input bitmap (bit n = pin n).
    pub fn is_active(&self, inputs: u32) -> bool {
        let high = inputs & (1 << self.pin) != 0;
        high != self.active_low
    }

    /// The pin's raw electrical level in the board's input bitmap.
    pub fn is_high(&self, inputs: u32) -> bool {
        inputs & (1 << self.pin) != 0
    }
}

/// Board pins the BlueSkyT reports in its input bitmap.
pub const BOARD_INPUT_PINS: std::ops::RangeInclusive<u8> = 10..=25;

/// One configured input, for showing its live state.
#[derive(Debug, Clone, PartialEq)]
pub struct InputRow {
    pub name: String,
    pub input: Input,
    pub high: bool,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxisConfig {
    pub enabled: bool,
    pub steps_per_unit: f64,
    /// mm/s (deg/s for rotary axes).
    pub max_velocity: f64,
    /// mm/s².
    pub acceleration: f64,
    pub soft_min: f64,
    pub soft_max: f64,
    pub home_input: Option<Input>,
    /// Home switch is in the positive direction.
    pub home_positive: bool,
    /// Homing seek speed as a fraction of `max_velocity`.
    pub home_speed: f64,
    /// Machine position set after homing, in mm.
    pub home_position: f64,
    /// How the axis finds its home: its own sensor (`home_input`), or, for Z only, a reference tool
    /// touched off on the tool setter (see [`crate::setterhome`]). Missing from older files: the sensor.
    #[serde(default)]
    pub home_method: HomeMethod,
}

/// The bare nose's setter touch must be at least this far above the bottom of Z's travel (mm), so the
/// search down and the setter's own overtravel stop short of Z's end stop.
pub const SETTER_HOME_MARGIN: f64 = 3.0;

/// How an axis is homed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeMethod {
    /// Seek its home sensor (`home_input`).
    #[default]
    Sensor,
    /// Z only: touch a reference tool off on the tool setter and set Z so the touch lands where that
    /// tool's touch was recorded. The home sensor is ignored, so a dead or stuck one blocks nothing.
    ToolSetter,
}

impl AxisConfig {
    /// The home sensor homing seeks, if this axis homes on one (none when it homes on the tool setter).
    pub fn home_switch(&self) -> Option<Input> {
        match self.home_method {
            HomeMethod::Sensor => self.home_input,
            HomeMethod::ToolSetter => None,
        }
    }
}

impl AxisConfig {
    pub fn disabled() -> Self {
        AxisConfig {
            enabled: false,
            steps_per_unit: 1.0,
            max_velocity: 1.0,
            acceleration: 1.0,
            soft_min: -1e9,
            soft_max: 1e9,
            home_input: None,
            home_positive: false,
            home_speed: 0.2,
            home_position: 0.0,
            home_method: HomeMethod::Sensor,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MachineConfig {
    pub name: String,
    pub axes: [AxisConfig; 6],
    pub probe: Option<Input>,
    pub estop: Option<Input>,
    /// Axis indexes in homing order.
    pub home_order: Vec<usize>,
    /// Distance moved off the switch after it releases, in mm.
    pub home_clearance: f64,
    /// After the fast seek finds the switch, back off this far (mm) and
    /// come back slowly to find it again precisely.
    pub home_pulloff: f64,
    /// Speed of that slow second approach, as a fraction of the seek speed.
    pub home_latch_speed: f64,
    pub soft_limits: bool,
    /// Constant velocity: blend corners. Off means exact stop at each G-code move (Mach3 "CV off").
    pub constant_velocity: bool,
    /// Allowed path deviation at blended corners, mm.
    pub junction_deviation: f64,
    /// Arc linearisation tolerance, mm.
    pub arc_tolerance: f64,
    pub jog_speed: f64,
    pub spindle_max_rpm: f64,
    pub spindle_spin_up: f64,
    pub spindle_spin_down: f64,
    /// The spindle can run counter-clockwise (M4, G84 tapping). The DMC2's
    /// VFD has one run output, so M4 would silently run it clockwise.
    pub spindle_reversible: bool,
    pub probing: crate::probing::ProbeSettings,
    /// At a tool change (M6), measure the new tool on the tool setter.
    pub tool_change_touch_off: bool,
    pub tool_change: ToolChangeSettings,
    pub wash_down: WashDownSettings,
    /// The run journal and the remote monitor (web page).
    pub monitor: MonitorSettings,
    /// What draws rcnc's window (applies the next time rcnc starts).
    pub renderer: Renderer,
    /// Automatic tool change with a nut-spinner rack.
    pub atc: crate::atc::AtcSettings,
    /// Homing Z on the tool setter (when Z's `home_method` is `tool_setter`).
    pub setter_home: crate::setterhome::SetterHomeSettings,
}

/// What draws rcnc's window. The mill PC's Intel OpenGL driver crashed rcnc mid-cut (2026-12-03), so on
/// Windows `auto` is Direct3D 12, through wgpu; `gl` is the OpenGL renderer rcnc used before.
/// `rcnc --renderer=...` overrides this for one start. A name rcnc doesn't know reads as `auto`, so a typo
/// can't cost the other settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Renderer {
    /// Direct3D 12 on Windows; OpenGL elsewhere.
    #[default]
    Auto,
    /// Direct3D 12 (Windows), through wgpu.
    Dx12,
    /// Vulkan, through wgpu.
    Vulkan,
    /// OpenGL (glow).
    Gl,
}

impl Renderer {
    pub const ALL: [Renderer; 4] = [Renderer::Auto, Renderer::Dx12, Renderer::Vulkan, Renderer::Gl];

    pub fn name(self) -> &'static str {
        match self {
            Renderer::Auto => "auto",
            Renderer::Dx12 => "dx12",
            Renderer::Vulkan => "vulkan",
            Renderer::Gl => "gl",
        }
    }

    pub fn parse(s: &str) -> Option<Renderer> {
        let s = s.trim().to_ascii_lowercase();
        Renderer::ALL.into_iter().find(|r| r.name() == s).or(match s.as_str() {
            "opengl" | "glow" => Some(Renderer::Gl),
            "d3d12" | "directx" | "wgpu" => Some(Renderer::Dx12),
            _ => None,
        })
    }

    /// `auto` made definite for this platform.
    pub fn resolve(self) -> Renderer {
        match self {
            Renderer::Auto if cfg!(windows) => Renderer::Dx12,
            Renderer::Auto => Renderer::Gl,
            r => r,
        }
    }
}

impl<'de> Deserialize<'de> for Renderer {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(Renderer::parse(&s).unwrap_or_default())
    }
}

/// The run journal (`runs\<time>-<program>.jsonl` in the data folder) and the web monitor.
/// The monitor shows the machine and can take uploaded files into one folder; it has no way to move the
/// machine, load, start or stop a program, or change a setting. It is off until it is switched on here, with
/// a token: it is a new listener on the mill PC's network, and opening one should go with a firewall rule
/// made on purpose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorSettings {
    /// Keep a journal of every program run (on by default: it costs a few kB per minute of cutting).
    pub journal: bool,
    /// Serve the monitor page (rcnc must be restarted to start or stop it).
    pub server: bool,
    /// Address to listen on: `0.0.0.0` (every network the PC is on; keep the firewall rule to the LAN) or
    /// one of the PC's own addresses.
    pub bind: String,
    pub port: u16,
    /// The password for the page (any user name) or `Authorization: Bearer <token>`. At least 12
    /// characters; the server won't start without one.
    pub token: String,
    /// Journals kept: the oldest beyond this many are deleted when a run starts (0: keep all).
    pub keep_runs: usize,
    /// Let the monitor page upload files (G-code, setup sheets, drawings) into `upload_dir`. They are only
    /// saved: opening one is done at the machine, in rcnc. Applies the next time rcnc starts.
    pub uploads: bool,
    /// Where uploads go; empty: the `uploads` folder in the data folder.
    pub upload_dir: String,
}

impl Default for MonitorSettings {
    fn default() -> Self {
        MonitorSettings { journal: true, server: false, bind: "0.0.0.0".into(), port: 7351, token: String::new(), keep_runs: 500, uploads: true, upload_dir: String::new() }
    }
}

/// Coolant wash-down: with the spindle stopped, turn the flood coolant on
/// and sweep the nozzle over the vise and table so the chips are washed off,
/// then turn it off again. The nozzle rides on the spindle head, so the
/// spindle sweeps the area at a safe height, in machine coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WashDownSettings {
    /// Sweep the saved vise location's outline (`vise_size` about the fixed
    /// centre block) plus `margin`. Off: sweep `x` and `y`.
    pub around_vise: bool,
    /// The whole vise's X and Y size, centred on its fixed centre block.
    pub vise_size: [f64; 2],
    /// Sweep this far past the vise's outline.
    pub margin: f64,
    /// The area to sweep when not around the vise: machine X and Y, low to high.
    pub x: [f64; 2],
    pub y: [f64; 2],
    /// Lowest machine Z to sweep at: Z is raised to it, never lowered.
    pub z: f64,
    /// Between the sweep's rows.
    pub spacing: f64,
    /// Sweep feed, mm/min: slower soaks every spot for longer.
    pub feed: f64,
    /// How many times the area is swept; every other pass runs crosswise.
    pub passes: u32,
    /// Seconds of coolant before the first move, so it is flowing.
    pub soak: f64,
}

impl Default for WashDownSettings {
    fn default() -> Self {
        // The two-station vise from vise.step: 317.7 x 144.5, centred on its centre block.
        WashDownSettings {
            around_vise: true,
            vise_size: [317.7, 144.5],
            margin: 15.0,
            x: [0.0, 0.0],
            y: [0.0, 0.0],
            z: 0.0,
            spacing: 30.0,
            feed: 3000.0,
            passes: 2,
            soak: 2.0,
        }
    }
}

/// Guided tool change at M6.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolChangeSettings {
    /// Stop the spindle, raise Z, move the bed back, wait for the new tool,
    /// measure it and go back. Off: just pause at M6, like Mach3.
    pub guided: bool,
    /// Machine X to change tools at, used only with `move_x`.
    pub x: f64,
    /// Machine Y to change tools at, so the spindle is easy to reach. None:
    /// the tool setter's Y (see `change_y`).
    pub y: Option<f64>,
    /// Also move X to `x`. Off: X stays where it is and only the bed moves.
    pub move_x: bool,
    /// Move X to the middle of its travel (`x_travel` from its home end);
    /// takes the place of `x` and `move_x`.
    pub centre_x: bool,
    /// How far X travels from its home switch, mm.
    pub x_travel: f64,
    /// Lowest machine Z to travel and change tools at; Z is raised to it, never lowered.
    pub z: f64,
    /// Go back to where the tool change started, with the spindle as it was. The coolant stays off: the
    /// program's next M7/M8 turns it on again.
    pub return_to_start: bool,
    /// Run the flood coolant over the tool setter for the fast search down onto it, to wash chips off it;
    /// off for the slow touches. Never with a touch probe in the spindle.
    pub setter_coolant: bool,
    /// Seconds to wait after the coolant goes off before the slow touches, so the spray stops and the setter
    /// drains.
    pub setter_drain: f64,
    /// Machine Z at which the collet nut with an empty collet in it touches the tool setter. A tool's tip
    /// touches that much higher than this as it sticks out, so measuring a tool gives its true stick-out.
    /// None until calibrated: by touching the empty collet off (Tool rack page), or from a measured tool
    /// whose stick-out is known (Tools page).
    pub empty_touch_z: Option<f64>,
    /// How far the measured stick-out may be from the program's before the tool change stops, mm.
    pub stickout_tolerance: f64,
}

impl Default for ToolChangeSettings {
    fn default() -> Self {
        // Top of Z, the bed at the tool setter's Y.
        let setter = crate::probing::ToolSetter::default();
        // X travel 343 mm: the DMC2's from the CAD (spindle x -123.7 to 219.3). Its
        // configured soft limits (Mach3's) don't contain the X home position, so
        // they can't give the middle.
        ToolChangeSettings {
            guided: true,
            x: setter.x,
            y: None,
            move_x: false,
            centre_x: true,
            x_travel: 343.0,
            z: 0.0,
            return_to_start: true,
            setter_coolant: true,
            setter_drain: 1.0,
            empty_touch_z: None,
            stickout_tolerance: 1.5,
        }
    }
}

impl Default for MachineConfig {
    fn default() -> Self {
        MachineConfig::dmc2()
    }
}

impl MachineConfig {
    /// Every configured input (home switches, probe/setter, E-stop) and its
    /// state in the board's input bitmap `inputs`. Read-only: nothing here moves.
    pub fn input_rows(&self, inputs: u32) -> Vec<InputRow> {
        let mut named: Vec<(String, Input)> = self
            .axes
            .iter()
            .enumerate()
            .filter(|(_, a)| a.enabled)
            .filter_map(|(i, a)| {
                let unused = if a.home_switch().is_none() { " (not used: homes on the tool setter)" } else { "" };
                a.home_input.map(|h| (format!("{} home{unused}", gcode::AXIS_LETTERS[i]), h))
            })
            .collect();
        named.extend(self.probe.map(|p| ("Probe / tool setter".to_string(), p)));
        named.extend(self.estop.map(|e| ("E-stop".to_string(), e)));
        named
            .into_iter()
            .map(|(name, input)| InputRow {
                name,
                input,
                high: input.is_high(inputs),
                active: input.is_active(inputs),
            })
            .collect()
    }

    /// Shariff DMC2, as configured in Jonas's Mach3 profile (DMC2.xml) and
    /// confirmed by USB capture.
    pub fn dmc2() -> Self {
        let linear = |velocity: f64,
                      home: Input,
                      home_positive: bool,
                      home_position: f64,
                      min: f64,
                      max: f64| AxisConfig {
            enabled: true,
            steps_per_unit: 200.0,
            max_velocity: velocity,
            acceleration: 2000.0,
            soft_min: min,
            soft_max: max,
            home_input: Some(home),
            home_positive,
            home_speed: 0.2,
            home_position,
            home_method: HomeMethod::Sensor,
        };
        let rotary_unused = || AxisConfig {
            steps_per_unit: 640.0,
            max_velocity: 25.0,
            acceleration: 120.0,
            soft_min: -100.0,
            soft_max: 100.0,
            ..AxisConfig::disabled()
        };
        MachineConfig {
            name: "Shariff DMC2".into(),
            axes: [
                linear(133.3, Input::new(12, false), false, -8.0, -300.0, 200.0),
                // Home position from the capture (102400 steps); check against the Mach3 DRO.
                // Mach3's soft limits (Y 0..195, Z -130..0) leave out its own home
                // positions and the tool setter. They're kept as Mach3 sends them to
                // the board, but rcnc won't turn soft limits on until they're fixed
                // (see `validate`): measure the real travel first.
                linear(133.3, Input::new(13, true), true, 512.0, 0.0, 195.0),
                linear(100.0, Input::new(15, true), true, 8.0, -130.0, 0.0),
                // A and B are disabled, but the profile keeps settings for them.
                rotary_unused(),
                rotary_unused(),
                AxisConfig::disabled(),
            ],
            probe: Some(Input::new(11, true)),
            estop: Some(Input::new(10, true)),
            home_order: vec![2, 1, 0],
            home_clearance: 1.0,
            home_pulloff: 2.0,
            home_latch_speed: 0.1,
            soft_limits: false,
            constant_velocity: false,
            junction_deviation: 0.01,
            arc_tolerance: 0.002,
            jog_speed: 0.35,
            spindle_max_rpm: 25000.0,
            spindle_spin_up: 12.0,
            spindle_spin_down: 1.0,
            spindle_reversible: false,
            probing: Default::default(),
            tool_change_touch_off: true,
            tool_change: Default::default(),
            wash_down: Default::default(),
            monitor: Default::default(),
            renderer: Renderer::Auto,
            atc: Default::default(),
            setter_home: Default::default(),
        }
    }

    /// The machine X and Y area the wash-down sweeps (low to high), kept
    /// inside the travel: never past a home switch, X within its travel from
    /// home, and inside the soft limits when they're on.
    pub fn wash_area(&self) -> Result<([f64; 2], [f64; 2]), String> {
        let w = &self.wash_down;
        let (mut x, mut y) = if w.around_vise {
            let Some(v) = &self.probing.vise.location else {
                return Err("it sweeps around the saved vise location, and there is none: run Find vise location (Probe page), or set an area by hand (Tools page)".into());
            };
            let cx = (v.faces[0] + v.faces[1]) / 2.0;
            let (hx, hy) = (w.vise_size[0].abs() / 2.0 + w.margin, w.vise_size[1].abs() / 2.0 + w.margin);
            ([cx - hx, cx + hx], [v.y - hy, v.y + hy])
        } else {
            ([w.x[0].min(w.x[1]), w.x[0].max(w.x[1])], [w.y[0].min(w.y[1]), w.y[0].max(w.y[1])])
        };
        for (i, r) in [&mut x, &mut y].into_iter().enumerate() {
            let a = &self.axes[i];
            let (mut lo, mut hi) = if self.soft_limits { (a.soft_min, a.soft_max) } else { (f64::NEG_INFINITY, f64::INFINITY) };
            if a.home_positive {
                hi = hi.min(a.home_position);
            } else {
                lo = lo.max(a.home_position);
            }
            if i == 0 && self.tool_change.x_travel.abs() > 0.0 {
                let t = self.tool_change.x_travel.abs();
                if a.home_positive {
                    lo = lo.max(a.home_position - t);
                } else {
                    hi = hi.min(a.home_position + t);
                }
            }
            *r = [r[0].clamp(lo, hi), r[1].clamp(lo, hi)];
        }
        if !(x[1] - x[0] > 1.0 && y[1] - y[0] > 1.0) || ![x[0], x[1], y[0], y[1]].iter().all(|v| v.is_finite()) {
            return Err(format!(
                "the area to sweep, X{:.1} to X{:.1} and Y{:.1} to Y{:.1}, is empty once kept inside the machine's travel (Tools page)",
                x[0], x[1], y[0], y[1]
            ));
        }
        Ok((x, y))
    }

    /// Machine X the tool change moves to, if it moves X: by default the
    /// middle of X's travel, so the spindle is easy to reach.
    pub fn change_x(&self) -> Option<f64> {
        let t = &self.tool_change;
        let x = &self.axes[0];
        let want = if t.centre_x {
            let half = t.x_travel.abs() / 2.0;
            if x.home_positive { x.home_position - half } else { x.home_position + half }
        } else if t.move_x {
            t.x
        } else {
            return None;
        };
        // Never past the configured soft limits, nor beyond the home switch: a
        // wrong travel or sign must not drive X into its end.
        let (mut lo, mut hi) = (x.soft_min.min(x.soft_max), x.soft_max.max(x.soft_min));
        if x.home_positive {
            hi = hi.min(x.home_position);
        } else {
            lo = lo.max(x.home_position);
        }
        Some(if lo <= hi { want.clamp(lo, hi) } else { x.home_position })
    }

    /// M6 runs the guided tool change (raise Z, bed back, measure on the setter, come back) rather than
    /// just pausing for the operator: it needs guided on and a probe input for the setter.
    pub fn guided_tool_change(&self) -> bool {
        self.tool_change.guided && self.probe.is_some()
    }

    /// The axes the guided tool change moves to machine positions are homed (Y and Z, and X when it
    /// moves X): unhomed, those positions mean nothing and the change refuses to start.
    pub fn tool_change_homed(&self, homed: &[bool; 6]) -> bool {
        homed[1] && homed[2] && (self.change_x().is_none() || homed[0])
    }

    /// Machine Y the tool change moves the bed to: by default the tool
    /// setter's Y (Jonas: that puts the bed where the spindle is easy to reach).
    pub fn change_y(&self) -> f64 {
        self.tool_change.y.unwrap_or(self.probing.setter.y)
    }

    pub fn to_steps(&self, pos: &Axes) -> [i64; 6] {
        std::array::from_fn(|i| (pos[i] * self.axes[i].steps_per_unit).round() as i64)
    }

    pub fn from_steps(&self, steps: &[i64; 6]) -> Axes {
        std::array::from_fn(|i| steps[i] as f64 / self.axes[i].steps_per_unit)
    }

    /// Check settings that would otherwise divide by zero, give NaN positions
    /// or make soft limits block homing and tool changes.
    pub fn validate(&self) -> Result<(), String> {
        let positive = |name: &str, v: f64| {
            if v.is_finite() && v > 0.0 {
                Ok(())
            } else {
                Err(format!("{name} must be more than 0"))
            }
        };
        for (i, a) in self.axes.iter().enumerate().filter(|(_, a)| a.enabled) {
            let l = gcode::AXIS_LETTERS[i];
            positive(&format!("{l} steps/mm"), a.steps_per_unit)?;
            positive(&format!("{l} max speed"), a.max_velocity)?;
            positive(&format!("{l} acceleration"), a.acceleration)?;
            positive(&format!("{l} home speed"), a.home_speed)?;
            if !(a.soft_min < a.soft_max) {
                return Err(format!("{l} soft min must be below its max"));
            }
            let homes = a.home_input.is_some() || (i == 2 && a.home_method == HomeMethod::ToolSetter);
            if self.soft_limits && homes && !(a.soft_min - 1e-6..=a.soft_max + 1e-6).contains(&a.home_position) {
                return Err(format!(
                    "{l} home position {} is outside its soft limits {}..{}",
                    a.home_position, a.soft_min, a.soft_max
                ));
            }
        }
        self.validate_setter_home()?;
        positive("arc tolerance", self.arc_tolerance)?;
        positive("home pull-off", self.home_pulloff)?;
        if !(self.home_latch_speed > 0.0 && self.home_latch_speed <= 1.0) {
            return Err("slow homing speed must be between 0 and 100% of the seek speed".into());
        }
        positive("max spindle speed", self.spindle_max_rpm)?;
        positive("wash-down row spacing", self.wash_down.spacing)?;
        positive("wash-down feed", self.wash_down.feed)?;
        if !(self.wash_down.soak >= 0.0 && self.wash_down.margin.is_finite()) {
            return Err("the wash-down soak can't be negative".into());
        }
        if !(self.junction_deviation >= 0.0) {
            return Err("corner tolerance can't be negative".into());
        }
        if !(self.spindle_spin_up >= 0.0 && self.spindle_spin_down >= 0.0) {
            return Err("spindle waits can't be negative".into());
        }
        if !(self.jog_speed > 0.0 && self.jog_speed <= 1.0) {
            return Err("jog speed must be between 0 and 100%".into());
        }
        let p = &self.probing;
        for (name, v) in [
            ("probe search feed", p.fast_feed),
            ("probe latch feed", p.slow_feed),
            ("probe travel feed", p.travel_feed),
            ("tool setter repeat tolerance", p.setter.repeat_tolerance),
        ] {
            positive(name, v)?;
        }
        if !(p.trip_confirm_ms >= 0.0 && p.trip_confirm_ms <= 1000.0) {
            return Err("probe trip confirm time must be between 0 and 1000 ms".into());
        }
        if self.soft_limits {
            let inside = |name: &str, pos: [f64; 3]| {
                match (0..3).find(|&i| {
                    let a = &self.axes[i];
                    a.enabled && (pos[i] < a.soft_min - 1e-6 || pos[i] > a.soft_max + 1e-6)
                }) {
                    Some(i) => Err(format!("the {name} ({} {}) is outside the soft limits", gcode::AXIS_LETTERS[i], pos[i])),
                    None => Ok(()),
                }
            };
            let t = &self.tool_change;
            if t.guided {
                let z = t.z.max(self.axes[2].soft_min);
                // Without move_x, X stays wherever it is.
                let x = self.change_x().unwrap_or(self.axes[0].soft_min);
                inside("tool change position", [x, self.change_y(), z])?;
            }
            let st = &p.setter;
            inside("tool setter", [st.x, st.y, st.travel_z.min(self.axes[2].soft_max)])?;
        }
        self.atc.validate(self)?;
        Ok(())
    }

    /// Z homes on the tool setter (its `home_method`), not on its sensor.
    pub fn z_homes_on_setter(&self) -> bool {
        self.axes[2].enabled && self.axes[2].home_method == HomeMethod::ToolSetter
    }

    fn validate_setter_home(&self) -> Result<(), String> {
        if let Some(i) = (0..6).find(|&i| i != 2 && self.axes[i].home_method == HomeMethod::ToolSetter) {
            return Err(format!("only Z can home on the tool setter, not {}", gcode::AXIS_LETTERS[i]));
        }
        if !self.z_homes_on_setter() {
            return Ok(());
        }
        if self.probe.is_none() {
            return Err("Z homes on the tool setter, and no probe / tool setter input is configured".into());
        }
        // the setter is reached in machine X and Y: they must home on their own sensors
        if let Some(i) = (0..2).find(|&i| self.axes[i].enabled && self.axes[i].home_switch().is_none()) {
            return Err(format!("Z homes on the tool setter, so {} needs its own home sensor", gcode::AXIS_LETTERS[i]));
        }
        let h = &self.setter_home;
        if let Some(z) = h.nose_z {
            // the search ends at the bottom of Z's travel; the touch must be well above it
            let bottom = self.axes[2].soft_min + SETTER_HOME_MARGIN;
            if !(z.is_finite() && z >= bottom) {
                return Err(format!("the bare nose's setter touch, Z{z:.3}, is less than {SETTER_HOME_MARGIN} mm above the bottom of Z's travel (Z{:.1})", self.axes[2].soft_min));
            }
        }
        crate::setterhome::offset_clear_of_rack(self)?;
        if !(h.search_feed.is_finite() && h.search_feed > 0.0) {
            return Err("the setter homing search feed must be more than 0".into());
        }
        if !(h.unhomed_jog > 0.0 && h.unhomed_jog <= 1.0) {
            return Err("the unhomed Z jog speed must be between 0 and 100% of the jog speed".into());
        }
        Ok(())
    }

    /// First soft-limit violation for a machine position, if limits are on.
    pub fn soft_limit_violation(&self, pos: &Axes) -> Option<usize> {
        if !self.soft_limits {
            return None;
        }
        (0..6).find(|&i| {
            let a = &self.axes[i];
            a.enabled && (pos[i] < a.soft_min - 1e-6 || pos[i] > a.soft_max + 1e-6)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine.json from before setter homing loads with every axis homing on its sensor; one that says
    /// `tool_setter` for Z ignores its sensor, and validates only with a probe input and X/Y sensors.
    #[test]
    fn z_home_method_setting() {
        let mut j = serde_json::to_value(MachineConfig::dmc2()).unwrap();
        for a in j["axes"].as_array_mut().unwrap() {
            a.as_object_mut().unwrap().remove("home_method");
        }
        j.as_object_mut().unwrap().remove("setter_home");
        let c: MachineConfig = serde_json::from_value(j.clone()).unwrap();
        assert_eq!(c, MachineConfig::dmc2());
        assert_eq!(c.axes[2].home_switch(), Some(Input::new(15, true)));
        j["axes"][2]["home_method"] = "tool_setter".into();
        let mut c: MachineConfig = serde_json::from_value(j).unwrap();
        assert!(c.z_homes_on_setter());
        assert_eq!(c.axes[2].home_switch(), None);
        assert!(c.input_rows(0).iter().any(|r| r.name.starts_with("Z home (not used")));
        assert_eq!(c.validate(), Ok(()));
        c.setter_home.nose_z = Some(-128.0);
        assert!(c.validate().unwrap_err().contains("bottom of Z's travel"));
        c.setter_home.nose_z = Some(-118.0);
        c.probe = None;
        assert!(c.validate().is_err());
        c.probe = Some(Input::new(11, true));
        c.axes[0].home_method = HomeMethod::ToolSetter;
        assert!(c.validate().unwrap_err().contains("only Z"));
    }

    /// The renderer is read leniently: a missing or unknown one is `auto`, and never costs the other settings.
    #[test]
    fn renderer_setting() {
        let c: MachineConfig = serde_json::from_str(r#"{"name": "x"}"#).unwrap();
        assert_eq!(c.renderer, Renderer::Auto);
        let c: MachineConfig = serde_json::from_str(r#"{"name": "x", "renderer": "gl"}"#).unwrap();
        assert_eq!(c.renderer, Renderer::Gl);
        let c: MachineConfig = serde_json::from_str(r#"{"name": "x", "renderer": "OpenGL", "spindle_max_rpm": 1234}"#).unwrap();
        assert_eq!((c.renderer, c.spindle_max_rpm), (Renderer::Gl, 1234.0));
        let c: MachineConfig = serde_json::from_str(r#"{"name": "x", "renderer": "dx13", "spindle_max_rpm": 1234}"#).unwrap();
        assert_eq!((c.renderer, c.spindle_max_rpm), (Renderer::Auto, 1234.0));
        for r in Renderer::ALL {
            let json = serde_json::to_string(&MachineConfig { renderer: r, ..MachineConfig::dmc2() }).unwrap();
            assert!(json.contains(&format!(r#""renderer":"{}""#, r.name())), "{json}");
            assert_eq!(serde_json::from_str::<MachineConfig>(&json).unwrap().renderer, r);
        }
        assert_eq!(Renderer::Dx12.resolve(), Renderer::Dx12);
        assert_ne!(Renderer::Auto.resolve(), Renderer::Auto);
    }

    #[test]
    fn input_rows_dmc2() {
        let c = MachineConfig::dmc2();
        // At rest on the DMC2: X (active high) low, Y/Z/probe/E-stop (active low) high.
        let rest = (1 << 13) | (1 << 15) | (1 << 11) | (1 << 10);
        let rows = c.input_rows(rest);
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["X home", "Y home", "Z home", "Probe / tool setter", "E-stop"]);
        assert!(rows.iter().all(|r| !r.active), "{rows:?}");
        let x = &rows[0];
        assert_eq!((x.input.pin, x.input.active_low, x.high), (12, false, false));
        // X switch closes: pin 12 goes high and X reads active, nothing else changes.
        let rows = c.input_rows(rest | (1 << 12));
        assert!(rows[0].high && rows[0].active);
        assert!(rows[1..].iter().all(|r| !r.active));
        // Z switch closes: its active-low pin drops.
        let rows = c.input_rows(rest & !(1 << 15));
        assert!(!rows[2].high && rows[2].active);
        // A disabled axis's home input isn't listed.
        let mut c = c;
        c.axes[0].enabled = false;
        assert_eq!(c.input_rows(rest)[0].name, "Y home");
    }

    #[test]
    fn input_levels() {
        let low = Input::new(11, true);
        assert!(low.is_active(0));
        assert!(!low.is_active(1 << 11));
        let high = Input::new(12, false);
        assert!(high.is_active(1 << 12));
    }

    #[test]
    fn settings_are_checked() {
        let mut c = MachineConfig::dmc2();
        c.validate().unwrap();
        c.arc_tolerance = 0.0;
        assert!(c.validate().is_err());
        // Mach3's DMC2 limits leave out the home positions: soft limits can't go on like that.
        let mut c = MachineConfig::dmc2();
        c.soft_limits = true;
        assert!(c.validate().unwrap_err().contains("home position"));
        c.axes[1].soft_max = 512.0;
        c.axes[2].soft_max = 8.0;
        c.validate().unwrap();
    }

    #[test]
    fn step_conversion_round_trips() {
        let c = MachineConfig::dmc2();
        let steps = c.to_steps(&[1.0, -2.5, 0.005, 0.0, 0.0, 0.0]);
        assert_eq!(&steps[..3], &[200, -500, 1]);
        assert_eq!(c.from_steps(&steps)[1], -2.5);
    }
}
