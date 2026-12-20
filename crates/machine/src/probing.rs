//! Probing routines: tool touch-off on the tool setter, Z surface, edges,
//! corners and bore/boss centres. They follow the "verser" Mach3 macros on
//! the DMC2 (M901-M927 and Jonas's touch-off script): every probe is two
//! passes (fast search, back off, slow latch), and every positioning move is
//! guarded, stopping with an error if the probe touches something.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::controller::Controller;

/// Probe and tool-setter settings, in mm and mm/min. Defaults are the DMC2's
/// Mach3 values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeSettings {
    /// First, fast search feed.
    pub fast_feed: f64,
    /// Second, slow latch feed.
    pub slow_feed: f64,
    /// Longest search before giving up.
    pub max_distance: f64,
    /// Back-off between the two passes and after the touch.
    pub latch: f64,
    /// Sideways clearance before going down beside an edge.
    pub xy_clearance: f64,
    /// How far below the start height to probe edges.
    pub z_depth: f64,
    /// Expected boss size for boss centre probing.
    pub boss_size: f64,
    /// Stylus ball diameter.
    pub stylus_diameter: f64,
    /// Touch plate thickness for Z surface probing.
    pub plate_thickness: f64,
    /// Set the work zero at what was found.
    pub auto_zero: bool,
    /// Feed for positioning moves.
    pub travel_feed: f64,
    /// How long, in ms, the probe input must read on continuously with the axis at rest before a
    /// touch counts (0: the first reading counts). The board stops on the first sample it sees, so
    /// a noise spike stops it early; with the input off again at rest, rcnc logs the glitch and the
    /// move carries on. The wait is spent standing still: it adds nothing to the reading. rcnc reads
    /// the inputs about every 25 ms, so anything under that means one reading. See `trip`.
    pub trip_confirm_ms: f64,
    /// Glitches one probe move may ride through before it fails as a noisy probe input.
    pub max_glitches: u32,
    pub setter: ToolSetter,
    /// Tool number of the touch probe that the probing cycles load. The spindle won't start with it loaded.
    pub probe_tool: u32,
    /// Every tool number that is a touch probe (`probe_tool` always counts too). With one of them in the
    /// spindle the coolant never comes on and the spindle never starts.
    pub probe_tools: Vec<u32>,
    pub find_stock: FindStockSettings,
    /// What the Calibrate probe wizard measured; nothing until it has run.
    pub calibration: ProbeCalibration,
    /// The two-station vise's fixed centre block, and where Find vise location found it.
    pub vise: ViseSettings,
}

/// How Find vise location touches the vise's fixed centre block (the fixed
/// jaw of both stations), and what it found. The jaws clamp along X, so the
/// block's -X face is the left station's fixed jaw and its +X face the right
/// station's; Find stock (`VISE=`) takes X from the saved faces instead of
/// touching a jaw every time.
///
/// The block's shape, from vise.step: two hardened insert bars (the fixed jaw
/// faces) stand 4 to 5 mm above a web between them and a 1.9 mm ledge on the
/// outside of each face; past the bars' ends the block steps down about 10 mm.
/// So the probe starts over the web, touches it, then the top of a bar, the
/// bars' ends along Y, and the faces just below the bar top, above the ledges.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViseSettings {
    /// Between the two fixed jaw faces (the insert bars' outer faces), X.
    pub gap: f64,
    /// Each insert bar's thickness along X: the bar top is touched half of it
    /// inside a face.
    pub jaw_thickness: f64,
    /// The insert bars' length along Y, between the ends that are touched.
    pub jaw_length: f64,
    /// Touch the bars' Y ends for the vise's Y middle (off: the middle is
    /// where the probe was started).
    pub ends: bool,
    /// Below the bar top to touch the faces and ends: above the ledges.
    pub face_depth: f64,
    /// Each face is touched this far either side of the middle in Y, for its angle.
    pub spread: f64,
    /// Measured gap and length further than this from the above are flagged.
    pub tolerance: f64,
    /// Where the block was found; None until Find vise location has been saved.
    pub location: Option<ViseLocation>,
}

impl Default for ViseSettings {
    fn default() -> Self {
        // From vise.step in the DMC2 rCAD machine: insert bar faces 33.274
        // apart, bars 12.7 thick and 95.5 long (so ±30 stays on them), their
        // tops 4.13 above the web and ledges (about 4.7 on the real vise).
        ViseSettings {
            gap: 33.27,
            jaw_thickness: 12.7,
            jaw_length: 95.5,
            ends: true,
            face_depth: 2.0,
            spread: 30.0,
            tolerance: 1.0,
            location: None,
        }
    }
}

