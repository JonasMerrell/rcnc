//! The interpreter: turns parsed blocks into machine operations in machine
//! coordinates (mm and degrees), keeping modal state, offsets, tools and
//! subprogram calls the way Mach3 does.

use std::collections::{BTreeMap, HashMap};

use crate::comp::Comp;

use crate::params::{num, Params};
use crate::parse::{parse_line, Block};

/// Positions for X Y Z A B C. Linear axes in mm, rotary axes in degrees.
pub type Axes = [f64; 6];

pub const AXIS_LETTERS: [char; 6] = ['X', 'Y', 'Z', 'A', 'B', 'C'];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    XY,
    ZX,
    YZ,
}

impl Plane {
    /// The two in-plane axis indexes and the normal axis index.
    pub fn axes(self) -> (usize, usize, usize) {
        match self {
            Plane::XY => (0, 1, 2),
            Plane::ZX => (2, 0, 1),
            Plane::YZ => (1, 2, 0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Units {
    Mm,
    Inch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spindle {
    Off,
    Cw,
    Ccw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionMode {
    Rapid,
    Linear,
    ArcCw,
    ArcCcw,
    Probe,
    /// Canned cycle, code*10 (810 = G81).
    Canned(u32),
    Off,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Tool {
    pub length: f64,
    pub diameter: f64,
    pub description: String,
    /// Cutter shape, for the picture shown at a tool change.
    pub kind: ToolKind,
    /// Cutting length, 0 if not known.
    pub flute_length: f64,
    /// How far the tool sticks out of the collet, 0 if not known.
    pub stickout: f64,
    /// Photo shown at a tool change in place of the drawing, if set.
    pub image: String,
    /// Flutes (teeth), 0 if not known: the tooth-passing tone a microphone hears.
    pub flutes: u32,
    /// The tool's first bending mode from a tap test at this stick-out (0: not measured): frequency, Hz,
    /// and damping ratio, for rCAD's chatter model.
    pub mode_hz: f64,
    pub mode_zeta: f64,
    /// Length (Z) wear, mm, on top of the measured length; `+` lifts the tool (it cuts higher), `−` lowers it.
    /// Kept when the tool is measured again. Applied by G43 (length + wear) and by rcnc's setter touch-off,
    /// which sets work Z as if the tool were this much longer. Within ±[`Tool::WEAR_LIMIT`].
    pub length_wear: f64,
    /// Diameter wear, mm (`+`: the cutter cuts bigger than its nominal diameter). Applied only by a wear-only
    /// G41/G42 (`(RCNC COMP WEAR)`, on a tool-centre path), as `diameter_wear / 2`. Within ±[`Tool::WEAR_LIMIT`].
    pub diameter_wear: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolKind {
    /// Guess from the description.
    #[default]
    Auto,
    Flat,
    Ball,
    Bull,
    Chamfer,
    Drill,
    /// A touch probe: `diameter` is the stylus ball.
    Probe,
}

impl ToolKind {
    pub const ALL: [ToolKind; 7] = [
        ToolKind::Auto,
        ToolKind::Flat,
        ToolKind::Ball,
        ToolKind::Bull,
        ToolKind::Chamfer,
        ToolKind::Drill,
        ToolKind::Probe,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ToolKind::Auto => "From description",
            ToolKind::Flat => "Flat end mill",
            ToolKind::Ball => "Ball end mill",
            ToolKind::Bull => "Bull nose",
            ToolKind::Chamfer => "Chamfer / V-bit",
            ToolKind::Drill => "Drill",
            ToolKind::Probe => "Touch probe",
        }
    }
}

impl Tool {
    /// The largest wear (length or diameter) accepted, mm: anything bigger is a mistake or a new tool.
    pub const WEAR_LIMIT: f64 = 1.0;

    /// The length G43 applies: the measured length plus its wear.
    pub fn effective_length(&self) -> f64 {
        self.length + self.length_wear
    }

    /// `wear` if it's a sane wear value (finite, within ±[`Tool::WEAR_LIMIT`]), rounded to 0.1 µm.
    pub fn check_wear(wear: f64) -> Result<f64, String> {
        if !wear.is_finite() || wear.abs() > Self::WEAR_LIMIT + 1e-9 {
            return Err(format!("wear {wear} mm is outside ±{} mm", Self::WEAR_LIMIT));
        }
        let w = (wear * 1e4).round() / 1e4;
        Ok(if w == 0.0 { 0.0 } else { w })
    }

    /// The tool's shape, guessed from its description when not set.
    pub fn shape(&self) -> ToolKind {
        if self.kind != ToolKind::Auto {
            return self.kind;
        }
        let d = self.description.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| d.contains(w));
        if has(&["probe"]) {
            ToolKind::Probe
        } else if has(&["ball"]) {
            ToolKind::Ball
        } else if has(&["bull", "corner rad", "radius"]) {
            ToolKind::Bull
        } else if has(&["chamfer", "v-bit", "vbit", "v bit", "engrav", "spot", "countersink"]) {
            ToolKind::Chamfer
        } else if has(&["drill"]) {
            ToolKind::Drill
        } else {
            ToolKind::Flat
        }
    }
}

/// One machine operation. All positions are machine coordinates.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Rapid {
        to: Axes,
    },
    /// Feed in mm/min.
    Linear {
        to: Axes,
        feed: f64,
    },
    Arc {
        to: Axes,
        /// Arc centre in machine coordinates (only the plane axes matter).
        center: Axes,
        plane: Plane,
        clockwise: bool,
        /// Extra full turns (the P word).
        turns: u32,
        feed: f64,
    },
    /// Probe (G31 / G38.2) towards `to`, stopping when the probe trips.
    Probe {
        to: Axes,
        feed: f64,
    },
    Dwell {
        seconds: f64,
    },
    Spindle {
        state: Spindle,
        rpm: f64,
    },
    Coolant {
        flood: bool,
        mist: bool,
    },
    ToolChange {
        tool: u32,
    },
    /// M0 (or M1 when `optional`).
    Pause {
        optional: bool,
    },
    /// M-code not built in, to be served by a macro.
    UserMCode {
        code: u32,
        p: Option<f64>,
        q: Option<f64>,
    },
    Message(String),
    /// Find the stock with the touch probe before carrying on (an `(RCNC FIND_STOCK ...)` comment).
    FindStock(StockRequest),
    /// Touch a surface at a point and set work Z from it (an `(RCNC PROBE_Z ...)` comment).
    ProbeZ(ZRequest),
    /// Find two bores and set work X/Y from them (an `(RCNC FIND_BORES ...)` comment).
    FindBores(BoresRequest),
    /// Zero every tool measured from now on on this setter reference (an
    /// `(RCNC Z_REFERENCE Vise)` comment): the job's Z0 is that surface.
    ZReference(String),
    /// Wash the vise and table down with the flood coolant (an `(RCNC WASH_DOWN)` comment,
    /// optionally `PASSES=n`): the spindle stops, coolant sweeps the area set up in rcnc, then the
    /// program carries on from where it was, spindle and coolant as they were.
    WashDown { passes: Option<u32> },
    /// G64 (`blend`: constant velocity, corners rounded within the planner's
    /// junction deviation) or G61 / G61.1 (exact stop at the end of every move).
    PathMode { blend: bool },
    ProgramEnd,
}

/// What a job asks the Find stock wizard to look for, from a comment like
/// `(RCNC FIND_STOCK SIZE=39,20,77 AT=0,0,0 TOL=1 DEPTH=3)`: the stock's X, Y
/// and Z size, the work coordinates its top centre should read, how far the
/// probed size may differ from the expected one, and how far below the top
/// to touch the sides. Always millimetres.
/// The probing cycles between a tool change and the next (see [`Interpreter::probe_segment`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeSegment {
    pub find_stock: bool,
    /// A Find stock takes X from the saved vise location (`VISE=`).
    pub vise: bool,
    pub find_bores: bool,
    pub probe_z: bool,
    /// Lines (0-based) of M0 stops, just after a `(MSG,...)` about the bores, before a Find bores.
    pub bore_stops: Vec<usize>,
}

impl ProbeSegment {
    pub fn probes(&self) -> bool {
        self.find_stock || self.find_bores || self.probe_z
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StockRequest {
    pub size: [f64; 3],
    pub top_centre: [f64; 3],
    pub tolerance: Option<f64>,
    pub depth: Option<f64>,
    /// `KEEPZ=1`: set only X/Y; Z comes from the tool measurements (a Z
    /// reference), and the top is only checked against `top_centre`.
    pub keep_z: bool,
    /// `JAWX=-1` (or 1): X comes from the fixed vise jaw on that side of the
    /// stock, touched beside the stock at work Z `JAWZ` (between the parallels
    /// and the jaw's top): the stock's face against it is X `AT - SIZE/2`.
    pub jaw: Option<(f64, f64)>,
    /// `JAWAT=x` (with `JAWX` or `VISE`): work X of the face that lies against the fixed
    /// jaw when it isn't the stock's own `AT - SIZE/2` face, e.g. a wall an
    /// earlier setup machined, gripped below a wider raw band the sides are
    /// touched on.
    pub jaw_at: Option<f64>,
    /// `VISE=-1` (or 1): like `JAWX`, the stock lies against the fixed jaw on
    /// that side of it, but the jaw's X comes from the saved Find vise
    /// location instead of a touch; the stock's face is checked against it.
    pub vise: Option<f64>,
    /// `XFACE=-1` (or 1): X comes from the stock's own face on that side alone, which is X
    /// `AT + side * SIZE/2`; the other X face is not touched and the X size is not checked (a
    /// plate bolted down with one end at the edge of the table or of the travel). Y is found
    /// from both faces as usual.
    pub x_face: Option<f64>,
    /// `CLEAR=mm`: cross the stock at least this far above its top (bolts or clamps stand on it),
    /// when that is more than the Find stock setting "Above the top".
    pub clear: Option<f64>,
}

/// The comment on a G41/G42 line that makes it wear-only: `G41 D3 (RCNC COMP WEAR)`. The path is already
/// the tool centre; the comp offsets it by the tool's `diameter_wear / 2` only.
pub const COMP_WEAR: &str = "RCNC COMP WEAR";

fn is_comp_wear(comment: &str) -> bool {
    comment.trim().trim_end_matches(')').trim().eq_ignore_ascii_case(COMP_WEAR)
}

/// The reference named in an `(RCNC Z_REFERENCE <name>)` comment.
fn z_reference(comment: &str) -> Option<Result<String, String>> {
    const KEYWORD: &str = "RCNC Z_REFERENCE";
    let rest = comment.trim();
    if rest.len() < KEYWORD.len() || !rest[..KEYWORD.len()].eq_ignore_ascii_case(KEYWORD) {
        return None;
    }
    let name = rest[KEYWORD.len()..].trim();
    Some(if name.is_empty() { Err("Z_REFERENCE needs a reference name, e.g. Vise".into()) } else { Ok(name.to_string()) })
}

/// `(RCNC WASH_DOWN)` or `(RCNC WASH_DOWN PASSES=3)`.
fn wash_down(comment: &str) -> Option<Result<Option<u32>, String>> {
    const KEYWORD: &str = "RCNC WASH_DOWN";
    let rest = comment.trim();
    if rest.len() < KEYWORD.len() || !rest[..KEYWORD.len()].eq_ignore_ascii_case(KEYWORD) {
        return None;
    }
    let mut passes = None;
    for word in rest[KEYWORD.len()..].split_whitespace() {
        let Some((k, v)) = word.split_once('=') else {
            return Some(Err(format!("WASH_DOWN: expected KEY=VALUE, got '{word}'")));
        };
        if !k.eq_ignore_ascii_case("PASSES") {
            return Some(Err(format!("WASH_DOWN: unknown setting {k}")));
        }
        match v.trim().parse::<u32>() {
            Ok(n) if (1..=20).contains(&n) => passes = Some(n),
            _ => return Some(Err(format!("WASH_DOWN: PASSES takes a whole number from 1 to 20, got '{v}'"))),
        }
    }
    Some(Ok(passes))
}

/// `(RCNC PROBE_Z AT=x,y Z=z SEARCH=mm)`: with the touch probe loaded, go
/// over work X/Y `AT`, probe down (up to `SEARCH` past where `Z` should be)
/// and set work Z so that surface reads `Z`, e.g. a parallel the part sits
/// on, for an exact thickness. Millimetres, work coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct ZRequest {
    pub at: [f64; 2],
    pub z: f64,
    pub search: Option<f64>,
}

/// `(RCNC FIND_BORES A=x,y B=x,y D=8 TOP=z DEPTH=3 TOL=0.1 ROT=0.2)`: with the
/// touch probe loaded, find the middles of two bores of diameter `D` that
/// should be at work X/Y `A` and `B` (their top at work Z `TOP`, touched `DEPTH`
/// below it), check their spacing (within `TOL` mm) and the part's turn (within
/// `ROT` degrees), and set work X/Y so the pair's middle is where it should be.
#[derive(Debug, Clone, PartialEq)]
pub struct BoresRequest {
    pub a: [f64; 2],
    pub b: [f64; 2],
    pub diameter: f64,
    pub top: f64,
    pub depth: f64,
    pub tolerance: f64,
    /// The most the part may be turned, degrees (`ROT`).
    pub rotation: f64,
    /// Turn the program's X/Y with the part by the angle measured (`ROTATE=1`; on by default when ROT is
    /// given, `ROTATE=0` to only check it).
    pub rotate: bool,
    /// `CLEAR=mm`: travel between the bores at least this far above `TOP` (bolts or clamps stand
    /// on the part), when that is more than the Find stock setting "Above the top".
    pub clear: Option<f64>,
}

/// `KEY=VALUE` words after a directive's keyword, or None if the comment isn't it.
fn directive<'a>(comment: &'a str, keyword: &str) -> Option<Result<Vec<(String, Vec<f64>)>, String>> {
    let rest = comment.trim();
    if rest.len() < keyword.len() || !rest[..keyword.len()].eq_ignore_ascii_case(keyword) {
        return None;
    }
    let tail = &rest[keyword.len()..];
    if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
        return None;
    }
    let mut out = vec![];
    for word in tail.split_whitespace() {
        let Some((k, v)) = word.split_once('=') else {
            return Some(Err(format!("{keyword}: expected KEY=VALUE, got '{word}'")));
        };
        let nums: Result<Vec<f64>, String> =
            v.split(',').map(|n| n.trim().parse::<f64>().map_err(|_| format!("{keyword}: bad number '{n}'"))).collect();
        match nums {
            Ok(n) => out.push((k.to_ascii_uppercase(), n)),
            Err(e) => return Some(Err(e)),
        }
    }
    Some(Ok(out))
}

fn take(words: &[(String, Vec<f64>)], key: &str, n: usize, what: &str) -> Result<Option<Vec<f64>>, String> {
    match words.iter().find(|(k, _)| k == key) {
        Some((_, v)) if v.len() == n => Ok(Some(v.clone())),
        Some(_) => Err(format!("{what}: {key} takes {n} number{}", if n == 1 { "" } else { "s" })),
        None => Ok(None),
    }
}

impl ZRequest {
    pub const KEYWORD: &'static str = "RCNC PROBE_Z";

    pub fn parse(comment: &str) -> Option<Result<ZRequest, String>> {
        let words = match directive(comment, Self::KEYWORD)? {
            Ok(w) => w,
            Err(e) => return Some(Err(e)),
        };
        let what = "PROBE_Z";
        Some((|| {
            let at = take(&words, "AT", 2, what)?.ok_or("PROBE_Z needs AT=x,y")?;
            let z = take(&words, "Z", 1, what)?.ok_or("PROBE_Z needs Z=")?[0];
            let search = take(&words, "SEARCH", 1, what)?.map(|v| v[0]);
            Ok(ZRequest { at: [at[0], at[1]], z, search })
        })())
    }
}

impl BoresRequest {
    pub const KEYWORD: &'static str = "RCNC FIND_BORES";

    pub fn parse(comment: &str) -> Option<Result<BoresRequest, String>> {
        let words = match directive(comment, Self::KEYWORD)? {
            Ok(w) => w,
            Err(e) => return Some(Err(e)),
        };
        let what = "FIND_BORES";
        Some((|| {
            let a = take(&words, "A", 2, what)?.ok_or("FIND_BORES needs A=x,y")?;
            let b = take(&words, "B", 2, what)?.ok_or("FIND_BORES needs B=x,y")?;
            let one = |k: &str, d: Option<f64>| -> Result<f64, String> {
                take(&words, k, 1, what)?.map(|v| v[0]).or(d).ok_or(format!("FIND_BORES needs {k}="))
            };
            let r = BoresRequest {
                a: [a[0], a[1]],
                b: [b[0], b[1]],
                diameter: one("D", None)?,
                top: one("TOP", None)?,
                depth: one("DEPTH", Some(3.0))?,
                tolerance: one("TOL", Some(0.1))?,
                rotation: one("ROT", Some(0.2))?,
                rotate: match take(&words, "ROTATE", 1, what)? {
                    Some(v) => v[0] != 0.0,
                    None => take(&words, "ROT", 1, what)?.is_some(),
                },
                clear: take(&words, "CLEAR", 1, what)?.map(|v| v[0]),
            };
            if r.clear.is_some_and(|c| !(c > 0.0)) {
                return Err("FIND_BORES: CLEAR= (how far above the top to travel) must be above zero".into());
            }
            if !(r.diameter > 0.0) || (r.a[0] - r.b[0]).hypot(r.a[1] - r.b[1]) < 1.0 {
                return Err("FIND_BORES needs D above zero and A and B apart".into());
            }
            Ok(r)
        })())
    }
}

impl StockRequest {
    pub const KEYWORD: &'static str = "RCNC FIND_STOCK";

    /// The request in a comment, `None` if the comment isn't one.
    pub fn parse(comment: &str) -> Option<Result<StockRequest, String>> {
        let rest = comment.trim();
        if rest.len() < Self::KEYWORD.len() || !rest[..Self::KEYWORD.len()].eq_ignore_ascii_case(Self::KEYWORD) {
            return None;
        }
        let mut r = StockRequest { size: [0.0; 3], top_centre: [0.0; 3], tolerance: None, depth: None, keep_z: false, jaw: None, jaw_at: None, vise: None, x_face: None, clear: None };
        let (mut jaw_side, mut jaw_z) = (None, None);
        let mut sized = false;
        let nums = |v: &str| -> Result<Vec<f64>, String> {
            v.split(',').map(|n| n.trim().parse::<f64>().map_err(|_| format!("FIND_STOCK: bad number '{n}'"))).collect()
        };
        let three = |v: &str| -> Result<[f64; 3], String> {
            let n = nums(v)?;
            n.try_into().map_err(|_| "FIND_STOCK: SIZE and AT take three numbers, X,Y,Z".to_string())
        };
        for word in rest[Self::KEYWORD.len()..].split_whitespace() {
            let Some((k, v)) = word.split_once('=') else {
                return Some(Err(format!("FIND_STOCK: expected KEY=VALUE, got '{word}'")));
            };
            let res = match k.to_ascii_uppercase().as_str() {
                "SIZE" => three(v).map(|s| {
                    r.size = s;
                    sized = true;
                }),
                "AT" => three(v).map(|a| r.top_centre = a),
                "TOL" => nums(v).map(|n| r.tolerance = n.first().copied()),
                "DEPTH" => nums(v).map(|n| r.depth = n.first().copied()),
                "KEEPZ" => nums(v).map(|n| r.keep_z = n.first().is_some_and(|v| *v != 0.0)),
                "JAWX" => nums(v).map(|n| jaw_side = n.first().map(|v| v.signum())),
                "JAWZ" => nums(v).map(|n| jaw_z = n.first().copied()),
                "JAWAT" => nums(v).map(|n| r.jaw_at = n.first().copied()),
                "CLEAR" => nums(v).and_then(|n| match n.first().copied() {
                    Some(v) if v > 0.0 => {
                        r.clear = Some(v);
                        Ok(())
                    }
                    _ => Err("FIND_STOCK: CLEAR= (how far above the top to cross the stock) must be above zero".to_string()),
                }),
                "VISE" => nums(v).map(|n| r.vise = n.first().map(|v| v.signum()).filter(|v| *v != 0.0)),
                "XFACE" => nums(v).and_then(|n| match n.first().copied() {
                    Some(v) if v != 0.0 => {
                        r.x_face = Some(v.signum());
                        Ok(())
                    }
                    _ => Err("FIND_STOCK: XFACE=-1 (the stock's -X face) or XFACE=1 (its +X face)".to_string()),
                }),
                _ => Err(format!("FIND_STOCK: unknown setting {k}")),
            };
            if let Err(e) = res {
                return Some(Err(e));
            }
        }
        if !sized || r.size.iter().any(|v| !(*v > 0.0)) {
            return Some(Err("FIND_STOCK needs SIZE=x,y,z with sizes above zero".into()));
        }
        r.jaw = match (jaw_side, jaw_z) {
            (Some(side), Some(z)) if side != 0.0 => Some((side, z)),
            (None, None) => None,
            _ => return Some(Err("FIND_STOCK: JAWX=-1 or 1 needs JAWZ= (the height to touch the jaw at)".into())),
        };
        if r.vise.is_some() && r.jaw.is_some() {
            return Some(Err("FIND_STOCK: VISE= (the saved vise location) or JAWX= with JAWZ= (touch the jaw), not both".into()));
        }
        if r.x_face.is_some() && (r.vise.is_some() || r.jaw.is_some()) {
            return Some(Err("FIND_STOCK: XFACE= (X from one face of the stock) doesn't go with VISE= or JAWX= (X from the fixed jaw)".into()));
        }
        if r.jaw_at.is_some() && r.jaw.is_none() && r.vise.is_none() {
            return Some(Err("FIND_STOCK: JAWAT= goes with VISE=, or JAWX= and JAWZ=".into()));
        }
        Some(Ok(r))
    }
}

/// Ops produced by one source line.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// 0-based source line index.
    pub line: usize,
    pub ops: Vec<Op>,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("line {}: {message}", line + 1)]
pub struct Error {
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ModalState {
    pub motion: MotionMode,
    pub plane: Plane,
    pub units: Units,
    pub absolute: bool,
    /// Mach3 defaults to incremental IJK (G91.1).
    pub arc_absolute: bool,
    pub inverse_time: bool,
    /// 0..=5 for G54..G59.
    pub coord_system: usize,
    pub tool_length_offset: f64,
    /// The tool whose length G43 applies (None with G49 or G43 H0).
    pub tlo_tool: Option<u32>,
    /// The tool's length wear included in `tool_length_offset` (taken when G43 ran).
    pub tlo_wear: f64,
    pub return_to_r: bool,
    /// Feed in mm/min (or inverse-time value when `inverse_time`).
    pub feed: f64,
    pub rpm: f64,
    pub spindle: Spindle,
    pub flood: bool,
    pub mist: bool,
    pub tool: u32,
    pub next_tool: u32,
    /// 400, 410 or 420 for G40/G41/G42.
    pub cutter_comp: u32,
    /// The active G41/G42 is wear-only (`(RCNC COMP WEAR)`): the radius it offsets by, mm, from the tool's
    /// `diameter_wear` (negative: towards the other side). None: off, or a full-radius G41/G42.
    pub comp_wear: Option<f64>,
    canned: CannedSticky,
}

#[derive(Debug, Clone, Default)]
struct CannedSticky {
    r: f64,
    z: f64,
    /// R and Z were given in this series of cycles (since the last G80 or other motion mode).
    r_set: bool,
    z_set: bool,
    q: f64,
    p: f64,
    /// Z at the start of the cycle (machine coordinates).
    initial_z: f64,
}

impl Default for ModalState {
    fn default() -> Self {
        ModalState {
            motion: MotionMode::Rapid,
            plane: Plane::XY,
            units: Units::Mm,
            absolute: true,
            arc_absolute: false,
            inverse_time: false,
            coord_system: 0,
            tool_length_offset: 0.0,
            tlo_tool: None,
            tlo_wear: 0.0,
            return_to_r: false,
            feed: 0.0,
            rpm: 0.0,
            spindle: Spindle::Off,
            flood: false,
            mist: false,
            tool: 0,
            next_tool: 0,
            cutter_comp: 400,
            comp_wear: None,
            canned: CannedSticky::default(),
        }
    }
}

/// A run that starts partway through the program (see [`Interpreter::start_window`]).
struct Window {
    /// Lines run first, before the program's own from `start`: the state the program has there.
    prelude: std::collections::VecDeque<String>,
    start: usize,
    /// The run ends before this line (None: at the program's end), with `epilogue` run there.
    stop: Option<usize>,
    epilogue: std::collections::VecDeque<String>,
}

struct Frame {
    return_line: usize,
    start_line: usize,
    remaining: u32,
}

/// The rest of a macro, parked after a probe so later lines see its result.
struct MacroFrame {
    code: u32,
    lines: Vec<String>,
    next: usize,
    /// Nesting depth the macro runs at.
    depth: u32,
    /// Program line that called it.
    line: usize,
}

pub struct Interpreter {
    lines: Vec<String>,
    labels: HashMap<u32, usize>,
    pc: usize,
    stack: Vec<Frame>,
    finished: bool,
    /// An M2 or M30 has run since the last rewind (not just the end of the text).
    ended_by_m2_m30: bool,
    pub params: Params,
    pub state: ModalState,
    /// Current machine position.
    pub position: Axes,
    pub tools: BTreeMap<u32, Tool>,
    /// Honour `/` block delete.
    pub block_delete: bool,
    /// Honour M1 optional stop.
    pub optional_stop: bool,
    /// User M-code macros: G-code run in place of `M<code>`, with P and Q in #1 and #2.
    pub macros: HashMap<u32, String>,
    macro_depth: u32,
    /// Parked macros, innermost last.
    macro_rest: Vec<MacroFrame>,
    /// Program line being executed (0 for MDI).
    exec_line: usize,
    comp: Option<Comp>,
    /// Set by G40/G41/G42 on the current block: None = off, Some((left, radius)).
    comp_change: Option<Option<(bool, f64)>>,
    /// The spindle can run in reverse; without it G84 is refused before it moves.
    pub spindle_reversible: bool,
    /// G92 offsets put aside by G92.2, for G92.3.
    g92_suspended: Option<Axes>,
    /// The current block has an F word (G93 needs one on every feed move).
    f_on_line: bool,
    /// A run from partway through the program, if one was started.
    window: Option<Window>,
}

/// Work coordinates of a machine position with the program offset `off` and a work rotation of `rotation`
/// degrees (counter-clockwise, about the work origin).
pub fn work_of(off: &Axes, rotation: f64, machine: &Axes) -> Axes {
    let (dx, dy) = (machine[0] - off[0], machine[1] - off[1]);
    let (s, c) = rotation.to_radians().sin_cos();
    let xy = if rotation == 0.0 { [dx, dy] } else { [c * dx + s * dy, -s * dx + c * dy] };
    std::array::from_fn(|i| if i < 2 { xy[i] } else { machine[i] - off[i] })
}

/// Arc endpoint radius mismatch that is still accepted, in mm.
const ARC_TOLERANCE: f64 = 0.01;
/// Peck retract clearance for G83, in mm.
const PECK_CLEARANCE: f64 = 0.25;
/// Most moves one canned-cycle line may expand to. A typo like L100000 or
/// Q0.0001 would otherwise build millions of moves in one go, holding up the
/// controller (and its E-stop and status checks) while it does.
const MAX_CYCLE_OPS: usize = 100_000;

impl Interpreter {
    pub fn new(program: &str) -> Self {
        let lines = program_lines(program);
        let labels = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| label_of(l).map(|n| (n, i)))
            .collect();
        Interpreter {
            lines,
            labels,
            pc: 0,
            stack: Vec::new(),
            finished: false,
            ended_by_m2_m30: false,
            params: Params::default(),
            state: ModalState::default(),
            position: [0.0; 6],
            tools: BTreeMap::new(),
            block_delete: true,
            optional_stop: true,
            macros: HashMap::new(),
            macro_depth: 0,
            macro_rest: Vec::new(),
            exec_line: 0,
            comp: None,
            comp_change: None,
            spindle_reversible: true,
            g92_suspended: None,
            f_on_line: false,
            window: None,
        }
    }