/// The fixed centre block as Find vise location found it, in machine
/// coordinates, which homing repeats to a few µm.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViseLocation {
    /// Machine X of the block's -X face (left station's fixed jaw) and +X face
    /// (right station's), at Y `y`.
    pub faces: [f64; 2],
    /// Machine Y of the block's middle along the jaws.
    pub y: f64,
    /// The faces' lean off the machine Y axis, degrees: X grows by
    /// tan(angle) for every mm of Y (0 for a vise trammed square).
    pub angle: f64,
    /// How far the tool setter's top is above the jaw top (like a Z reference).
    pub setter_above_top: f64,
    /// Measured X between the faces and Y length of the insert bars.
    pub gap: f64,
    pub length: Option<f64>,
    /// How far the bar top is above the web between the bars (the ledges'
    /// height, like the vise's built-in parallels).
    #[serde(default)]
    pub web_below_top: f64,
}

impl ViseLocation {
    /// Machine X of the fixed jaw face a stock lies against at machine Y `y`:
    /// `side` -1 for a jaw on the stock's -X side (the block's +X face, right
    /// station), 1 for one on its +X side (the block's -X face, left station).
    pub fn jaw_x(&self, side: f64, y: f64) -> f64 {
        let face = if side < 0.0 { self.faces[1] } else { self.faces[0] };
        face + (y - self.y) * self.angle.to_radians().tan()
    }
}

/// The touch probe as measured on known references. A probe triggers a
/// little after the ball first touches, so the ball acts smaller than it is,
/// and by a different amount along X and Y; and it triggers on a surface at
/// a slightly different height than on the tool setter it was measured on.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeCalibration {
    /// The ball's effective diameter touching along X and along Y, mm; zero
    /// until calibrated (the nominal stylus diameter is used).
    pub diameter: [f64; 2],
    /// What the diameter was measured on, e.g. "Ø20.000 bore".
    pub diameter_on: String,
    /// Added to every Z touch the probe makes: how far the real surface is
    /// above where the probe, measured on the setter, says it is.
    pub z_offset: f64,
    /// The Z reference the offset was measured on.
    pub z_offset_on: String,
}

impl ProbeSettings {
    /// Tool `t` is a touch probe: no coolant and no spindle with it in.
    pub fn is_probe(&self, t: u32) -> bool {
        t != 0 && (t == self.probe_tool || self.probe_tools.contains(&t))
    }

    /// The ball's effective radius touching along `axis` (0 = X, 1 = Y).
    pub fn ball_radius(&self, axis: usize) -> f64 {
        match self.calibration.diameter.get(axis) {
            Some(d) if *d > 0.0 => d / 2.0,
            _ => self.stylus_diameter / 2.0,
        }
    }
}

/// The tool-table entry a new table gets for the touch probe.
pub fn probe_tool_entry(s: &ProbeSettings) -> gcode::Tool {
    gcode::Tool {
        diameter: s.stylus_diameter,
        description: "Touch probe".into(),
        kind: gcode::ToolKind::Probe,
        ..Default::default()
    }
}

/// How the Find stock wizard probes a block from roughly above its middle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FindStockSettings {
    /// How far off the rough position (and the stock's size) may be: each side
    /// is approached from this far outside where it should be, and searched
    /// for up to twice this far.
    pub clearance: f64,
    /// Longest search down for the top.
    pub z_search: f64,
    /// Height above the top to move sideways at.
    pub z_clearance: f64,
    /// Below the top to touch the sides, unless the job says otherwise.
    pub depth: f64,
    /// Largest difference between the probed and expected X/Y size, unless
    /// the job says otherwise.
    pub tolerance: f64,
}

impl Default for FindStockSettings {
    fn default() -> Self {
        FindStockSettings { clearance: 8.0, z_search: 25.0, z_clearance: 5.0, depth: 3.0, tolerance: 1.0 }
    }
}

/// A fixed tool setter. Touching a tool off on it sets the work Z zero so
/// the tool tip reads the setter top's height on the setter, which is how
/// Jonas's Mach3 "Z- Probing Script" buttons work: Z zero is that far below
/// the setter's top, on the table or on the vise.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolSetter {
    /// Machine X/Y of the setter.
    pub x: f64,
    pub y: f64,
    /// Machine Z to travel at on the way there.
    pub travel_z: f64,
    pub max_distance: f64,
    /// Work Z of the setter's top when `reference` isn't one of `references`.
    pub offset: f64,
    /// Named Z zeros (table, vise) and the setter top's height above each.
    pub references: Vec<ZReference>,
    /// The reference Z zero is set to, by name; tool changes keep it.
    pub reference: String,
    /// Height to retract above the touch.
    pub retract: f64,
    /// The slow touches may differ by at most this (but see `slow_touches`: one outlier among three
    /// or more is dropped, with a warning).
    pub repeat_tolerance: f64,
    /// Slow touches per measurement (at least 2). The reading is their median.
    pub slow_touches: u32,
}