    /// Replace the program, keeping machine state, offsets (each with its work rotation) and tools.
    pub fn load(&mut self, program: &str) {
        let fresh = Interpreter::new(program);
        self.lines = fresh.lines;
        self.labels = fresh.labels;
        self.rewind();
    }

    /// The work rotation of the active work offset, degrees counter-clockwise about the work origin (0: none).
    /// It is kept with the offset (parameter 5230 for G54, 5250 for G55, ...), from a probing routine that
    /// measured the part turned (Find bores) or `G10 L2 Pn R`, until it is set again or cleared: through the
    /// program's end, a Stop, another program and a restart.
    pub fn rotation(&self) -> f64 {
        self.params.coord_rotation(self.state.coord_system)
    }

    /// Turn the active work offset's XY by `degrees` about its origin from here on (0 clears it): work X/Y
    /// read along the part's turned axes. G53 moves and machine coordinates are not turned.
    pub fn set_rotation(&mut self, degrees: f64) {
        self.params.set_coord_rotation(self.state.coord_system, degrees);
    }

    /// A vector in work XY turned into machine XY.
    fn turn(&self, v: [f64; 2]) -> [f64; 2] {
        if self.rotation() == 0.0 {
            return v;
        }
        let (s, c) = self.rotation().to_radians().sin_cos();
        [c * v[0] - s * v[1], s * v[0] + c * v[1]]
    }

    /// A vector in machine XY turned back into work XY.
    fn unturn(&self, v: [f64; 2]) -> [f64; 2] {
        if self.rotation() == 0.0 {
            return v;
        }
        let (s, c) = self.rotation().to_radians().sin_cos();
        [c * v[0] + s * v[1], -s * v[0] + c * v[1]]
    }

    /// Machine coordinates of a point in work coordinates (offsets and rotation as they are now).
    pub fn to_machine(&self, work: &Axes) -> Axes {
        let off = self.program_offset();
        let xy = self.turn([work[0], work[1]]);
        std::array::from_fn(|i| if i < 2 { xy[i] + off[i] } else { work[i] + off[i] })
    }

    /// Work coordinates of a point in machine coordinates.
    pub fn to_work(&self, machine: &Axes) -> Axes {
        work_of(&self.program_offset(), self.rotation(), machine)
    }

    /// Machine X/Y for the X/Y words of a move from machine `pos` (absolute or incremental, rotated).
    fn xy_target(&self, wx: Option<f64>, wy: Option<f64>, pos: &Axes) -> [f64; 2] {
        if self.rotation() == 0.0 {
            let off = self.program_offset();
            let one = |i: usize, w: Option<f64>| match w {
                None => pos[i],
                Some(v) if self.state.absolute => v + off[i],
                Some(v) => pos[i] + v,
            };
            return [one(0, wx), one(1, wy)];
        }
        if wx.is_none() && wy.is_none() {
            return [pos[0], pos[1]];
        }
        if self.state.absolute {
            let cur = self.to_work(pos);
            let w = [wx.unwrap_or(cur[0]), wy.unwrap_or(cur[1])];
            let off = self.program_offset();
            let m = self.turn(w);
            [m[0] + off[0], m[1] + off[1]]
        } else {
            let d = self.turn([wx.unwrap_or(0.0), wy.unwrap_or(0.0)]);
            [pos[0] + d[0], pos[1] + d[1]]
        }
    }

    /// Back to the start of the program, with the modes a program may
    /// assume (G17 G21 G90 G91.1 G94 G80 G98, no cutter comp) rather than
    /// whatever the last program or MDI left. Work offsets, the tool and its
    /// length offset stay.
    pub fn rewind(&mut self) {
        let st = &mut self.state;
        let d = ModalState::default();
        st.motion = d.motion;
        st.plane = d.plane;
        st.units = d.units;
        st.absolute = d.absolute;
        st.arc_absolute = d.arc_absolute;
        st.inverse_time = d.inverse_time;
        st.return_to_r = d.return_to_r;
        st.canned = d.canned;
        self.comp = None;
        self.comp_change = None;
        self.state.cutter_comp = 400;
        self.state.comp_wear = None;
        self.pc = 0;
        self.stack.clear();
        self.macro_rest.clear();
        self.macro_depth = 0;
        self.finished = false;
        self.ended_by_m2_m30 = false;
        self.window = None;
    }

    /// Run from line `start` (0-based) instead of the top: the `prelude` lines first (they put the
    /// machine in the state the program has at `start`), then the program from `start`. With `stop`, the
    /// run ends before that line, running the `epilogue` lines there instead of the rest. Prelude steps
    /// report line `start`, epilogue steps the line before `stop`, so line numbers stay the program's.
    /// Rewinding ends the window. Programs with subprograms can't be started partway.
    pub fn start_window(&mut self, start: usize, prelude: Vec<String>, stop: Option<usize>, epilogue: Vec<String>) -> Result<(), String> {
        if start >= self.lines.len() {
            return Err(format!("line {} is past the end of the program", start + 1));
        }
        if stop.is_some_and(|s| s <= start) {
            return Err("the run would end before it starts".into());
        }
        if self.lines.iter().any(|l| code_words(&l.to_ascii_uppercase().split(['(', ';']).next().unwrap_or_default().to_string()).iter().any(|(c, v)| *c == 'M' && (*v == 98.0 || *v == 99.0))) {
            return Err("this program calls subprograms (M98): it can only run from the top".into());
        }
        self.rewind();
        self.pc = start;
        self.window = Some(Window { prelude: prelude.into(), start, stop, epilogue: epilogue.into() });
        Ok(())
    }

    /// The window being run: its start line and the line it stops before, if any.
    pub fn window(&self) -> Option<(usize, Option<usize>)> {
        self.window.as_ref().map(|w| (w.start, w.stop))
    }

    /// A window's stop line has been reached (outside any subprogram).
    fn at_window_stop(&self) -> bool {
        self.window.as_ref().is_some_and(|w| w.stop.is_some_and(|s| self.pc >= s)) && self.stack.is_empty()
    }

    /// Run one prelude or epilogue line, reported as program line `line`.
    fn extra_step(&mut self, line: usize, text: &str) -> Result<Step, Error> {
        self.exec_line = line;
        let err = |m: String| Error { line, message: format!("start-up line '{text}': {m}") };
        let block = parse_line(text, &self.params).map_err(err)?;
        let ops = self.execute(&block).map_err(err)?;
        if ops.iter().any(|op| matches!(op, Op::ProgramEnd)) {
            self.finished = true;
        }
        Ok(Step { line, ops })
    }