/// A surface Z zero can be set on with the tool setter, and the setter top's
/// height above it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZReference {
    pub name: String,
    pub setter_top: f64,
}

impl ToolSetter {
    /// Work Z of the setter's top: from the reference in use, or `offset`.
    pub fn top(&self) -> f64 {
        self.active().map_or(self.offset, |r| r.setter_top)
    }

    pub fn active(&self) -> Option<&ZReference> {
        self.references.iter().find(|r| r.name == self.reference)
    }
}

impl Default for ProbeSettings {
    fn default() -> Self {
        ProbeSettings {
            fast_feed: 500.0,
            slow_feed: 10.0,
            max_distance: 50.0,
            latch: 1.0,
            xy_clearance: 5.0,
            z_depth: 5.0,
            boss_size: 90.0,
            stylus_diameter: 2.0,
            plate_thickness: 0.0,
            auto_zero: true,
            travel_feed: 3000.0,
            trip_confirm_ms: crate::trip::DEFAULT_CONFIRM_MS,
            max_glitches: crate::trip::DEFAULT_MAX_GLITCHES,
            setter: ToolSetter::default(),
            probe_tool: 99,
            probe_tools: vec![99],
            find_stock: FindStockSettings::default(),
            calibration: ProbeCalibration::default(),
            vise: ViseSettings::default(),
        }
    }
}