    /// Program line `line` (0-based) as loaded.
    pub fn line_text(&self, line: usize) -> Option<&str> {
        self.lines.get(line).map(String::as_str)
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The first line from where the program will start that needs the machine homed, and why: a tool
    /// change (M6, when `tool_changes` go to machine positions), machine coordinates (G53, G28, G30)
    /// or a probing routine (`(RCNC FIND_STOCK ...)`, `FIND_BORES`, `PROBE_Z`). Its number counts from 1.
    pub fn needs_homing(&self, tool_changes: bool) -> Option<(usize, &'static str)> {
        self.lines.iter().enumerate().skip(self.pc).find_map(|(n, line)| {
            let up = line.to_ascii_uppercase();
            let (code, comment) = up.split_once(['(', ';']).unwrap_or((up.as_str(), ""));
            if ["RCNC FIND_STOCK", "RCNC FIND_BORES", "RCNC PROBE_Z"].iter().any(|d| comment.trim_start().starts_with(d)) {
                return Some((n + 1, "a probing routine"));
            }
            if comment.trim_start().starts_with("RCNC WASH_DOWN") {
                return Some((n + 1, "a coolant wash-down (it sweeps an area in machine coordinates)"));
            }
            code_words(code).iter().find_map(|(c, v)| match (c, *v) {
                ('M', v) if v == 6.0 && tool_changes => Some((n + 1, "a tool change")),
                ('G', v) if v == 53.0 || v == 28.0 || v == 30.0 => Some((n + 1, "machine coordinates")),
                _ => None,
            })
        })
    }

    /// What the probe will be used for after a tool change on line `from` (0-based), up to the next
    /// tool change or the program's end: so the change can ask for every check those probing cycles
    /// need at once (the stylus tapped, the bores cleaned out, the saved vise location trusted).
    pub fn probe_segment(&self, from: usize) -> ProbeSegment {
        let mut seg = ProbeSegment::default();
        let mut message = String::new();
        let mut stops = Vec::new();
        for (n, line) in self.lines.iter().enumerate().skip(from + 1) {
            let up = line.to_ascii_uppercase();
            let (code, comment) = up.split_once(['(', ';']).unwrap_or((up.as_str(), ""));
            let comment = comment.trim_start();
            if comment.starts_with("RCNC FIND_STOCK") {
                seg.find_stock = true;
                seg.vise |= comment.split(|c: char| c.is_whitespace() || c == ')').any(|w| w.starts_with("VISE="));
            } else if comment.starts_with("RCNC FIND_BORES") {
                seg.find_bores = true;
                seg.bore_stops.append(&mut stops);
            } else if comment.starts_with("RCNC PROBE_Z") {
                seg.probe_z = true;
            } else if let Some(m) = comment.strip_prefix("MSG,") {
                message = m.to_string();
            }
            let words = code_words(code);
            if words.iter().any(|(c, v)| *c == 'M' && (*v == 6.0 || *v == 2.0 || *v == 30.0)) {
                break;
            }
            // a stop to clean out the bores before Find bores: the tool change asks for that instead
            if words.iter().any(|(c, v)| *c == 'M' && *v == 0.0) {
                if message.contains("BORE") {
                    stops.push(n);
                }
                message.clear();
            }
        }
        seg
    }

    /// Next line to execute.
    pub fn pc(&self) -> usize {
        self.pc
    }

    /// The program ended at an M2 or M30 it ran, rather than by running out of lines (or a window's
    /// epilogue; check [`Interpreter::window`] for that).
    pub fn ended_by_m2_m30(&self) -> bool {
        self.ended_by_m2_m30
    }

    pub fn is_finished(&self) -> bool {
        if !self.macro_rest.is_empty() {
            return false;
        }
        if self.finished {
            return true;
        }
        match &self.window {
            Some(w) if !w.prelude.is_empty() => false,
            Some(w) if self.at_window_stop() => w.epilogue.is_empty(),
            _ => self.pc >= self.lines.len(),
        }
    }

    /// Offset from program to machine coordinates for the active state.
    pub fn program_offset(&self) -> Axes {
        let coord = self.params.coord_offset(self.state.coord_system);
        let g92 = self.params.get_axes(num::G92);
        let mut off: Axes = std::array::from_fn(|i| coord[i] + g92[i]);
        off[2] += self.state.tool_length_offset;
        off
    }

    /// Current position in program (work) coordinates.
    pub fn work_position(&self) -> Axes {
        self.to_work(&self.position)
    }

    /// Report where a probe move actually stopped.
    pub fn probe_result(&mut self, machine: Axes) {
        self.position = machine;
        let work = self.work_position();
        self.params.set_axes(num::PROBE_X, work);
    }

    /// Execute one MDI line immediately (not part of the loaded program).
    pub fn execute_line(&mut self, text: &str) -> Result<Vec<Op>, Error> {
        self.macro_rest.clear();
        self.exec_line = 0;
        let block = parse_line(text, &self.params).map_err(|message| Error { line: 0, message })?;
        let ops = self
            .execute(&block)
            .map_err(|message| Error { line: 0, message })?;
        Ok(ops)
    }

    /// Execute the next program line. `None` once the program has ended.
    pub fn next_step(&mut self) -> Result<Option<Step>, Error> {
        if let Some(step) = self.resume_macro()? {
            return Ok(Some(step));
        }
        if let Some(w) = &mut self.window {
            if let Some(text) = w.prelude.pop_front() {
                let start = w.start;
                return self.extra_step(start, &text).map(Some);
            }
        }
        if !self.finished && self.at_window_stop() {
            let w = self.window.as_mut().expect("in a window");
            let line = w.stop.unwrap_or(1).saturating_sub(1);
            let Some(text) = w.epilogue.pop_front() else {
                self.finished = true;
                return Ok(None);
            };
            let mut step = self.extra_step(line, &text)?;
            if self.is_finished() && !step.ops.iter().any(|op| matches!(op, Op::ProgramEnd)) {
                step.ops.push(Op::ProgramEnd);
                self.finished = true;
            }
            return Ok(Some(step));
        }
        if self.is_finished() {
            return Ok(None);
        }
        let line = self.pc;
        self.pc += 1;
        self.exec_line = line;
        let err = |message| Error { line, message };
        let block = parse_line(&self.lines[line], &self.params).map_err(err)?;
        if block.block_delete && self.block_delete {
            return Ok(Some(Step { line, ops: vec![] }));
        }
        let mut ops = self.execute(&block).map_err(err)?;
        if block.codes('M').any(|m| m == 980) {
            self.call(&block).map_err(err)?;
        }
        if block.codes('M').any(|m| m == 990) {
            self.ret();
        }
        if ops.iter().any(|op| matches!(op, Op::ProgramEnd)) {
            self.finished = true;
        }
        if self.is_finished() && !ops.iter().any(|op| matches!(op, Op::ProgramEnd)) {
            ops.push(Op::ProgramEnd);
            self.finished = true;
        }
        Ok(Some(Step { line, ops }))
    }

    /// Run the whole program, assuming every probe reaches its target.
    /// Used for preview and checks.
    pub fn run_to_end(&mut self, max_steps: usize) -> Result<Vec<Step>, Error> {
        let mut steps = Vec::new();
        while let Some(step) = self.next_step()? {
            for op in &step.ops {
                if let Op::Probe { to, .. } = op {
                    self.probe_result(*to);
                }
            }
            steps.push(step);
            if steps.len() >= max_steps {
                return Err(Error {
                    line: self.pc,
                    message: "program too long or loops forever".into(),
                });
            }
        }
        Ok(steps)
    }

    fn call(&mut self, b: &Block) -> Result<(), String> {
        let p = b.get('P').ok_or("M98 needs P")? as u32;
        let start = *self
            .labels
            .get(&p)
            .ok_or_else(|| format!("subprogram O{p} not found"))?;
        let count = b.get('L').map(|l| l as u32).unwrap_or(1);
        if count == 0 {
            return Ok(());
        }
        if self.stack.len() > 32 {
            return Err("subprogram calls nested too deeply".into());
        }
        self.stack.push(Frame {
            return_line: self.pc,
            start_line: start + 1,
            remaining: count - 1,
        });
        self.pc = start + 1;
        Ok(())
    }

    fn ret(&mut self) {
        match self.stack.last_mut() {
            Some(frame) if frame.remaining > 0 => {
                frame.remaining -= 1;
                self.pc = frame.start_line;
            }
            Some(_) => {
                let frame = self.stack.pop().unwrap();
                self.pc = frame.return_line;
            }
            None => self.finished = true,
        }
    }

    fn linear(&self, v: f64) -> f64 {
        match self.state.units {
            Units::Mm => v,
            Units::Inch => v * 25.4,
        }
    }

    fn axis_value(&self, axis: usize, v: f64) -> f64 {
        if axis < 3 {
            self.linear(v)
        } else {
            v
        }
    }

    fn axis_words(&self, b: &Block) -> [Option<f64>; 6] {
        std::array::from_fn(|i| b.get(AXIS_LETTERS[i]).map(|v| self.axis_value(i, v)))
    }

    /// Machine-coordinate target from the axis words of `b`.
    fn target(&self, b: &Block, machine_coords: bool) -> Axes {
        let words = self.axis_words(b);
        let off = self.program_offset();
        let mut t: Axes = std::array::from_fn(|i| match words[i] {
            None => self.position[i],
            Some(v) if machine_coords => v,
            Some(v) if self.state.absolute => v + off[i],
            Some(v) => self.position[i] + v,
        });
        if !machine_coords {
            let xy = self.xy_target(words[0], words[1], &self.position);
            t[0] = xy[0];
            t[1] = xy[1];
        }
        t
    }

    /// Execute a block, then apply cutter compensation to its moves.
    fn execute(&mut self, b: &Block) -> Result<Vec<Op>, String> {
        let before = self.position;
        let ops = self.execute_raw(b)?;
        let mut out = Vec::new();
        if let Some(change) = self.comp_change.take() {
            // G40, or a new G41/G42: finish the old compensation first.
            let mut actual = before;
            if let Some(mut comp) = self.comp.take() {
                actual = comp.actual();
                out.extend(comp.flush());
            }
            if let Some((left, radius)) = change {
                if radius > 0.0 {
                    self.comp = Some(Comp::new(left, radius, &before, &actual));
                }
            }
        }
        match &mut self.comp {
            Some(comp) => out.extend(comp.process(ops)?),
            None => out.extend(ops),
        }
        Ok(out)
    }

    fn execute_raw(&mut self, b: &Block) -> Result<Vec<Op>, String> {
        let mut ops = Vec::new();
        let gs: Vec<u32> = b.codes('G').collect();
        let ms: Vec<u32> = b.codes('M').collect();
        // Check the whole block before it changes any state.
        check_known_codes(&gs, &ms)?;
        check_modal_groups(&gs, &ms)?;
        self.f_on_line = b.has('F');

        for c in &b.comments {
            if let Some(msg) = c.strip_prefix("MSG,").or_else(|| c.strip_prefix("msg,")) {
                ops.push(Op::Message(msg.trim().to_string()));
            } else if let Some(req) = StockRequest::parse(c) {
                ops.push(Op::FindStock(req?));
            } else if let Some(req) = ZRequest::parse(c) {
                ops.push(Op::ProbeZ(req?));
            } else if let Some(req) = BoresRequest::parse(c) {
                ops.push(Op::FindBores(req?));
            } else if let Some(name) = z_reference(c) {
                ops.push(Op::ZReference(name?));
            } else if let Some(passes) = wash_down(c) {
                ops.push(Op::WashDown { passes: passes? });
            }
        }

        // Units first: an F on the same line is in the new units.
        for g in &gs {
            match g {
                200 => self.state.units = Units::Inch,
                210 => self.state.units = Units::Mm,
                _ => {}
            }
        }
        // Feed mode, feed, speed, tool select.
        if gs.contains(&930) {
            self.state.inverse_time = true;
        }
        if gs.contains(&940) {
            self.state.inverse_time = false;
        }
        if let Some(f) = b.get('F') {
            self.state.feed = if self.state.inverse_time {
                f
            } else {
                self.linear(f)
            };
        }
        if let Some(s) = b.get('S') {
            self.state.rpm = s;
            if self.state.spindle != Spindle::Off {
                ops.push(Op::Spindle {
                    state: self.state.spindle,
                    rpm: s,
                });
            }
        }
        if let Some(t) = b.get('T') {
            self.state.next_tool = t as u32;
        }

        // Tool change, spindle, coolant.
        if ms.contains(&60) {
            self.state.tool = self.state.next_tool;
            ops.push(Op::ToolChange {
                tool: self.state.tool,
            });
        }
        for m in &ms {
            let spindle = match m {
                30 => Some(Spindle::Cw),
                40 => Some(Spindle::Ccw),
                50 => Some(Spindle::Off),
                _ => None,
            };
            if let Some(state) = spindle {
                self.state.spindle = state;
                ops.push(Op::Spindle {
                    state,
                    rpm: self.state.rpm,
                });
            }
        }
        if ms.iter().any(|m| matches!(m, 70 | 80 | 90)) {
            if ms.contains(&70) {
                self.state.mist = true;
            }
            if ms.contains(&80) {
                self.state.flood = true;
            }
            if ms.contains(&90) {
                self.state.mist = false;
                self.state.flood = false;
            }
            ops.push(Op::Coolant {
                flood: self.state.flood,
                mist: self.state.mist,
            });
        }

        // Dwell.
        if gs.contains(&40) {
            let p = b.get('P').ok_or("G4 needs P")?;
            // Mach3 treats P as seconds by default.
            ops.push(Op::Dwell { seconds: p });
        }

        // Plane, units, cutter comp, tool length, coordinate system, distance modes.
        for g in &gs {
            match g {
                170 => self.state.plane = Plane::XY,
                180 => self.state.plane = Plane::ZX,
                190 => self.state.plane = Plane::YZ,
                400 => {
                    self.state.cutter_comp = 400;
                    self.state.comp_wear = None;
                    self.comp_change = Some(None);
                }
                410 | 420 => {
                    if self.state.plane != Plane::XY {
                        return Err("cutter compensation needs the XY plane (G17)".into());
                    }
                    let d = b.get('D').map(|d| d as u32).unwrap_or(self.state.tool);
                    let left = *g == 410;
                    let (left, radius) = if b.comments.iter().any(|c| is_comp_wear(c)) {
                        // The path is the tool centre already (rCAD's rcnc post): offset by the wear only. A tool
                        // not in the table has no wear. Taken now, so a wear edit applies at the next G41/G42.
                        let r = if d == 0 { 0.0 } else { self.tools.get(&d).map_or(0.0, |t| t.diameter_wear / 2.0) };
                        self.state.comp_wear = Some(r);
                        // a cutter smaller than nominal (− wear) goes nearer the wall: the other side
                        if r < 0.0 { (!left, -r) } else { (left, r) }
                    } else {
                        let diameter = if d == 0 {
                            0.0
                        } else {
                            self.tools
                                .get(&d)
                                .map(|t| t.diameter)
                                .ok_or_else(|| format!("tool {d} is not in the tool table (needed for G41/G42 D{d})"))?
                        };
                        self.state.comp_wear = None;
                        (left, diameter / 2.0)
                    };
                    self.state.cutter_comp = *g;
                    self.comp_change = Some(Some((left, radius)));
                }
                430 => {
                    let h = b.get('H').map(|h| h as u32).unwrap_or(self.state.tool);
                    if h == 0 {
                        // H0: no tool, no offset.
                        self.state.tool_length_offset = 0.0;
                        self.state.tlo_wear = 0.0;
                        self.state.tlo_tool = None;
                    } else {
                        let tool = self
                            .tools
                            .get(&h)
                            .ok_or_else(|| format!("tool {h} is not in the tool table"))?;
                        self.state.tool_length_offset = tool.effective_length();
                        self.state.tlo_wear = tool.length_wear;
                        self.state.tlo_tool = Some(h);
                    }
                }
                490 => {
                    self.state.tool_length_offset = 0.0;
                    self.state.tlo_wear = 0.0;
                    self.state.tlo_tool = None;
                }
                540..=590 if g % 10 == 0 => self.state.coord_system = ((g - 540) / 10) as usize,
                610 | 611 => ops.push(Op::PathMode { blend: false }),
                640 => ops.push(Op::PathMode { blend: true }),
                900 => self.state.absolute = true,
                910 => self.state.absolute = false,
                901 => self.state.arc_absolute = true,
                911 => self.state.arc_absolute = false,
                980 => self.state.return_to_r = false,
                990 => self.state.return_to_r = true,
                _ => {}
            }
        }

        // Non-modal: G10, G28, G30, G92, G53.
        let machine_coords = gs.contains(&530);
        let mut axes_used_by_nonmodal = false;
        for g in &gs {
            match g {
                100 => {
                    self.g10(b)?;
                    axes_used_by_nonmodal = true;
                }
                280 | 300 => {
                    ops.extend(self.go_home(b, *g == 280));
                    axes_used_by_nonmodal = true;
                }
                281 => {
                    self.params.set_axes(num::G28_HOME, self.position);
                }
                301 => {
                    self.params.set_axes(num::G30_HOME, self.position);
                }
                920 => {
                    let words = self.axis_words(b);
                    if self.rotation() != 0.0 && (words[0].is_some() || words[1].is_some()) {
                        return Err("G92 X/Y can't be set with a work rotation in force".into());
                    }
                    let coord = self.params.coord_offset(self.state.coord_system);
                    let mut g92 = self.params.get_axes(num::G92);
                    for i in 0..6 {
                        if let Some(v) = words[i] {
                            let tlo = if i == 2 {
                                self.state.tool_length_offset
                            } else {
                                0.0
                            };
                            g92[i] = self.position[i] - coord[i] - tlo - v;
                        }
                    }
                    self.params.set_axes(num::G92, g92);
                    axes_used_by_nonmodal = true;
                }
                921 => {
                    self.params.set_axes(num::G92, [0.0; 6]);
                    self.g92_suspended = None;
                }
                922 => {
                    // Suspend: G92.3 brings the offsets back.
                    self.g92_suspended = Some(self.params.get_axes(num::G92));
                    self.params.set_axes(num::G92, [0.0; 6]);
                }
                923 => {
                    if let Some(g92) = self.g92_suspended.take() {
                        self.params.set_axes(num::G92, g92);
                    }
                }
                _ => {}
            }
        }

        // Motion mode.
        for g in &gs {
            let mode = match g {
                0 => MotionMode::Rapid,
                10 => MotionMode::Linear,
                20 => MotionMode::ArcCw,
                30 => MotionMode::ArcCcw,
                310 | 382 => MotionMode::Probe,
                730 | 810 | 820 | 830 | 840 | 850 | 890 => MotionMode::Canned(*g),
                800 => MotionMode::Off,
                _ => continue,
            };
            if let MotionMode::Canned(_) = mode {
                if !matches!(self.state.motion, MotionMode::Canned(_)) {
                    // A new series: R and Z must be given again.
                    self.state.canned = CannedSticky { initial_z: self.position[2], ..Default::default() };
                }
            }
            self.state.motion = mode;
        }

        let has_axes = AXIS_LETTERS.iter().any(|&l| b.has(l));
        if has_axes && !axes_used_by_nonmodal {
            ops.extend(self.motion(b, machine_coords)?);
        }

        // Stops and user M-codes.
        for m in &ms {
            match m {
                0 => ops.push(Op::Pause { optional: false }),
                10 if self.optional_stop => ops.push(Op::Pause { optional: true }),
                20 | 300 => {
                    self.end_program();
                    ops.push(Op::ProgramEnd);
                }
                m if m % 10 == 0 && !is_builtin_m(m / 10) => {
                    let code = m / 10;
                    match self.macros.get(&code).cloned() {
                        Some(text) => ops.extend(self.run_macro(code, &text, b)?),
                        None => ops.push(Op::UserMCode {
                            code,
                            p: b.get('P'),
                            q: b.get('Q'),
                        }),
                    }
                }
                _ => {}
            }
        }

        for &(index, value) in &b.assignments {
            self.params.set(index, value);
        }
        self.params
            .set(num::COORD_SYSTEM, self.state.coord_system as f64 + 1.0);
        Ok(ops)
    }

    fn end_program(&mut self) {
        self.ended_by_m2_m30 = true;
        // M2/M30 reset these modes, as in Mach3.
        self.params.set_axes(num::G92, [0.0; 6]);
        self.state.plane = Plane::XY;
        self.state.absolute = true;
        self.state.inverse_time = false;
        self.state.motion = MotionMode::Linear;
        self.state.spindle = Spindle::Off;
        self.state.flood = false;
        self.state.mist = false;
        self.state.canned = CannedSticky::default();
        self.state.return_to_r = false;
        self.state.cutter_comp = 400;
        self.state.comp_wear = None;
        self.g92_suspended = None;
    }

    /// Expand a user M-code macro in place. Macros are straight-line G-code
    /// (no subprograms) and may call other macros, up to a few levels deep.
    /// Lines after a probe are parked and run by later steps, once the probe
    /// result is known.
    fn run_macro(&mut self, code: u32, text: &str, b: &Block) -> Result<Vec<Op>, String> {
        if self.macro_depth >= 8 {
            return Err(format!("M{code}: macros nested too deeply"));
        }
        self.params.set(1, b.get('P').unwrap_or(0.0));
        self.params.set(2, b.get('Q').unwrap_or(0.0));
        let frame = MacroFrame {
            code,
            lines: text.lines().map(str::to_owned).collect(),
            next: 0,
            depth: self.macro_depth,
            line: self.exec_line,
        };
        self.macro_lines(frame, false)
    }

    /// Run the next lines of a parked macro, if any.
    pub fn resume_macro(&mut self) -> Result<Option<Step>, Error> {
        let Some(frame) = self.macro_rest.pop() else {
            return Ok(None);
        };
        let line = frame.line;
        let ops = self
            .macro_lines(frame, true)
            .map_err(|message| Error { line, message })?;
        Ok(Some(Step { line, ops }))
    }

    /// Run macro lines until one probes; park the rest. `comp` applies cutter
    /// compensation, which the calling block does for lines run in place.
    fn macro_lines(&mut self, mut frame: MacroFrame, comp: bool) -> Result<Vec<Op>, String> {
        let outer_depth = self.macro_depth;
        self.macro_depth = frame.depth + 1;
        let mut ops = Vec::new();
        let mut result = Ok(());
        while frame.next < frame.lines.len() {
            let i = frame.next;
            frame.next += 1;
            // A nested macro that probes parks itself at this index.
            let parked = self.macro_rest.len();
            let step = parse_line(&frame.lines[i], &self.params).and_then(|block| {
                if block.block_delete && self.block_delete {
                    return Ok(Vec::new());
                }
                if block.label.is_some() || block.codes('M').any(|m| matches!(m, 980 | 990 | 300 | 20)) {
                    return Err("subprograms and program end are not allowed in macros".into());
                }
                if comp {
                    self.execute(&block)
                } else {
                    self.execute_raw(&block)
                }
            });
            match step {
                Ok(o) => {
                    let probes = o.iter().any(|op| matches!(op, Op::Probe { .. }));
                    ops.extend(o);
                    if (probes || self.macro_rest.len() > parked) && frame.next < frame.lines.len() {
                        // Run the rest after anything the nested macro parked.
                        self.macro_rest.insert(parked, frame);
                        break;
                    }
                }
                Err(e) => {
                    result = Err(format!("M{} macro line {}: {e}", frame.code, i + 1));
                    break;
                }
            }
        }
        self.macro_depth = outer_depth;
        result.map(|()| ops)
    }

    fn g10(&mut self, b: &Block) -> Result<(), String> {
        let l = b.get('L').ok_or("G10 needs L")? as u32;
        let p = b.get('P').ok_or("G10 needs P")?;
        match l {
            1 | 10 => {
                let tool = p as u32;
                let mut entry = self.tools.get(&tool).cloned().unwrap_or_default();
                if let Some(z) = b.get('Z') {
                    let z = self.linear(z);
                    entry.length = if l == 1 {
                        z
                    } else {
                        // L10: length such that the current position reads Z (with the tool's wear on top).
                        let coord = self.params.coord_offset(self.state.coord_system);
                        let g92 = self.params.get_axes(num::G92);
                        self.position[2] - coord[2] - g92[2] - z - entry.length_wear
                    };
                }
                if let Some(r) = b.get('R') {
                    entry.diameter = 2.0 * self.linear(r);
                }
                if let Some(d) = b.get('D') {
                    entry.diameter = self.linear(d);
                }
                self.tools.insert(tool, entry);
            }
            2 | 20 => {
                let index = match p as usize {
                    0 => self.state.coord_system,
                    n @ 1..=6 => n - 1,
                    _ => return Err("G10 L2/L20 P must be 0..6".into()),
                };
                // R: that work offset's rotation (as LinuxCNC's G10 L2 R); R0 clears it. X/Y can't be set
                // in a turned system unless the same block sets its rotation.
                let r = b.get('R');
                if r.is_none() && self.params.coord_rotation(index) != 0.0 && (b.get('X').is_some() || b.get('Y').is_some()) {
                    return Err(format!("G10 X/Y offsets can't be set while G{} has a work rotation: clear it first (G10 L2 P{} R0)", 54 + index, index + 1));
                }
                if let Some(r) = r {
                    self.params.set_coord_rotation(index, r);
                }
                let words = self.axis_words(b);
                let mut off = self.params.coord_offset(index);
                let g92 = self.params.get_axes(num::G92);
                for i in 0..6 {
                    if let Some(v) = words[i] {
                        off[i] = if l == 2 {
                            v
                        } else {
                            let tlo = if i == 2 {
                                self.state.tool_length_offset
                            } else {
                                0.0
                            };
                            self.position[i] - g92[i] - tlo - v
                        };
                    }
                }
                self.params.set_coord_offset(index, off);
            }
            _ => return Err(format!("G10 L{l} is not supported")),
        }
        Ok(())
    }

    fn go_home(&mut self, b: &Block, g28: bool) -> Vec<Op> {
        let home = self
            .params
            .get_axes(if g28 { num::G28_HOME } else { num::G30_HOME });
        let words = self.axis_words(b);
        let any = words.iter().any(Option::is_some);
        let mut ops = Vec::new();
        if any {
            let mid = self.target(b, false);
            if mid != self.position {
                ops.push(Op::Rapid { to: mid });
                self.position = mid;
            }
        }
        let mut to = self.position;
        for i in 0..6 {
            if !any || words[i].is_some() {
                to[i] = home[i];
            }
        }
        ops.push(Op::Rapid { to });
        self.position = to;
        ops
    }

    fn feed_for(&self, length: f64) -> Result<f64, String> {
        if self.state.inverse_time {
            if self.state.feed <= 0.0 || !self.f_on_line {
                return Err("inverse time feed (G93) needs F on every feed move".into());
            }
            return Ok(length * self.state.feed);
        }
        if self.state.feed <= 0.0 {
            return Err("feed rate is zero; set F".into());
        }
        Ok(self.state.feed)
    }

    fn motion(&mut self, b: &Block, machine_coords: bool) -> Result<Vec<Op>, String> {
        let to = self.target(b, machine_coords);
        let mut ops = Vec::new();
        match self.state.motion {
            MotionMode::Off => return Err("axis words with no motion mode (G80 active)".into()),
            MotionMode::Rapid => ops.push(Op::Rapid { to }),
            MotionMode::Linear => {
                let feed = self.feed_for(distance(&self.position, &to))?;
                ops.push(Op::Linear { to, feed });
            }
            MotionMode::Probe => {
                let feed = self.feed_for(distance(&self.position, &to))?;
                ops.push(Op::Probe { to, feed });
            }
            MotionMode::ArcCw | MotionMode::ArcCcw => {
                ops.push(self.arc(b, to, self.state.motion == MotionMode::ArcCw)?);
            }
            MotionMode::Canned(code) => return self.canned(b, code),
        }
        self.position = to;
        Ok(ops)
    }

    fn arc(&self, b: &Block, to: Axes, clockwise: bool) -> Result<Op, String> {
        let plane = self.state.plane;
        let (a0, a1, _) = plane.axes();
        let from = self.position;
        let mut center = from;
        if let Some(r) = b.get('R') {
            let r = self.linear(r);
            let dx = to[a0] - from[a0];
            let dy = to[a1] - from[a1];
            let chord = dx.hypot(dy);
            if chord < 1e-9 {
                return Err("R-format arc needs distinct start and end points".into());
            }
            let half = chord / 2.0;
            if half > r.abs() + ARC_TOLERANCE {
                return Err("arc radius too small for its endpoints".into());
            }
            let h = (r * r - half * half).max(0.0).sqrt();
            // Centre is to the right of the chord for CW minor arcs.
            let side = if clockwise == (r > 0.0) { -1.0 } else { 1.0 };
            center[a0] = from[a0] + dx / 2.0 - side * h * dy / chord;
            center[a1] = from[a1] + dy / 2.0 + side * h * dx / chord;
        } else {
            let letters = match plane {
                Plane::XY => ('I', 'J'),
                Plane::ZX => ('K', 'I'),
                Plane::YZ => ('J', 'K'),
            };
            let o0 = b.get(letters.0).map(|v| self.linear(v));
            let o1 = b.get(letters.1).map(|v| self.linear(v));
            if o0.is_none() && o1.is_none() {
                return Err("arc needs R or centre offsets".into());
            }
            if self.rotation() != 0.0 && plane != Plane::XY {
                return Err("arcs outside the XY plane (G18/G19) can't run with a work rotation".into());
            }
            if self.state.arc_absolute {
                let off = self.program_offset();
                // A missing offset is 0 in program coordinates, as for any absolute word.
                let c = self.turn([o0.unwrap_or(0.0), o1.unwrap_or(0.0)]);
                center[a0] = c[0] + off[a0];
                center[a1] = c[1] + off[a1];
            } else {
                // I/J run along the part's (turned) axes too
                let d = self.turn([o0.unwrap_or(0.0), o1.unwrap_or(0.0)]);
                center[a0] = from[a0] + d[0];
                center[a1] = from[a1] + d[1];
            }
            let r0 = (from[a0] - center[a0]).hypot(from[a1] - center[a1]);
            let r1 = (to[a0] - center[a0]).hypot(to[a1] - center[a1]);
            if (r0 - r1).abs() > ARC_TOLERANCE + 0.001 * r0 {
                return Err(format!(
                    "arc end radius {r1:.4} differs from start radius {r0:.4}"
                ));
            }
        }
        let turns = b
            .get('P')
            .map(|p| (p as u32).saturating_sub(1))
            .unwrap_or(0);
        if turns > 10_000 {
            return Err(format!("arc P{} is too many turns", turns + 1));
        }
        let length = arc_length(&from, &to, &center, plane, clockwise, turns);
        let feed = self.feed_for(length)?;
        Ok(Op::Arc {
            to,
            center,
            plane,
            clockwise,
            turns,
            feed,
        })
    }

    fn canned(&mut self, b: &Block, code: u32) -> Result<Vec<Op>, String> {
        if self.comp.is_some() || matches!(self.comp_change, Some(Some(_))) {
            return Err("canned cycles can't run with cutter compensation on (G40 first)".into());
        }
        if self.state.plane != Plane::XY {
            return Err("canned cycles are only supported in the XY plane (G17)".into());
        }
        if self.state.inverse_time {
            return Err("canned cycles can't run in inverse time feed (G93); use G94".into());
        }
        if code == 840 {
            // Refused before it moves: finding out at the bottom leaves the tap in the hole.
            if !self.spindle_reversible {
                return Err("G84 needs a spindle that runs in reverse; this one can't (use a tapping head and G81/G85)".into());
            }
            if self.state.spindle != Spindle::Cw {
                return Err("G84 needs the spindle running forward (M3) first".into());
            }
        }
        let feed = self.feed_for(0.0)?;
        let off = self.program_offset();
        let st = &mut self.state.canned;
        let lin = |v: f64| {
            if self.state.units == Units::Inch {
                v * 25.4
            } else {
                v
            }
        };
        if let Some(r) = b.get('R') {
            st.r = lin(r);
            st.r_set = true;
        }
        if let Some(z) = b.get('Z') {
            st.z = lin(z);
            st.z_set = true;
        }
        if !st.r_set {
            return Err("canned cycle needs R (the retract height)".into());
        }
        if !st.z_set {
            return Err("canned cycle needs Z (the hole depth)".into());
        }
        if let Some(q) = b.get('Q') {
            st.q = lin(q).abs();
        }
        if let Some(p) = b.get('P') {
            st.p = p;
        }
        let st = st.clone();
        let repeats = b.get('L').map(|l| l as u32).unwrap_or(1);
        let (r_z, bottom) = if self.state.absolute {
            (st.r + off[2], st.z + off[2])
        } else {
            let r = st.initial_z + st.r;
            (r, r + st.z)
        };
        let clear_z = if self.state.return_to_r {
            r_z
        } else {
            st.initial_z.max(r_z)
        };
        if (code == 830 || code == 730) && st.q <= 0.0 {
            return Err("G73/G83 need a positive Q".into());
        }
        if bottom > r_z + 1e-9 {
            return Err("canned cycle Z is above R".into());
        }

        let pecks = if code == 830 || code == 730 { ((r_z - bottom) / st.q).ceil().max(1.0) } else { 1.0 };
        if repeats as f64 * pecks * 4.0 > MAX_CYCLE_OPS as f64 {
            return Err(format!(
                "canned cycle makes too many moves ({repeats} holes, {pecks} pecks each); check L and Q"
            ));
        }
        let mut ops = Vec::new();
        let mut pos = self.position;
        let words = self.axis_words(b);
        for _ in 0..repeats {
            let rapid = |pos: &mut Axes, z: f64, ops: &mut Vec<Op>| {
                pos[2] = z;
                ops.push(Op::Rapid { to: *pos });
            };
            // Below R: straight up first, so the move to the hole can't be a diagonal through the part.
            if pos[2] < r_z {
                rapid(&mut pos, r_z, &mut ops);
            }
            let xy = self.xy_target(words[0], words[1], &pos);
            pos[0] = xy[0];
            pos[1] = xy[1];
            ops.push(Op::Rapid { to: pos });
            rapid(&mut pos, r_z, &mut ops);
            let feed_to = |pos: &mut Axes, z: f64, ops: &mut Vec<Op>| {
                pos[2] = z;
                ops.push(Op::Linear { to: *pos, feed });
            };
            match code {
                810 | 820 => {
                    feed_to(&mut pos, bottom, &mut ops);
                    if code == 820 && st.p > 0.0 {
                        ops.push(Op::Dwell { seconds: st.p });
                    }
                }
                830 | 730 => {
                    let mut depth = r_z;
                    while depth > bottom + 1e-9 {
                        let next = (depth - st.q).max(bottom);
                        if code == 830 && depth < r_z {
                            rapid(&mut pos, depth + PECK_CLEARANCE, &mut ops);
                        }
                        feed_to(&mut pos, next, &mut ops);
                        depth = next;
                        if depth > bottom + 1e-9 {
                            if code == 830 {
                                rapid(&mut pos, r_z, &mut ops);
                            } else {
                                rapid(&mut pos, depth + PECK_CLEARANCE, &mut ops);
                            }
                        }
                    }
                }
                840 => {
                    // Tapping: feed in, reverse the spindle, feed out, restore it.
                    let rpm = self.state.rpm;
                    feed_to(&mut pos, bottom, &mut ops);
                    if st.p > 0.0 {
                        ops.push(Op::Dwell { seconds: st.p });
                    }
                    ops.push(Op::Spindle { state: Spindle::Ccw, rpm });
                    feed_to(&mut pos, r_z, &mut ops);
                    ops.push(Op::Spindle { state: Spindle::Cw, rpm });
                }
                850 | 890 => {
                    feed_to(&mut pos, bottom, &mut ops);
                    if code == 890 && st.p > 0.0 {
                        ops.push(Op::Dwell { seconds: st.p });
                    }
                    feed_to(&mut pos, r_z, &mut ops);
                }
                _ => unreachable!(),
            }
            rapid(&mut pos, clear_z, &mut ops);
        }
        self.position = pos;
        Ok(ops)
    }
}

fn label_of(line: &str) -> Option<u32> {
    let t = line.trim_start();
    let rest = t.strip_prefix('O').or_else(|| t.strip_prefix('o'))?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// A line's words, without its comment: each letter and the number after it.
fn code_words(code: &str) -> Vec<(char, f64)> {
    let mut words = vec![];
    let mut chars = code.chars().filter(|c| !c.is_whitespace()).peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_alphabetic() {
            let mut num = String::new();
            while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit() || **d == '.') {
                num.push(*d);
                chars.next();
            }
            words.push((c, num.parse::<f64>().unwrap_or(f64::NAN)));
        }
    }
    words
}

/// The program's lines. A `%` line after the start (or a second `%`) ends
/// the program: anything after it is not run.
fn program_lines(program: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut seen_code = false;
    for line in program.lines() {
        if line.trim_start().starts_with('%') {
            if seen_code {
                break;
            }
            seen_code = true;
        } else if !line.trim().is_empty() {
            seen_code = true;
        }
        lines.push(line.to_owned());
    }
    lines
}

/// Two codes from the same modal group on one line is an error (RS274/NGC),
/// not "the last one wins".
fn check_modal_groups(gs: &[u32], ms: &[u32]) -> Result<(), String> {
    const G_GROUPS: &[(&str, &[u32])] = &[
        ("motion", &[0, 10, 20, 30, 310, 382, 730, 800, 810, 820, 830, 840, 850, 890]),
        ("plane", &[170, 180, 190]),
        ("units", &[200, 210]),
        ("distance", &[900, 910]),
        ("feed mode", &[930, 940]),
        ("cutter compensation", &[400, 410, 420]),
        ("tool length", &[430, 490]),
        ("coordinate system", &[540, 550, 560, 570, 580, 590]),
        ("return mode", &[980, 990]),
    ];
    const M_GROUPS: &[(&str, &[u32])] = &[("spindle", &[30, 40, 50]), ("stop", &[0, 10, 20, 300])];
    let check = |letter: char, codes: &[u32], groups: &[(&str, &[u32])]| {
        for (name, group) in groups {
            if codes.iter().filter(|c| group.contains(c)).count() > 1 {
                return Err(format!("two {letter}-codes from the {name} group on one line"));
            }
        }
        Ok(())
    };
    check('G', gs, G_GROUPS)?;
    check('M', ms, M_GROUPS)
}

fn is_builtin_m(m: u32) -> bool {
    matches!(m, 0..=9 | 30 | 48 | 49 | 98 | 99)
}

fn check_known_codes(gs: &[u32], _ms: &[u32]) -> Result<(), String> {
    const KNOWN: &[u32] = &[
        0, 10, 20, 30, 40, 100, 170, 180, 190, 200, 210, 280, 281, 300, 301, 310, 382, 400, 410,
        420, 430, 490, 530, 540, 550, 560, 570, 580, 590, 610, 611, 640, 730, 800, 810, 820, 830,
        840, 850, 890, 900, 901, 910, 911, 920, 921, 922, 923, 930, 940, 980, 990,
    ];
    for g in gs {
        if !KNOWN.contains(g) {
            let code = if g % 10 == 0 {
                format!("G{}", g / 10)
            } else {
                format!("G{}.{}", g / 10, g % 10)
            };
            return Err(format!("{code} is not supported"));
        }
    }
    Ok(())
}

pub fn distance(a: &Axes, b: &Axes) -> f64 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt()
}