impl Default for ToolSetter {
    fn default() -> Self {
        // From Jonas's Mach3 screen set (PA Interface_v05.set, "Z- Probing
        // Script"): G53 X-5 Y289, search 100, retract 10. Its two buttons set
        // Z zero on the table, CalibratedOffset 18.96 + 49.99 - 5.145 = 63.805
        // below the setter top, or on the vise, 23.195 higher (40.610). A third
        // script, macros/DMC2/HiddenScript.m1s, makes the same move with
        // CalibratedOffset 0.0 + 13.860 - 0.55 = 13.31: kept as "Other".
        ToolSetter {
            x: -5.0,
            y: 289.0,
            travel_z: 0.0,
            max_distance: 100.0,
            offset: 18.96 + 49.99 - 5.145,
            references: vec![
                ZReference { name: "Table".into(), setter_top: 18.96 + 49.99 - 5.145 },
                ZReference { name: "Vise".into(), setter_top: 18.96 + 49.99 - 5.145 - 23.195 },
                ZReference { name: "Other (13.31)".into(), setter_top: 13.860 - 0.55 },
            ],
            reference: "Table".into(),
            retract: 10.0,
            repeat_tolerance: 0.02,
            slow_touches: DEFAULT_SLOW_TOUCHES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeJob {
    /// Touch the current tool off on the tool setter, keeping the Z reference in use.
    ToolTouchOff,
    /// Touch the current tool off on the tool setter and set Z zero on the
    /// setter's reference with this index (table, vise).
    SetZ(usize),
    /// Touch the collet nut with an empty collet in it on the tool setter: the zero every tool's stick-out
    /// is measured from. Doesn't change Z zero.
    EmptyCollet,
    /// Probe down to the surface (or touch plate) below.
    ZSurface,
    /// Probe an edge by moving along `axis` (0 = X, 1 = Y) in the given direction.
    Edge { axis: usize, positive: bool },
    /// Outside corner, starting diagonally off it at probing clearance:
    /// an X edge, then a Y edge, probing in these directions.
    Corner { x_positive: bool, y_positive: bool },
    /// Centre of a bore, starting inside it at probing height.
    BoreCentre,
    /// Centre of a boss, starting above its middle.
    BossCentre,
}

impl ProbeJob {
    pub fn name(&self) -> String {
        let dir = |p: bool| if p { "+" } else { "-" };
        match self {
            ProbeJob::ToolTouchOff => "Tool touch-off".into(),
            ProbeJob::SetZ(i) => format!("Set Z on reference {}", i + 1),
            ProbeJob::EmptyCollet => "Empty collet touch".into(),
            ProbeJob::ZSurface => "Z surface".into(),
            ProbeJob::Edge { axis, positive } => format!("{}{} edge", ["X", "Y"][*axis], dir(*positive)),
            ProbeJob::Corner { x_positive, y_positive } => {
                format!("X{} Y{} corner", dir(*x_positive), dir(*y_positive))
            }
            ProbeJob::BoreCentre => "Bore centre".into(),
            ProbeJob::BossCentre => "Boss centre".into(),
        }
    }
}

/// Runs after earlier steps, with the touches recorded so far, and returns more steps.
pub(crate) type Then = Box<dyn FnOnce(&mut Controller, &[f64]) -> Result<Vec<Step>, String> + Send>;

pub(crate) enum Step {
    /// Move one axis to a machine position. Guarded moves stop with an error if the probe touches.
    MoveTo { axis: usize, to: f64, feed: f64, guarded: bool },
    /// Move one axis by a distance from wherever it is when the step starts.
    MoveBy { axis: usize, by: f64, feed: f64, guarded: bool },
    /// Probe along one axis; an error if nothing is touched. `record` keeps the touch position.
    Probe { axis: usize, by: f64, feed: f64, record: bool },
    /// Probe along one axis where touching nothing is an answer too: records the touch position, or
    /// NaN if the move ended without one (the tool rack's "is the spindle empty" check).
    Seek { axis: usize, by: f64, feed: f64 },
    /// Move one axis to a machine position at exactly `feed`: not stopped by the probe input and not
    /// slowed by the feed override (the tool rack's moves that follow a turning thread).
    FeedTo { axis: usize, to: f64, feed: f64 },
    Then(Then),
    /// Wait this many seconds (spindle spin-up/down).
    Wait(f64),
    /// Wait for the operator (Cycle Start, or a tool change's Continue).
    Operator,
}

pub(crate) struct Routine {
    pub name: String,
    pub steps: VecDeque<Step>,
    /// Machine positions of the recorded touches, in order.
    pub hits: Vec<f64>,
}

/// Two-pass probe as in the verser macros' ProbeAxis: search, back off,
/// latch slowly, back off. Records one touch.
pub(crate) fn touch(s: &ProbeSettings, axis: usize, positive: bool, distance: f64) -> Vec<Step> {
    let dir = if positive { 1.0 } else { -1.0 };
    vec![
        Step::Probe { axis, by: dir * distance, feed: s.fast_feed, record: false },
        Step::MoveBy { axis, by: -dir * s.latch, feed: s.fast_feed, guarded: false },
        Step::Probe { axis, by: dir * 2.0 * s.latch, feed: s.slow_feed, record: true },
        Step::MoveBy { axis, by: -dir * s.latch, feed: s.fast_feed, guarded: false },
    ]
}

/// Slow touches on the setter per measurement unless set otherwise.
pub const DEFAULT_SLOW_TOUCHES: u32 = 3;

/// Go to the tool setter and measure the tool: a fast search, then
/// `slow_touches` slow touches with a back-off after each. Records those.
pub(crate) fn setter_steps(s: &ProbeSettings) -> Vec<Step> {
    let mut steps = setter_approach(s);
    steps.push(setter_fast(s));
    steps.push(setter_back_off(s));
    steps.extend(setter_slow(s));
    steps
}

/// Over the tool setter at its travel height.
pub(crate) fn setter_approach(s: &ProbeSettings) -> Vec<Step> {
    let t = &s.setter;
    vec![guarded_to(s, 2, t.travel_z), guarded_to(s, 0, t.x), guarded_to(s, 1, t.y)]
}

/// The fast search down onto the setter (not recorded).
pub(crate) fn setter_fast(s: &ProbeSettings) -> Step {
    Step::Probe { axis: 2, by: -s.setter.max_distance, feed: s.fast_feed, record: false }
}

/// Lift the latch distance off the setter.
pub(crate) fn setter_back_off(s: &ProbeSettings) -> Step {
    Step::MoveBy { axis: 2, by: s.latch, feed: s.fast_feed, guarded: false }
}

impl ToolSetter {
    /// Slow touches per measurement, at least 2 (an older file's 0 or 1 still means 2).
    pub fn touches(&self) -> usize {
        self.slow_touches.clamp(2, 9) as usize
    }
}

/// After the fast search and its back-off: the slow touches, each backed off after (all recorded).
pub(crate) fn setter_slow(s: &ProbeSettings) -> Vec<Step> {
    let mut steps = Vec::new();
    for _ in 0..s.setter.touches() {
        steps.push(Step::Probe { axis: 2, by: -2.0 * s.latch, feed: s.slow_feed, record: true });
        steps.push(Step::MoveBy { axis: 2, by: s.latch, feed: s.fast_feed, guarded: false });
    }
    steps
}

/// What a set of slow touches came to.
#[derive(Debug, Clone, PartialEq)]
pub struct SlowReading {
    /// The reading to use: the median of the touches kept.
    pub value: f64,
    /// The touch left out as an outlier, by index, if one was.
    pub dropped: Option<usize>,
    /// Largest minus smallest of all the touches.
    pub spread: f64,
}

fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

fn spread(v: &[f64]) -> f64 {
    let (lo, hi) = v.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &x| (lo.min(x), hi.max(x)));
    hi - lo
}

/// The slow touches' reading. All within `tolerance` of each other: their
/// median. Otherwise, with three or more touches, if exactly one touch is an
/// outlier (more than `tolerance` from every other touch, and the others all
/// within `tolerance` of each other), the median of the others, noting the
/// outlier: one false early trip from noise shouldn't stop a tool change. Anything else is an error: the touches can't be trusted. With two
/// touches this is the plain check: within the tolerance, their average.
pub fn slow_reading(hits: &[f64], tolerance: f64) -> Result<SlowReading, String> {
    if hits.len() < 2 {
        return Err("too few slow touches".into());
    }
    let limit = tolerance + 1e-9;
    let all = spread(hits);
    if all <= limit {
        return Ok(SlowReading { value: median(hits), dropped: None, spread: all });
    }
    if hits.len() >= 3 {
        // the one touch furthest from the median is the only candidate
        let m = median(hits);
        let (worst, _) = hits.iter().enumerate().fold((0, -1.0), |(bi, bd), (i, &x)| if (x - m).abs() > bd { (i, (x - m).abs()) } else { (bi, bd) });
        let rest: Vec<f64> = hits.iter().enumerate().filter(|&(i, _)| i != worst).map(|(_, &x)| x).collect();
        // an outlier agrees with none of the others, and they all agree with each other
        let alone = rest.iter().all(|x| (x - hits[worst]).abs() > limit);
        if alone && spread(&rest) <= limit {
            return Ok(SlowReading { value: median(&rest), dropped: Some(worst), spread: all });
        }
    }
    Err(format!("Tool length readings differ by {} mm (limit {} mm)", fmt(all), fmt(tolerance)))
}

/// The tool's touch on the setter from the last `slow_touches` readings, or why they can't be
/// trusted. Logs every reading, and a warning when one was dropped as an outlier.
pub(crate) fn setter_reading(c: &mut Controller, s: &ProbeSettings, hits: &[f64]) -> Result<f64, String> {
    let n = s.setter.touches();
    if hits.len() < n {
        return Err(format!("the tool setter wasn't touched {n} times"));
    }
    let hits = &hits[hits.len() - n..];
    let list = hits.iter().map(|h| format!("{h:.4}")).collect::<Vec<_>>().join(", ");
    match slow_reading(hits, s.setter.repeat_tolerance) {
        Ok(r) => {
            c.info(format!("Setter touches at Z {list}: spread {:.4} mm, using Z{:.4}", r.spread, r.value));
            if let Some(i) = r.dropped {
                c.info(format!(
                    "Warning: setter touch {} of {n} (Z{:.4}) is an outlier, {:.4} mm off the others; left out. \
                     Electrical noise on the probe input or a chip on the setter?",
                    i + 1,
                    hits[i],
                    (hits[i] - r.value).abs()
                ));
            }
            Ok(r.value)
        }
        Err(e) => {
            c.info(format!("Setter touches at Z {list}: they disagree"));
            Err(format!(
                "{e}. Check that the setter is clean, the tool is tight in the collet and nothing is loose."
            ))
        }
    }
}

/// Set work Z from a touch on the setter at machine Z `hit`, then retract.
pub(crate) fn touch_off(c: &mut Controller, s: &ProbeSettings, hit: f64) -> Vec<Step> {
    let t = &s.setter;
    // the active work offset's own reference if a program named one for it, else the setter's
    let (name, top) = c.offset_reference().unwrap_or((t.active().map(|r| r.name.clone()), t.top()));
    // the tool's length wear goes into each Z zero it sets
    c.forget_z_wear();
    c.setter_zero(hit, top);
    c.tool_measured = true;
    c.setter_hit = Some(hit);
    let others = c.zero_other_offsets(hit);
    let on = name.map(|n| format!(" on the {}", n.to_lowercase())).unwrap_or_default();
    let also = if others.is_empty() { String::new() } else { format!(" (also {})", others.iter().map(|g| format!("G{g}")).collect::<Vec<_>>().join(", ")) };
    let wear = c.z_wear_set().filter(|(_, w)| *w != 0.0).map(|(t, w)| format!(", T{t} length wear {w:+.3} mm applied")).unwrap_or_default();
    c.report(format!("Tool touched off: Z zero set{on}{also}, setter top at Z{}{wear}", fmt(top)));
    // Retract, but no higher than the travel height.
    let to = (hit + t.retract).min(t.travel_z.max(hit));
    vec![Step::MoveTo { axis: 2, to, feed: s.travel_feed, guarded: false }]
}

fn guarded_by(s: &ProbeSettings, axis: usize, by: f64) -> Step {
    Step::MoveBy { axis, by, feed: s.travel_feed, guarded: true }
}

pub(crate) fn guarded_to(s: &ProbeSettings, axis: usize, to: f64) -> Step {
    Step::MoveTo { axis, to, feed: s.travel_feed, guarded: true }
}

fn then(f: impl FnOnce(&mut Controller, &[f64]) -> Result<Vec<Step>, String> + Send + 'static) -> Step {
    Step::Then(Box::new(f))
}

pub(crate) fn fmt(v: f64) -> String {
    format!("{v:.3}")
}

/// Steps for one edge, ending back at the start height with the stylus over the edge.
/// The touch is recorded as the stylus centre; the edge is half a stylus further on.
fn edge_steps(s: &ProbeSettings, axis: usize, positive: bool) -> Vec<Step> {
    let dir = if positive { 1.0 } else { -1.0 };
    let mut steps = vec![guarded_by(s, axis, -dir * s.xy_clearance), guarded_by(s, 2, -s.z_depth)];
    steps.extend(touch(s, axis, positive, s.max_distance));
    steps.push(guarded_by(s, 2, s.z_depth));
    steps
}

pub(crate) fn build(job: ProbeJob, s: &ProbeSettings, start: [f64; 6]) -> Routine {
    let mut name = job.name();
    let mut steps: Vec<Step> = Vec::new();
    // the ball's effective radius along X and Y (calibrated, or the nominal ball)
    let (rx, ry) = (s.ball_radius(0), s.ball_radius(1));
    let auto = s.auto_zero;
    match job {
        ProbeJob::ToolTouchOff => {
            steps.extend(setter_steps(s));
            let s2 = s.clone();
            steps.push(then(move |c, hits| { let hit = setter_reading(c, &s2, hits)?; Ok(touch_off(c, &s2, hit)) }));
        }
        ProbeJob::SetZ(i) => {
            if let Some(r) = s.setter.references.get(i) {
                name = format!("Set Z: {}", r.name.to_lowercase());
            }
            steps.extend(setter_steps(s));
            let s2 = s.clone();
            steps.push(then(move |c, hits| {
                let hit = setter_reading(c, &s2, hits)?;
                let r = s2.setter.references.get(i).ok_or("that Z reference no longer exists")?;
                // Tool changes from now on keep Z zero on this surface.
                let s = c.use_z_reference(&r.name);
                Ok(touch_off(c, &s, hit))
            }));
        }
        ProbeJob::EmptyCollet => {
            steps.extend(setter_approach(s));
            let s2 = s.clone();
            steps.push(then(move |c, _| {
                // The setter's search distance is sized for tool tips; the empty collet sits up to the
                // longest tool's stick-out lower than those.
                let by = -(s2.setter.max_distance + c.longest_stickout() + 10.0);
                let mut steps = vec![Step::Probe { axis: 2, by, feed: s2.fast_feed, record: false }, setter_back_off(&s2)];
                steps.extend(setter_slow(&s2));
                Ok(steps)
            }));
            let s2 = s.clone();
            steps.push(then(move |c, hits| {
                let hit = setter_reading(c, &s2, hits)?;
                // (the slow touches end backed off the setter, so a refusal leaves it clear too)
                c.calibrate_empty_touch(hit)?;
                Ok(vec![Step::MoveTo { axis: 2, to: s2.setter.travel_z.max(hit), feed: s2.travel_feed, guarded: false }])
            }));
        }
        ProbeJob::ZSurface => {
            steps.extend(touch(s, 2, false, s.max_distance));
            let (plate, z0) = (s.plate_thickness, start[2]);
            let feed = s.travel_feed;
            steps.push(then(move |c, hits| {
                let hit = hits[0] + c.probe_z_offset();
                if auto {
                    c.set_work_axis(2, hit, plate);
                }
                c.report(format!("Z surface at machine Z{}", fmt(hit - plate)));
                Ok(vec![Step::MoveTo { axis: 2, to: z0, feed, guarded: true }])
            }));
        }
        ProbeJob::Edge { axis, positive } => {
            steps.extend(edge_steps(s, axis, positive));
            let feed = s.travel_feed;
            let r = s.ball_radius(axis);
            steps.push(then(move |c, hits| {
                let edge = hits[0] + if positive { r } else { -r } + c.ball_offset(axis);
                if auto {
                    c.set_work_axis(axis, edge, 0.0);
                }
                c.report(format!("{} edge at machine {}", ["X", "Y"][axis], fmt(edge)));
                Ok(vec![Step::MoveTo { axis, to: edge, feed, guarded: true }])
            }));
        }
        ProbeJob::Corner { x_positive, y_positive } => {
            // Start diagonally off the corner. Step along the Y face to probe X,
            // back to the start, then along the X face to probe Y.
            let along = 2.0 * s.xy_clearance;
            let (dx, dy) = (if x_positive { 1.0 } else { -1.0 }, if y_positive { 1.0 } else { -1.0 });
            steps.push(guarded_by(s, 1, dy * along));
            steps.extend(edge_steps(s, 0, x_positive));
            steps.push(guarded_to(s, 0, start[0]));
            steps.push(guarded_to(s, 1, start[1]));
            steps.push(guarded_by(s, 0, dx * along));
            steps.extend(edge_steps(s, 1, y_positive));
            steps.push(guarded_to(s, 1, start[1]));
            steps.push(guarded_to(s, 0, start[0]));
            let feed = s.travel_feed;
            steps.push(then(move |c, hits| {
                let x = hits[0] + if x_positive { rx } else { -rx } + c.ball_offset(0);
                let y = hits[1] + if y_positive { ry } else { -ry } + c.ball_offset(1);
                if auto {
                    c.set_work_axis(0, x, 0.0);
                    c.set_work_axis(1, y, 0.0);
                }
                c.report(format!("Corner at machine X{} Y{}", fmt(x), fmt(y)));
                Ok(vec![
                    Step::MoveTo { axis: 0, to: x, feed, guarded: true },
                    Step::MoveTo { axis: 1, to: y, feed, guarded: true },
                ])
            }));
        }
        ProbeJob::BoreCentre => {
            // Touch X+ and X-, centre in X, then Y+ and Y- from there.
            let feed = s.travel_feed;
            let s2 = s.clone();
            steps.extend(touch(s, 0, true, s.max_distance));
            steps.push(guarded_to(s, 0, start[0]));
            steps.extend(touch(s, 0, false, s.max_distance));
            steps.push(then(move |_, hits| {
                let xc = (hits[0] + hits[1]) / 2.0;
                let mut more = vec![Step::MoveTo { axis: 0, to: xc, feed, guarded: true }];
                more.extend(touch(&s2, 1, true, s2.max_distance));
                more.push(Step::MoveTo { axis: 1, to: start[1], feed, guarded: true });
                more.extend(touch(&s2, 1, false, s2.max_distance));
                Ok(more)
            }));
            steps.push(then(move |c, hits| {
                let xc = (hits[0] + hits[1]) / 2.0 + c.ball_offset(0);
                let yc = (hits[2] + hits[3]) / 2.0 + c.ball_offset(1);
                let dx = hits[0] - hits[1] + 2.0 * rx;
                let dy = hits[2] - hits[3] + 2.0 * ry;
                if auto {
                    c.set_work_axis(0, xc, 0.0);
                    c.set_work_axis(1, yc, 0.0);
                }
                c.report(format!(
                    "Bore centre at machine X{} Y{}, diameter {} (X {} / Y {})",
                    fmt(xc), fmt(yc), fmt((dx + dy) / 2.0), fmt(dx), fmt(dy)
                ));
                Ok(vec![Step::MoveTo { axis: 1, to: yc, feed, guarded: true }])
            }));
        }
        ProbeJob::BossCentre => {
            let out = s.boss_size / 2.0 + s.xy_clearance + s.stylus_diameter / 2.0;
            let feed = s.travel_feed;
            for axis in 0..2 {
                for positive in [true, false] {
                    // From above the middle: out past the side, down, probe inward, up, back.
                    let dir = if positive { 1.0 } else { -1.0 };
                    steps.push(guarded_to(s, axis, start[axis] - dir * out));
                    steps.push(guarded_by(s, 2, -s.z_depth));
                    steps.extend(touch(s, axis, positive, out));
                    steps.push(guarded_to(s, 2, start[2]));
                    steps.push(guarded_to(s, axis, start[axis]));
                }
            }
            steps.push(then(move |c, hits| {
                let xc = (hits[0] + hits[1]) / 2.0 + c.ball_offset(0);
                let yc = (hits[2] + hits[3]) / 2.0 + c.ball_offset(1);
                let dx = hits[1] - hits[0] - 2.0 * rx;
                let dy = hits[3] - hits[2] - 2.0 * ry;
                if auto {
                    c.set_work_axis(0, xc, 0.0);
                    c.set_work_axis(1, yc, 0.0);
                }
                c.report(format!(
                    "Boss centre at machine X{} Y{}, size X {} Y {}",
                    fmt(xc), fmt(yc), fmt(dx), fmt(dy)
                ));
                Ok(vec![
                    Step::MoveTo { axis: 0, to: xc, feed, guarded: true },
                    Step::MoveTo { axis: 1, to: yc, feed, guarded: true },
                ])
            }));
        }
    }
    Routine { name, steps: steps.into(), hits: Vec::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(hits: &[f64]) -> SlowReading {
        slow_reading(hits, 0.02).unwrap_or_else(|e| panic!("{hits:?}: {e}"))
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn three_touches_that_agree_give_their_median() {
        let r = ok(&[30.010, 30.000, 30.020]);
        assert!(near(r.value, 30.010) && r.dropped.is_none() && near(r.spread, 0.020), "{r:?}");
        // the median, not the mean: 30.000, 30.001, 30.019 -> 30.001
        assert!(near(ok(&[30.019, 30.000, 30.001]).value, 30.001));
    }

    #[test]
    fn one_outlier_is_dropped_and_the_rest_used() {
        // high or low, first, middle or last: the two that agree are used, their average
        for (hits, out) in [([30.095, 30.000, 30.001], 0), ([30.000, 29.950, 30.001], 1), ([30.000, 30.001, 30.060], 2)] {
            let r = ok(&hits);
            assert_eq!(r.dropped, Some(out), "{hits:?}");
            assert!(near(r.value, 30.0005), "{hits:?}: {r:?}");
        }
        // five touches, one off: the median of the other four
        let r = ok(&[30.000, 30.010, 30.200, 30.004, 30.006]);
        assert_eq!(r.dropped, Some(2));
        assert!(near(r.value, 30.005), "{r:?}");
    }

    #[test]
    fn touches_that_scatter_fail() {
        // no two agree
        let e = slow_reading(&[30.000, 30.050, 30.100], 0.02).unwrap_err();
        assert!(e.contains("differ by 0.100 mm (limit 0.020 mm)"), "{e}");
        // two outliers out of five
        assert!(slow_reading(&[30.0, 30.0, 30.0, 30.1, 29.9], 0.02).is_err());
        // two agree, but the third sits between them and the outside of the limit both ways
        assert!(slow_reading(&[30.000, 30.015, 30.030], 0.02).is_err());
    }

    #[test]
    fn two_touches_are_the_plain_check() {
        let r = ok(&[30.000, 30.010]);
        assert!(near(r.value, 30.005) && r.dropped.is_none());
        let e = slow_reading(&[30.000, 30.095], 0.02).unwrap_err();
        assert!(e.contains("differ by 0.095 mm"), "{e}");
        assert!(slow_reading(&[30.0], 0.02).is_err());
    }

    #[test]
    fn the_touch_count_is_at_least_two() {
        let mut t = ToolSetter::default();
        assert_eq!(t.touches(), 3);
        t.slow_touches = 0;
        assert_eq!(t.touches(), 2);
        t.slow_touches = 1;
        assert_eq!(t.touches(), 2);
        let s = ProbeSettings { setter: ToolSetter { slow_touches: 4, ..Default::default() }, ..Default::default() };
        assert_eq!(setter_slow(&s).iter().filter(|st| matches!(st, Step::Probe { record: true, .. })).count(), 4);
    }

    #[test]
    fn settings_saved_before_the_filter_load_with_its_defaults() {
        // a machine.json probing block from before these settings existed
        let old = r#"{"fast_feed": 400.0, "slow_feed": 10.0, "latch": 1.0, "setter": {"x": -5.0, "repeat_tolerance": 0.02}}"#;
        let s: ProbeSettings = serde_json::from_str(old).unwrap();
        assert_eq!(s.fast_feed, 400.0);
        assert_eq!(s.trip_confirm_ms, crate::trip::DEFAULT_CONFIRM_MS);
        assert_eq!(s.max_glitches, crate::trip::DEFAULT_MAX_GLITCHES);
        assert_eq!(s.setter.slow_touches, DEFAULT_SLOW_TOUCHES);
        assert_eq!(s.setter.x, -5.0);
    }
}