/// Signed sweep angle in radians (negative for clockwise).
pub fn arc_sweep(
    from: &Axes,
    to: &Axes,
    center: &Axes,
    plane: Plane,
    clockwise: bool,
    turns: u32,
) -> f64 {
    let (a0, a1, _) = plane.axes();
    let start = (from[a1] - center[a1]).atan2(from[a0] - center[a0]);
    let end = (to[a1] - center[a1]).atan2(to[a0] - center[a0]);
    let tau = std::f64::consts::TAU;
    let mut sweep = end - start;
    if clockwise {
        if sweep >= -1e-9 {
            sweep -= tau;
        }
        sweep - tau * turns as f64
    } else {
        if sweep <= 1e-9 {
            sweep += tau;
        }
        sweep + tau * turns as f64
    }
}

pub fn arc_length(
    from: &Axes,
    to: &Axes,
    center: &Axes,
    plane: Plane,
    clockwise: bool,
    turns: u32,
) -> f64 {
    let (a0, a1, n) = plane.axes();
    let r = (from[a0] - center[a0]).hypot(from[a1] - center[a1]);
    let sweep = arc_sweep(from, to, center, plane, clockwise, turns);
    (r * sweep).hypot(to[n] - from[n])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_shape_from_description() {
        let t = |d: &str| Tool { description: d.into(), ..Default::default() }.shape();
        assert_eq!(t("6 mm 2-flute flat"), ToolKind::Flat);
        assert_eq!(t("1/8in Ball nose"), ToolKind::Ball);
        assert_eq!(t("90deg V-bit"), ToolKind::Chamfer);
        assert_eq!(t("5 mm drill"), ToolKind::Drill);
        let set = Tool { kind: ToolKind::Bull, description: "drill".into(), ..Default::default() };
        assert_eq!(set.shape(), ToolKind::Bull);
    }

    fn run(program: &str) -> (Interpreter, Vec<Op>) {
        let mut i = Interpreter::new(program);
        let steps = i.run_to_end(10_000).unwrap();
        let ops = steps.into_iter().flat_map(|s| s.ops).collect();
        (i, ops)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn finds_what_needs_homing() {
        assert_eq!(Interpreter::new("G0 X1\n(RCNC WASH_DOWN)\nM30").needs_homing(true).map(|h| h.0), Some(2));
        assert_eq!(Interpreter::new("G0 X1\nG1 Y2 F100\nM30").needs_homing(true), None);
        assert_eq!(Interpreter::new("G0 X1 (M6 in a comment)\nT1 M06\nM30").needs_homing(true), Some((2, "a tool change")));
        assert_eq!(Interpreter::new("T1 M6\nM30").needs_homing(false), None, "a tool change done where the tool is");
        assert_eq!(Interpreter::new("G0 X1\nG53 G0 Z0\nM30").needs_homing(true), Some((2, "machine coordinates")));
        assert_eq!(Interpreter::new("G0 X1\n(RCNC FIND_BORES A=0,0 B=1,0 D=8 TOP=0)\nM30").needs_homing(true), Some((2, "a probing routine")));
        // M60 / G530 aren't M6 / G53
        assert_eq!(Interpreter::new("M60\nG0 X5\nM30").needs_homing(true), None);
    }

    #[test]
    fn g64_and_g61_set_the_path_mode() {
        let (_, ops) = run("G64 G1 X1 F100\nG61\nG61.1\nM30");
        let modes: Vec<_> = ops.iter().filter_map(|o| match o {
            Op::PathMode { blend } => Some(*blend),
            _ => None,
        }).collect();
        assert_eq!(modes, [true, false, false]);
        // the mode comes before the move on its line
        assert!(matches!(ops[0], Op::PathMode { blend: true }), "{ops:?}");
    }

    #[test]
    fn rapid_and_feed_with_units() {
        let (_, ops) = run("G20 G0 X1\nG1 Y1 F10\nM30");
        assert_eq!(
            ops[0],
            Op::Rapid {
                to: [25.4, 0.0, 0.0, 0.0, 0.0, 0.0]
            }
        );
        assert_eq!(
            ops[1],
            Op::Linear {
                to: [25.4, 25.4, 0.0, 0.0, 0.0, 0.0],
                feed: 254.0
            }
        );
        assert_eq!(ops[2], Op::ProgramEnd);
    }

    #[test]
    fn incremental_moves() {
        let (i, _) = run("G91 G0 X5 Y5\nX5\nM30");
        assert!(close(i.position[0], 10.0));
        assert!(close(i.position[1], 5.0));
    }

    #[test]
    fn work_offsets_and_g92() {
        let (i, ops) = run("G10 L2 P1 X100 Y50\nG54 G0 X0 Y0\nG92 X10\nG0 X0\nM30");
        assert_eq!(
            ops[0],
            Op::Rapid {
                to: [100.0, 50.0, 0.0, 0.0, 0.0, 0.0]
            }
        );
        assert_eq!(
            ops[1],
            Op::Rapid {
                to: [90.0, 50.0, 0.0, 0.0, 0.0, 0.0]
            }
        );
        // M30 clears G92.
        assert_eq!(i.params.get_axes(num::G92), [0.0; 6]);
    }

    #[test]
    fn g10_l20_sets_offset_from_current_position() {
        let (i, _) = run("G53 G0 X30 Y40\nG10 L20 P1 X0 Y0\nM30");
        assert_eq!(i.params.coord_offset(0)[0], 30.0);
        assert_eq!(i.params.coord_offset(0)[1], 40.0);
    }

    #[test]
    fn machine_coords_g53() {
        let (_, ops) = run("G10 L2 P1 X100\nG53 G0 X5\nM30");
        assert_eq!(
            ops[0],
            Op::Rapid {
                to: [5.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }
        );
    }

    #[test]
    fn tool_length_offset() {
        let (_, ops) = run("G10 L1 P3 Z25\nT3 M6\nG43 H3\nG0 Z0\nM30");
        assert_eq!(ops[0], Op::ToolChange { tool: 3 });
        assert_eq!(
            ops[1],
            Op::Rapid {
                to: [0.0, 0.0, 25.0, 0.0, 0.0, 0.0]
            }
        );
    }

    #[test]
    fn arc_ij_incremental_default() {
        let (_, ops) = run("G0 X10 Y0\nG3 X0 Y10 I-10 J0 F100\nM30");
        match &ops[1] {
            Op::Arc {
                center, clockwise, ..
            } => {
                assert!(close(center[0], 0.0) && close(center[1], 0.0));
                assert!(!clockwise);
            }
            other => panic!("expected arc, got {other:?}"),
        }
    }

    #[test]
    fn arc_r_format_minor_and_major() {
        let (_, ops) = run("G0 X0 Y0\nG2 X10 Y0 R5 F100\nM30");
        let Op::Arc { center, .. } = &ops[1] else {
            panic!()
        };
        assert!(close(center[0], 5.0) && close(center[1], 0.0));

        let (_, ops) = run("G0 X0 Y0\nG2 X10 Y0 R10 F100\nM30");
        let Op::Arc { center, .. } = &ops[1] else {
            panic!()
        };
        // Minor CW arc from (0,0) to (10,0): centre below the chord.
        assert!(center[1] < 0.0);

        let (_, ops) = run("G0 X0 Y0\nG2 X10 Y0 R-10 F100\nM30");
        let Op::Arc { center, .. } = &ops[1] else {
            panic!()
        };
        assert!(center[1] > 0.0);
    }

    #[test]
    fn arc_radius_mismatch_is_error() {
        let mut i = Interpreter::new("G0 X10\nG2 X0 Y5 I-10 F100");
        i.next_step().unwrap();
        assert!(i.next_step().is_err());
    }

    #[test]
    fn arc_sweep_direction() {
        let from = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let to = [0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        let c = [0.0; 6];
        let ccw = arc_sweep(&from, &to, &c, Plane::XY, false, 0);
        let cw = arc_sweep(&from, &to, &c, Plane::XY, true, 0);
        assert!(close(ccw, std::f64::consts::FRAC_PI_2));
        assert!(close(cw, -3.0 * std::f64::consts::FRAC_PI_2));
        // Full circle when start equals end.
        assert!(close(
            arc_sweep(&from, &from, &c, Plane::XY, false, 0),
            std::f64::consts::TAU
        ));
    }

    #[test]
    fn feed_required() {
        let mut i = Interpreter::new("G1 X10");
        assert!(i.next_step().is_err());
    }

    #[test]
    fn canned_drill_g81_g98() {
        let (i, ops) = run("G0 Z10\nG98 G81 X5 Y5 Z-3 R2 F100\nX10\nG80\nM30");
        let zs: Vec<f64> = ops
            .iter()
            .filter_map(|o| match o {
                Op::Rapid { to } | Op::Linear { to, .. } => Some(to[2]),
                _ => None,
            })
            .collect();
        // Z10, XY at Z10, down to R2, feed to -3, back to 10; then second hole.
        assert_eq!(zs, vec![10.0, 10.0, 2.0, -3.0, 10.0, 10.0, 2.0, -3.0, 10.0]);
        assert!(close(i.position[0], 10.0));
    }

    #[test]
    fn tapping_g84_reverses_spindle() {
        let (_, ops) = run("M3 S500\nG0 Z5\nG98 G84 X0 Y0 Z-6 R1 F500\nG80\nM30");
        let spindle: Vec<Spindle> = ops
            .iter()
            .filter_map(|o| match o {
                Op::Spindle { state, .. } => Some(*state),
                _ => None,
            })
            .collect();
        assert_eq!(spindle, vec![Spindle::Cw, Spindle::Ccw, Spindle::Cw]);
        let ccw = ops.iter().position(|o| matches!(o, Op::Spindle { state: Spindle::Ccw, .. })).unwrap();
        assert!(matches!(ops[ccw - 1], Op::Linear { to, .. } if to[2] == -6.0));
    }

    #[test]
    fn user_macros_expand_in_place() {
        let mut i = Interpreter::new("G0 X1\nM150 P7\nG0 X3\nM30");
        i.macros.insert(150, "G0 X#1\n(MSG,from macro)".into());
        let ops: Vec<Op> = std::iter::from_fn(|| i.next_step().unwrap()).flat_map(|s| s.ops).collect();
        assert!(matches!(ops[1], Op::Rapid { to } if to[0] == 7.0));
        assert_eq!(ops[2], Op::Message("from macro".into()));
        assert!(matches!(ops[3], Op::Rapid { to } if to[0] == 3.0));
    }

    #[test]
    fn macro_lines_after_a_probe_see_its_result() {
        let mut i = Interpreter::new("M150\nG0 X1\nM30");
        i.macros.insert(150, "G31 Z-10 F100\n#100=#2002\nG0 Z#100".into());
        let first = i.next_step().unwrap().unwrap();
        assert!(matches!(first.ops[..], [Op::Probe { .. }]));
        // The probe stopped early, at Z-3.
        i.probe_result([0.0, 0.0, -3.0, 0.0, 0.0, 0.0]);
        let rest = i.next_step().unwrap().unwrap();
        assert_eq!(rest.line, 0);
        assert_eq!(i.params.get(100), -3.0);
        assert!(matches!(rest.ops[..], [Op::Rapid { to }] if to[2] == -3.0));
        let next = i.next_step().unwrap().unwrap();
        assert_eq!(next.line, 1);
    }

    #[test]
    fn nested_macro_resumes_inner_first() {
        let mut i = Interpreter::new("M150\nM30");
        i.macros.insert(150, "M151\n(MSG,outer)".into());
        i.macros.insert(151, "G31 Z-10 F100\n(MSG,inner)".into());
        let ops: Vec<Op> = std::iter::from_fn(|| i.next_step().unwrap()).flat_map(|s| s.ops).collect();
        let msgs: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                Op::Message(m) => Some(m.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(msgs, vec!["inner", "outer"]);
    }

    #[test]
    fn canned_peck_g83() {
        let (_, ops) = run("G0 Z5\nG99 G83 X0 Y0 Z-6 R1 Q3 F100\nG80\nM30");
        let feeds: Vec<f64> = ops
            .iter()
            .filter_map(|o| match o {
                Op::Linear { to, .. } => Some(to[2]),
                _ => None,
            })
            .collect();
        assert_eq!(feeds, vec![-2.0, -5.0, -6.0]);
        let Op::Rapid { to } = &ops[ops.len() - 2] else {
            panic!()
        };
        assert_eq!(to[2], 1.0);
    }

    #[test]
    fn canned_cycles_that_would_make_millions_of_moves_are_refused() {
        for program in ["G0 Z5\nG81 X0 Y0 Z-1 R1 L1000000 F100", "G0 Z5\nG83 X0 Y0 Z-100 R1 Q0.00001 F100"] {
            let mut i = Interpreter::new(program);
            i.next_step().unwrap();
            let err = i.next_step().unwrap_err();
            assert!(err.message.contains("too many moves"), "{}", err.message);
        }
        let mut i = Interpreter::new("G0 X1 Y0\nG2 X1 Y0 I-1 J0 P100000 F100");
        i.next_step().unwrap();
        assert!(i.next_step().is_err());
    }

    #[test]
    fn subprogram_call_with_repeats() {
        let program = "G0 X0\nM98 P100 L3\nM30\nO100\nG91 G0 X1\nG90\nM99";
        let (i, _) = run(program);
        assert!(close(i.position[0], 3.0));
    }

    #[test]
    fn parameters_flow_between_lines() {
        let (i, _) = run("#100=12.5\nG0 X#100\n#101=[#100*2]\nG0 Y#101\nM30");
        assert!(close(i.position[0], 12.5));
        assert!(close(i.position[1], 25.0));
    }

    #[test]
    fn probe_sets_params() {
        let mut i = Interpreter::new("G10 L2 P1 Z-50\nG31 Z-60 F50\nM30");
        i.next_step().unwrap();
        let step = i.next_step().unwrap().unwrap();
        assert_eq!(
            step.ops,
            vec![Op::Probe {
                to: [0.0, 0.0, -110.0, 0.0, 0.0, 0.0],
                feed: 50.0
            }]
        );
        i.probe_result([0.0, 0.0, -107.5, 0.0, 0.0, 0.0]);
        assert!(close(i.params.get(num::PROBE_X + 2), -57.5));
    }

    #[test]
    fn user_m_codes_and_spindle() {
        let (_, ops) = run("S12000 M3\nM8\nM917\nM5 M9\nM30");
        assert_eq!(
            ops[0],
            Op::Spindle {
                state: Spindle::Cw,
                rpm: 12000.0
            }
        );
        assert_eq!(
            ops[1],
            Op::Coolant {
                flood: true,
                mist: false
            }
        );
        assert_eq!(
            ops[2],
            Op::UserMCode {
                code: 917,
                p: None,
                q: None
            }
        );
        assert_eq!(
            ops[3],
            Op::Spindle {
                state: Spindle::Off,
                rpm: 12000.0
            }
        );
    }

    #[test]
    fn unsupported_g_code_is_error() {
        let mut i = Interpreter::new("G12 I5");
        assert!(i.next_step().is_err());
    }

    #[test]
    fn g28_via_intermediate() {
        let (_, ops) = run("G0 X10 Z5\nG28 Z10\nM30");
        assert_eq!(
            ops[1],
            Op::Rapid {
                to: [10.0, 0.0, 10.0, 0.0, 0.0, 0.0]
            }
        );
        assert_eq!(
            ops[2],
            Op::Rapid {
                to: [10.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }
        );
    }

    fn first_error(program: &str) -> String {
        let mut i = Interpreter::new(program);
        i.run_to_end(10_000).unwrap_err().message
    }

    #[test]
    fn units_on_the_same_line_apply_to_f() {
        let (_, ops) = run("G20\nG21 G1 X1 F100\nM30");
        assert_eq!(ops[0], Op::Linear { to: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], feed: 100.0 });
    }

    #[test]
    fn a_new_program_starts_from_default_modes() {
        let mut i = Interpreter::new("G20 G91 G0 X1");
        i.run_to_end(100).unwrap();
        i.load("G0 X1\nM30");
        let ops: Vec<Op> = i.run_to_end(100).unwrap().into_iter().flat_map(|s| s.ops).collect();
        assert_eq!(ops[0], Op::Rapid { to: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0] });
    }

    #[test]
    fn canned_cycles_rise_before_moving_over() {
        let (_, ops) = run("G0 Z-2\nG81 X10 Y10 R2 Z-5 F100\nG80\nM30");
        // Straight up to R first, then over to the hole.
        assert_eq!(ops[1], Op::Rapid { to: [0.0, 0.0, 2.0, 0.0, 0.0, 0.0] });
        assert_eq!(ops[2], Op::Rapid { to: [10.0, 10.0, 2.0, 0.0, 0.0, 0.0] });
    }

    #[test]
    fn canned_cycles_need_r_and_z() {
        assert!(first_error("G81 X1 Z-5 F100").contains("needs R"));
        assert!(first_error("G81 X1 R2 Z-5 F100\nG80\nG81 X2 Z-5").contains("needs R"));
        assert!(first_error("G81 X1 R2 Z5 F100").contains("above R"));
        assert!(first_error("G93 G81 X1 R2 Z-5 F1").contains("inverse time"));
    }

    #[test]
    fn g84_is_refused_before_it_moves() {
        let mut i = Interpreter::new("M3 S500\nG84 X5 R2 Z-5 F100");
        i.spindle_reversible = false;
        let err = i.run_to_end(100).unwrap_err();
        assert_eq!(err.line, 1);
        assert!(err.message.contains("reverse"), "{}", err.message);
        assert!(first_error("M4 S500\nG84 X5 R2 Z-5 F100").contains("forward"));
        assert!(first_error("G84 X5 R2 Z-5 F100").contains("forward"));
    }

    #[test]
    fn g43_adds_the_length_wear() {
        let mut i = Interpreter::new("G43 H3\nG0 Z0\nM30");
        i.tools.insert(3, Tool { length: 25.0, length_wear: -0.02, ..Default::default() });
        let ops: Vec<Op> = i.run_to_end(100).unwrap().into_iter().flat_map(|s| s.ops).collect();
        assert!((i.state.tool_length_offset - 24.98).abs() < 1e-12, "{}", i.state.tool_length_offset);
        assert_eq!(i.state.tlo_wear, -0.02);
        assert!(matches!(ops[0], Op::Rapid { to } if (to[2] - 24.98).abs() < 1e-12), "{ops:?}");
    }

    #[test]
    fn g10_keeps_the_wear() {
        let mut i = Interpreter::new("G10 L1 P3 Z30\nG53 G0 Z50\nG10 L10 P3 Z10\nM30");
        i.tools.insert(3, Tool { length: 25.0, length_wear: 0.05, ..Default::default() });
        i.run_to_end(100).unwrap();
        // L10: the effective length (length + wear) puts machine Z50 at work Z10
        assert_eq!(i.tools[&3].length_wear, 0.05);
        assert!((i.tools[&3].effective_length() - 40.0).abs() < 1e-12, "{:?}", i.tools[&3]);
    }

    #[test]
    fn wear_is_clamped() {
        assert_eq!(Tool::check_wear(0.01), Ok(0.01));
        assert_eq!(Tool::check_wear(-1.0), Ok(-1.0));
        assert_eq!(Tool::check_wear(0.000_04), Ok(0.0));
        assert!(Tool::check_wear(1.0001).is_err());
        assert!(Tool::check_wear(-2.0).is_err());
        assert!(Tool::check_wear(f64::NAN).is_err());
    }

    #[test]
    fn g43_h0_is_no_offset() {
        let mut i = Interpreter::new("G10 L1 P3 Z25\nG43 H3\nG43 H0\nM30");
        i.run_to_end(100).unwrap();
        assert_eq!(i.state.tool_length_offset, 0.0);
        assert_eq!(i.state.tlo_tool, None);
    }

    #[test]
    fn a_work_rotation_turns_moves_and_arc_centres_about_the_work_origin() {
        let mut i = Interpreter::new("");
        i.params.set_coord_offset(0, [100.0, 200.0, -50.0, 0.0, 0.0, 0.0]);
        i.set_rotation(90.0);
        // X10 along the part's X, turned 90°: machine +Y from the origin
        let ops = i.execute_line("G0 X10 Y0 Z5").unwrap();
        match &ops[0] {
            Op::Rapid { to } => assert!(close(to[0], 100.0) && close(to[1], 210.0) && close(to[2], -45.0), "{to:?}"),
            other => panic!("{other:?}"),
        }
        let w = i.work_position();
        assert!(close(w[0], 10.0) && close(w[1], 0.0), "{w:?}");
        // only Y given: X stays where it is along the part
        match &i.execute_line("G1 Y5 F100").unwrap()[0] {
            Op::Linear { to, .. } => assert!(close(to[0], 95.0) && close(to[1], 210.0), "{to:?}"),
            other => panic!("{other:?}"),
        }
        // an arc: centre from I/J along the part's axes too
        match &i.execute_line("G3 X0 Y15 I-10 J0").unwrap()[0] {
            Op::Arc { to, center, .. } => {
                assert!(close(center[0], 95.0) && close(center[1], 200.0), "{center:?}");
                assert!(close(to[0], 85.0) && close(to[1], 200.0), "{to:?}");
            }
            other => panic!("{other:?}"),
        }
        // incremental moves turn too
        match &i.execute_line("G91 G1 X1").unwrap()[0] {
            Op::Linear { to, .. } => assert!(close(to[0], 85.0) && close(to[1], 201.0), "{to:?}"),
            other => panic!("{other:?}"),
        }
        i.execute_line("G90").unwrap();
        // G53: machine coordinates, never turned
        match &i.execute_line("G53 G0 X10 Y20").unwrap()[0] {
            Op::Rapid { to } => assert!(close(to[0], 10.0) && close(to[1], 20.0), "{to:?}"),
            other => panic!("{other:?}"),
        }
        // offsets can't be set by position while turned
        assert!(i.execute_line("G92 X0").is_err());
        assert!(i.execute_line("G10 L20 P1 X0").is_err());
        // a small turn, as Find bores measures one: a point 44 mm out lands within a hair of where it should
        let mut i = Interpreter::new("G0 X0 Y44
M30");
        i.set_rotation(-0.094);
        let to = match &i.next_step().unwrap().unwrap().ops[0] {
            Op::Rapid { to } => *to,
            other => panic!("{other:?}"),
        };
        let a = (-0.094f64).to_radians();
        assert!(close(to[0], -44.0 * a.sin()) && close(to[1], 44.0 * a.cos()), "{to:?}");
        // it is saved with the work offset: the program's end keeps it, and so does loading another
        i.run_to_end(10).unwrap();
        assert_eq!(i.rotation(), -0.094);
        i.load("G0 X1");
        assert_eq!(i.rotation(), -0.094);
        assert_eq!(i.params.persistent().get(&5230), Some(&-0.094), "kept between sessions with G54");
    }

    #[test]
    fn a_work_rotation_belongs_to_its_work_offset() {
        let mut i = Interpreter::new("M30");
        i.set_rotation(0.2);
        // G55 has none of its own; back in G54 it is there again
        i.execute_line("G55").unwrap();
        assert_eq!(i.rotation(), 0.0);
        i.execute_line("G10 L20 P0 X0 Y0").unwrap();
        i.execute_line("G54").unwrap();
        assert_eq!(i.rotation(), 0.2);
        // X/Y of a turned offset can't be set by position...
        let e = i.execute_line("G10 L20 P1 X0").unwrap_err().to_string();
        assert!(e.contains("G10 L2 P1 R0"), "{e}");
        // ...Z can, and so can another offset's X/Y
        i.execute_line("G10 L20 P1 Z0").unwrap();
        i.execute_line("G10 L2 P2 X5").unwrap();
        // G10 L2 R sets and clears it (as LinuxCNC), for the offset P names
        i.execute_line("G10 L2 P2 R-0.05").unwrap();
        assert_eq!((i.rotation(), i.params.coord_rotation(1)), (0.2, -0.05));
        i.execute_line("G10 L2 P1 R0").unwrap();
        assert_eq!(i.rotation(), 0.0);
        i.execute_line("G10 L20 P1 X0").unwrap();
        // X/Y and R in one block: the offset is set and the system left turned by R
        i.execute_line("G10 L2 P1 X10 Y20 R0.1").unwrap();
        assert_eq!((i.params.coord_offset(0)[0], i.rotation()), (10.0, 0.1));
    }

    #[test]
    fn g92_2_suspends_and_g92_3_restores() {
        let mut i = Interpreter::new("G92 X10\nG92.2\n");
        i.run_to_end(100).unwrap();
        assert_eq!(i.params.get(num::G92), 0.0);
        i.execute_line("G92.3").unwrap();
        assert_eq!(i.params.get(num::G92), -10.0);
    }

    #[test]
    fn g90_1_missing_offset_is_zero() {
        let (_, ops) = run("G90.1 G0 X10 Y0\nG3 X0 Y10 J0 F100\nM30");
        match &ops[1] {
            Op::Arc { center, .. } => assert!(close(center[0], 0.0) && close(center[1], 0.0)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn g93_needs_f_on_every_move() {
        assert!(first_error("G93 G1 X1 F2\nX2").contains("F on every"));
    }

    #[test]
    fn conflicting_codes_are_errors() {
        assert!(first_error("G0 G1 X5").contains("motion"));
        assert!(first_error("M3 M5").contains("spindle"));
        // Nothing on a rejected line takes effect.
        let mut i = Interpreter::new("");
        assert!(i.execute_line("G20 G12 X1").is_err());
        assert_eq!(i.state.units, Units::Mm);
    }

    #[test]
    fn closing_percent_ends_the_program() {
        let (i, ops) = run("%\nG0 X1\n%\nG0 X99\n");
        assert!(close(i.position[0], 1.0));
        assert!(!ops.iter().any(|op| matches!(op, Op::Rapid { to } if to[0] == 99.0)));
    }

    #[test]
    fn find_stock_comment() {
        let (_, ops) = run("(RCNC FIND_STOCK SIZE=39,20,77 AT=0,0,-1.5 TOL=0.8)\nM30");
        assert_eq!(
            ops[0],
            Op::FindStock(StockRequest { size: [39.0, 20.0, 77.0], top_centre: [0.0, 0.0, -1.5], tolerance: Some(0.8), depth: None, keep_z: false, jaw: None, jaw_at: None, vise: None, x_face: None, clear: None })
        );
        assert!(StockRequest::parse("rcnc find_stock size=1,2,3 depth=2").unwrap().is_ok());
        let r = StockRequest::parse("RCNC FIND_STOCK SIZE=25.4,98,12.2 AT=0,0,12.2 JAWX=-1 JAWZ=2.5 JAWAT=-12.5").unwrap().unwrap();
        assert_eq!((r.jaw, r.jaw_at), (Some((-1.0, 2.5)), Some(-12.5)));
        assert!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2,3 JAWAT=-1").unwrap().is_err());
        let v = StockRequest::parse("RCNC FIND_STOCK SIZE=32,77,20 AT=0,0,20 KEEPZ=1 VISE=-1 JAWAT=-12").unwrap().unwrap();
        assert_eq!((v.vise, v.jaw, v.jaw_at), (Some(-1.0), None, Some(-12.0)));
        assert!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2,3 VISE=1 JAWX=1 JAWZ=2").unwrap().is_err());
        let x = StockRequest::parse("RCNC FIND_STOCK SIZE=304.8,203.2,6 AT=0,0,6 KEEPZ=1 XFACE=-1").unwrap().unwrap();
        assert_eq!((x.x_face, x.jaw, x.vise), (Some(-1.0), None, None));
        assert!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2,3 XFACE=0").unwrap().is_err());
        assert_eq!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2,3 CLEAR=12.6").unwrap().unwrap().clear, Some(12.6));
        assert_eq!(x.clear, None);
        assert!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2,3 CLEAR=0").unwrap().is_err());
        assert!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2,3 XFACE=1 VISE=1").unwrap().is_err());
        assert!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2,3 XFACE=-1 JAWX=-1 JAWZ=2").unwrap().is_err());
        assert!(StockRequest::parse("RCNC FIND_STOCK SIZE=1,2").unwrap().is_err());
        assert!(StockRequest::parse("just a comment").is_none());
        let mut i = Interpreter::new("(RCNC FIND_STOCK SIZE=a,b,c)");
        assert!(i.next_step().is_err());
    }

    #[test]
    fn probe_z_and_find_bores_comments() {
        let (_, ops) = run("(RCNC PROBE_Z AT=-14,-44 Z=-19 SEARCH=30)\n(RCNC FIND_BORES A=-10,28 B=11,-22 D=8 TOP=-3 DEPTH=3 TOL=0.1 ROT=0.2)\nM30");
        assert_eq!(ops[0], Op::ProbeZ(ZRequest { at: [-14.0, -44.0], z: -19.0, search: Some(30.0) }));
        let Op::FindBores(b) = &ops[1] else { panic!("{ops:?}") };
        assert_eq!((b.a, b.b, b.diameter, b.top, b.depth, b.tolerance, b.rotation), ([-10.0, 28.0], [11.0, -22.0], 8.0, -3.0, 3.0, 0.1, 0.2));
        assert!(ZRequest::parse("RCNC PROBE_Z Z=1").unwrap().is_err());
        assert!(BoresRequest::parse("RCNC FIND_BORES A=0,0 B=0,0 D=8 TOP=0").unwrap().is_err());
        assert_eq!(b.clear, None);
        assert_eq!(BoresRequest::parse("RCNC FIND_BORES A=0,0 B=9,0 D=8 TOP=0 CLEAR=12.6").unwrap().unwrap().clear, Some(12.6));
        assert!(BoresRequest::parse("RCNC FIND_BORES A=0,0 B=9,0 D=8 TOP=0 CLEAR=-1").unwrap().is_err());
        assert!(ZRequest::parse("RCNC PROBE_ZED AT=0,0 Z=0").is_none());
    }

    #[test]
    fn wash_down_comment() {
        let (_, ops) = run("(RCNC WASH_DOWN)\n(rcnc wash_down passes=3)\nM30");
        let washes: Vec<_> = ops.iter().filter_map(|o| match o { Op::WashDown { passes } => Some(*passes), _ => None }).collect();
        assert_eq!(washes, [None, Some(3)]);
        let mut i = Interpreter::new("");
        assert!(i.execute_line("(RCNC WASH_DOWN PASSES=0)").is_err());
        assert!(i.execute_line("(RCNC WASH_DOWN SPEED=3)").is_err());
    }

    #[test]
    fn probe_segment_reads_up_to_the_next_tool_change() {
        let i = Interpreter::new(
            "T99 M6\n(RCNC FIND_STOCK SIZE=1,2,3 VISE=-1)\nM5\n(MSG,Blow the chips out of the two carrier bores)\nM0\n(MSG,Turn the part)\nM0\n(RCNC FIND_BORES A=0,0 B=1,0 D=8 TOP=0)\nT3 M6\n(RCNC FIND_STOCK SIZE=1,2,3)\n(MSG,bores)\nM0\nM30",
        );
        let seg = i.probe_segment(0);
        assert_eq!(seg, ProbeSegment { find_stock: true, vise: true, find_bores: true, probe_z: false, bore_stops: vec![4] });
        // after T3: no Find bores, so the bores stop isn't one
        let seg = i.probe_segment(8);
        assert_eq!(seg, ProbeSegment { find_stock: true, ..Default::default() });
    }

    #[test]
    fn a_window_runs_its_prelude_then_the_program_from_its_start_then_its_epilogue() {
        let mut i = Interpreter::new("G0 X1\nG0 X2\nG0 X3\nG0 X4\nG0 X5\nM30");
        i.start_window(2, vec!["G0 Y7".into(), "S100 M3".into()], Some(4), vec!["G0 Z9".into(), "M30".into()]).unwrap();
        assert_eq!(i.window(), Some((2, Some(4))));
        let steps = i.run_to_end(100).unwrap();
        let lines: Vec<usize> = steps.iter().map(|s| s.line).collect();
        // prelude steps report the start line, epilogue steps the op's last line
        assert_eq!(lines, vec![2, 2, 2, 3, 3, 3]);
        let to = |s: &Step| match &s.ops[0] {
            Op::Rapid { to } => [to[0], to[1], to[2]],
            op => panic!("{op:?}"),
        };
        assert_eq!(to(&steps[0]), [0.0, 7.0, 0.0]);
        assert!(matches!(steps[1].ops[0], Op::Spindle { state: Spindle::Cw, rpm } if rpm == 100.0));
        assert_eq!(to(&steps[2]), [3.0, 7.0, 0.0]);
        assert_eq!(to(&steps[3]), [4.0, 7.0, 0.0]);
        assert_eq!(to(&steps[4]), [4.0, 7.0, 9.0]);
        assert!(steps[5].ops.contains(&Op::ProgramEnd));
        assert!(i.is_finished());
        // line 5 (X5) never ran; a rewind ends the window: the whole program again
        i.rewind();
        assert_eq!(i.window(), None);
        assert_eq!(i.run_to_end(100).unwrap().len(), 6);
    }

    #[test]
    fn a_window_to_the_end_finishes_with_the_program() {
        let mut i = Interpreter::new("G0 X1\nG0 X2\nG0 X3");
        i.start_window(1, vec!["G0 Y1".into()], None, vec![]).unwrap();
        let steps = i.run_to_end(100).unwrap();
        assert_eq!(steps.iter().map(|s| s.line).collect::<Vec<_>>(), vec![1, 1, 2]);
        assert!(steps.last().unwrap().ops.contains(&Op::ProgramEnd));
        // an empty epilogue still ends there
        let mut i = Interpreter::new("G0 X1\nG0 X2\nG0 X3");
        i.start_window(0, vec![], Some(2), vec![]).unwrap();
        let steps = i.run_to_end(100).unwrap();
        assert_eq!(steps.iter().map(|s| s.line).collect::<Vec<_>>(), vec![0, 1]);
        assert!(steps.last().unwrap().ops.contains(&Op::ProgramEnd));
    }

    #[test]
    fn a_window_is_refused_where_it_cant_work() {
        let mut i = Interpreter::new("G0 X1\nM98 P100\nM30\nO100\nG0 X2\nM99");
        assert!(i.start_window(0, vec![], None, vec![]).unwrap_err().contains("subprograms"));
        let mut i = Interpreter::new("G0 X1\nG0 X2");
        assert!(i.start_window(5, vec![], None, vec![]).is_err());
        assert!(i.start_window(1, vec![], Some(1), vec![]).is_err());
        // a bad prelude line fails at the start line, saying which
        i.start_window(1, vec!["G0 X1 G1".into(), "Q".into()], None, vec![]).unwrap();
        let e = i.run_to_end(10).unwrap_err();
        assert_eq!(e.line, 1);
        assert!(e.message.contains("start-up line"), "{e}");
    }
}
