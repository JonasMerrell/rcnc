//! The machine controller: owns the backend, interpreter and planner, runs
//! programs, MDI, jogging and homing, and publishes a snapshot for the UI.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, RwLock};
use std::thread;
use std::time::Duration;

use gcode::params::num;
use gcode::{Axes, Interpreter, MotionMode, Op, Plane, Spindle, Tool, Units, AXIS_LETTERS};

use crate::backend::{AxisMove, Backend, BoardInfo, Outputs, Status};
use crate::config::MachineConfig;
use crate::planner::{op_to_moves, Generator};
use crate::sim::Clock;
use crate::probing::{self, ProbeJob, Routine, Step};
use crate::store::{self, SavedState};
use crate::trip::{Trip, TripFilter};

mod calibrate;
mod probecal;
mod findstock;
mod hometest;
mod atc;
mod toolchange;
mod vise;
mod wash;
mod wear;
mod zhome;
pub use calibrate::{CalibrateStage, CalibrateView};
pub use hometest::{stats as home_test_stats, HomeTestView};
pub use probecal::{ProbeCalShape, ProbeCalStage, ProbeCalTarget, ProbeCalView};
pub use findstock::{FindStockStage, FindStockView, ProbeRetryView, StockFound, STOCK_REFERENCE};
pub use toolchange::{AutoChangeView, ProbeChecksView, ToolChangeStage, ToolChangeView};
pub use vise::{FindViseStage, FindViseView};

/// Segments kept queued on the board while streaming (240 ms at 4 ms).
/// Small enough that feed hold reacts quickly, large enough to ride out USB hiccups.
const TARGET_QUEUE: usize = 60;
/// Moves kept buffered in the planner for look-ahead.
const LOOKAHEAD_MOVES: usize = 200;
/// Missed status replies in a row before the link counts as lost.
const POLL_RETRIES: u32 = 3;
/// A continuous jog stops unless the UI says the key or button is still
/// held this often (a lost key-up, a hung or minimised window).
const JOG_KEEPALIVE: f64 = 0.5;
/// Longest a decelerating Stop waits for the machine to come to rest before
/// it aborts anyway.
const STOP_TIMEOUT: f64 = 1.5;
/// Board and planner positions may differ by this many steps (rounding).
const POSITION_SLACK: i64 = 2;
/// Program lines read per controller cycle at most. Lines that make no
/// motion (comments, or a subprogram that loops without moving) would
/// otherwise keep the controller in one cycle for good: no status polls, no
/// E-stop input, no Stop.
const MAX_LINES_PER_CYCLE: usize = 2_000;
/// Steps a probe move may run on past where the probe input was first seen,
/// beyond its own braking distance, before rcnc stops it itself.
const PROBE_OVERRUN_SLACK: i64 = 3;

#[derive(Debug, Clone)]
pub enum Command {
    Connect,
    Disconnect,
    /// Enter E-stop: drives and outputs off. Always safe to send.
    EStop,
    /// Leave E-stop or an alarm and enable the drives. Does nothing in any
    /// other mode, so a repeated or late Reset can't skip a state.
    Reset,
    Jog {
        axis: usize,
        positive: bool,
        step: Option<f64>,
    },
    JogStop,
    /// A continuous jog's key or button is still held (see `JOG_KEEPALIVE`).
    JogAlive,
    /// Home one axis, or all axes in the configured order.
    Home(Option<usize>),
    Mdi(String),
    Load {
        name: String,
        text: String,
    },
    CycleStart,
    /// Start the loaded program partway: its start-up preamble, then from `start` (to `stop`, with the
    /// epilogue there). Only from Idle, homed, for the program and tool in the spindle it was worked out for.
    RunFrom(Box<crate::runfrom::RunFrom>),
    FeedHold,
    Stop,
    /// Set the active work offset so this axis reads zero.
    ZeroAxis(usize),
    SetFeedOverride(f64),
    /// The adaptive feed while a program runs: a share of the programmed feed, 0.3 to 2 (1 = off; over 1 only
    /// in air, never on a move going down).
    SetAdaptiveFeed(f64),
    SetRapidOverride(f64),
    SetSpindleOverride(f64),
    SetJogSpeed(f64),
    SetSoftLimits(bool),
    /// Add or replace a tool-table entry; `None` removes it. An existing tool keeps its wear: that's
    /// set by `SetToolWear` only.
    SetTool(u32, Option<Tool>),
    /// Set a tool's length and/or diameter wear, mm (`None`: unchanged), within ±`Tool::WEAR_LIMIT`.
    /// Allowed while a program runs: it applies at the next tool change, touch-off or G43, never mid-move.
    SetToolWear { tool: u32, length: Option<f64>, diameter: Option<f64> },
    /// Set the offsets of a work coordinate system (0 = G54 .. 5 = G59).
    SetWorkOffset { system: usize, offset: Axes },
    /// Drop the active work offset's rotation (Find bores saved it with the offset). Not while a program runs.
    ClearRotation,
    /// Replace the machine configuration. Reconnects the board so it gets the new settings.
    SetConfig(Box<MachineConfig>),
    /// Run a probing routine. Allowed when idle, or while a program is paused (e.g. at M6).
    Probe(ProbeJob),
    /// The new tool is loaded: carry on with the tool change, measuring it
    /// or not (`None`: as set up).
    ToolChangeContinue { measure: Option<bool> },
    /// At the touch probe's tool change: the operator ticked (or unticked) "the bores are cleaned out"
    /// and "the vise location is accurate".
    ToolChangeChecks { bores: bool, vise: bool },
    /// Start the Find stock wizard by hand (a program asks for it with a FIND_STOCK comment).
    FindStock(gcode::StockRequest),
    /// The probe is over the stock: carry on with Find stock.
    FindStockContinue,
    /// A probing step in a program failed and holds it: run the same request again from the top.
    ProbeAgain,
    /// Write a line in the message log (e.g. why the listening held the feed).
    Note(String),
    /// A probing step in a program failed a tolerance check only: set what it measured anyway and carry on.
    ProbeAccept,
    /// The tool last measured on the setter sticks out exactly this far (mm): calibrate the stick-out check.
    CalibrateStickout { stickout: f64 },
    /// A tap test measured this tool's ring: keep its frequency and damping in the tool table (allowed
    /// during a tool change).
    SetToolMode { tool: u32, hz: f64, zeta: f64 },
    /// Find stock, before Continue: touch the sides `depth` mm below the top and
    /// accept a size within `tolerance` mm of the job's.
    FindStockSettings { depth: f64, tolerance: f64 },
    /// Air cut: run programs this many mm higher than written (None: for real). Only while idle.
    SetAirCut(Option<f64>),
    /// Calibrate the Z reference with this index: with the touch probe, or
    /// (`gauge`: its thickness) a measured tool on a gauge block.
    CalibrateZ { reference: usize, gauge: Option<f64> },
    /// Homing repeatability test: home `axis` `cycles` more times, moving
    /// `away` mm off the switch in between, and report the scatter.
    HomeTest { axis: usize, cycles: usize, away: f64 },
    /// Carry on with the calibration: over the surface / on the gauge, or save.
    CalibrateContinue,
    /// Calibrate the touch probe on a known bore, cylinder, pocket, block or Z reference.
    CalibrateProbe(ProbeCalTarget),
    /// Carry on with the probe calibration: in place, measure again after the
    /// probe was turned, or save the result.
    CalibrateProbeContinue,
    /// After a shape's result: wait for the probe to be turned half a
    /// turn in the spindle, then measure again to find how far off centre it is.
    CalibrateProbeTurn,
    /// Find vise location: find the vise's fixed centre block with the touch probe.
    FindVise,
    /// Carry on with Find vise location: over the block, or save the result.
    FindViseContinue,
    /// Wash the vise and table down with the flood coolant (Tools page settings).
    WashDown,
    /// Find stock with a saved vise location (`VISE=`), before Continue: move the probe over where
    /// the stock should be, against the fixed jaw.
    FindStockOverStock,
    /// Tool rack: say what is in the spindle (`tool` 0 with `empty`: nothing; 0 without: not known).
    AtcSetSpindle { tool: u32, empty: bool },
    /// Tool rack: say whether a tool is in its pocket.
    AtcSetPocket { tool: u32, full: bool },
    /// The spindle speed the transducer hears now (None: not heard), for the tool rack's checks.
    SpindleHeard(Option<f64>),
    /// Z homes on the tool setter: the operator has jogged the spindle up clear and says it is bare.
    /// Homes Y and X, then Z on the setter (see [`crate::setterhome`]).
    HomeZOnSetter,
    /// Z homes on the tool setter: the operator says Z is at this machine Z now (by hand, against a
    /// known height), so `nose_z` can be captured the first time. Z counts as homed from here.
    SetZHere(f64),
    /// With Z homed and the spindle bare (the operator says): touch the bare nose off on the setter and
    /// keep where it touched as `setter_home.nose_z`.
    CaptureNoseZ,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Disconnected,
    EStop,
    Idle,
    Jog,
    Homing,
    Running,
    Probing,
    Alarm,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub mode: Mode,
    pub machine: Axes,
    pub work: Axes,
    /// The active work offset's rotation (degrees counter-clockwise about the work origin, 0: none): from Find
    /// bores measuring the part turned, saved with the offset until it is measured, set or cleared again.
    pub rotation: f64,
    pub coord_system: usize,
    pub tool: u32,
    pub tool_length_offset: f64,
    /// The length wear in `tool_length_offset` (from G43).
    pub tlo_wear: f64,
    /// The loaded tool's length wear in work Z now (from its setter touch-off): tool, wear mm.
    pub z_wear: Option<(u32, f64)>,
    /// A wear-only G41/G42 (`(RCNC COMP WEAR)`) is on: the radius it offsets by, mm (negative: other side).
    pub comp_wear: Option<f64>,
    pub modal: String,
    /// Line currently executing in the loaded program (0-based): the board's own line, from the segments it
    /// has played (its queue count), or the line of the action (M0, M6, a dwell, a probe) waiting now.
    pub line: Option<usize>,
    /// The furthest program line read ahead into the planner and the board's queue (0-based). Up to the
    /// look-ahead (200 moves, ~0.25 s queued on the board) past `line`: it has *not* run yet.
    pub queued_line: Option<usize>,
    pub program_name: Option<String>,
    pub program: Arc<String>,
    /// A run started partway (see [`crate::runfrom`]) is going: its start line, and the line it ends
    /// before if it runs one op only.
    pub run_window: Option<(usize, Option<usize>)>,
    pub feed_rate: f64,
    pub velocity: f64,
    pub hold: bool,
    pub paused: Option<String>,
    pub spindle: Spindle,
    pub rpm: f64,
    pub flood: bool,
    pub mist: bool,
    pub homed: [bool; 6],
    pub inputs: u32,
    pub probe_active: bool,
    pub estop_input: bool,
    pub feed_override: f64,
    /// The adaptive feed now applied (1 = none).
    pub adaptive_feed: f64,
    pub rapid_override: f64,
    pub spindle_override: f64,
    pub jog_speed: f64,
    pub soft_limits: bool,
    pub board: Option<BoardInfo>,
    pub alarm: Option<String>,
    /// Shared with the controller: copied only when a line is added.
    pub log: Arc<VecDeque<String>>,
    pub config: MachineConfig,
    pub tools: BTreeMap<u32, Tool>,
    /// G54..G59 offsets.
    pub work_offsets: [Axes; 6],
    pub g92: Axes,
    /// The guided tool change in progress.
    pub tool_change: Option<ToolChangeView>,
    /// The Find stock wizard in progress.
    pub find_stock: Option<FindStockView>,
    /// A probing step in the program failed and holds it.
    pub probe_retry: Option<ProbeRetryView>,
    /// What the last probing (Find stock, Find bores, Probe Z, a probe job) found or why it failed,
    /// until the next one.
    pub last_probe: Option<String>,
    /// A Z reference calibration in progress.
    pub calibrate: Option<CalibrateView>,
    /// A touch probe calibration in progress.
    pub probe_cal: Option<ProbeCalView>,
    /// Find vise location in progress.
    pub find_vise: Option<FindViseView>,
    /// A coolant wash-down is running.
    pub washing: bool,
    /// How far the probe's ball sits off the spindle axis, X/Y mm, as last
    /// measured while it has stayed in the spindle (None: not measured).
    pub probe_runout: Option<[f64; 2]>,
    /// The tool last measured on the setter (it can calibrate the stick-out check).
    pub last_measured_tool: Option<u32>,
    /// The last homing test, running or finished.
    pub home_test: Option<HomeTestView>,
    /// The tool in the spindle as far as the controller knows (0: unknown).
    pub loaded_tool: u32,
    /// The loaded tool has been measured on the tool setter since it went in.
    pub tool_measured: bool,
    /// Air cut: programs run this many mm higher than written.
    pub air_cut: Option<f64>,
    /// User M-code macros, for the preview.
    pub macros: Arc<HashMap<u32, String>>,
    /// Persistent parameters (work offsets, G28/G30 homes, G92), for the preview.
    pub params: BTreeMap<u32, f64>,
    /// The spindle can run in reverse (M4, G84).
    pub spindle_reversible: bool,
    /// The tool rack: what is in the spindle and which pockets are full.
    pub atc: crate::atc::AtcState,
    /// Controller clock when this snapshot was taken; it stops moving if the
    /// controller thread dies.
    pub time: f64,
    /// A Stop is waiting for the machine to slow down.
    pub stopping: bool,
}

/// Where and what was last saved, so only changes get written.
struct Persist {
    dir: PathBuf,
    /// What was last handed to the saver (None: write it again).
    state: Option<SavedState>,
    config: Option<MachineConfig>,
    checked_at: f64,
    saver: store::Saver,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum HomePhase {
    /// Fast, toward the switch.
    Seek,
    /// Off the switch by `home_pulloff`.
    PullOff,
    /// Slowly back onto the switch: the precise touch.
    Latch,
    /// Slowly off it again until it releases.
    BackOff,
    /// Away by `home_clearance`; the axis is then at its home position.
    Clear,
    /// Homing test: away from the switch before homing again.
    Away,
}

#[derive(Debug)]
enum Wait {
    None,
    /// All queued motion finished and the board idle.
    Motion,
    Until(f64),
    Pause(String),
    /// Paused for a tool change; Cycle Start may touch the new tool off first.
    ToolChange(String),
    Probe,
    /// A routine (the guided tool change) runs in its place.
    Routine,
    /// A probing step failed: held until Probe again, Accept anyway or Stop.
    ProbeRetry,
}

enum Source {
    Program,
    Mdi,
}

struct Exec {
    source: Source,
    pending: VecDeque<(usize, Op)>,
    wait: Wait,
    /// Planner received the last move of the program/MDI.
    exhausted: bool,
    line: usize,
    /// The furthest line handed to the planner (or run as an action).
    queued: usize,
    /// An error found while reading ahead: the moves before it still run,
    /// then the alarm is raised with the machine at rest.
    fault: Option<String>,
    /// The program has finished (said so); what still runs is the rack putting the tool away.
    finished: bool,
}

pub struct Controller {
    backend: Box<dyn Backend>,
    clock: Arc<dyn Clock>,
    config: MachineConfig,
    interp: Interpreter,
    generator: Generator,
    mode: Mode,
    status: Status,
    outputs: Outputs,
    exec: Option<Exec>,
    home: VecDeque<usize>,
    home_phase: HomePhase,
    /// Board position where the slow approach found the switch, and where
    /// it released, this home.
    home_latch_at: i64,
    home_release_at: i64,
    home_test: Option<HomeTestView>,
    homed: [bool; 6],
    spindle_override: f64,
    board: Option<BoardInfo>,
    alarm: Option<String>,
    log: Arc<VecDeque<String>>,
    program_name: Option<String>,
    program: Arc<String>,
    persist: Option<Persist>,
    routine: Option<Routine>,
    /// The single-axis move a routine step is waiting on: (step, target).
    routine_move: Option<(RoutineMove, f64)>,
    /// Mode to return to when the routine ends.
    routine_return: Mode,
    /// The routine waits for the operator.
    routine_waiting: bool,
    /// The routine waits until this time.
    routine_until: Option<f64>,
    tool_change: Option<toolchange::ToolChange>,
    /// Homing Z on the tool setter: a home waiting for Y and X.
    z_home: zhome::ZHome,
    find_stock: Option<FindStockView>,
    calibrate: Option<CalibrateView>,
    probe_cal: Option<ProbeCalView>,
    find_vise: Option<FindViseView>,
    wash: Option<wash::Wash>,
    /// The loaded probe's ball offset from the spindle axis, measured since it went in.
    probe_runout: Option<[f64; 2]>,
    /// The checks the operator made when the touch probe was loaded (the stylus tapped, the bores
    /// cleaned out, the vise location trusted), for the probing cycles up to the next tool change.
    probe_checks: Option<toolchange::ProbeChecks>,
    /// Tests: the operator makes the probe's checks at its tool change before pressing Continue
    /// (tests of the checks themselves turn this off).
    #[cfg(test)]
    test_operator_checks: bool,
    /// The last tool measured on the setter and the machine Z its tip touched at (for the stick-out check).
    last_setter_hit: Option<(u32, f64)>,
    /// The program's last (MSG,...), for an M0 that follows it.
    last_message: Option<String>,
    /// An automatic probing request (Probe Z, Find bores) runs in place of the program.
    auto_probe: bool,
    /// The request running now (to run again if it fails), what it measured if it failed only a
    /// tolerance, and the machine Z the probe goes back up to if it fails.
    probe_again: Option<findstock::ProbeAgain>,
    probe_accept: Option<findstock::Accept>,
    probe_safe_z: Option<f64>,
    /// A probing step in the program failed: the program waits for the operator.
    probe_retry: Option<findstock::ProbeRetry>,
    last_probe: Option<String>,
    /// The tool in the spindle has been measured on the setter since it was loaded.
    pub(crate) tool_measured: bool,
    /// Machine Z of the last setter touch of the tool in the spindle.
    pub(crate) setter_hit: Option<f64>,
    /// The length wear the setter touch-offs put into work Z.
    z_wear: Option<wear::ZWear>,
    /// The Z reference that zeroes each work offset (G54…G59), once a program or Find stock named one: every
    /// tool measured sets Z in all of them, so one program can cut in two vise stations (G54 and G55).
    pub(crate) cs_references: [Option<String>; 6],
    /// Mode to go back to when a jog ends (a jog during Find stock).
    jog_return: Option<Mode>,
    /// The top of Z's travel, found by homing Z at its top: nothing may be
    /// commanded above it.
    z_top: Option<f64>,
    /// Air cut: the program's moves run this much higher. Tool changes,
    /// probing and G53 moves near the top of Z stay where they are.
    air_cut: Option<f64>,
    /// G64 / G61 from the program; None: the profile's constant velocity setting.
    path_blend: Option<bool>,
    /// The tool in the spindle, as far as the controller knows (0: unknown).
    loaded_tool: u32,
    /// The tool rack's state, kept between runs.
    pub(crate) atc: crate::atc::AtcState,
    /// The spindle speed last heard by the transducer and when (controller clock).
    pub(crate) heard_rpm: Option<(f64, f64)>,
    /// Status polls that failed in a row.
    poll_failures: u32,
    /// A Stop is decelerating; abort at this time if it hasn't stopped by then.
    stopping: Option<f64>,
    /// Last time the UI said a continuous jog is still held.
    jog_alive: f64,
    jog_continuous: bool,
    /// Where a probe job started while a program was paused, and the Z
    /// program offset then, to go back before the program carries on.
    routine_resume: Option<(Axes, f64)>,
    /// The probe or guarded move running now, watched from the status polls.
    probe_watch: Option<ProbeWatch>,
    /// Probe input glitches ridden through since start-up.
    glitch_count: u32,
    macros: Arc<HashMap<u32, String>>,
    /// The board's line when the last program action ran, until the board reports another (it has
    /// played a move streamed since): before that its line is an old one.
    board_line_after_action: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
enum RoutineMove {
    Guarded(usize),
    Free,
    Probe(usize, bool),
    /// A probe that may end without a touch (see `Step::Seek`).
    Seek(usize),
}

impl Controller {
    pub fn new(config: MachineConfig, backend: Box<dyn Backend>, clock: Arc<dyn Clock>) -> Self {
        let period = backend.segment_period();
        Controller {
            generator: Generator::new(config.clone(), period, [0.0; 6]),
            backend,
            clock,
            config,
            interp: Interpreter::new(""),
            mode: Mode::Disconnected,
            status: Status::default(),
            outputs: Outputs::default(),
            exec: None,
            home: VecDeque::new(),
            home_phase: HomePhase::Seek,
            home_latch_at: 0,
            home_release_at: 0,
            home_test: None,
            homed: [false; 6],
            spindle_override: 1.0,
            board: None,
            alarm: None,
            log: Arc::new(VecDeque::new()),
            program_name: None,
            program: Arc::new(String::new()),
            persist: None,
            routine: None,
            routine_move: None,
            routine_return: Mode::Idle,
            routine_waiting: false,
            routine_until: None,
            tool_change: None,
            z_home: Default::default(),
            find_stock: None,
            calibrate: None,
            probe_cal: None,
            find_vise: None,
            wash: None,
            probe_runout: None,
            probe_checks: None,
            #[cfg(test)]
            test_operator_checks: true,
            last_setter_hit: None,
            last_message: None,
            auto_probe: false,
            probe_again: None,
            probe_accept: None,
            probe_safe_z: None,
            probe_retry: None,
            last_probe: None,
            tool_measured: false,
            setter_hit: None,
            z_wear: None,
            cs_references: Default::default(),
            jog_return: None,
            air_cut: None,
            path_blend: None,
            z_top: None,
            loaded_tool: 0,
            atc: Default::default(),
            heard_rpm: None,
            poll_failures: 0,
            stopping: None,
            jog_alive: 0.0,
            jog_continuous: false,
            routine_resume: None,
            probe_watch: None,
            glitch_count: 0,
            macros: Arc::new(HashMap::new()),
            board_line_after_action: None,
        }
        .with_interp_config()
    }

    fn with_interp_config(mut self) -> Self {
        self.interp.spindle_reversible = self.config.spindle_reversible;
        self
    }

    /// Keep the tool table, work offsets and machine config in `dir`, loading
    /// what was saved there before. Changes are written within a second.
    pub fn persist_to(&mut self, dir: PathBuf) {
        match store::load::<SavedState>(&dir.join("state.json")) {
            Ok(Some(state)) => {
                self.interp.tools = state.tools.clone();
                for (&k, &v) in &state.params {
                    if num::PERSISTENT.contains(&k) {
                        self.interp.params.set(k, v);
                    }
                }
                self.interp.state.coord_system =
                    (self.interp.params.get(num::COORD_SYSTEM) as usize).clamp(1, 6) - 1;
                // The rack remembers what was in the spindle: without it every restart would
                // need the first change made by hand.
                self.atc = state.atc.clone();
                if self.config.atc.enabled && self.atc.spindle_tool != 0 {
                    self.loaded_tool = self.atc.spindle_tool;
                    self.info(format!("Tool rack: T{} was in the spindle when rcnc last ran; correct it on the Tools page if that has changed", self.loaded_tool));
                }
            }
            Ok(None) => {
                // A new tool table starts with the touch probe in it.
                let t = self.config.probing.probe_tool;
                if t != 0 {
                    self.interp.tools.insert(t, probing::probe_tool_entry(&self.config.probing));
                }
            }
            Err(e) => {
                // Keep the unreadable file: the next save would overwrite the
                // tool table and offsets in it.
                let kept = store::set_aside(&dir.join("state.json"));
                self.info(format!("Alarm: could not load the saved tools and offsets ({e}); {kept}"));
                self.alarm = Some("Saved tools and offsets could not be loaded; check the tool table and work offsets".into());
            }
        }
        self.load_macros(&dir.join("macros"));
        self.persist = Some(Persist {
            dir,
            state: Some(self.saved_state()),
            config: Some(self.config.clone()),
            checked_at: f64::NEG_INFINITY,
            saver: store::Saver::new(),
        });
    }

    /// Load user M-code macros: files named like `M150.nc` (or `.ngc`, `.txt`)
    /// hold G-code that runs in place of that M-code.
    pub fn load_macros(&mut self, dir: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        self.interp.macros.clear();
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let code = stem.strip_prefix(['M', 'm']).and_then(|n| n.parse::<u32>().ok());
            if let (Some(code), true) = (code, matches!(ext.as_str(), "nc" | "ngc" | "txt")) {
                match std::fs::read_to_string(&path) {
                    Ok(text) => {
                        self.interp.macros.insert(code, text);
                    }
                    Err(e) => self.info(format!("Could not read macro {}: {e}", path.display())),
                }
            }
        }
        self.macros = Arc::new(self.interp.macros.clone());
        if !self.interp.macros.is_empty() {
            let mut codes: Vec<_> = self.interp.macros.keys().map(|c| format!("M{c}")).collect();
            codes.sort();
            self.info(format!("Macros: {}", codes.join(", ")));
        }
    }

    fn saved_state(&self) -> SavedState {
        SavedState {
            tools: self.interp.tools.clone(),
            params: self.interp.params.persistent(),
            atc: self.atc.clone(),
        }
    }

    /// Hand any unsaved change to the saver now.
    fn autosave_now(&mut self) {
        if let Some(p) = &mut self.persist {
            p.checked_at = f64::NEG_INFINITY;
        }
        self.autosave();
    }

    fn autosave(&mut self) {
        let now = self.clock.now();
        let Some(p) = &self.persist else { return };
        if now - p.checked_at < 1.0 {
            return;
        }
        let state = self.saved_state();
        let p = self.persist.as_mut().unwrap();
        p.checked_at = now;
        let mut errors = p.saver.errors();
        if !errors.is_empty() {
            // Write both again, later rather than flooding the log every second.
            p.state = None;
            p.config = None;
            p.checked_at = now + 30.0;
        } else {
            if p.state.as_ref() != Some(&state) {
                match p.saver.save(&p.dir.join("state.json"), &state) {
                    Ok(()) => p.state = Some(state),
                    Err(e) => errors.push(e),
                }
            }
            if p.config.as_ref() != Some(&self.config) {
                match p.saver.save(&p.dir.join("machine.json"), &self.config) {
                    Ok(()) => p.config = Some(self.config.clone()),
                    Err(e) => errors.push(e),
                }
            }
        }
        for e in errors {
            self.info(format!("Could not save settings: {e}"));
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Wait until settings handed to the saver are on disk.
    pub fn wait_for_saves(&self) {
        if let Some(p) = &self.persist {
            p.saver.wait();
        }
    }

    pub fn interpreter(&self) -> &Interpreter {
        &self.interp
    }

    pub(crate) fn info(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        if let Some(p) = &self.persist {
            store::append_log(&p.dir, &msg);
        }
        let log = Arc::make_mut(&mut self.log);
        log.push_back(msg);
        while log.len() > 200 {
            log.pop_front();
        }
    }

    fn clear_routine(&mut self) {
        self.routine = None;
        self.routine_move = None;
        self.routine_waiting = false;
        self.routine_until = None;
        self.routine_resume = None;
        self.tool_change = None;
        self.z_home.pending = false;
        self.find_stock = None;
        self.calibrate = None;
        self.probe_cal = None;
        self.find_vise = None;
        self.wash = None;
        self.auto_probe = false;
        self.probe_again = None;
        self.probe_accept = None;
        self.probe_safe_z = None;
        self.probe_retry = None;
        self.jog_return = None;
    }

    /// Abort all motion, switch the spindle and coolant off and rewind the
    /// program. The interpreter forgets the spindle and coolant too, so a
    /// later S word or Cycle Start doesn't quietly turn them back on.
    fn drop_motion(&mut self) {
        self.clear_routine();
        let _ = self.backend.abort();
        self.generator.clear();
        self.generator.hold = false;
        self.exec = None;
        self.stopping = None;
        self.jog_continuous = false;
        self.probe_watch = None;
        self.home.clear();
        self.outputs.spindle_on = false;
        self.outputs.flood = false;
        self.outputs.mist = false;
        let st = &mut self.interp.state;
        st.spindle = Spindle::Off;
        st.flood = false;
        st.mist = false;
        self.interp.rewind();
    }

    fn raise(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.drop_motion();
        self.info(format!("Alarm: {msg}"));
        self.alarm = Some(msg);
        self.mode = Mode::Alarm;
    }

    fn machine_position(&self) -> Axes {
        self.config.from_steps(&self.status.position)
    }

    fn sync_position(&mut self) {
        let pos = self.machine_position();
        // In an air cut the interpreter works where the program thinks the machine is.
        let mut program = pos;
        program[2] -= self.air_cut.unwrap_or(0.0);
        self.interp.position = program;
        self.generator.reset_position(pos);
    }


    fn is_ready(&self) -> bool {
        matches!(self.mode, Mode::Idle)
    }

    pub fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Connect => {
                if self.mode == Mode::Disconnected {
                    self.connect();
                }
            }
            Command::EStop => {
                if self.mode == Mode::Disconnected {
                    // The link may be gone, but try anyway.
                    let _ = self.backend.abort();
                } else {
                    self.enter_estop("E-stop pressed");
                }
            }
            Command::Disconnect => {
                self.drop_motion();
                self.outputs = Outputs::default();
                self.backend.disconnect();
                self.mode = Mode::Disconnected;
                self.board = None;
            }
            Command::Reset => self.reset(),
            Command::Jog {
                axis,
                positive,
                step,
            } => self.jog(axis, positive, step),
            Command::JogStop => {
                // Sent even if the mode already reads Idle: a stale status can
                // make a jog look finished while the axis still runs.
                if matches!(self.mode, Mode::Jog | Mode::Idle) {
                    let _ = self.backend.stop_axis_move();
                }
                self.jog_continuous = false;
            }
            Command::JogAlive => self.jog_alive = self.clock.now(),
            Command::Home(axis) => {
                if let Some(t) = &mut self.home_test {
                    t.running = false;
                }
                self.start_homing(axis)
            }
            Command::HomeTest { axis, cycles, away } => self.start_home_test(axis, cycles, away),
            Command::Mdi(text) => self.mdi(&text),
            Command::Load { name, text } => {
                if matches!(self.mode, Mode::Running | Mode::Homing | Mode::Probing) {
                    self.info(format!("Cannot load {name} while the machine is running"));
                    return;
                }
                self.interp.load(&text);
                self.probe_checks = None;
                self.tools_from_header(&text);
                self.program = Arc::new(text);
                self.info(format!("Loaded {name}"));
                self.program_name = Some(name);
            }
            Command::CycleStart => self.cycle_start(),
            Command::RunFrom(run) => self.run_from(*run),
            Command::FeedHold => self.feed_hold(),
            Command::Note(msg) => self.info(msg),
            Command::Stop => self.stop(),
            Command::ZeroAxis(axis) => {
                if self.is_ready() && axis < AXIS_LETTERS.len() {
                    if axis < 2 {
                        // X/Y zeroed by hand: a new setup, the turn Find bores measured no longer belongs to it
                        self.clear_rotation();
                    }
                    let line = format!("G10 L20 P0 {}0", AXIS_LETTERS[axis]);
                    if let Err(e) = self.interp.execute_line(&line) {
                        self.info(e.to_string());
                    }
                }
            }
            Command::SetFeedOverride(v) => {
                self.generator.feed_override = v.clamp(0.0, 3.0);
                if self.generator.feed_override == 0.0 {
                    // Single-axis moves can't slow down to 0%; hold them like Feed Hold.
                    self.hold_axis_move("feed override at 0%");
                }
            }
            // only a running program's feed moves: never a jog, a probe or a routine
            Command::SetAdaptiveFeed(v) => self.generator.adaptive = if self.mode == Mode::Running { v.clamp(0.3, 2.0) } else { 1.0 },
            Command::SetRapidOverride(v) => self.generator.rapid_override = v.clamp(0.0, 1.0),
            Command::SetSpindleOverride(v) => self.spindle_override = v.clamp(0.0, 2.0),
            Command::SetJogSpeed(v) => self.config.jog_speed = v.clamp(0.001, 1.0),
            Command::SetSoftLimits(on) => {
                if on {
                    let mut c = self.config.clone();
                    c.soft_limits = true;
                    if let Err(e) = c.validate() {
                        return self.info(format!("Soft limits not turned on: {e}"));
                    }
                }
                self.config.soft_limits = on;
            }
            Command::SetTool(n, tool) => {
                if !(self.is_ready() || self.paused_at_rest() || matches!(self.mode, Mode::EStop | Mode::Disconnected | Mode::Alarm)) {
                    return self.info("Stop the machine (or pause at M0/M6) before changing the tool table");
                }
                match tool {
                    Some(mut t) => {
                        // the wear is SetToolWear's, never overwritten by a whole-tool edit
                        if let Some(old) = self.interp.tools.get(&n) {
                            t.length_wear = old.length_wear;
                            t.diameter_wear = old.diameter_wear;
                        } else {
                            t.length_wear = 0.0;
                            t.diameter_wear = 0.0;
                        }
                        // Keep an active G43 offset in step with an edited length (its wear as G43 took it).
                        if self.interp.state.tlo_tool == Some(n) {
                            self.interp.state.tool_length_offset = t.length + self.interp.state.tlo_wear;
                        }
                        self.interp.tools.insert(n, t);
                    }
                    None => {
                        self.interp.tools.remove(&n);
                    }
                }
            }
            Command::SetToolWear { tool, length, diameter } => self.set_tool_wear(tool, length, diameter),
            Command::SetWorkOffset { system, offset } => {
                if system < 6 && !matches!(self.mode, Mode::Running) {
                    let before = self.interp.params.coord_offset(system);
                    self.interp.params.set_coord_offset(system, offset);
                    if before[0] != offset[0] || before[1] != offset[1] {
                        self.clear_rotation_of(system);
                    }
                }
            }
            Command::ClearRotation => {
                if !matches!(self.mode, Mode::Running | Mode::Probing) {
                    self.clear_rotation();
                }
            }
            Command::SetConfig(config) => self.set_config(*config),
            Command::Probe(job) => self.start_probe(job),
            Command::ToolChangeContinue { measure } => self.tool_change_continue(measure),
            Command::ToolChangeChecks { bores, vise } => self.tool_change_checks(bores, vise),
            Command::FindStock(request) => {
                if self.is_ready() {
                    self.start_find_stock(request);
                } else {
                    self.info("Find stock needs the machine idle");
                }
            }
            Command::FindStockContinue => self.find_stock_continue(),
            Command::ProbeAgain => self.probe_again(),
            Command::ProbeAccept => self.probe_accept(),
            Command::CalibrateStickout { stickout } => self.calibrate_stickout(stickout),
            Command::SetToolMode { tool, hz, zeta } => {
                let t = self.interp.tools.entry(tool).or_default();
                (t.mode_hz, t.mode_zeta) = (hz, zeta);
                self.report(format!("T{tool} tap test: rings at {hz:.0} Hz, damping {zeta:.3}; kept in the tool table"));
            }
            Command::FindStockSettings { depth, tolerance } => self.find_stock_settings(depth, tolerance),
            Command::CalibrateZ { reference, gauge } => self.start_calibrate(reference, gauge),
            Command::CalibrateContinue => self.calibrate_continue(),
            Command::CalibrateProbe(target) => self.start_probe_cal(target),
            Command::CalibrateProbeContinue => self.probe_cal_continue(),
            Command::CalibrateProbeTurn => self.probe_cal_turn(),
            Command::FindVise => self.start_find_vise(),
            Command::FindViseContinue => self.find_vise_continue(),
            Command::WashDown => self.start_wash_down(None),
            Command::AtcSetSpindle { tool, empty } => self.atc_set_spindle(tool, empty),
            Command::AtcSetPocket { tool, full } => self.atc_set_pocket(tool, full),
            Command::SpindleHeard(rpm) => self.heard_rpm = rpm.map(|r| (r, self.clock.now())),
            Command::FindStockOverStock => self.find_stock_over_stock(),
            Command::HomeZOnSetter => self.start_setter_home(),
            Command::SetZHere(z) => self.set_z_here(z),
            Command::CaptureNoseZ => self.start_nose_capture(),
            Command::SetAirCut(lift) => {
                if !self.is_ready() {
                    return self.info("Air cut can only be switched while the machine is idle");
                }
                self.air_cut = lift.filter(|l| *l > 0.0);
                self.sync_position();
                self.info(match self.air_cut {
                    Some(l) => format!("Air cut: programs run {l} mm above the work"),
                    None => "Air cut off: programs cut for real".to_string(),
                });
            }
        }
    }

    fn set_config(&mut self, config: MachineConfig) {
        if matches!(self.mode, Mode::Running | Mode::Homing | Mode::Jog | Mode::Probing) {
            self.info("Stop the machine before changing settings");
            return;
        }
        if config == self.config {
            return;
        }
        if let Err(e) = config.validate() {
            self.info(format!("Settings not applied: {e}"));
            return;
        }
        self.interp.spindle_reversible = config.spindle_reversible;
        let pos = self.machine_position();
        // The board takes axis and pin settings at connect time.
        let reconnect = config.axes != self.config.axes
            || config.probe != self.config.probe
            || config.estop != self.config.estop;
        let (feed, rapid) = (self.generator.feed_override, self.generator.rapid_override);
        self.config = config;
        self.generator = Generator::new(self.config.clone(), self.backend.segment_period(), pos);
        self.generator.feed_override = feed;
        self.generator.rapid_override = rapid;
        if reconnect {
            self.info("Settings applied");
        }
        if reconnect && self.mode != Mode::Disconnected {
            // The board takes axis settings at connect time.
            self.backend.disconnect();
            self.mode = Mode::Disconnected;
            self.connect();
        }
    }

    /// A program is paused (M0, M1, M6 or a failed touch-off) with the machine at rest.
    fn paused_at_rest(&self) -> bool {
        self.mode == Mode::Running
            && matches!(&self.exec, Some(Exec { wait: Wait::Pause(_) | Wait::ToolChange(_), .. }))
            && self.generator.is_idle()
            && self.status.idle
    }

    fn start_probe(&mut self, job: ProbeJob) {
        let paused = self.paused_at_rest();
        if self.generator.feed_override == 0.0 {
            return self.info("Feed override is at 0%");
        }
        if !(self.is_ready() || paused) {
            self.info("Probing needs the machine idle, or a program paused");
            return;
        }
        let Some(probe) = self.config.probe else {
            return self.info("No probe input is configured");
        };
        if probe.is_active(self.status.inputs) {
            return self.info("Probe is already touching; check its connection");
        }
        self.sync_position();
        self.info(format!("{} started", job.name()));
        // A paused program carries on from where it stopped, not from the probe's end position.
        self.routine_resume = paused.then(|| (self.machine_position(), self.interp.program_offset()[2]));
        self.routine = Some(probing::build(job, &self.config.probing, self.machine_position()));
        self.routine_move = None;
        self.routine_return = self.mode;
        self.mode = Mode::Probing;
        self.routine_step();
    }

    /// Advance the probing routine; called when the board is idle.
    fn routine_step(&mut self) {
        if self.routine_waiting {
            return;
        }
        if let Some(t) = self.routine_until {
            if self.clock.now() < t {
                return;
            }
            self.routine_until = None;
        }
        let pos = self.machine_position();
        let probe_hit = self.config.probe.is_some_and(|p| p.is_active(self.status.inputs));
        if let Some((m, target)) = self.routine_move.take() {
            match m {
                RoutineMove::Guarded(axis) if probe_hit && (pos[axis] - target).abs() > 0.01 => {
                    return self.end_routine(Err(format!(
                        "Probe touched during a {} move",
                        AXIS_LETTERS[axis]
                    )));
                }
                RoutineMove::Probe(axis, record) => {
                    if !probe_hit {
                        return self.end_routine(Err("Probe search finished without touching".into()));
                    }
                    if let (true, Some(routine)) = (record, &mut self.routine) {
                        routine.hits.push(pos[axis]);
                    }
                }
                RoutineMove::Seek(axis) => {
                    if let Some(routine) = &mut self.routine {
                        routine.hits.push(if probe_hit { pos[axis] } else { f64::NAN });
                    }
                }
                _ => {}
            }
        }
        loop {
            let pos = self.machine_position();
            let Some(routine) = &mut self.routine else { return };
            let Some(step) = routine.steps.pop_front() else {
                return self.end_routine(Ok(()));
            };
            let hits = routine.hits.clone();
            let (axis, to, feed, kind) = match step {
                Step::Then(f) => {
                    match f(self, &hits) {
                        Ok(more) => {
                            let Some(routine) = self.routine.as_mut() else { return };
                            for s in more.into_iter().rev() {
                                routine.steps.push_front(s);
                            }
                            continue;
                        }
                        Err(e) => return self.end_routine(Err(e)),
                    }
                }
                Step::Wait(seconds) => {
                    if seconds > 0.0 {
                        self.routine_until = Some(self.clock.now() + seconds);
                        return;
                    }
                    continue;
                }
                Step::Operator => {
                    self.routine_waiting = true;
                    return;
                }
                Step::MoveTo { axis, to, feed, guarded } => (axis, to, feed, guarded),
                Step::MoveBy { axis, by, feed, guarded } => (axis, pos[axis] + by, feed, guarded),
                Step::Probe { axis, by, feed, record } => {
                    let mut p = pos;
                    p[axis] += by;
                    if let Some(violation) = self.config.soft_limit_violation(&p) {
                        return self.end_routine(Err(format!("probe move outside {} soft limit", AXIS_LETTERS[violation])));
                    }
                    match self.routine_axis_move(axis, pos[axis] + by, feed, true) {
                        Ok(()) => self.routine_move = Some((RoutineMove::Probe(axis, record), pos[axis] + by)),
                        Err(e) => return self.end_routine(Err(e)),
                    }
                    return;
                }
                Step::Seek { axis, by, feed } => {
                    let mut p = pos;
                    p[axis] += by;
                    if let Some(violation) = self.config.soft_limit_violation(&p) {
                        return self.end_routine(Err(format!("probe move outside {} soft limit", AXIS_LETTERS[violation])));
                    }
                    match self.routine_axis_move(axis, pos[axis] + by, feed, true) {
                        Ok(()) => self.routine_move = Some((RoutineMove::Seek(axis), pos[axis] + by)),
                        Err(e) => return self.end_routine(Err(e)),
                    }
                    return;
                }
                Step::FeedTo { axis, to, feed } => {
                    if (to - pos[axis]).abs() < 1e-6 {
                        continue;
                    }
                    let mut p = pos;
                    p[axis] = to;
                    if let Some(violation) = self.config.soft_limit_violation(&p) {
                        return self.end_routine(Err(format!("move outside {} soft limit", AXIS_LETTERS[violation])));
                    }
                    match self.routine_axis_move_at(axis, to, feed, false, 1.0) {
                        Ok(()) => self.routine_move = Some((RoutineMove::Free, to)),
                        Err(e) => return self.end_routine(Err(e)),
                    }
                    return;
                }
            };
            if (to - pos[axis]).abs() < 1e-6 {
                continue;
            }
            if let Some(violation) = {
                let mut p = pos;
                p[axis] = to;
                self.config.soft_limit_violation(&p)
            } {
                return self.end_routine(Err(format!("move outside {} soft limit", AXIS_LETTERS[violation])));
            }
            match self.routine_axis_move(axis, to, feed, kind) {
                Ok(()) => {
                    let m = if kind { RoutineMove::Guarded(axis) } else { RoutineMove::Free };
                    self.routine_move = Some((m, to));
                }
                Err(e) => return self.end_routine(Err(e)),
            }
            return;
        }
    }

    /// The highest machine Z anything may command once Z is homed at the top:
    /// where homing leaves it, just under the home switch. Above it is the
    /// switch, then the limit.
    pub(crate) fn z_ceiling(&self) -> Option<f64> {
        self.z_top.filter(|_| self.homed[2])
    }

    fn routine_axis_move(&mut self, axis: usize, to: f64, feed: f64, stop_on_probe: bool) -> Result<(), String> {
        self.routine_axis_move_at(axis, to, feed, stop_on_probe, self.axis_override())
    }

    /// `scale`: the share of `feed` to move at (the feed override, or 1 for a move that must keep its feed).
    fn routine_axis_move_at(&mut self, axis: usize, to: f64, feed: f64, stop_on_probe: bool, scale: f64) -> Result<(), String> {
        // Lifts and returns (tool change, probing) go no higher than the top of Z.
        let to = match self.z_ceiling() {
            Some(top) if axis == 2 && to > top => top,
            _ => to,
        };
        let from = self.machine_position()[axis];
        let probe = self.config.probe.ok_or("no probe input configured")?;
        if stop_on_probe && probe.is_active(self.status.inputs) {
            return Err("Probe is touching before the move".into());
        }
        let a = &self.config.axes[axis];
        let spu = a.steps_per_unit;
        let m = AxisMove {
            axis,
            positive: to > from,
            steps: ((to - from).abs() * spu).round() as u32,
            velocity: (feed / 60.0 * scale).min(a.max_velocity) * spu,
            acceleration: a.acceleration * spu,
            stop_on: stop_on_probe.then_some((probe, true)),
        };
        if m.steps == 0 {
            return Ok(());
        }
        self.send_axis_move(m)
    }

    /// Start a single-axis move; one that stops on the probe is watched (see `watch_probe`).
    fn send_axis_move(&mut self, m: AxisMove) -> Result<(), String> {
        self.backend.axis_move(&m).map_err(|e| e.to_string())?;
        self.status.idle = false;
        let (now, confirm) = (self.clock.now(), self.config.probing.trip_confirm_ms);
        self.probe_watch = m.stop_on.map(|_| ProbeWatch::new(&m, self.status.position[m.axis], now, confirm));
        Ok(())
    }

    /// The board stops a probe move on the probe input by itself. Check it
    /// did: if the axis keeps going past the point where the input was first
    /// seen by more than its braking distance, stop it from here and fail
    /// the probe (a wrong pin or polarity setting, or a board that ignores
    /// the stop pin, would otherwise drive the probe on until its move
    /// ends). Also notes where the touch happened, between two polls, for the log.
    fn watch_probe(&mut self) {
        let Some(w) = &mut self.probe_watch else { return };
        let pos = self.status.position[w.axis];
        let touching = self.config.probe.is_some_and(|p| p.is_active(self.status.inputs));
        match w.first_seen {
            None if touching => w.first_seen = Some(pos),
            None => w.last_clear = pos,
            // On, then off again while the axis still moves: a glitch only these polls saw (the
            // board didn't stop on it). It mustn't count as the touch, or the overrun check below.
            Some(seen) if !touching && !self.status.idle => {
                let t = self.clock.now() - w.started;
                w.first_seen = None;
                w.last_clear = pos;
                w.glitches += 1;
                let n = w.glitches;
                let mm = seen as f64 / self.config.axes[w.axis].steps_per_unit;
                let axis = AXIS_LETTERS[w.axis];
                self.glitch_count += 1;
                let total = self.glitch_count;
                self.info(format!(
                    "Probe: glitch {n} on this move ({total} since start-up): the input was on at {axis}{mm:.4}, {t:.3} s into the move, and off again with the board still moving (ignored)"
                ));
            }
            Some(_) if !touching => {}
            Some(seen) => {
                let past = (pos - seen) * w.dir;
                if past > w.braking + PROBE_OVERRUN_SLACK {
                    let axis = AXIS_LETTERS[w.axis];
                    self.probe_watch = None;
                    self.info(format!(
                        "Warning: the board kept moving {axis} {past} steps after the probe input came on; rcnc stopped it. Check the probe pin settings"
                    ));
                    // Where it stopped is not where it touched: fail the probe.
                    self.hold_axis_move("the board did not stop on the probe input");
                }
            }
        }
    }

    /// A probe move came to rest. If it stopped short of its end, the board
    /// saw the probe input: count that as a touch only once the input has
    /// read on continuously for `trip_confirm_ms` (holding `status.idle` off
    /// meanwhile, so nothing takes the touch early). If it goes off again, the
    /// stop was a glitch: log it and carry on with the rest of the move, up to
    /// `max_glitches` times. The touch is where the board stopped, so the
    /// confirm time adds nothing to it.
    fn probe_settle(&mut self) {
        if self.stopping.is_some() || !matches!(self.mode, Mode::Probing | Mode::Running) {
            return self.probe_report();
        }
        let Some(mut w) = self.probe_watch else { return };
        let now = self.clock.now();
        let touching = self.config.probe.is_some_and(|p| p.is_active(self.status.inputs));
        let pos = self.status.position[w.axis];
        let short = (w.target - pos) * w.dir;
        if short <= 0 {
            // it ran its full length: no stop on the input to check
            return self.probe_report();
        }
        let trip = match w.filter.sample(now, touching, pos) {
            // off at the first reading at rest: the board stopped on something already gone
            Trip::Clear => Trip::Glitch { at: pos, t: now, lasted: 0.0 },
            t => t,
        };
        let axis = AXIS_LETTERS[w.axis];
        let spu = self.config.axes[w.axis].steps_per_unit;
        match trip {
            Trip::Clear | Trip::Pending => {
                self.probe_watch = Some(w);
                self.status.idle = false;
            }
            Trip::Tripped { .. } => {
                self.probe_watch = Some(w);
                if w.glitches > 0 {
                    let n = w.glitches;
                    self.info(format!("Probe: touched {axis}{:.4} after riding through {n} glitch{}", pos as f64 / spu, if n == 1 { "" } else { "es" }));
                }
                self.probe_report();
            }
            Trip::Glitch { at, t, lasted } => {
                w.glitches += 1;
                w.filter.reset();
                self.glitch_count += 1;
                let (n, total) = (w.glitches, self.glitch_count);
                let held = if lasted > 0.0 { format!("on for {:.0} ms at rest, then off", lasted * 1000.0) } else { "off again at rest".to_string() };
                self.info(format!(
                    "Probe: glitch {n} on this move ({total} since start-up): the board stopped at {axis}{:.4}, {:.3} s into the move, but the input was {held}",
                    at as f64 / spu,
                    t - w.started
                ));
                if n > self.config.probing.max_glitches {
                    return self.hold_axis_move(&format!("a noisy probe input ({n} glitches on one move)"));
                }
                // carry on with the rest of the move, as it was sent
                let mut m = w.m;
                m.steps = short as u32;
                if let Err(e) = self.backend.axis_move(&m) {
                    return self.hold_axis_move(&format!("a failed resend ({e})"));
                }
                self.status.idle = false;
                (w.first_seen, w.last_clear) = (None, pos);
                self.probe_watch = Some(w);
            }
        }
    }

    /// A probe move came to rest: say where it touched, and how far past it the axis stopped.
    fn probe_report(&mut self) {
        let Some(w) = self.probe_watch.take() else { return };
        let Some(seen) = w.first_seen else { return };
        let a = &self.config.axes[w.axis];
        let mm = |steps: i64| steps as f64 / a.steps_per_unit;
        let stop = self.status.position[w.axis];
        self.info(format!(
            "Probe: touched {} between {:.4} and {:.4}, stopped at {:.4} ({:.4} past the first poll that saw it)",
            AXIS_LETTERS[w.axis],
            mm(w.last_clear),
            mm(seen),
            mm(stop),
            mm((stop - seen) * w.dir),
        ));
    }

    fn end_routine(&mut self, result: Result<(), String>) {
        let name = self.routine.take().map(|r| r.name).unwrap_or_default();
        self.routine_move = None;
        self.routine_waiting = false;
        self.routine_until = None;
        let _ = self.backend.abort();
        self.probe_watch = None;
        self.sync_position();
        if let Some((start, z_offset)) = self.routine_resume.take() {
            if result.is_err() {
                // The program can't carry on from wherever the probe stopped.
                return self.raise(format!("{name} failed while the program was paused: {}", result.unwrap_err()));
            }
            self.info(format!("{name} done; going back to where the program paused"));
            // Up first, then over, then down to the same work height (a re-measured tool stops where its tip was).
            let feed = self.config.probing.travel_feed;
            let to = |axis, to| Step::MoveTo { axis, to, feed, guarded: true };
            let pos = self.machine_position();
            let z = start[2] - z_offset + self.interp.program_offset()[2];
            let up = pos[2].max(start[2]).max(z);
            self.routine = Some(Routine {
                name: "Return to the paused program".into(),
                steps: [to(2, up), to(0, start[0]), to(1, start[1]), to(2, z)].into(),
                hits: Vec::new(),
            });
            return self.routine_step();
        }
        self.mode = self.routine_return;
        match &result {
            Ok(()) => self.info(format!("{name} done")),
            Err(e) => {
                // Never let a program carry on after a failed touch-off.
                if let Some(exec) = &mut self.exec {
                    if matches!(exec.wait, Wait::None) {
                        exec.wait = Wait::Pause(format!("{name} failed: {e}"));
                    }
                }
                self.info(format!("{name} stopped: {e}"));
            }
        }
        self.end_tool_change(&result);
        self.end_find_stock(&result);
        self.end_calibrate(&result);
        self.end_probe_cal(&result);
        self.end_find_vise(&result);
        self.end_wash_down(&result);
    }

    /// Set the active work offset so machine position `machine` on `axis` reads `work`.
    /// Drop the active work offset's rotation, saying so if there was one.
    pub(crate) fn clear_rotation(&mut self) {
        self.clear_rotation_of(self.interp.state.coord_system);
    }

    /// Drop the rotation saved with work offset `cs` (0 = G54), saying so if there was one.
    pub(crate) fn clear_rotation_of(&mut self, cs: usize) {
        let was = self.interp.params.coord_rotation(cs);
        if was != 0.0 {
            self.interp.params.set_coord_rotation(cs, 0.0);
            self.info(format!("Work rotation cleared (G{} was turned {was:+.3}°)", 54 + cs));
        }
    }

    pub(crate) fn set_work_axis(&mut self, axis: usize, machine: f64, work: f64) {
        let cs = self.interp.state.coord_system;
        self.set_work_axis_in(cs, axis, machine, work);
    }

    /// As `set_work_axis`, for work offset `cs` (0 = G54), active or not.
    pub(crate) fn set_work_axis_in(&mut self, cs: usize, axis: usize, machine: f64, work: f64) {
        if axis < 2 {
            // X or Y set afresh: the turn saved with this offset belonged to the setup before (Find bores
            // sets its own turn after the X/Y it sets)
            self.clear_rotation_of(cs);
        }
        let mut coord = self.interp.params.coord_offset(cs);
        // G92 and the like ride on top of whichever work offset is active
        let active = self.interp.params.coord_offset(self.interp.state.coord_system);
        let others = self.interp.program_offset()[axis] - active[axis];
        coord[axis] = machine - work - others;
        self.interp.params.set_coord_offset(cs, coord);
    }

    /// Make `name` the setter's Z reference, kept by later touch-offs and
    /// tool changes (and saved with the settings). Returns the probe settings.
    pub(crate) fn use_z_reference(&mut self, name: &str) -> crate::probing::ProbeSettings {
        self.config.probing.setter.reference = name.to_string();
        let cs = self.interp.state.coord_system;
        if cs < 6 {
            self.cs_references[cs] = Some(name.to_string());
        }
        self.config.probing.clone()
    }

    /// The reference a program named for the active work offset, and its setter top.
    pub(crate) fn offset_reference(&self) -> Option<(Option<String>, f64)> {
        let name = self.cs_references.get(self.interp.state.coord_system)?.clone()?;
        let top = self.config.probing.setter.references.iter().find(|r| r.name == name)?.setter_top;
        Some((Some(name), top))
    }

    /// After a setter touch at machine Z `hit`: zero Z in every other work offset that has a reference of its
    /// own (the active one is set by the touch-off itself). Returns the offsets set, as G-numbers.
    pub(crate) fn zero_other_offsets(&mut self, hit: f64) -> Vec<u32> {
        let active = self.interp.state.coord_system;
        let mut set = vec![];
        for cs in (0..6).filter(|c| *c != active) {
            let Some(name) = self.cs_references[cs].clone() else { continue };
            let Some(top) = self.config.probing.setter.references.iter().find(|r| r.name == name).map(|r| r.setter_top) else { continue };
            self.setter_zero_in(cs, hit, top);
            set.push(54 + cs as u32);
        }
        set
    }

    /// Fill the tool table from the tool list a CAM post writes at the top of
    /// a program, `(T24 3 FLUTE DLC 1/4 - D6.35 flat end mill, 3 flutes, flute
    /// length 19.05, stickout 24)`, so the tool change can show each tool.
    /// Measured lengths and photos stay as they are.
    fn tools_from_header(&mut self, text: &str) {
        let mut added = vec![];
        let mut updated = vec![];
        for (n, from) in header_tools(text) {
            let mut tool = self.interp.tools.get(&n).cloned().unwrap_or_default();
            let before = tool.clone();
            let new = !self.interp.tools.contains_key(&n);
            tool.description = from.description;
            if from.diameter > 0.0 {
                tool.diameter = from.diameter;
            }
            if from.flute_length > 0.0 {
                tool.flute_length = from.flute_length;
            }
            if from.stickout > 0.0 {
                tool.stickout = from.stickout;
            }
            if from.flutes > 0 {
                tool.flutes = from.flutes;
            }
            if tool.kind == gcode::ToolKind::Auto {
                tool.kind = tool.shape();
            }
            if new {
                added.push(format!("T{n}"));
            } else if tool != before {
                updated.push(format!("T{n}"));
            } else {
                continue;
            }
            self.interp.tools.insert(n, tool);
        }
        if !added.is_empty() {
            self.info(format!("Tool table: added {} from the program", added.join(", ")));
        }
        if !updated.is_empty() {
            self.info(format!("Tool table: updated {} from the program (measured lengths kept)", updated.join(", ")));
        }
    }

    /// Show a problem found outside the controller (unreadable settings) as an alarm.
    pub fn report_alarm(&mut self, msg: String) {
        self.alarm = Some(msg.trim_start_matches("Alarm: ").to_string());
        self.info(msg);
    }

    pub(crate) fn report(&mut self, msg: String) {
        self.last_probe = Some(msg.clone());
        self.info(msg);
    }

    fn connect(&mut self) {
        match self.backend.connect(&self.config) {
            Ok(info) => {
                self.info(format!("Connected to {} ({})", info.name, info.firmware));
                self.board = Some(info);
                self.mode = Mode::EStop;
                self.homed = [false; 6];
                self.poll_failures = 0;
                // Whatever was on before the link went down stays off.
                self.drop_motion();
                self.outputs = Outputs::default();
                if let Ok(s) = self.backend.poll(&self.outputs) {
                    self.status = s;
                    self.sync_position();
                }
            }
            Err(e) => self.info(format!("Connect failed: {e}")),
        }
    }

    fn reset(&mut self) {
        match self.mode {
            Mode::Disconnected => self.info("Not connected: press Connect first"),
            Mode::EStop | Mode::Alarm => {
                if self
                    .config
                    .estop
                    .is_some_and(|i| i.is_active(self.status.inputs))
                {
                    self.info("E-stop input is still active");
                    return;
                }
                // Like Mach3, leaving reset repeats the handshake and configuration.
                if let Err(e) = self.backend.connect(&self.config) {
                    self.info(format!("Reset failed: {e}"));
                    return;
                }
                self.alarm = None;
                self.outputs.enable = true;
                self.mode = Mode::Idle;
                self.sync_position();
                self.info("Reset: drives enabled");
            }
            // Already out of reset: a second Reset (a double click) must not do anything.
            _ => {}
        }
    }

    fn enter_estop(&mut self, why: &str) {
        self.drop_motion();
        self.outputs = Outputs::default();
        self.mode = Mode::EStop;
        // With the drives off the motors coast: the position is no longer trusted.
        self.unhome();
        self.info(format!("E-stop: {why}"));
    }

    fn unhome(&mut self) {
        if self.homed.iter().any(|h| *h) {
            self.homed = [false; 6];
            self.z_top = None;
            self.info("Axes need homing again");
        }
    }

    /// Single-axis moves (probing, homing, routines) follow the feed override up to 100%.
    fn axis_override(&self) -> f64 {
        self.generator.feed_override.clamp(0.01, 1.0)
    }

    fn feed_hold(&mut self) {
        match self.mode {
            Mode::Running if !matches!(&self.exec, Some(Exec { wait: Wait::Probe, .. })) => self.generator.hold = true,
            _ => self.hold_axis_move("Feed hold"),
        }
    }

    /// A single-axis move (a probe, homing, a probing or tool-change move)
    /// can't pause and resume; Feed Hold stops it and its job.
    fn hold_axis_move(&mut self, why: &str) {
        // rcnc stops it: not a stop on the probe input to confirm or carry on from
        self.probe_watch = None;
        match self.mode {
            Mode::Probing if !self.routine_waiting => {
                let _ = self.backend.stop_axis_move();
                self.end_routine(Err(format!("{why} stopped the move")));
            }
            Mode::Homing => {
                let _ = self.backend.stop_axis_move();
                self.raise(format!("Homing stopped: {why}"));
            }
            Mode::Running if matches!(&self.exec, Some(Exec { wait: Wait::Probe, .. })) => {
                let _ = self.backend.stop_axis_move();
                self.raise(format!("Probe move stopped: {why}"));
            }
            _ => {}
        }
    }

    fn jog(&mut self, axis: usize, positive: bool, step: Option<f64>) {
        // Find stock waits for the operator to jog over the stock.
        let locating = self.locating() && self.status.idle;
        if !(self.is_ready() || locating) || !self.config.axes.get(axis).is_some_and(|a| a.enabled) {
            return;
        }
        // slow for Z while it homes on the tool setter and isn't homed
        let share = self.unhomed_jog_share(axis, positive);
        let a = &self.config.axes[axis];
        let spu = a.steps_per_unit;
        // Even unhomed, a continuous jog never runs further than the axis is long.
        let travel = travel_steps(a) as f64;
        let mut steps: u32 = match step {
            Some(d) => (d.abs() * spu).round() as u32,
            None => travel.min(u32::MAX as f64) as u32,
        };
        if let (2, true, Some(top)) = (axis, positive, self.z_ceiling()) {
            let room = top - self.machine_position()[2];
            steps = steps.min((room.max(0.0) * spu).floor() as u32);
        }
        if self.config.soft_limits && self.homed[axis] {
            let pos = self.machine_position()[axis];
            let room = if positive {
                a.soft_max - pos
            } else {
                pos - a.soft_min
            };
            steps = steps.min((room.max(0.0) * spu).floor() as u32);
        }
        if steps == 0 {
            return;
        }
        let m = AxisMove {
            axis,
            positive,
            steps,
            velocity: a.max_velocity * self.config.jog_speed * share * spu,
            acceleration: a.acceleration * spu,
            // The probe stops a jog that runs it into the stock (unless it is
            // touching already: then the jog is what takes it off again).
            stop_on: if locating && self.locate_guarded() {
                self.config.probe.filter(|p| !p.is_active(self.status.inputs)).map(|p| (p, true))
            } else {
                None
            },
        };
        match self.backend.axis_move(&m) {
            Ok(()) => {
                self.jog_return = locating.then_some(self.mode);
                self.mode = Mode::Jog;
                self.jog_continuous = step.is_none();
                self.jog_alive = self.clock.now();
            }
            Err(e) => self.info(format!("Jog failed: {e}")),
        }
    }

    fn start_homing(&mut self, axis: Option<usize>) {
        if !self.is_ready() {
            return;
        }
        if self.generator.feed_override == 0.0 {
            return self.info("Feed override is at 0%");
        }
        self.home = match axis {
            Some(a) => [a].into(),
            None => self.config.home_order.iter().copied().collect(),
        };
        self.home
            .retain(|&a| self.config.axes.get(a).is_some_and(|a| a.enabled && a.home_switch().is_some()));
        if self.config.z_homes_on_setter() && matches!(axis, None | Some(2)) && !self.z_home.pending {
            self.info("Z homes on the tool setter, not on a sensor: use the Home button's Home Z on the setter, with the spindle up clear and bare");
        }
        if self.home.is_empty() {
            return;
        }
        self.mode = Mode::Homing;
        self.home_phase = HomePhase::Seek;
        self.home_move();
    }

    fn home_move(&mut self) {
        let Some(&axis) = self.home.front() else {
            return;
        };
        let a = &self.config.axes[axis];
        let spu = a.steps_per_unit;
        let Some(input) = a.home_switch() else {
            return self.raise(format!("{} has no home switch configured", AXIS_LETTERS[axis]));
        };
        let seek = a.max_velocity * a.home_speed * self.axis_override() * spu;
        let toward = a.home_positive;
        // No further than the axis is long: a broken switch wire must not drive it into its stop.
        let travel = travel_steps(a);
        let slow = seek * self.config.home_latch_speed;
        let pulloff = (self.config.home_pulloff * spu).round() as u32;
        let m = match self.home_phase {
            HomePhase::Seek => AxisMove {
                axis,
                positive: toward,
                steps: travel,
                velocity: seek,
                acceleration: a.acceleration * spu,
                stop_on: Some((input, true)),
            },
            HomePhase::PullOff => AxisMove {
                axis,
                positive: !toward,
                steps: pulloff,
                velocity: seek,
                acceleration: a.acceleration * spu,
                stop_on: None,
            },
            // Twice the pull-off: the switch must be found again well before that.
            HomePhase::Latch => AxisMove {
                axis,
                positive: toward,
                steps: pulloff.saturating_mul(2),
                velocity: slow,
                acceleration: a.acceleration * spu,
                stop_on: Some((input, true)),
            },
            HomePhase::BackOff => AxisMove {
                axis,
                positive: !toward,
                steps: (20.0 * spu) as u32,
                velocity: slow,
                acceleration: a.acceleration * spu,
                stop_on: Some((input, false)),
            },
            HomePhase::Clear => AxisMove {
                axis,
                positive: !toward,
                steps: (self.config.home_clearance * spu).round() as u32,
                velocity: seek,
                acceleration: a.acceleration * spu,
                stop_on: None,
            },
            // At half the axis's top speed, like a rapid across the table.
            HomePhase::Away => AxisMove {
                axis,
                positive: !toward,
                steps: (self.home_test.as_ref().map_or(0.0, |t| t.away) * spu).round() as u32,
                velocity: a.max_velocity * 0.5 * self.axis_override() * spu,
                acceleration: a.acceleration * spu,
                stop_on: None,
            },
        };
        if let Err(e) = self.backend.axis_move(&m) {
            self.raise(format!("Homing failed: {e}"));
        }
    }

    fn homing_step_done(&mut self) {
        let Some(&axis) = self.home.front() else {
            self.mode = Mode::Idle;
            return self.sync_position();
        };
        let a = self.config.axes[axis].clone();
        let Some(input) = a.home_switch() else {
            return self.raise(format!("{} has no home switch configured", AXIS_LETTERS[axis]));
        };
        match self.home_phase {
            HomePhase::Seek => {
                if !input.is_active(self.status.inputs) {
                    return self.raise(format!("{} home switch not found", AXIS_LETTERS[axis]));
                }
                self.home_phase = HomePhase::PullOff;
            }
            HomePhase::PullOff => {
                if input.is_active(self.status.inputs) {
                    return self.raise(format!(
                        "{} home switch still on after backing off {} mm (raise the home pull-off)",
                        AXIS_LETTERS[axis], self.config.home_pulloff
                    ));
                }
                self.home_phase = HomePhase::Latch;
            }
            HomePhase::Latch => {
                if !input.is_active(self.status.inputs) {
                    return self.raise(format!(
                        "{} home switch not found again on the slow approach",
                        AXIS_LETTERS[axis]
                    ));
                }
                self.home_latch_at = self.status.position[axis];
                self.home_phase = HomePhase::BackOff;
            }
            HomePhase::BackOff => {
                if input.is_active(self.status.inputs) {
                    return self.raise(format!(
                        "{} home switch did not release",
                        AXIS_LETTERS[axis]
                    ));
                }
                self.home_release_at = self.status.position[axis];
                self.home_phase = HomePhase::Clear;
            }
            HomePhase::Away => {
                self.home_phase = HomePhase::Seek;
            }
            HomePhase::Clear => {
                let mut steps = self.status.position;
                steps[axis] = (a.home_position * a.steps_per_unit).round() as i64;
                // Where the last home would put this one: how far the switch moved.
                let shift = self.homed[axis]
                    .then(|| (self.status.position[axis] - steps[axis]) as f64 / a.steps_per_unit);
                let hysteresis = (self.home_latch_at - self.home_release_at).abs() as f64 / a.steps_per_unit;
                if let Err(e) = self.backend.set_position(steps) {
                    return self.raise(format!("Homing failed: {e}"));
                }
                self.status.position = steps;
                self.homed[axis] = true;
                if axis == 2 && a.home_positive {
                    self.z_top = Some(a.home_position);
                }
                match shift {
                    Some(d) => self.info(format!("{} homed ({:+.3} mm from the last home)", AXIS_LETTERS[axis], d)),
                    None => self.info(format!("{} homed", AXIS_LETTERS[axis])),
                }
                if self.home_test_record(axis, shift, hysteresis) {
                    self.home_phase = HomePhase::Away;
                    return self.home_move();
                }
                self.home.pop_front();
                self.home_phase = HomePhase::Seek;
                if self.home.is_empty() {
                    self.mode = Mode::Idle;
                    self.sync_position();
                    // Y and X are homed: Z on the tool setter next, if that is what they were homed for
                    if std::mem::take(&mut self.z_home.pending) {
                        self.setter_touch(false);
                    }
                    return;
                }
            }
        }
        self.home_move();
    }

    fn mdi(&mut self, text: &str) {
        if !self.is_ready() {
            self.info("MDI needs the machine idle and out of reset");
            return;
        }
        self.sync_position();
        self.info(format!("> {}", text.replace('\n', " / ")));
        // Several lines run one after the other (the UI's "Go to Work Zero").
        let mut pending = VecDeque::new();
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            match self.interp.execute_line(line) {
                Ok(ops) => {
                    if i + 1 < lines.len() && ops.iter().any(|op| matches!(op, Op::Probe { .. })) {
                        self.sync_position();
                        return self.info("A probe must be the last line of a multi-line MDI");
                    }
                    pending.extend(ops.into_iter().map(|op| (0, op)));
                }
                Err(e) => {
                    // Nothing has moved yet; the interpreter's idea of the position goes back too.
                    self.sync_position();
                    return self.info(e.message);
                }
            }
        }
        self.exec = Some(Exec {
            source: Source::Mdi,
            pending,
            wait: Wait::None,
            exhausted: false,
            line: 0,
            queued: 0,
            fault: None,
            finished: false,
        });
        self.mode = Mode::Running;
    }

    fn cycle_start(&mut self) {
        match self.mode {
            Mode::Probing if self.find_stock.is_some() => self.find_stock_continue(),
            Mode::Probing if self.calibrate.is_some() => self.calibrate_continue(),
            Mode::Probing if self.probe_cal.is_some() => self.probe_cal_continue(),
            Mode::Probing if self.find_vise.is_some() => self.find_vise_continue(),
            Mode::Probing => self.tool_change_continue(None),
            Mode::Running => {
                self.generator.hold = false;
                let tool_change = matches!(&self.exec, Some(Exec { wait: Wait::ToolChange(_), .. }));
                if tool_change && self.config.tool_change_touch_off {
                    // Touch off first; the program carries on when it succeeds.
                    self.start_probe(ProbeJob::ToolTouchOff);
                    if self.mode != Mode::Probing {
                        return;
                    }
                }
                if let Some(exec) = &mut self.exec {
                    if matches!(exec.wait, Wait::Pause(_) | Wait::ToolChange(_)) {
                        exec.wait = Wait::None;
                    }
                }
                if self.probe_retry.is_some() {
                    self.info("A probing step failed: press Probe again, Accept anyway or Stop");
                }
            }
            Mode::Idle => {
                if self.interp.line_count() == 0 {
                    self.info("No program loaded");
                    return;
                }
                if self.interp.is_finished() {
                    self.interp.rewind();
                }
                // a tool change, a probing routine or a G53 move goes to places in machine coordinates:
                // refuse before the first cut rather than stop halfway
                let unhomed: Vec<String> = (0..3).filter(|&a| self.config.axes[a].enabled && !self.homed[a]).map(|a| AXIS_LETTERS[a].to_string()).collect();
                if let (false, Some((line, why))) = (unhomed.is_empty(), self.interp.needs_homing(self.config.tool_change.guided || self.config.tool_change_touch_off || self.config.atc.enabled)) {
                    return self.info(format!(
                        "Home the machine first (Ref All Home): {} not homed, and the program has {why} (line {line}), which goes to machine positions",
                        unhomed.join(", ")
                    ));
                }
                if self.interp.pc() == 0 {
                    self.path_blend = None;
                    self.probe_checks = None;
                    // the tool rack: say which changes it makes and which are by hand, and don't
                    // start a program one of whose changes it would have to refuse
                    if self.config.atc.enabled {
                        let changes = crate::atc::tool_changes(&self.program);
                        // the tool put away at the program's M2/M30 (not after an air cut)
                        let end = crate::atc::program_end(&self.program).filter(|_| self.air_cut.is_none());
                        match crate::atc::check_program(&self.config.atc, &self.atc, self.loaded_tool, &changes, end) {
                            Err(e) => return self.info(format!("Not started: {e}")),
                            Ok(p) => {
                                if let Some(text) = p.summary() {
                                    self.info(format!("Tool rack: {text}"));
                                }
                            }
                        }
                    }
                }
                self.begin_program();
            }
            _ => {}
        }
    }

    /// Run the program from the interpreter's next line.
    fn begin_program(&mut self) {
        // a wear changed while the last program ran goes in before this one moves
        self.apply_pending_wear();
        let cs = self.interp.state.coord_system;
        let turned = self.interp.params.coord_rotation(cs);
        if turned != 0.0 {
            // saved with the offset by Find bores (or G10 L2 R): say so, a turn nobody expects cuts in the wrong place
            self.info(format!("G{} is turned {turned:+.3}° (saved with the work offset): the program's X/Y turn with the part until Find bores measures again, X/Y are set again, or the rotation is cleared", 54 + cs));
        }
        self.sync_position();
        self.exec = Some(Exec {
            source: Source::Program,
            pending: VecDeque::new(),
            wait: Wait::None,
            exhausted: false,
            line: self.interp.pc(),
            queued: self.interp.pc(),
            fault: None,
            finished: false,
        });
        self.mode = Mode::Running;
    }

    /// Start the program partway (see [`crate::runfrom`]): refused unless the machine is idle and homed and
    /// the plan is for the loaded program and the tool in the spindle.
    fn run_from(&mut self, run: crate::runfrom::RunFrom) {
        let refuse = |c: &mut Self, why: String| c.info(format!("Start at line {} refused: {why}", run.start + 1));
        if !self.is_ready() {
            return refuse(self, "the machine must be idle (not running, paused, homing or in E-stop)".into());
        }
        if !Arc::ptr_eq(&run.program, &self.program) && *run.program != *self.program {
            return refuse(self, "the program changed since it was worked out; open it again from the op list".into());
        }
        if run.loaded_tool != self.loaded_tool {
            return refuse(self, format!("it was worked out with T{} in the spindle, and T{} is in now", run.loaded_tool, self.loaded_tool));
        }
        let unhomed: Vec<String> = (0..3).filter(|&a| self.config.axes[a].enabled && !self.homed[a]).map(|a| AXIS_LETTERS[a].to_string()).collect();
        if !unhomed.is_empty() {
            return refuse(self, format!("home the machine first ({} not homed): the start-up lifts Z in machine coordinates", unhomed.join(", ")));
        }
        if let Err(e) = self.interp.start_window(run.start, run.preamble, run.stop, run.epilogue) {
            return refuse(self, e);
        }
        self.path_blend = None;
        self.probe_checks = None;
        match run.stop {
            Some(stop) => self.info(format!("Starting at line {}, ending before line {}", run.start + 1, stop + 1)),
            None => self.info(format!("Starting at line {}, to the end", run.start + 1)),
        }
        self.begin_program();
    }

    /// Stop, slowing down first: an abort at full speed can lose steps.
    /// A second Stop (or the timeout) aborts at once.
    fn stop(&mut self) {
        match self.mode {
            // Nothing moving (a pause, a tool change waiting for the operator): stop now.
            Mode::Running | Mode::Jog | Mode::Homing | Mode::Probing if self.status.idle && self.generator.is_idle() => {
                self.finish_stop(false)
            }
            Mode::Running | Mode::Jog | Mode::Homing | Mode::Probing if self.stopping.is_none() => {
                self.clear_routine();
                self.home.clear();
                let probing = matches!(&self.exec, Some(Exec { wait: Wait::Probe, .. }));
                if self.mode == Mode::Running && !probing {
                    // The planner ramps down; streaming stops once it's at rest.
                    self.generator.hold = true;
                    // Nothing more is read from the program.
                    if let Some(exec) = &mut self.exec {
                        exec.exhausted = true;
                        exec.pending.clear();
                    }
                } else {
                    // Single-axis moves (including a G31/G38 probe in a program
                    // or MDI) stop with the board's own deceleration.
                    self.probe_watch = None;
                    let _ = self.backend.stop_axis_move();
                    if let Some(exec) = &mut self.exec {
                        exec.exhausted = true;
                        exec.pending.clear();
                    }
                }
                self.stopping = Some(self.clock.now() + STOP_TIMEOUT);
                self.info("Stopping");
            }
            Mode::Running | Mode::Jog | Mode::Homing | Mode::Probing => self.finish_stop(false),
            // The link may be gone, but try anyway.
            Mode::Disconnected => {
                let _ = self.backend.abort();
            }
            _ => {}
        }
    }

    /// The machine has stopped after a Stop (or `forced`: it didn't in time).
    fn finish_stop(&mut self, forced: bool) {
        self.drop_motion();
        // checks made for this run: the vise or the part may be touched before the next
        self.probe_checks = None;
        self.mode = Mode::Idle;
        if let Ok(s) = self.backend.poll(&self.outputs) {
            self.status = s;
        }
        self.sync_position();
        if forced {
            // Aborted while still moving: steps may have been lost.
            self.unhome();
        }
        self.info("Stopped");
    }

    /// The board stopped answering. Make a best effort to stop it and switch
    /// everything off, then wait for the operator to reconnect.
    fn lose_link(&mut self, why: &str) {
        self.drop_motion();
        self.outputs = Outputs::default();
        self.homed = [false; 6];
        // Sends abort and outputs off before closing, if the board still listens.
        self.backend.disconnect();
        self.board = None;
        self.mode = Mode::Disconnected;
        self.info(format!(
            "Lost connection: {why}. Motion was aborted if the board could still hear us; check the machine, then Reset to reconnect"
        ));
    }

    /// One controller cycle. Call every few milliseconds.
    pub fn update(&mut self) {
        self.autosave();
        // the adaptive feed belongs to a running program
        if self.mode != Mode::Running {
            self.generator.adaptive = 1.0;
        }
        if self.mode == Mode::Disconnected {
            return;
        }
        if self.mode == Mode::EStop {
            self.outputs = Outputs::default();
        }
        // Hard interlock, whatever asked for it: never coolant with the touch probe in the spindle.
        if (self.outputs.flood || self.outputs.mist) && self.probe_in_spindle() {
            self.outputs.flood = false;
            self.outputs.mist = false;
            self.info(format!("Warning: coolant switched off: the touch probe (T{}) is in the spindle", self.loaded_tool));
        }
        let machine = self.machine_position();
        self.outputs.work_position = self.interp.to_work(&machine);
        self.outputs.feed_rate = self.interp.state.feed;
        match self.backend.poll(&self.outputs) {
            Ok(s) => {
                self.status = s;
                self.poll_failures = 0;
                if self.board_line_after_action.is_some_and(|l| l != self.status.line) {
                    self.board_line_after_action = None;
                }
            }
            Err(e) => {
                // One missed reply is not a lost link; try again next cycle.
                self.poll_failures += 1;
                if self.poll_failures >= POLL_RETRIES {
                    self.lose_link(&e.to_string());
                }
                return;
            }
        }
        if self.mode != Mode::EStop
            && self
                .config
                .estop
                .is_some_and(|i| i.is_active(self.status.inputs))
        {
            self.enter_estop("E-stop input");
            return;
        }
        self.watch_probe();
        self.find_stock_watch();
        self.tool_change_watch();
        self.calibrate_watch();
        self.probe_cal_watch();
        self.find_vise_watch();
        if self.status.idle {
            self.probe_settle();
        }
        if let Some(deadline) = self.stopping {
            let at_rest = self.status.idle && self.generator.speed() == 0.0;
            if at_rest || self.clock.now() >= deadline {
                return self.finish_stop(!at_rest);
            }
            if self.mode == Mode::Running {
                self.stream();
            }
            return;
        }
        match self.mode {
            Mode::Jog if self.status.idle => {
                self.mode = self.jog_return.take().unwrap_or(Mode::Idle);
                self.jog_continuous = false;
                self.sync_position();
            }
            Mode::Jog if self.jog_continuous && self.clock.now() - self.jog_alive > JOG_KEEPALIVE => {
                // The UI stopped saying the key is held: lost key-up, lost focus or a hung window.
                let _ = self.backend.stop_axis_move();
                self.jog_continuous = false;
                self.info("Jog stopped: the jog key or button is no longer held");
            }
            Mode::Homing if self.status.idle => self.homing_step_done(),
            Mode::Probing if self.status.idle => self.routine_step(),
            Mode::Running => self.run(),
            _ => {}
        }
    }

    fn run(&mut self) {
        self.fill_planner();
        if self.mode != Mode::Running {
            return;
        }
        self.stream();
        if self.mode != Mode::Running {
            return;
        }
        let now = self.clock.now();
        let motion_done = self.generator.is_idle() && self.status.idle;
        // Only after streamed motion: probes and routines resync the planner themselves.
        let streamed = matches!(&self.exec, Some(Exec { wait: Wait::Motion | Wait::None, .. }));
        if motion_done && streamed && !self.position_matches() {
            return;
        }
        let Some(exec) = &mut self.exec else { return };
        if motion_done {
            if let Some(fault) = exec.fault.take() {
                return self.raise(fault);
            }
        }
        match &exec.wait {
            Wait::Motion if motion_done => exec.wait = Wait::None,
            Wait::Until(t) if now >= *t => exec.wait = Wait::None,
            Wait::Probe if self.status.idle => {
                exec.wait = Wait::None;
                let pos = self.config.from_steps(&self.status.position);
                let tripped = self
                    .config
                    .probe
                    .is_some_and(|p| p.is_active(self.status.inputs));
                self.interp.probe_result(pos);
                self.generator.reset_position(pos);
                if !tripped {
                    // Carrying on would set zeros or cut from a probe result that never happened.
                    let line = exec.line;
                    return self.raise(format!(
                        "line {}: probe reached the end of its move without touching",
                        line + 1
                    ));
                }
            }
            _ => {}
        }
        let Some(exec) = self.exec.as_ref() else { return };
        if exec.exhausted
            && exec.pending.is_empty()
            && matches!(exec.wait, Wait::None)
            && motion_done
        {
            self.finish();
        }
    }

    /// At rest, the board's step counters must be where the planner put
    /// them. If not, motion was lost (a dropped frame, a buffer underrun or a
    /// stall): alarm rather than carry on from a position that is wrong.
    fn position_matches(&mut self) -> bool {
        let planned = self.generator.steps();
        let board = self.status.position;
        let Some(axis) = (0..6).find(|&i| (planned[i] - board[i]).abs() > POSITION_SLACK) else {
            return true;
        };
        let off = board[axis] - planned[axis];
        self.raise(format!(
            "the board's {} position is {off} steps off where rcnc sent it; motion may have been lost. Check the machine and home again",
            AXIS_LETTERS[axis]
        ));
        self.unhome();
        false
    }

    fn finish(&mut self) {
        if let Some(exec @ Exec { source: Source::Program, finished: false, .. }) = &mut self.exec {
            exec.finished = true;
            self.info("Program finished");
            // the job is done; the rack may still put the tool away, which the program waits for
            if let Some(tool) = self.put_away_at_end() {
                self.info(format!("Tool rack: putting T{tool} away at the end of the program, so the next one starts with the spindle empty"));
                // as a programmed T0: the selected tool is none
                self.interp.state.tool = 0;
                self.start_atc_change(0, None);
                if let Some(a) = self.tool_change.as_mut().and_then(|t| t.view.auto.as_mut()) {
                    a.at_end = true;
                }
                // under way (the program ends when it's done), or refused with an alarm (the program
                // still finished)
                if self.mode != Mode::Running {
                    return;
                }
            }
        }
        self.probe_checks = None;
        self.exec = None;
        self.mode = Mode::Idle;
        self.sync_position();
    }

    /// At the program's own end: the tool the rack puts away, if any. Only after an M2/M30 the program
    /// ran (not "only this op", whose end rcnc adds; a start from an op runs to the program's own end),
    /// not with the air cut offset (the real run usually follows with the same tool), and only a tool
    /// with a pocket: the probe, or any tool with none, stays in the spindle with nothing asked.
    fn put_away_at_end(&mut self) -> Option<u32> {
        if !self.interp.ended_by_m2_m30() || self.interp.window().is_some_and(|(_, stop)| stop.is_some()) {
            return None;
        }
        let tool = crate::atc::put_away_at_end(&self.config.atc, &self.atc, self.loaded_tool)?;
        if self.air_cut.is_some() {
            self.info(format!("Tool rack: T{tool} stays in the spindle after an air cut"));
            return None;
        }
        Some(tool)
    }

    /// Pull ops into the planner until an action needs the machine stopped.
    fn fill_planner(&mut self) {
        let mut lines_read = 0;
        let z_top = self.z_ceiling();
        loop {
            let Some(exec) = &mut self.exec else { return };
            if !matches!(exec.wait, Wait::None)
                || self.generator.buffered_moves() >= LOOKAHEAD_MOVES
            {
                return;
            }
            if exec.pending.is_empty() {
                if exec.exhausted {
                    return;
                }
                // The rest waits for the next cycle.
                if lines_read >= MAX_LINES_PER_CYCLE {
                    return;
                }
                lines_read += 1;
                match exec.source {
                    // A macro that probes runs its remaining lines after the probe.
                    Source::Mdi => match self.interp.resume_macro() {
                        Ok(Some(step)) => {
                            let line = step.line;
                            exec.pending.extend(step.ops.into_iter().map(|op| (line, op)));
                        }
                        Ok(None) => {
                            exec.exhausted = true;
                            return;
                        }
                        Err(e) => {
                            exec.fault = Some(e.to_string());
                            exec.exhausted = true;
                            return;
                        }
                    },
                    Source::Program => match self.interp.next_step() {
                        Ok(Some(step)) => {
                            let line = step.line;
                            exec.pending
                                .extend(step.ops.into_iter().map(|op| (line, op)));
                            if self.interp.is_finished() {
                                exec.exhausted = true;
                            }
                        }
                        Ok(None) => {
                            exec.exhausted = true;
                            return;
                        }
                        Err(e) => {
                            // Run what was read before the bad line, then alarm at rest.
                            exec.fault = Some(e.to_string());
                            exec.exhausted = true;
                            return;
                        }
                    },
                }
                continue;
            }
            let Some((line, op)) = exec.pending.front().cloned() else { continue };
            if let Op::PathMode { blend } = op {
                // the planner blends the moves it gets from now on: no need to stop for it
                exec.pending.pop_front();
                self.path_blend = Some(blend);
                continue;
            }
            let mut from = self.generator.end_position();
            let lift = self.air_cut.unwrap_or(0.0);
            from[2] -= lift;
            let mut moves = op_to_moves(&op, &from, line, self.config.arc_tolerance);
            if lift > 0.0 {
                // never above just under the Z home switch (G53 Z0 retracts), once Z is homed
                let z = &self.config.axes[2];
                let top = match (self.homed[2], z.home_positive) {
                    (true, true) => z.home_position - 0.5,
                    _ => f64::INFINITY,
                };
                for m in &mut moves {
                    m.to[2] = (m.to[2] + lift).min(top.max(m.to[2]));
                }
            }
            if !moves.is_empty() {
                // Check the whole op before any of it is queued, and stop
                // reading: what is queued runs, then the alarm comes at rest.
                let bad = moves.iter().find_map(|m| {
                    if m.to.iter().any(|v| !v.is_finite()) {
                        Some("invalid coordinate".to_string())
                    } else {
                        self.config.soft_limit_violation(&m.to).map(|a| format!("move outside {} soft limit", AXIS_LETTERS[a])).or_else(|| {
                            z_top.filter(|top| m.to[2] > top + 1e-6).map(|top| {
                                format!("Z would go to machine Z{:.3}, above the top of its travel (Z{top}): check the work offset and the tool length", m.to[2])
                            })
                        })
                    }
                });
                if let Some(why) = bad {
                    exec.fault = Some(format!("line {}: {why}", line + 1));
                    exec.exhausted = true;
                    exec.pending.clear();
                    return;
                }
                exec.pending.pop_front();
                exec.queued = line;
                let blend = self.path_blend.unwrap_or(self.config.constant_velocity);
                for mut m in moves {
                    m.continues |= blend;
                    self.generator.push(m);
                }
                continue;
            }
            // A non-motion op: wait until everything before it has run.
            if !(self.generator.is_idle() && self.status.idle) {
                exec.wait = Wait::Motion;
                return;
            }
            // A probe move can't creep at 0%: wait until the override is raised.
            if matches!(op, Op::Probe { .. }) && self.generator.feed_override == 0.0 {
                return;
            }
            exec.pending.pop_front();
            exec.line = line;
            exec.queued = line;
            self.action(line, op);
        }
    }

    /// How long the drive takes to reach `rpm` from rest. The spin-up wait in the settings is the
    /// time to the spindle's top speed; the drive ramps at a steady rate, so a lower speed takes
    /// that share of it.
    pub(crate) fn spin_up_wait(&self, rpm: f64) -> f64 {
        self.config.spindle_spin_up * (rpm.abs() / self.config.spindle_max_rpm.max(1.0)).clamp(0.0, 1.0)
    }

    fn action(&mut self, line: usize, op: Op) {
        self.board_line_after_action = Some(self.status.line);
        let now = self.clock.now();
        let wait = match op {
            Op::Dwell { seconds } => Wait::Until(now + seconds),
            Op::Spindle { state, rpm } => {
                if state == Spindle::Ccw && !self.config.spindle_reversible {
                    return self.raise(format!(
                        "line {}: this spindle can't run in reverse (M4 or G84 tapping); use a tapping head",
                        line + 1
                    ));
                }
                if state != Spindle::Off && self.probe_in_spindle() {
                    return self.raise(format!(
                        "line {}: the touch probe (T{}) is in the spindle; load a cutter before starting it",
                        line + 1,
                        self.config.probing.probe_tool
                    ));
                }
                let was_on = self.outputs.spindle_on;
                let reversing = was_on && state != Spindle::Off && self.outputs.spindle_ccw != (state == Spindle::Ccw);
                let rpm = rpm * self.spindle_override;
                // a new speed while it runs: the VFD ramps to it, so wait the spin-up time scaled by the change
                // (at least a quarter of it) before cutting at the new speed
                let speed_change = (rpm - self.outputs.spindle_rpm).abs();
                let retime = (was_on && state != Spindle::Off && speed_change > 0.01 * rpm.max(1.0))
                    .then(|| self.config.spindle_spin_up * (speed_change / self.config.spindle_max_rpm.max(1.0)).clamp(0.25, 1.0));
                self.outputs.spindle_on = state != Spindle::Off;
                self.outputs.spindle_ccw = state == Spindle::Ccw;
                self.outputs.spindle_rpm = rpm;
                self.outputs.spindle_duty = (rpm / self.config.spindle_max_rpm).clamp(0.0, 1.0);
                match (was_on, self.outputs.spindle_on) {
                    (false, true) => Wait::Until(now + self.spin_up_wait(rpm)),
                    (true, false) => Wait::Until(now + self.config.spindle_spin_down),
                    _ if reversing => Wait::Until(now + self.config.spindle_spin_down + self.spin_up_wait(rpm)),
                    _ => retime.map(|t| Wait::Until(now + t)).unwrap_or(Wait::None),
                }
            }
            Op::Coolant { flood, mist } => {
                // Hard interlock: never coolant on the touch probe. Refused, not an alarm: the probe stays
                // dry and its moves are right without coolant, so the program carries on.
                if (flood || mist) && self.probe_in_spindle() {
                    let what = if matches!(&self.exec, Some(Exec { source: Source::Program, .. })) { format!("line {}", line + 1) } else { "MDI".into() };
                    self.info(format!(
                        "Warning: {what}: {} refused, the touch probe (T{}) is in the spindle; the coolant stays off",
                        match (flood, mist) {
                            (true, true) => "M7/M8 (mist and flood)",
                            (true, false) => "M8 (flood)",
                            _ => "M7 (mist)",
                        },
                        self.loaded_tool
                    ));
                    self.outputs.flood = false;
                    self.outputs.mist = false;
                } else {
                    self.outputs.flood = flood;
                    self.outputs.mist = mist;
                }
                Wait::None
            }
            // with the rack on; without it, the arms below decide as they always did
            Op::ToolChange { tool } if self.config.atc.enabled && tool != 0 && tool == self.loaded_tool => {
                self.info(format!("T{tool} is already loaded"));
                // not measured again: a wear changed since its touch-off goes in now, at rest
                self.apply_pending_wear();
                Wait::None
            }
            Op::ToolChange { tool } if self.atc_takes(tool) => {
                // the tool rack changes it, or says why not
                let program = matches!(&self.exec, Some(Exec { source: Source::Program, .. }));
                self.start_atc_change(tool, program.then_some(line));
                return;
            }
            Op::ToolChange { tool } if self.config.guided_tool_change() => {
                if tool == self.loaded_tool {
                    self.info(format!("T{tool} is already loaded"));
                    // not measured again: a wear changed since its touch-off goes in now, at rest
                    self.apply_pending_wear();
                    Wait::None
                } else {
                    let program = matches!(&self.exec, Some(Exec { source: Source::Program, .. }));
                    self.start_tool_change(tool, program.then_some(line));
                    return;
                }
            }
            Op::ToolChange { tool } => {
                // the operator loads `tool` now: as far as rcnc knows it's in the spindle from here
                if self.config.probing.is_probe(tool) {
                    if self.outputs.flood || self.outputs.mist {
                        self.info(format!("Coolant off: T{tool} is a touch probe"));
                    }
                    self.outputs.flood = false;
                    self.outputs.mist = false;
                }
                if tool != self.loaded_tool {
                    self.probe_runout = None;
                    self.tool_measured = false;
                }
                self.loaded_tool = tool;
                Wait::ToolChange(if self.config.tool_change_touch_off {
                    format!("Load tool {tool}, then press Cycle Start to touch it off and carry on")
                } else {
                    format!("Load tool {tool}, touch it off if needed, then press Cycle Start")
                })
            }
            // a (MSG,...) just before the stop says what it's for
            Op::Pause { .. } if self.probe_checks.as_ref().is_some_and(|p| p.bore_stops.contains(&line)) => {
                self.last_message = None;
                self.info(format!("Line {}: skipped the stop to clean out the bores: that was checked at the probe's tool change", line + 1));
                Wait::None
            }
            Op::Pause { optional } => Wait::Pause(match (optional, self.last_message.take()) {
                (true, None) => "Optional stop (M1)".into(),
                (true, Some(m)) => format!("Optional stop (M1): {m}"),
                (false, None) => "Program paused (M0)".into(),
                (false, Some(m)) => format!("Program paused (M0): {m}"),
            }),
            Op::UserMCode { code, .. } => Wait::Pause(format!(
                "M{code} macro is not available yet; press Cycle Start to skip it"
            )),
            Op::Message(text) => {
                self.info(text.clone());
                self.last_message = Some(text);
                Wait::None
            }
            Op::FindStock(request) => {
                self.start_find_stock(request);
                return;
            }
            Op::ZReference(name) => {
                if !self.config.probing.setter.references.iter().any(|r| r.name.eq_ignore_ascii_case(&name)) {
                    return self.raise(format!("line {}: there is no Z reference called {name} (Probe tab)", line + 1));
                }
                let name = self.config.probing.setter.references.iter().find(|r| r.name.eq_ignore_ascii_case(&name)).unwrap().name.clone();
                self.use_z_reference(&name);
                // a tool already measured is zeroed on it now (a second work offset named after the tool change)
                if let (true, Some(hit)) = (self.tool_measured, self.setter_hit) {
                    let top = self.config.probing.setter.top();
                    self.setter_zero(hit, top);
                    self.info(format!("Z zero for this work offset and the tools measured from now on: the {name} reference"));
                } else {
                    self.info(format!("Z zero for the tools measured from now on: the {name} reference"));
                }
                Wait::None
            }
            Op::ProbeZ(request) => {
                self.start_probe_z(request);
                return;
            }
            Op::FindBores(request) => {
                self.start_find_bores(request);
                return;
            }
            Op::WashDown { passes } => {
                self.start_wash_down(passes);
                return;
            }
            Op::Probe { to, feed } => match self.probe_move(&to, feed) {
                Ok(()) => Wait::Probe,
                Err(msg) => return self.raise(format!("line {}: {msg}", line + 1)),
            },
            // taken in fill_planner
            Op::PathMode { .. } => Wait::None,
            Op::ProgramEnd => {
                self.outputs.spindle_on = false;
                self.outputs.flood = false;
                self.outputs.mist = false;
                if let Some(exec) = &mut self.exec {
                    exec.exhausted = true;
                    exec.pending.clear();
                }
                Wait::None
            }
            Op::Rapid { .. } | Op::Linear { .. } | Op::Arc { .. } => Wait::None,
        };
        if let Some(exec) = &mut self.exec {
            exec.wait = wait;
        }
    }

    fn probe_move(&mut self, to: &Axes, feed: f64) -> Result<(), String> {
        let probe = self.config.probe.ok_or("no probe input configured")?;
        if probe.is_active(self.status.inputs) {
            return Err("probe is already touching".into());
        }
        let from = self.machine_position();
        let moving: Vec<usize> = (0..6).filter(|&i| (to[i] - from[i]).abs() > 1e-9).collect();
        let [axis] = moving[..] else {
            return Err("this board can only probe along one axis at a time".into());
        };
        if let Some(v) = self.config.soft_limit_violation(to) {
            return Err(format!("probe move outside {} soft limit", AXIS_LETTERS[v]));
        }
        let a = &self.config.axes[axis];
        let spu = a.steps_per_unit;
        let m = AxisMove {
            axis,
            positive: to[axis] > from[axis],
            steps: ((to[axis] - from[axis]).abs() * spu).round() as u32,
            velocity: (feed / 60.0 * self.axis_override()).min(a.max_velocity) * spu,
            acceleration: a.acceleration * spu,
            stop_on: Some((probe, true)),
        };
        self.send_axis_move(m)
    }

    /// Keep the board's queue topped up from the planner.
    fn stream(&mut self) {
        // Saturating: a garbled status report must not wrap this round.
        let queued = self.backend.queue_capacity().saturating_sub(self.status.queue_free);
        if queued >= TARGET_QUEUE || self.generator.is_empty() {
            return;
        }
        // A Stop has ramped down: let the board finish what it has, then abort.
        if self.stopping.is_some() && self.generator.speed() == 0.0 {
            return;
        }
        // The board ran out of segments in the middle of a move: it stopped
        // dead and restarted with no ramp, which can lose steps. The position
        // check at the next stop catches lost steps; say what happened.
        if self.status.idle && self.status.queue_free >= self.backend.queue_capacity() && self.generator.speed() > 1.0 {
            self.info("Warning: the motion buffer ran empty mid-move (the PC was too slow); check the part");
        }
        let mut segments = Vec::with_capacity(TARGET_QUEUE.saturating_sub(queued));
        while segments.len() < TARGET_QUEUE - queued {
            match self.generator.tick() {
                Some(s) => segments.push(s),
                None => break,
            }
            if self.generator.is_empty() {
                break;
            }
        }
        if segments.is_empty() {
            return;
        }
        let last = self.generator.is_empty();
        match self.backend.push_segments(&segments, last) {
            Ok(()) => {
                // The last poll predates this push.
                self.status.idle = false;
                self.status.queue_free = self.status.queue_free.saturating_sub(segments.len());
            }
            Err(e) => self.raise(format!("Board rejected motion: {e}")),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let machine = self.machine_position();
        let st = &self.interp.state;
        let line = match (&self.mode, &self.exec) {
            (
                Mode::Running,
                Some(Exec {
                    source: Source::Program,
                    wait,
                    line,
                    ..
                }),
            ) => Some(
                // the line the board plays (also while a non-motion op waits behind the look-ahead, and
                // once it has played the last move), unless it has played nothing since the last action:
                // then that action's line
                if matches!(wait, Wait::None | Wait::Motion) && self.board_line_after_action.is_none() {
                    self.status.line
                } else {
                    *line
                },
            ),
            _ => None,
        };
        let queued_line = match (&self.mode, &self.exec) {
            (Mode::Running, Some(Exec { source: Source::Program, queued, .. })) => Some(*queued),
            _ => None,
        };
        let paused = match &self.exec {
            Some(Exec {
                wait: Wait::Pause(msg) | Wait::ToolChange(msg),
                ..
            }) => Some(msg.clone()),
            _ => None,
        };
        Snapshot {
            mode: self.mode,
            machine,
            work: self.interp.to_work(&machine),
            rotation: self.interp.rotation(),
            coord_system: st.coord_system,
            tool: st.tool,
            tool_length_offset: st.tool_length_offset,
            tlo_wear: st.tlo_wear,
            z_wear: self.z_wear_in_effect(),
            comp_wear: st.comp_wear,
            modal: modal_text(&self.interp),
            line,
            queued_line,
            program_name: self.program_name.clone(),
            program: self.program.clone(),
            run_window: self.interp.window().filter(|_| self.mode != Mode::Idle),
            feed_rate: st.feed,
            velocity: self.generator.speed() * 60.0,
            hold: self.generator.hold || (self.mode == Mode::Running && self.generator.feed_override == 0.0),
            paused,
            spindle: if self.outputs.spindle_on {
                if self.outputs.spindle_ccw {
                    Spindle::Ccw
                } else {
                    Spindle::Cw
                }
            } else {
                Spindle::Off
            },
            rpm: self.outputs.spindle_rpm,
            flood: self.outputs.flood,
            mist: self.outputs.mist,
            homed: self.homed,
            inputs: self.status.inputs,
            probe_active: self
                .config
                .probe
                .is_some_and(|p| p.is_active(self.status.inputs)),
            estop_input: self
                .config
                .estop
                .is_some_and(|p| p.is_active(self.status.inputs)),
            feed_override: self.generator.feed_override,
            adaptive_feed: if self.mode == Mode::Running { self.generator.adaptive } else { 1.0 },
            rapid_override: self.generator.rapid_override,
            spindle_override: self.spindle_override,
            jog_speed: self.config.jog_speed,
            soft_limits: self.config.soft_limits,
            board: self.board.clone(),
            alarm: self.alarm.clone(),
            log: self.log.clone(),
            config: self.config.clone(),
            tools: self.interp.tools.clone(),
            work_offsets: std::array::from_fn(|i| self.interp.params.coord_offset(i)),
            g92: self.interp.params.get_axes(num::G92),
            tool_change: self.tool_change.as_ref().map(|t| t.view.clone()),
            find_stock: self.find_stock.clone(),
            probe_retry: self.probe_retry.as_ref().map(|r| r.view.clone()),
            last_probe: self.last_probe.clone(),
            calibrate: self.calibrate.clone(),
            probe_cal: self.probe_cal.clone(),
            find_vise: self.find_vise.clone(),
            washing: self.wash.is_some(),
            probe_runout: self.probe_runout,
            last_measured_tool: self.last_setter_hit.map(|h| h.0),
            home_test: self.home_test.clone(),
            loaded_tool: self.loaded_tool,
            tool_measured: self.tool_measured,
            air_cut: self.air_cut,
            macros: self.macros.clone(),
            params: self.interp.params.persistent(),
            spindle_reversible: self.config.spindle_reversible,
            atc: self.atc.clone(),
            time: self.clock.now(),
            stopping: self.stopping.is_some(),
        }
    }

    /// After a panic inside the controller: try to stop the board and switch
    /// everything off, and wait in E-stop.
    fn recover(&mut self, what: &str) {
        let _ = self.backend.abort();
        self.probe_watch = None;
        self.exec = None;
        self.clear_routine();
        self.generator.clear();
        // A Stop that was slowing down must not finish later and leave E-stop for Idle.
        self.stopping = None;
        self.jog_continuous = false;
        self.outputs = Outputs::default();
        let _ = self.backend.poll(&self.outputs);
        self.homed = [false; 6];
        if self.mode != Mode::Disconnected {
            self.mode = Mode::EStop;
        }
        self.alarm = Some(format!("Internal error: {what}"));
        self.info(format!("Alarm: internal error ({what}); motion aborted and outputs off"));
    }

    /// rcnc is quitting (or its window crashed): stop the machine, switch
    /// everything off, let the board go and finish saving.
    pub fn shut_down(&mut self) {
        if self.mode != Mode::Disconnected {
            if matches!(self.mode, Mode::Running | Mode::Jog | Mode::Homing | Mode::Probing) {
                self.info("Quitting: motion aborted");
            }
            self.drop_motion();
            self.outputs = Outputs::default();
            // Abort, a status exchange with reset on (drives, spindle and
            // coolant off), then let go of the board.
            self.backend.disconnect();
            self.mode = Mode::Disconnected;
        }
        self.autosave_now();
        self.wait_for_saves();
    }
}

/// A single-axis move that stops on the probe, as the status polls see it.
#[derive(Debug, Clone, Copy)]
struct ProbeWatch {
    axis: usize,
    /// +1 or -1, the direction of travel.
    dir: i64,
    /// Steps the axis needs to stop from the move's speed.
    braking: i64,
    /// Position at the last poll with the probe input off.
    last_clear: i64,
    /// Position at the first poll with it on.
    first_seen: Option<i64>,
    /// The move as sent, to carry on with after a glitch.
    m: AxisMove,
    /// Where the whole move ends, in steps.
    target: i64,
    /// When the move was first sent (s), for the glitch log.
    started: f64,
    /// Debounces the probe input once the axis is at rest.
    filter: TripFilter,
    /// Glitches ridden through so far on this move.
    glitches: u32,
}

impl ProbeWatch {
    fn new(m: &AxisMove, start: i64, now: f64, confirm_ms: f64) -> Self {
        let braking = if m.acceleration > 0.0 { m.velocity * m.velocity / (2.0 * m.acceleration) } else { 0.0 };
        let dir = if m.positive { 1 } else { -1 };
        ProbeWatch {
            axis: m.axis,
            dir,
            braking: braking.ceil() as i64,
            last_clear: start,
            first_seen: None,
            m: *m,
            target: start + dir * m.steps as i64,
            started: now,
            filter: TripFilter::from_ms(confirm_ms),
            glitches: 0,
        }
    }
}

/// Steps in the longest move the axis could need: its soft-limit span or
/// home position, whichever reaches further, plus a margin.
fn travel_steps(a: &crate::config::AxisConfig) -> u32 {
    let span = a.soft_max.max(a.home_position) - a.soft_min.min(a.home_position);
    ((span.abs() + 10.0) * a.steps_per_unit).min(u32::MAX as f64) as u32
}

fn modal_text(interp: &Interpreter) -> String {
    let st = &interp.state;
    let motion = match st.motion {
        MotionMode::Rapid => "G0".to_string(),
        MotionMode::Linear => "G1".into(),
        MotionMode::ArcCw => "G2".into(),
        MotionMode::ArcCcw => "G3".into(),
        MotionMode::Probe => "G31".into(),
        MotionMode::Canned(c) => format!("G{}", c / 10),
        MotionMode::Off => "G80".into(),
    };
    let plane = match st.plane {
        Plane::XY => "G17",
        Plane::ZX => "G18",
        Plane::YZ => "G19",
    };
    let units = if st.units == Units::Mm { "G21" } else { "G20" };
    let dist = if st.absolute { "G90" } else { "G91" };
    let feed = if st.inverse_time { "G93" } else { "G94" };
    let comp = match (st.cutter_comp, st.comp_wear.is_some()) {
        (410, false) => " G41",
        (420, false) => " G42",
        (410, true) => " G41 wear",
        (420, true) => " G42 wear",
        _ => "",
    };
    format!(
        "{motion} {plane} {units} {dist} {feed} G{}{comp}",
        54 + st.coord_system
    )
}

/// Where the controller thread hands each cycle's snapshot to a reader on another thread, without ever
/// waiting for it. One way only: the reader gets snapshots and has nothing to send back.
pub struct SnapshotTap {
    tx: mpsc::SyncSender<Arc<Snapshot>>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl SnapshotTap {
    /// A tap holding up to `capacity` snapshots the reader hasn't taken yet (about 5 ms of the controller's
    /// time each), the receiver, and the count of snapshots dropped because it was full.
    pub fn new(capacity: usize) -> (SnapshotTap, mpsc::Receiver<Arc<Snapshot>>, Arc<std::sync::atomic::AtomicU64>) {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
        (SnapshotTap { tx, dropped: dropped.clone() }, rx, dropped)
    }

    /// Hand over a snapshot if there is room, else drop it. Never blocks.
    pub fn offer(&self, snap: &Arc<Snapshot>) {
        if let Err(mpsc::TrySendError::Full(_)) = self.tx.try_send(snap.clone()) {
            self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Handle to a controller running on its own thread.
#[derive(Clone)]
pub struct ControllerHandle {
    tx: mpsc::Sender<Command>,
    /// Swapped whole each cycle, so the UI's copy is a pointer, not the log,
    /// the tool table and the settings copied under the lock every frame.
    snapshot: Arc<RwLock<Arc<Snapshot>>>,
    /// Asks the controller thread to stop the machine and end.
    shutdown: mpsc::Sender<mpsc::SyncSender<()>>,
    /// Set once the controller thread has stopped the machine and ended.
    done: Arc<std::sync::atomic::AtomicBool>,
    /// Set by [`crash_stop`](Self::crash_stop): stop the machine and end, as for `shutdown`.
    emergency: Arc<std::sync::atomic::AtomicBool>,
}

impl ControllerHandle {
    pub fn spawn(controller: Controller) -> Self {
        Self::spawn_with_tap(controller, None)
    }

    /// Like [`spawn`](Self::spawn), and each cycle's snapshot is also offered to `tap` (the run journal and
    /// the monitor). Offered with `try_send` only: when the receiver is slow or gone the snapshot is
    /// dropped (and counted in [`SnapshotTap::dropped`]), so nothing at the other end can ever hold up the
    /// controller. Nothing comes back the other way.
    pub fn spawn_with_tap(mut controller: Controller, tap: Option<SnapshotTap>) -> Self {
        let (tx, rx) = mpsc::channel::<Command>();
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<mpsc::SyncSender<()>>();
        let snapshot = Arc::new(RwLock::new(Arc::new(controller.snapshot())));
        let shared = snapshot.clone();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = done.clone();
        let end = move || finished.store(true, std::sync::atomic::Ordering::SeqCst);
        let emergency = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let crashed = emergency.clone();
        thread::Builder::new()
            .name(CONTROLLER_THREAD.into())
            .spawn(move || loop {
                // Quitting, or the UI is gone (it closed or crashed): never
                // leave the board with the spindle on and motion queued.
                let quit = if crashed.load(std::sync::atomic::Ordering::SeqCst) {
                    Some(None)
                } else {
                    match shutdown_rx.try_recv() {
                        Ok(ack) => Some(Some(ack)),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => Some(None),
                    }
                };
                if let Some(ack) = quit {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| controller.shut_down()));
                    end();
                    if let Some(ack) = ack {
                        let _ = ack.try_send(());
                    }
                    return;
                }
                // A bug that panics must not leave the board running with
                // nothing listening: catch it, stop the machine and carry on in E-stop.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loop {
                        match rx.try_recv() {
                            Ok(cmd) => controller.handle(cmd),
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => return false,
                        }
                    }
                    controller.update();
                    true
                }));
                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| controller.shut_down()));
                        end();
                        return;
                    }
                    Err(panic) => {
                        let what = panic_message(&*panic);
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| controller.recover(&what)));
                    }
                }
                // Taking the snapshot can't be allowed to end the thread either.
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| controller.snapshot())) {
                    Ok(snap) => {
                        let snap = Arc::new(snap);
                        if let Some(tap) = &tap {
                            tap.offer(&snap);
                        }
                        match shared.write() {
                            Ok(mut s) => *s = snap,
                            Err(poisoned) => *poisoned.into_inner() = snap,
                        }
                    }
                    Err(panic) => {
                        let what = panic_message(&*panic);
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| controller.recover(&what)));
                    }
                }
                thread::sleep(Duration::from_millis(5));
            })
            .expect("spawn controller thread");
        ControllerHandle { tx, snapshot, shutdown: shutdown_tx, done, emergency }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        match self.snapshot.read() {
            Ok(s) => s.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// [`shut_down`](Self::shut_down) for a crash handler, running on a thread that has just faulted: it
    /// only sets a flag and polls, with no allocation and no lock (the faulting thread may hold the heap's,
    /// or the heap may be what's broken). The controller thread sees the flag within a cycle (5 ms), stops
    /// the motion, switches the spindle, coolant and drives off and lets the board go, as when rcnc quits.
    /// True if it said it had, within `timeout`. Must not be called from the controller thread itself.
    pub fn crash_stop(&self, timeout: Duration) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.emergency.store(true, SeqCst);
        let deadline = std::time::Instant::now() + timeout;
        while !self.done.load(SeqCst) {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }

    /// Stop all motion, switch the spindle, coolant and drives off, let the
    /// board go and end the controller thread. Waits up to `timeout` for it
    /// to finish; true if it did. Safe to call more than once.
    pub fn shut_down(&self, timeout: Duration) -> bool {
        let done = || self.done.load(std::sync::atomic::Ordering::SeqCst);
        if done() {
            return true;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.shutdown.send(ack_tx).is_err() {
            return done();
        }
        // In slices: if another caller's request got there first, this one
        // is never answered, but `done` still says the machine is stopped.
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match ack_rx.recv_timeout(Duration::from_millis(10)) {
                Ok(()) => return true,
                Err(_) if done() => return true,
                Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                Err(mpsc::RecvTimeoutError::Timeout) if std::time::Instant::now() >= deadline => return false,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// The tools listed in a program's opening comments, before its first block:
/// `(T<n> <description>)`, with `D<diameter>` (or `Ø`) as a word of the
/// description and optional `flute length <mm>` and `stickout <mm>`.
pub fn header_tools(text: &str) -> Vec<(u32, Tool)> {
    let mut out = vec![];
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('%') {
            continue;
        }
        let Some(inner) = line.strip_prefix('(').and_then(|l| l.strip_suffix(')')) else { break };
        let Some(rest) = inner.strip_prefix('T') else { continue };
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let Ok(n) = digits.parse::<u32>() else { continue };
        let description = rest[digits.len()..].trim();
        if !rest[digits.len()..].starts_with(' ') || description.is_empty() {
            continue;
        }
        let number = |s: &str| s.trim_end_matches([',', ')']).parse::<f64>().ok();
        let words: Vec<&str> = description.split_whitespace().collect();
        let diameter = words
            .iter()
            .find_map(|w| w.strip_prefix('D').or_else(|| w.strip_prefix('Ø')).and_then(number))
            .unwrap_or(0.0);
        let after = |key: &str| description.find(key).and_then(|i| description[i + key.len()..].split_whitespace().next()).and_then(number);
        // the description shown at the tool change, without the sizes appended for rcnc
        let shown = description.split(", flute length").next().unwrap_or(description).trim().to_string();
        let tool = Tool {
            description: shown,
            diameter,
            flute_length: after("flute length ").unwrap_or(0.0),
            stickout: after("stickout ").unwrap_or(0.0),
            // "3 flutes"
            flutes: words.windows(2).find(|w| w[1].trim_end_matches([',', ')']) == "flutes" || w[1].trim_end_matches([',', ')']) == "flute").and_then(|w| w[0].parse().ok()).unwrap_or(0),
            ..Default::default()
        };
        out.push((n, tool));
    }
    out
}

/// Name of the controller thread (a panic hook can tell it apart).
pub const CONTROLLER_THREAD: &str = "machine-controller";

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{ManualClock, Simulator};

    fn setup() -> (Controller, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::default());
        let sim = Simulator::new(clock.clone());
        let mut c = Controller::new(MachineConfig::dmc2(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        assert_eq!(c.mode(), Mode::Idle);
        (c, clock)
    }

    fn run_until_idle(c: &mut Controller, clock: &ManualClock, max_seconds: f64) {
        let mut t = 0.0;
        loop {
            clock.advance(0.005);
            c.update();
            t += 0.005;
            if c.mode() == Mode::Idle || c.mode() == Mode::Alarm {
                return;
            }
            assert!(t < max_seconds, "still {:?} after {max_seconds}s", c.mode());
        }
    }

    /// Wraps the simulator so a test can drop status replies and see what was sent.
    #[derive(Default)]
    struct Wire {
        fail_polls: bool,
        aborts: usize,
        disconnects: usize,
        axis_stops: usize,
        last_poll: Option<Outputs>,
        moves: Vec<AxisMove>,
    }

    struct Flaky(Simulator, Arc<std::sync::Mutex<Wire>>);

    impl Backend for Flaky {
        fn name(&self) -> &str {
            "flaky"
        }
        fn connect(&mut self, config: &MachineConfig) -> crate::backend::Result<BoardInfo> {
            self.0.connect(config)
        }
        fn disconnect(&mut self) {
            let mut w = self.1.lock().unwrap();
            w.aborts += 1;
            w.disconnects += 1;
            drop(w);
            self.0.disconnect()
        }
        fn segment_period(&self) -> f64 {
            self.0.segment_period()
        }
        fn queue_capacity(&self) -> usize {
            self.0.queue_capacity()
        }
        fn poll(&mut self, outputs: &Outputs) -> crate::backend::Result<Status> {
            let mut w = self.1.lock().unwrap();
            w.last_poll = Some(*outputs);
            if w.fail_polls {
                return Err(crate::backend::BackendError::Io("no reply".into()));
            }
            self.0.poll(outputs)
        }
        fn push_segments(&mut self, segments: &[crate::planner::Segment], last: bool) -> crate::backend::Result<()> {
            self.0.push_segments(segments, last)
        }
        fn axis_move(&mut self, m: &AxisMove) -> crate::backend::Result<()> {
            self.1.lock().unwrap().moves.push(m.clone());
            self.0.axis_move(m)
        }
        fn stop_axis_move(&mut self) -> crate::backend::Result<()> {
            self.1.lock().unwrap().axis_stops += 1;
            self.0.stop_axis_move()
        }
        fn abort(&mut self) -> crate::backend::Result<()> {
            self.1.lock().unwrap().aborts += 1;
            self.0.abort()
        }
        fn set_position(&mut self, steps: [i64; 6]) -> crate::backend::Result<()> {
            self.0.set_position(steps)
        }
    }

    fn flaky_setup() -> (Controller, Arc<ManualClock>, Arc<std::sync::Mutex<Wire>>) {
        let clock = Arc::new(ManualClock::default());
        let wire = Arc::new(std::sync::Mutex::new(Wire::default()));
        let sim = Flaky(Simulator::new(clock.clone()), wire.clone());
        let mut c = Controller::new(MachineConfig::dmc2(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        assert_eq!(c.mode(), Mode::Idle);
        (c, clock, wire)
    }

    #[test]
    fn quitting_mid_run_stops_the_machine_and_switches_off() {
        let (mut c, clock, wire) = flaky_setup();
        c.handle(Command::Load { name: "t".into(), text: "M3 S10000\nM8\nG1 X50 F100\nM30".into() });
        c.handle(Command::CycleStart);
        tick(&mut c, &clock, 1200);
        assert_eq!(c.mode(), Mode::Running);
        assert_eq!(c.snapshot().spindle, Spindle::Cw);
        let handle = ControllerHandle::spawn(c);
        assert!(handle.shut_down(Duration::from_secs(2)));
        assert_eq!(wire.lock().unwrap().disconnects, 1, "the board was let go with outputs off");
        // A second call (the panic hook, then main) is harmless.
        assert!(handle.shut_down(Duration::from_secs(2)));
    }

    /// A crash in the window's thread (a graphics driver fault): the crash handler's stop needs nothing from
    /// the UI side, which is frozen and still holds its handle and channels.
    #[test]
    fn a_crash_stop_mid_run_stops_the_machine_and_switches_off() {
        let (mut c, clock, wire) = flaky_setup();
        c.handle(Command::Load { name: "t".into(), text: "M3 S10000\nM8\nG1 X50 F100\nM30".into() });
        c.handle(Command::CycleStart);
        tick(&mut c, &clock, 1200);
        assert_eq!(c.mode(), Mode::Running);
        let handle = ControllerHandle::spawn(c);
        let ui = handle.clone();
        let start = std::time::Instant::now();
        assert!(handle.crash_stop(Duration::from_secs(2)));
        assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());
        assert_eq!(wire.lock().unwrap().disconnects, 1, "the board was let go with outputs off");
        // then main's own shut_down, if it gets that far, is harmless
        assert!(ui.shut_down(Duration::from_secs(2)));
        assert_eq!(wire.lock().unwrap().disconnects, 1);
    }

    #[test]
    fn the_machine_stops_when_the_window_goes_away() {
        let (mut c, clock, wire) = flaky_setup();
        c.handle(Command::Load { name: "t".into(), text: "M3 S10000\nG1 X50 F100\nM30".into() });
        c.handle(Command::CycleStart);
        tick(&mut c, &clock, 10);
        drop(ControllerHandle::spawn(c));
        let start = std::time::Instant::now();
        while wire.lock().unwrap().disconnects == 0 {
            assert!(start.elapsed() < Duration::from_secs(2), "controller kept running with no UI");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_loop_without_motion_does_not_hold_up_the_controller() {
        let (mut c, clock) = setup();
        let text = "M98 P100 L4000000000\nM30\nO100\n(nothing here)\nM99";
        c.handle(Command::Load { name: "t".into(), text: text.into() });
        c.handle(Command::CycleStart);
        let start = std::time::Instant::now();
        tick(&mut c, &clock, 20);
        assert!(start.elapsed() < Duration::from_secs(2), "one cycle read the whole loop");
        assert_eq!(c.mode(), Mode::Running);
        // Still listening: Stop ends it.
        c.handle(Command::Stop);
        tick(&mut c, &clock, 2);
        assert_eq!(c.mode(), Mode::Idle);
    }

    /// Small deterministic random numbers for the fuzz and soak tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[(self.next() % of.len() as u64) as usize]
        }
        fn num(&mut self, range: f64) -> String {
            let v = (self.next() % 2_000_001) as f64 / 1_000_000.0 - 1.0;
            match self.next() % 20 {
                0 => "0".into(),
                1 => format!("{}", (self.next() % 100_000) as f64 * 1e3),
                2 => "-0.0001".into(),
                3 => "[#100+1]".into(),
                _ => format!("{:.3}", v * range),
            }
        }
    }

    fn random_line(r: &mut Rng) -> String {
        let words = ["G0", "G1", "G2", "G3", "G4", "G17", "G18", "G19", "G20", "G21", "G28", "G30", "G31", "G38.2", "G40", "G41", "G42",
            "G43", "G49", "G53", "G54", "G55", "G59", "G61", "G64", "G73", "G80", "G81", "G82", "G83", "G84", "G85", "G89", "G90", "G91",
            "G90.1", "G91.1", "G92", "G92.1", "G92.2", "G93", "G94", "G98", "G99", "M0", "M1", "M3", "M4", "M5", "M6", "M7", "M8", "M9",
            "M98", "M99", "M30", "T1", "T2", "#100=", "(comment)", "%", "/", "O100", "N10"];
        let letters = ["X", "Y", "Z", "A", "I", "J", "K", "R", "F", "S", "P", "Q", "L", "H", "D"];
        let mut line = String::new();
        for _ in 0..(r.next() % 4 + 1) {
            line.push_str(r.pick(&words));
            line.push(' ');
        }
        for _ in 0..(r.next() % 5) {
            let letter = r.pick(&letters);
            line.push_str(letter);
            line.push_str(&r.num(if letter == "F" { 2000.0 } else { 50.0 }));
            line.push(' ');
        }
        line
    }

    /// Random, mostly broken G-code through the interpreter, planner and
    /// simulator: whatever it does, nothing may panic (debug builds also
    /// trap integer overflow), and every run must end.
    #[test]
    fn random_programs_never_panic_the_controller() {
        fuzz(300, 1);
    }

    #[test]
    #[ignore = "long; cargo test --release -- --ignored"]
    fn random_programs_never_panic_the_controller_long() {
        fuzz(20_000, 7);
    }

    fn fuzz(programs: usize, seed: u64) {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
        for n in 0..programs {
            let (mut c, clock) = setup();
            c.handle(Command::SetConfig(Box::new({
                let mut cfg = MachineConfig::dmc2();
                cfg.spindle_spin_up = 0.0;
                cfg.spindle_spin_down = 0.0;
                cfg
            })));
            if c.mode() != Mode::Idle {
                c.handle(Command::Reset);
            }
            let text: Vec<String> = (0..30).map(|_| random_line(&mut r)).collect();
            let text = text.join("\n");
            c.handle(Command::Load { name: format!("fuzz{n}"), text: text.clone() });
            c.handle(Command::CycleStart);
            for i in 0..4000 {
                clock.advance(0.005);
                c.update();
                let _ = c.snapshot();
                match c.mode() {
                    Mode::Idle | Mode::Alarm | Mode::EStop | Mode::Disconnected => break,
                    _ if i % 200 == 199 => c.handle(Command::CycleStart),
                    _ => {}
                }
            }
            // Whatever state it's in, Stop and E-stop bring it back.
            c.handle(Command::Stop);
            tick(&mut c, &clock, 400);
            c.handle(Command::EStop);
            tick(&mut c, &clock, 2);
            assert_eq!(c.mode(), Mode::EStop, "program:\n{text}");
        }
    }

    /// A long 3D-finishing-like program on the simulator: it must finish at
    /// the right place, and no controller cycle may take long enough to run
    /// the board's motion queue dry (240 ms; aim for far less).
    #[test]
    #[ignore = "long; cargo test --release -- --ignored"]
    fn soak_long_program() {
        let (mut c, clock) = setup();
        let mut text = String::from("G21 G90 G17\nG0 Z5\nG0 X0 Y0\nM3 S12000\nG1 Z-1 F300\n");
        let mut lines = 0;
        for row in 0..400 {
            let y = row as f64 * 0.25;
            for k in 0..=200 {
                let x = if row % 2 == 0 { k as f64 * 0.5 } else { 100.0 - k as f64 * 0.5 };
                let z = -1.0 - 0.5 * ((x * 0.1).sin() * (y * 0.1).cos());
                text.push_str(&format!("G1 X{x:.3} Y{y:.3} Z{z:.3} F1500\n"));
                lines += 1;
            }
            if row % 50 == 49 {
                text.push_str("G2 X100 Y{y} I0 J0.5\n".replace("{y}", &format!("{:.3}", y + 1.0)).replace("X100", if row % 2 == 0 { "X100" } else { "X0" }).as_str());
                text.push_str(&format!("G0 Z5\nG0 Y{:.3}\nG1 Z-1 F300\n", y + 0.25));
            }
        }
        text.push_str("G0 Z5\nM5\nG0 X0 Y0\nM30\n");
        c.handle(Command::Load { name: "soak".into(), text });
        c.handle(Command::CycleStart);
        let mut worst = Duration::ZERO;
        let mut simulated = 0.0;
        let start = std::time::Instant::now();
        while c.mode() == Mode::Running {
            clock.advance(0.005);
            simulated += 0.005;
            let t = std::time::Instant::now();
            c.update();
            let _ = c.snapshot();
            worst = worst.max(t.elapsed());
            assert!(simulated < 24.0 * 3600.0, "never finished");
        }
        let s = c.snapshot();
        eprintln!(
            "soak: {lines} moves, {:.0} min machine time in {:?}, slowest cycle {worst:?}",
            simulated / 60.0,
            start.elapsed()
        );
        assert_eq!(c.mode(), Mode::Idle, "alarm: {:?}\n{:?}", s.alarm, s.log);
        assert!(s.alarm.is_none());
        assert!(s.machine[0].abs() < 1e-3 && s.machine[1].abs() < 1e-3, "{:?}", s.machine);
        assert!(!s.log.iter().any(|l| l.contains("ran empty")), "{:?}", s.log);
        assert!(worst < Duration::from_millis(50), "slowest cycle {worst:?}");
    }

    fn tick(c: &mut Controller, clock: &ManualClock, n: usize) {
        for _ in 0..n {
            clock.advance(0.005);
            c.update();
        }
    }

    #[test]
    fn lost_link_aborts_and_reconnects_with_outputs_off() {
        let (mut c, clock, wire) = flaky_setup();
        c.handle(Command::Mdi("M3 S10000".into()));
        run_until_idle(&mut c, &clock, 30.0);
        c.handle(Command::Jog { axis: 0, positive: true, step: None });
        tick(&mut c, &clock, 10);
        assert_eq!(c.mode(), Mode::Jog);
        wire.lock().unwrap().fail_polls = true;
        // One missed reply is retried.
        tick(&mut c, &clock, 1);
        assert_eq!(c.mode(), Mode::Jog);
        let aborts = wire.lock().unwrap().aborts;
        tick(&mut c, &clock, POLL_RETRIES as usize);
        assert_eq!(c.mode(), Mode::Disconnected);
        assert!(wire.lock().unwrap().aborts > aborts, "no abort sent");
        assert_eq!(c.interpreter().state.spindle, Spindle::Off);
        // Stop still tries to abort while disconnected.
        let aborts = wire.lock().unwrap().aborts;
        c.handle(Command::Stop);
        assert!(wire.lock().unwrap().aborts > aborts);

        // Reset alone doesn't reconnect; Connect does, into E-stop with everything off.
        wire.lock().unwrap().fail_polls = false;
        c.handle(Command::Reset);
        assert_eq!(c.mode(), Mode::Disconnected);
        c.handle(Command::Connect);
        assert_eq!(c.mode(), Mode::EStop);
        let sent = wire.lock().unwrap().last_poll.unwrap();
        assert!(!sent.enable && !sent.spindle_on, "{sent:?}");
        tick(&mut c, &clock, 5);
        let sent = wire.lock().unwrap().last_poll.unwrap();
        assert!(!sent.enable && !sent.spindle_on, "{sent:?}");
    }

    /// A new spindle speed while it runs waits for the VFD to get there (the spin-up time scaled by the change).
    #[test]
    fn a_speed_change_waits_for_the_spindle() {
        let start_of_moves = |text: &str| {
            let (mut c, clock) = setup();
            c.handle(Command::Load { name: "t".into(), text: text.into() });
            c.handle(Command::CycleStart);
            let x0 = c.snapshot().machine[0];
            for _ in 0..20_000 {
                clock.advance(0.005);
                c.update();
                if (c.snapshot().machine[0] - x0).abs() > 1e-6 {
                    return (clock.now(), c.config.spindle_spin_up, c.config.spindle_max_rpm);
                }
            }
            panic!("never moved");
        };
        let (plain, spin, max) = start_of_moves("M3 S24000\nG91 G1 X1 F600\nM30");
        let (changed, _, _) = start_of_moves("M3 S24000\nS12000\nG91 G1 X1 F600\nM30");
        let want = spin * (12000.0 / max).clamp(0.25, 1.0);
        assert!(spin > 0.0 && (changed - plain - want).abs() < 0.05, "{plain} {changed} {want}");
    }

    /// Starting the spindle waits the share of the spin-up time that its speed is of the top speed.
    #[test]
    fn spin_up_wait_follows_the_speed() {
        let start_of_moves = |text: &str| {
            let (mut c, clock) = setup();
            c.handle(Command::Load { name: "t".into(), text: text.into() });
            c.handle(Command::CycleStart);
            let x0 = c.snapshot().machine[0];
            for _ in 0..20_000 {
                clock.advance(0.005);
                c.update();
                if (c.snapshot().machine[0] - x0).abs() > 1e-6 {
                    return (clock.now(), c.config.spindle_spin_up, c.config.spindle_max_rpm);
                }
            }
            panic!("never moved");
        };
        let (none, spin, max) = start_of_moves("G91 G1 X1 F600\nM30");
        let (full, _, _) = start_of_moves(&format!("M3 S{max}\nG91 G1 X1 F600\nM30"));
        let (quarter, _, _) = start_of_moves(&format!("M3 S{}\nG91 G1 X1 F600\nM30", max / 4.0));
        let (over, _, _) = start_of_moves(&format!("M3 S{}\nG91 G1 X1 F600\nM30", max * 2.0));
        assert!(spin > 0.0);
        assert!((full - none - spin).abs() < 0.05, "{none} {full} {spin}");
        assert!((quarter - none - spin / 4.0).abs() < 0.05, "{none} {quarter} {spin}");
        assert!((over - none - spin).abs() < 0.05, "never longer than the full wait: {none} {over} {spin}");
    }

    /// How long a feed hold takes to stop a cut at 2400 mm/min, from the command to the axes at rest (the
    /// board still plays what is queued, about 0.24 s, then the planner's deceleration), and how far it goes.
    #[test]
    fn feed_hold_stops_a_cut_quickly() {
        let (mut c, clock) = setup();
        c.homed = [true; 6];
        c.handle(Command::Mdi("G91 G1 Y100 F2400".into()));
        // into the cut at full feed
        for _ in 0..200 {
            clock.advance(0.005);
            c.update();
        }
        let s = c.snapshot();
        assert!((s.velocity - 2400.0).abs() < 1.0, "{}", s.velocity);
        let (t0, y0) = (clock.now(), s.machine[1]);
        c.handle(Command::FeedHold);
        let mut stopped = None;
        let mut last = y0;
        for _ in 0..400 {
            clock.advance(0.005);
            c.update();
            let y = c.snapshot().machine[1];
            if (y - last).abs() < 1e-9 && stopped.is_none() {
                stopped = Some((clock.now() - t0, y - y0));
            }
            last = y;
        }
        let (dt, dy) = stopped.expect("stopped");
        eprintln!("feed hold: stopped {dt:.3} s and {dy:.2} mm after the command");
        assert!(dt < 0.35 && dy < 12.0, "{dt} {dy}");
    }

    /// The adaptive feed acts on the segments the controller makes next: the board's queue (240 ms) runs
    /// out at the old feed first, then the axes slow at their acceleration.
    #[test]
    fn the_adaptive_feed_takes_hold_after_the_board_queue() {
        let (mut c, clock) = setup();
        c.homed = [true; 6];
        c.handle(Command::Load { name: "t".into(), text: "G91 G1 Y100 F2400\nM30".into() });
        c.handle(Command::CycleStart);
        tick(&mut c, &clock, 200);
        assert!((c.snapshot().velocity - 2400.0).abs() < 1.0, "{}", c.snapshot().velocity);
        let t0 = clock.now();
        c.handle(Command::SetAdaptiveFeed(0.6));
        assert_eq!(c.snapshot().adaptive_feed, 0.6);
        // the board's real speed, from where the axes are (over 20 ms: a few 4 ms segments)
        let (mut starts, mut there) = (None, None);
        let mut ys = std::collections::VecDeque::from([c.snapshot().machine[1]]);
        for _ in 0..400 {
            clock.advance(0.005);
            c.update();
            ys.push_back(c.snapshot().machine[1]);
            if ys.len() > 5 {
                ys.pop_front();
            }
            let v = (ys.back().unwrap() - ys.front().unwrap()) / (0.005 * (ys.len() - 1) as f64) * 60.0;
            if ys.len() == 5 && v < 2350.0 && starts.is_none() {
                starts = Some(clock.now() - t0);
            }
            if ys.len() == 5 && v <= 1450.0 && there.is_none() {
                there = Some(clock.now() - t0);
            }
        }
        let (starts, there) = (starts.expect("slows"), there.expect("gets to 60%"));
        eprintln!("adaptive feed 100% -> 60%: starts slowing {starts:.3} s, at 60% {there:.3} s after the command");
        assert!(starts > 0.2 && starts < 0.3 && there < 0.4, "{starts} {there}");
        // and it is gone when the program ends
        run_until_idle(&mut c, &clock, 30.0);
        assert_eq!(c.mode(), Mode::Idle);
        assert_eq!(c.snapshot().adaptive_feed, 1.0);
        // never outside a program
        c.handle(Command::SetAdaptiveFeed(0.5));
        assert_eq!(c.snapshot().adaptive_feed, 1.0);
    }

    /// Over 100% (in air) on moves along the work, never on a move going down.
    #[test]
    fn the_adaptive_feed_never_speeds_up_a_plunge() {
        let (mut c, clock) = setup();
        c.homed = [true; 6];
        c.handle(Command::Load { name: "t".into(), text: "G91 G1 Y40 F1200\nG1 Z-20 F600\nM30".into() });
        c.handle(Command::CycleStart);
        tick(&mut c, &clock, 20);
        c.handle(Command::SetAdaptiveFeed(1.3));
        // the board's speed over 40 ms (positions come back a few segments at a time)
        let (mut fastest_y, mut fastest_z) = (0.0f64, 0.0f64);
        let mut ms = std::collections::VecDeque::from([c.snapshot().machine]);
        for _ in 0..2000 {
            clock.advance(0.005);
            c.update();
            ms.push_back(c.snapshot().machine);
            if ms.len() > 9 {
                ms.pop_front();
                let (a, b) = (ms.front().unwrap(), ms.back().unwrap());
                fastest_y = fastest_y.max((b[1] - a[1]).abs() / 0.04 * 60.0);
                fastest_z = fastest_z.max((b[2] - a[2]).abs() / 0.04 * 60.0);
            }
        }
        assert!(fastest_y > 1500.0 && fastest_y < 1600.0, "Y {fastest_y}");
        assert!(fastest_z < 610.0, "Z {fastest_z}");
    }

    #[test]
    fn estop_rewinds_and_forgets_the_spindle() {
        let (mut c, clock) = setup();
        c.handle(Command::Load {
            name: "t".into(),
            text: "M3 S24000\nG91\nG1 X10 F600\nG1 X10\nG1 X10\nG1 X10\nG1 X10\nM30".into(),
        });
        c.handle(Command::CycleStart);
        // Past the spin-up (the full wait, at top speed) and into the moves.
        tick(&mut c, &clock, 2600);
        assert_eq!(c.mode(), Mode::Running);
        assert!(c.interpreter().pc() > 2);
        c.handle(Command::EStop);
        assert_eq!(c.mode(), Mode::EStop);
        assert_eq!(c.interpreter().pc(), 0);
        assert_eq!(c.interpreter().state.spindle, Spindle::Off);
        c.handle(Command::Reset);
        assert_eq!(c.mode(), Mode::Idle);
        // An S word alone must not start the spindle again.
        c.handle(Command::Mdi("S12000".into()));
        run_until_idle(&mut c, &clock, 5.0);
        assert_eq!(c.snapshot().spindle, Spindle::Off);
    }

    #[test]
    fn stop_clears_feed_hold() {
        let (mut c, clock) = setup();
        c.handle(Command::Mdi("G91 G1 X20 F600".into()));
        tick(&mut c, &clock, 100);
        c.handle(Command::FeedHold);
        tick(&mut c, &clock, 100);
        c.handle(Command::Stop);
        run_until_idle(&mut c, &clock, 2.0);
        let x = c.snapshot().machine[0];
        c.handle(Command::Mdi("G91 G1 X5 F600".into()));
        run_until_idle(&mut c, &clock, 10.0);
        assert!((c.snapshot().machine[0] - x - 5.0).abs() < 0.01);
    }

    #[test]
    fn probe_without_contact_raises_an_alarm() {
        let (mut c, clock) = setup();
        c.handle(Command::Load {
            name: "t".into(),
            text: "G91 G31 Z-5 F300\nG10 L20 P1 Z0\nM30".into(),
        });
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 30.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm);
        assert!(s.alarm.unwrap().contains("without touching"));
        assert_eq!(c.interpreter().params.coord_offset(0)[2], 0.0, "G10 must not run");
    }

    #[test]
    fn saves_and_restores_tools_and_offsets() {
        let dir = std::env::temp_dir().join(format!("rcnc-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut c, clock) = setup();
        c.persist_to(dir.clone());
        c.handle(Command::SetTool(4, Some(Tool { length: 12.5, diameter: 6.0, description: "6 mm".into(), ..Default::default() })));
        c.handle(Command::Mdi("G10 L2 P2 X10 Y20 Z-30".into()));
        run_until_idle(&mut c, &clock, 1.0);
        c.handle(Command::Mdi("G55".into()));
        run_until_idle(&mut c, &clock, 1.0);
        c.handle(Command::SetJogSpeed(0.5));
        clock.advance(2.0);
        c.update();
        c.wait_for_saves();

        let (mut d, _) = setup();
        d.persist_to(dir.clone());
        let s = d.snapshot();
        assert_eq!(s.tools[&4].diameter, 6.0);
        assert_eq!(s.work_offsets[1][..3], [10.0, 20.0, -30.0]);
        assert_eq!(s.coord_system, 1);
        let config: MachineConfig = store::load(&dir.join("machine.json")).unwrap().unwrap();
        assert_eq!(config.jog_speed, 0.5);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Simulator with a 60 mm block, X/Y 100..160 mm, top at Z 100, probe at X180 Y130 Z103.
    fn probing_setup() -> (Controller, Arc<ManualClock>) {
        probing_setup_with(|_| {})
    }

    fn probing_setup_with(world: impl FnOnce(&mut Simulator)) -> (Controller, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::default());
        let mut sim = Simulator::new(clock.clone());
        world(&mut sim);
        sim.world.block = Some(([20_000, 32_000], [20_000, 32_000], 20_000));
        let mut c = Controller::new(MachineConfig::dmc2(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Mdi("G53 G0 Z103".into()));
        run_until_idle(&mut c, &clock, 5.0);
        (c, clock)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.02
    }

    #[test]
    fn probes_z_surface_and_sets_zero() {
        let (mut c, clock) = probing_setup();
        c.handle(Command::Mdi("G53 G0 X130 Y130".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Probe(ProbeJob::ZSurface));
        assert_eq!(c.mode(), Mode::Probing);
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Z surface done")), "{:?}", s.log);
        assert!(close(s.machine[2], 103.0), "{:?}", s.machine);
        assert!(close(s.work[2], 3.0), "{:?}", s.work);
    }

    #[test]
    fn probes_edge_with_stylus_radius() {
        let (mut c, clock) = probing_setup();
        c.handle(Command::Probe(ProbeJob::Edge { axis: 0, positive: false }));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("X- edge done")), "{:?}", s.log);
        // The sim's probe is a point touching at X160; the 2 mm stylus edge is 1 mm in.
        assert!(close(s.machine[0], 159.0), "{:?}", s.machine);
        assert!(close(s.work[0], 0.0), "{:?}", s.work);
        assert!(close(s.machine[2], 103.0));
    }

    #[test]
    fn tool_touch_off_sets_z_from_setter() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        c.handle(Command::SetConfig(Box::new(config)));
        assert_eq!(c.mode(), Mode::Idle, "probe settings don't need a reconnect");
        c.handle(Command::Probe(ProbeJob::ToolTouchOff));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Tool touch-off done")), "{:?}", s.log);
        // The table (sim probe plane) is at machine Z30, so Z30 now reads 13.31.
        assert!(close(s.work[2] - s.machine[2], 13.31 - 30.0), "{:?} {:?}", s.work, s.machine);
        assert!(close(s.machine[2], 40.0));
    }

    #[test]
    fn length_wear_goes_into_the_touch_off_and_is_kept() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        c.handle(Command::SetConfig(Box::new(config)));
        c.loaded_tool = 3;
        c.handle(Command::SetTool(3, Some(Tool { diameter: 6.0, ..Default::default() })));
        c.handle(Command::SetToolWear { tool: 3, length: Some(0.1), diameter: None });
        c.handle(Command::Probe(ProbeJob::ToolTouchOff));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        // + wear: Z zero 0.1 higher, so the setter (sim table at machine Z30) reads 0.1 lower
        assert!(close(s.work[2] - s.machine[2], 13.31 - 30.0 - 0.1), "{:?} {:?}", s.work, s.machine);
        assert_eq!(s.z_wear, Some((3, 0.1)));
        assert!(s.log.iter().any(|l| l.contains("T3 length wear +0.100 mm applied")), "{:?}", s.log);

        // idle: a new wear goes into Z zero at once
        c.handle(Command::SetToolWear { tool: 3, length: Some(-0.2), diameter: None });
        let s = c.snapshot();
        assert!(close(s.work[2] - s.machine[2], 13.31 - 30.0 + 0.2), "{:?} {:?}", s.work, s.machine);
        assert_eq!(s.z_wear, Some((3, -0.2)));
        assert!(s.log.iter().any(|l| l.contains("T3 length wear +0.100 → -0.200 mm")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("now in effect: Z zero (G54) moved -0.300 mm")), "{:?}", s.log);

        // out of range: refused, nothing changes
        c.handle(Command::SetToolWear { tool: 3, length: Some(1.5), diameter: None });
        c.handle(Command::SetToolWear { tool: 3, length: None, diameter: Some(-3.0) });
        let s = c.snapshot();
        assert_eq!((s.tools[&3].length_wear, s.tools[&3].diameter_wear), (-0.2, 0.0));
        assert_eq!(s.log.iter().filter(|l| l.contains("wear refused")).count(), 2, "{:?}", s.log);
        assert!(close(s.work[2] - s.machine[2], 13.31 - 30.0 + 0.2));

        // editing the tool keeps its wear, and so does measuring it again
        c.handle(Command::SetTool(3, Some(Tool { diameter: 6.35, description: "new".into(), ..Default::default() })));
        assert_eq!(c.snapshot().tools[&3].length_wear, -0.2);
        c.handle(Command::Probe(ProbeJob::ToolTouchOff));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert!(close(s.work[2] - s.machine[2], 13.31 - 30.0 + 0.2), "{:?} {:?}", s.work, s.machine);
        assert_eq!(s.tools[&3].length_wear, -0.2);

        // cleared
        c.handle(Command::SetToolWear { tool: 3, length: Some(0.0), diameter: None });
        let s = c.snapshot();
        assert!(close(s.work[2] - s.machine[2], 13.31 - 30.0), "{:?} {:?}", s.work, s.machine);
        assert_eq!(s.z_wear, Some((3, 0.0)));
    }

    #[test]
    fn a_wear_change_while_running_waits_for_the_next_tool_change() {
        let (mut c, clock) = guided_setup();
        c.interp.tools.insert(3, Tool { diameter: 6.0, ..Default::default() });
        // set while the change waits for the tool: the touch-off takes it
        c.handle(Command::SetToolWear { tool: 3, length: Some(0.05), diameter: None });
        c.handle(Command::CycleStart);
        run_tool_change_to(&mut c, &clock, None);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Running);
        assert!(close(s.work[2], 110.0), "same work Z: {:?}", s.work);
        assert!(close(s.machine[2], 126.69 + 0.05), "{:?}", s.machine);
        assert_eq!(s.z_wear, Some((3, 0.05)));

        // set mid-program: nothing moves now
        let z0 = c.interp.params.coord_offset(0)[2];
        c.handle(Command::SetToolWear { tool: 3, length: Some(0.02), diameter: None });
        let s = c.snapshot();
        assert!(close(c.interp.params.coord_offset(0)[2], z0));
        assert_eq!(s.z_wear, Some((3, 0.05)), "still the old wear");
        assert!(s.log.iter().any(|l| l.contains("+0.050 → +0.020 mm; it applies at the next tool change")), "{:?}", s.log);
        // the program's next M6 for the same tool, at rest, puts it in
        run_until_idle(&mut c, &clock, 30.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("T3 is already loaded")), "{:?}", s.log);
        assert!(close(c.interp.params.coord_offset(0)[2], z0 - 0.03), "{} {z0}", c.interp.params.coord_offset(0)[2]);
        assert_eq!(s.z_wear, Some((3, 0.02)));
    }

    #[test]
    fn finds_boss_centre_and_corner() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.boss_size = 60.0;
        c.handle(Command::SetConfig(Box::new(config)));
        assert_eq!(c.mode(), Mode::Idle, "probe settings don't need a reconnect");
        c.handle(Command::Mdi("G53 G0 X128 Y133".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Probe(ProbeJob::BossCentre));
        run_until_idle(&mut c, &clock, 120.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Boss centre done")), "{:?}", s.log);
        assert!(close(s.machine[0], 130.0) && close(s.machine[1], 130.0), "{:?}", s.machine);
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0));

        // Outside corner at X160 Y160, from just outside it.
        c.handle(Command::Mdi("G53 G0 X163 Y163".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Probe(ProbeJob::Corner { x_positive: false, y_positive: false }));
        run_until_idle(&mut c, &clock, 120.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("corner done")), "{:?}", s.log);
        assert!(close(s.machine[0], 159.0) && close(s.machine[1], 159.0), "{:?}", s.machine);
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0));
    }

    #[test]
    fn probe_without_contact_stops_cleanly() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.max_distance = 2.0;
        c.handle(Command::SetConfig(Box::new(config)));
        assert_eq!(c.mode(), Mode::Idle, "probe settings don't need a reconnect");
        c.handle(Command::Probe(ProbeJob::ZSurface));
        run_until_idle(&mut c, &clock, 30.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("without touching")), "{:?}", s.log);
        assert_eq!(s.mode, Mode::Idle);
    }

    #[test]
    fn homes_all_axes() {
        let (mut c, clock) = setup();
        c.handle(Command::Home(None));
        assert_eq!(c.mode(), Mode::Homing);
        run_until_idle(&mut c, &clock, 120.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?}", s.alarm);
        assert_eq!(&s.homed[..3], &[true, true, true]);
        assert!((s.machine[0] - -8.0).abs() < 1e-9);
        assert!((s.machine[2] - 8.0).abs() < 1e-9);
    }

    #[test]
    fn runs_a_program() {
        let (mut c, clock) = setup();
        let start = c.snapshot().machine;
        c.handle(Command::Load {
            name: "t.nc".into(),
            text: "G91 G1 X-10 F300\nG0 Y5\nG2 X10 Y0 I5 J0 F600\nG90\nM30".into(),
        });
        c.handle(Command::CycleStart);
        assert_eq!(c.mode(), Mode::Running);
        run_until_idle(&mut c, &clock, 30.0);
        let end = c.snapshot().machine;
        assert!((end[0] - start[0]).abs() < 1e-9);
        assert!((end[1] - (start[1] + 5.0)).abs() < 1e-9);
    }

    #[test]
    fn mdi_and_zero() {
        let (mut c, clock) = setup();
        c.handle(Command::ZeroAxis(0));
        c.handle(Command::Mdi("G0 X12.5".into()));
        run_until_idle(&mut c, &clock, 10.0);
        let s = c.snapshot();
        assert!((s.work[0] - 12.5).abs() < 1e-9);
    }

    #[test]
    fn probe_stops_on_contact() {
        let (mut c, clock) = setup();
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 120.0);
        // Simulated plate is 30 mm above the bottom of Z travel.
        c.handle(Command::Mdi("G53 G31 Z-150 F300".into()));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle);
        assert!(s.probe_active);
        assert!(s.machine[2] > -150.0);
        let tripped_at = c.interpreter().params.get(gcode::params::num::PROBE_X + 2);
        assert!((tripped_at - s.work[2]).abs() < 1e-9);
    }

    #[test]
    fn feed_hold_pauses_motion() {
        let (mut c, clock) = setup();
        c.handle(Command::Load {
            name: "t".into(),
            text: "G91 G1 X50 F1200\nM30".into(),
        });
        c.handle(Command::CycleStart);
        for _ in 0..200 {
            clock.advance(0.005);
            c.update();
        }
        c.handle(Command::FeedHold);
        for _ in 0..200 {
            clock.advance(0.005);
            c.update();
        }
        let held = c.snapshot().machine[0];
        for _ in 0..100 {
            clock.advance(0.005);
            c.update();
        }
        assert_eq!(c.snapshot().machine[0], held);
        assert_eq!(c.mode(), Mode::Running);
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 30.0);
    }

    #[test]
    fn tool_change_pauses_until_cycle_start() {
        let (mut c, clock) = setup();
        let mut config = MachineConfig::dmc2();
        config.tool_change.guided = false;
        config.tool_change_touch_off = false;
        c.handle(Command::SetConfig(Box::new(config)));
        c.handle(Command::Load {
            name: "t".into(),
            text: "T2 M6\nG91 G0 X1\nM30".into(),
        });
        c.handle(Command::CycleStart);
        for _ in 0..10 {
            clock.advance(0.005);
            c.update();
        }
        assert!(c.snapshot().paused.unwrap().contains("tool 2"));
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 10.0);
        assert_eq!(c.snapshot().tool, 2);
    }

    #[test]
    fn tool_change_touches_off_then_continues() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        config.tool_change_touch_off = true;
        config.tool_change.guided = false;
        c.handle(Command::SetConfig(Box::new(config)));
        assert_eq!(c.mode(), Mode::Idle, "probe settings don't need a reconnect");
        c.handle(Command::Load {
            name: "t".into(),
            text: "T3 M6\nG0 Z20\nM30".into(),
        });
        // the touch-off goes to the setter, in machine coordinates: not before homing
        c.handle(Command::CycleStart);
        assert_eq!(c.mode(), Mode::Idle);
        assert!(c.snapshot().log.iter().any(|l| l.contains("Home the machine first") && l.contains("a tool change (line 1)")), "{:?}", c.snapshot().log);
        // (as if homed where the simulator stands, so the machine positions below hold)
        c.homed = [true; 6];
        c.handle(Command::CycleStart);
        for _ in 0..10 {
            clock.advance(0.005);
            c.update();
        }
        assert!(c.snapshot().paused.unwrap().contains("touch it off"));
        c.handle(Command::CycleStart);
        assert_eq!(c.mode(), Mode::Probing);
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Tool touch-off done")), "{:?}", s.log);
        // Work Z20 is 20 - 13.31 above the setter top at machine Z30.
        assert!(close(s.machine[2], 30.0 + 20.0 - 13.31), "{:?}", s.machine);
    }

    fn guided_setup() -> (Controller, Arc<ManualClock>) {
        guided_setup_with(|_| {}, |t| t.move_x = true)
    }

    /// A program with a tool change, run up to the operator wait (spindle
    /// down, Z up, bed back), on a sim and tool change settings changed by
    /// `world` and `settings`.
    fn guided_setup_with(
        world: impl FnOnce(&mut Simulator),
        settings: impl FnOnce(&mut crate::config::ToolChangeSettings),
    ) -> (Controller, Arc<ManualClock>) {
        let (mut c, clock) = probing_setup_with(world);
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        config.tool_change =
            crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, centre_x: false, ..Default::default() };
        settings(&mut config.tool_change);
        c.handle(Command::SetConfig(Box::new(config)));
        // Homing the sim takes a while; the change only needs to know it's been done.
        c.homed = [true; 6];
        c.handle(Command::Mdi("G53 G0 X130 Y130 Z110".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Load {
            name: "t".into(),
            text: "S1000 M3 M8\nT3 M6\nG4 P0.1\nM5 M9\nT3 M6\nM30".into(),
        });
        c.handle(Command::CycleStart);
        // Run up to the operator wait: spindle down, lift, move over.
        for _ in 0..20_000 {
            clock.advance(0.005);
            c.update();
            if c.snapshot().tool_change.is_some_and(|t| t.stage == ToolChangeStage::Loading) {
                break;
            }
        }
        (c, clock)
    }

    /// The stick-out check: calibrated from a tool whose stick-out is known, it stops a tool change whose
    /// tool sticks out more than the tolerance off the program's, and says so.
    #[test]
    fn m0_shows_the_message_before_it() {
        let (mut c, clock) = setup();
        c.handle(Command::Load { name: "t".into(), text: "(MSG,Blow the chips out of the groove)\nM0\nM0\nM30".into() });
        c.handle(Command::CycleStart);
        for _ in 0..20 {
            clock.advance(0.005);
            c.update();
        }
        assert_eq!(c.snapshot().paused.as_deref(), Some("Program paused (M0): Blow the chips out of the groove"));
        c.handle(Command::CycleStart);
        for _ in 0..20 {
            clock.advance(0.005);
            c.update();
        }
        assert_eq!(c.snapshot().paused.as_deref(), Some("Program paused (M0)"), "the message is used once");
    }

    #[test]
    fn tool_change_checks_the_stickout() {
        let run = |nut_face: Option<f64>| {
            let (mut c, clock) = probing_setup_with(|_| {});
            let mut config = MachineConfig::dmc2();
            config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
            config.tool_change = crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, centre_x: false, empty_touch_z: nut_face, ..Default::default() };
            c.handle(Command::SetConfig(Box::new(config)));
            c.homed = [true; 6];
            c.handle(Command::Mdi("G53 G0 X130 Y130 Z110".into()));
            run_until_idle(&mut c, &clock, 5.0);
            // the header gives T3 a 24 mm stick-out
            c.handle(Command::Load { name: "t".into(), text: "(T3 6 mm end mill - D6 flat end mill, 3 flutes, flute length 18, stickout 24)\nT3 M6\nM30".into() });
            c.handle(Command::CycleStart);
            for _ in 0..80_000 {
                clock.advance(0.005);
                c.update();
                let s = c.snapshot();
                if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                    c.handle(Command::ToolChangeContinue { measure: Some(true) });
                }
                if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Mismatch) && c.routine_waiting || s.mode == Mode::Idle {
                    break;
                }
            }
            (c, clock)
        };
        // not calibrated: no check, but the measurement is kept for calibrating
        let (mut c, _) = run(None);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert_eq!(s.last_measured_tool, Some(3));
        // say T3 really sticks out 24: the setter (sim table) touched at machine Z30
        c.handle(Command::CalibrateStickout { stickout: 24.0 });
        assert!(close(c.snapshot().config.tool_change.empty_touch_z.unwrap(), 6.0), "{:?}", c.snapshot().config.tool_change.empty_touch_z);

        // calibrated as if the empty collet touched 3 mm higher: T3 measures 21, 3 off the program's 24
        let (c, _) = run(Some(9.0));
        let s = c.snapshot();
        let t = s.tool_change.clone().expect("the change waits");
        assert_eq!(t.stage, ToolChangeStage::Mismatch);
        assert!(close(t.measured_stickout.unwrap(), 21.0), "{t:?}");
        assert!(t.problem.as_ref().unwrap().contains("sticks out 21.0 mm, the program expects 24.0"), "{:?}", t.problem);
        // within the tolerance: carries on
        let (c, _) = run(Some(5.0));
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("T3 stick-out measured 25.0 mm (program expects 24.0)")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
    }

    #[test]
    fn guided_tool_change_measures_and_returns() {
        let (mut c, clock) = guided_setup();
        let s = c.snapshot();
        let t = s.tool_change.clone().expect("tool change running");
        assert_eq!((t.from, t.to, t.measure), (0, 3, true));
        assert!(close(s.machine[0], 10.0) && close(s.machine[1], 20.0) && close(s.machine[2], 120.0), "{:?}", s.machine);
        assert_eq!(s.spindle, Spindle::Off, "spindle stops for the change");
        assert!(!s.flood);

        c.handle(Command::CycleStart);
        // Back at the start before the program carries on: spindle on again, coolant off until the program's M8.
        for _ in 0..40_000 {
            clock.advance(0.005);
            c.update();
            if c.snapshot().tool_change.is_none() {
                break;
            }
        }
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Tool touched off")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Tool 3 loaded")), "{:?}", s.log);
        assert!(close(s.machine[0], 130.0) && close(s.machine[1], 130.0), "{:?}", s.machine);
        // The setter (sim table) at machine Z30 reads 13.31, so work Z110 is now machine Z126.69.
        assert!(close(s.work[2], 110.0), "{:?}", s.work);
        assert!(close(s.machine[2], 126.69), "{:?}", s.machine);
        assert_eq!(s.mode, Mode::Running);
        assert_eq!(s.spindle, Spindle::Cw);
        assert!(!s.flood, "the coolant stays off after the change");
        assert!(s.log.iter().any(|l| l.contains("Coolant stays off after the tool change")), "{:?}", s.log);

        run_until_idle(&mut c, &clock, 30.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("T3 is already loaded")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
    }

    #[test]
    fn guided_tool_change_can_skip_measuring_and_be_stopped() {
        let (mut c, clock) = guided_setup();
        c.handle(Command::ToolChangeContinue { measure: Some(false) });
        for _ in 0..40_000 {
            clock.advance(0.005);
            c.update();
            if c.snapshot().tool_change.is_none() {
                break;
            }
        }
        let s = c.snapshot();
        assert!(!s.log.iter().any(|l| l.contains("Tool touched off")), "{:?}", s.log);
        // Unmeasured, it may be longer than the last tool: it stays at the safe height.
        assert!(close(s.machine[2], c.snapshot().config.tool_change.z.max(110.0)), "{:?}", s.machine);
        assert!(s.log.iter().any(|l| l.contains("wasn't measured")), "{:?}", s.log);

        let (mut c, _clock) = guided_setup();
        c.handle(Command::Stop);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle);
        assert!(s.tool_change.is_none());
    }

    /// Run until the tool change is at `stage`, or over.
    fn run_tool_change_to(c: &mut Controller, clock: &ManualClock, stage: Option<ToolChangeStage>) {
        for _ in 0..80_000 {
            clock.advance(0.005);
            c.update();
            if c.snapshot().tool_change.map(|t| t.stage) == stage {
                return;
            }
        }
        panic!("tool change never got to {stage:?}: {:?}", c.snapshot().log);
    }

    #[test]
    fn tool_change_raises_z_then_moves_x_to_the_middle_then_the_bed_back() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.tool_change =
            crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, ..Default::default() };
        // The DMC2's X homes at -8 and travels 343 mm: the middle is X163.5.
        assert_eq!(config.change_x(), Some(163.5));
        c.handle(Command::SetConfig(Box::new(config)));
        c.homed = [true; 6];
        c.handle(Command::Mdi("G53 G0 X130 Y130 Z110".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Mdi("T2 M6".into()));
        let mut path = Vec::new();
        for _ in 0..20_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            path.push(s.machine);
            if s.tool_change.is_some_and(|t| t.stage == ToolChangeStage::Loading) {
                break;
            }
        }
        let end = *path.last().unwrap();
        assert!(close(end[0], 163.5) && close(end[1], 20.0) && close(end[2], 120.0), "{end:?}");
        // X only once Z is all the way up, and Y only once X is there.
        for p in &path {
            if !close(p[0], 130.0) {
                assert!(close(p[2], 120.0), "X moved before Z was up: {p:?}");
            }
            if !close(p[1], 130.0) {
                assert!(close(p[2], 120.0) && close(p[0], 163.5), "Y moved too early: {p:?}");
            }
        }
        // Kept inside the soft limits and on the travel side of the home switch.
        let mut short = MachineConfig::dmc2();
        short.axes[0].soft_max = 120.0;
        assert_eq!(short.change_x(), Some(120.0));
        short.tool_change.x_travel = -1000.0;
        short.axes[0].soft_max = 200.0;
        assert_eq!(short.change_x(), Some(200.0));
        short.tool_change.centre_x = false;
        short.tool_change.move_x = true;
        short.tool_change.x = -50.0;
        assert_eq!(short.change_x(), Some(-8.0), "not past the home switch");
        // With both off, X stays where it is.
        let mut config = c.snapshot().config.clone();
        config.tool_change.centre_x = false;
        assert_eq!(config.change_x(), None);
    }

    #[test]
    fn tool_change_needs_the_machine_homed() {
        let (mut c, clock) = probing_setup();
        c.handle(Command::Mdi("T2 M6".into()));
        tick(&mut c, &clock, 5);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm);
        assert!(s.alarm.as_deref().is_some_and(|a| a.contains("Home the machine")), "{:?}", s.alarm);
    }

    #[test]
    fn tool_change_puts_the_bed_at_the_setters_y_by_default() {
        // Jonas: the bed at the setter's Y (G53 Y289) leaves the spindle easy to reach.
        let mut config = MachineConfig::dmc2();
        assert_eq!(config.tool_change.y, None);
        assert_eq!(config.change_y(), 289.0);
        config.tool_change.y = Some(480.0);
        assert_eq!(config.change_y(), 480.0);
    }

    #[test]
    fn tool_change_measures_three_times_and_uses_the_median() {
        // After the first slow touch the setter reads 2 steps (0.01 mm) higher, then 2 more: the
        // three slow touches are Z30, Z30.01 and Z30.02, inside the 0.02 mm limit.
        let (mut c, clock) = guided_setup_with(|sim| sim.world.touch_shifts = [0, 2, 2].into(), |_| {});
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run_tool_change_to(&mut c, &clock, None);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Running, "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Tool touched off")), "{:?}", s.log);
        // The median, Z30.01, reads 13.31 on the setter.
        assert!((s.machine[2] - s.work[2] - (30.01 - 13.31)).abs() < 1e-6, "{:?} {:?}", s.machine, s.work);
        assert!(s.log.iter().any(|l| l.contains("Setter touches at Z 30.0000, 30.0100, 30.0200: spread 0.0200 mm, using Z30.0100")), "{:?}", s.log);
        assert!(!s.log.iter().any(|l| l.contains("outlier")), "{:?}", s.log);
    }

    #[test]
    fn tool_change_pauses_when_the_readings_disagree_and_measures_again() {
        // Each slow reading is 20 steps (0.1 mm) higher than the one before, then the setter holds still.
        let (mut c, clock) = guided_setup_with(|sim| sim.world.touch_shifts = [0, 20, 20].into(), |_| {});
        let s = c.snapshot();
        let offset_before = s.machine[2] - s.work[2];
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run_tool_change_to(&mut c, &clock, Some(ToolChangeStage::Mismatch));
        // Let it lift off the setter.
        tick(&mut c, &clock, 400);
        let s = c.snapshot();
        let t = s.tool_change.clone().unwrap();
        let problem = t.problem.expect("a reason for the pause");
        assert!(problem.contains("differ by 0.200 mm (limit 0.020 mm)"), "{problem}");
        assert!(problem.contains("setter is clean"), "{problem}");
        assert!(close(s.machine[2], 120.0), "lifted off the setter: {:?}", s.machine);
        assert!(close(s.machine[2] - s.work[2], offset_before), "work Z untouched: {:?}", s.work);
        assert!(!s.log.iter().any(|l| l.contains("Tool touched off")), "{:?}", s.log);

        // Measure again (Cycle Start works too): this time both readings agree.
        c.handle(Command::CycleStart);
        run_tool_change_to(&mut c, &clock, None);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Running, "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Measuring the tool again")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Tool touched off")), "{:?}", s.log);
        // The setter now sits 0.2 mm higher: machine Z30.2 reads 13.31.
        assert!(close(s.machine[2] - s.work[2], 30.2 - 13.31), "{:?} {:?}", s.machine, s.work);
    }

    /// Probing sim with the setter at X50 Y50 (the sim table, machine Z30)
    /// and its Table/Vise references as configured.
    fn reference_setup() -> (Controller, Arc<ManualClock>) {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        let s = &mut config.probing.setter;
        (s.x, s.y, s.travel_z) = (50.0, 50.0, 120.0);
        config.tool_change = crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, centre_x: false, ..Default::default() };
        c.handle(Command::SetConfig(Box::new(config)));
        c.homed = [true; 6];
        c.handle(Command::Mdi("G53 G0 X50 Y50 Z110".into()));
        run_until_idle(&mut c, &clock, 5.0);
        (c, clock)
    }

    #[test]
    fn set_z_on_the_table_and_the_vise() {
        let s = crate::probing::ToolSetter::default();
        assert_eq!(s.reference, "Table");
        assert!(close(s.references[0].setter_top, 63.805) && close(s.references[1].setter_top, 40.61));
        assert!(close(s.references[2].setter_top, 13.31), "HiddenScript.m1s kept");

        let (mut c, clock) = reference_setup();
        c.handle(Command::Probe(ProbeJob::SetZ(1)));
        run_until_idle(&mut c, &clock, 90.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Set Z: vise done")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Z zero set on the vise, setter top at Z40.610")), "{:?}", s.log);
        // The setter top (machine Z30) reads 40.61: Z zero is 40.61 below it.
        assert!(close(s.machine[2] - s.work[2], 30.0 - 40.61), "{:?} {:?}", s.machine, s.work);
        assert_eq!(s.config.probing.setter.reference, "Vise");

        c.handle(Command::Probe(ProbeJob::SetZ(0)));
        run_until_idle(&mut c, &clock, 90.0);
        let s = c.snapshot();
        assert!(close(s.machine[2] - s.work[2], 30.0 - 63.805), "{:?} {:?}", s.machine, s.work);
        assert_eq!(s.config.probing.setter.reference, "Table");
    }

    #[test]
    fn set_z_checks_the_readings_too() {
        let (mut c, clock) = probing_setup_with(|sim| sim.world.touch_shifts = [0, 20, 20].into());
        let mut config = MachineConfig::dmc2();
        let st = &mut config.probing.setter;
        (st.x, st.y, st.travel_z) = (50.0, 50.0, 120.0);
        c.handle(Command::SetConfig(Box::new(config)));
        c.handle(Command::Mdi("G53 G0 X50 Y50 Z110".into()));
        run_until_idle(&mut c, &clock, 5.0);
        let before = c.snapshot();
        c.handle(Command::Probe(ProbeJob::SetZ(1)));
        run_until_idle(&mut c, &clock, 90.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("differ by 0.200 mm")), "{:?}", s.log);
        assert!(close(s.machine[2] - s.work[2], before.machine[2] - before.work[2]), "Z zero unchanged");
        assert_eq!(s.config.probing.setter.reference, "Table", "reference unchanged");
    }

    #[test]
    fn a_tool_change_keeps_the_vise_reference() {
        let (mut c, clock) = reference_setup();
        c.handle(Command::Probe(ProbeJob::SetZ(1)));
        run_until_idle(&mut c, &clock, 90.0);
        c.handle(Command::Mdi("T4 M6".into()));
        run_tool_change_to(&mut c, &clock, Some(ToolChangeStage::Loading));
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run_tool_change_to(&mut c, &clock, None);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Tool 4 loaded")), "{:?}", s.log);
        assert!(close(s.machine[2] - s.work[2], 30.0 - 40.61), "{:?} {:?}", s.machine, s.work);
    }

    #[test]
    fn a_tool_change_never_returns_lower_than_it_began() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter {
            x: 50.0,
            y: 50.0,
            travel_z: 120.0,
            offset: 13.31,
            reference: String::new(),
            ..Default::default()
        };
        config.tool_change = crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, centre_x: false, ..Default::default() };
        c.handle(Command::SetConfig(Box::new(config)));
        c.homed = [true; 6];
        // A stale Z zero, 40 mm above where touching off will put it.
        c.handle(Command::Mdi("G10 L2 P1 Z56.69".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Mdi("G53 G0 X130 Y130 Z110".into()));
        run_until_idle(&mut c, &clock, 5.0);
        let start = c.snapshot().machine;
        assert!(close(start[0], 130.0) && close(start[2], 110.0), "{start:?}");
        c.handle(Command::Load { name: "t".into(), text: "T3 M6\nM30".into() });
        c.handle(Command::CycleStart);
        run_tool_change_to(&mut c, &clock, Some(ToolChangeStage::Loading));
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        // Lowest Z once back over where the change began.
        let mut lowest_back = f64::MAX;
        let mut measured = false;
        for _ in 0..80_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            measured |= s.log.iter().any(|l| l.contains("Tool touched off"));
            if measured && close(s.machine[0], 130.0) && close(s.machine[1], 130.0) {
                lowest_back = lowest_back.min(s.machine[2]);
            }
            if s.tool_change.is_none() {
                break;
            }
        }
        let s = c.snapshot();
        assert!(measured, "{:?}", s.log);
        // Back at the same work Z would be machine Z70: it stays at the safe height instead.
        assert!(close(s.machine[2], 120.0), "{:?}", s.machine);
        assert!(close(lowest_back, 120.0), "{lowest_back}");
        assert!(s.log.iter().any(|l| l.contains("Staying at the safe height")), "{:?}", s.log);
    }

    #[test]
    fn a_mismatch_can_be_cancelled() {
        let (mut c, clock) = guided_setup_with(|sim| sim.world.touch_shifts = [0, 20, 20].into(), |_| {});
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run_tool_change_to(&mut c, &clock, Some(ToolChangeStage::Mismatch));
        tick(&mut c, &clock, 400);
        c.handle(Command::Stop);
        let s = c.snapshot();
        assert!(s.tool_change.is_none());
        assert_ne!(s.mode, Mode::Running);
    }

    #[test]
    fn one_outlying_slow_touch_is_left_out_with_a_warning() {
        // The first slow touch reads Z30, then the setter reads 0.1 mm higher and holds: 30, 30.1, 30.1.
        let (mut c, clock) = guided_setup_with(|sim| sim.world.touch_shifts = [0, 20].into(), |_| {});
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run_tool_change_to(&mut c, &clock, None);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Running, "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Setter touches at Z 30.0000, 30.1000, 30.1000")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Warning: setter touch 1 of 3 (Z30.0000) is an outlier")), "{:?}", s.log);
        assert!(close(s.machine[2] - s.work[2], 30.1 - 13.31), "{:?} {:?}", s.machine, s.work);
    }

    #[test]
    fn two_slow_touches_can_still_be_set() {
        // an older machine.json, or Jonas's choice: two touches, their average, the plain check
        let (mut c, clock) = guided_setup_with(|sim| sim.world.touch_shifts = [0, 2].into(), |_| {});
        // (settings can't change mid-program; this is what a saved 2 would give)
        c.config.probing.setter.slow_touches = 2;
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run_tool_change_to(&mut c, &clock, None);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Setter touches at Z 30.0000, 30.0100:")), "{:?}", s.log);
        assert!((s.machine[2] - s.work[2] - (30.005 - 13.31)).abs() < 1e-6, "{:?} {:?}", s.machine, s.work);
    }

    #[test]
    fn a_glitch_on_the_probe_input_is_ridden_through() {
        // Noise stops the board at Z30.5, 0.5 mm above the setter (sim step 6100), once on the fast
        // touch and again on the first slow one: each time the input is off again at rest, so the
        // move carries on down.
        let (mut c, clock) = guided_setup_with(|sim| sim.world.glitches = vec![(2, 6_100), (2, 6_100)], |_| {});
        c.handle(Command::ToolChangeContinue { measure: Some(true) });
        run_tool_change_to(&mut c, &clock, None);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Running, "{:?}", s.log);
        let glitches: Vec<_> = s.log.iter().filter(|l| l.contains("Probe: glitch 1 on this move")).collect();
        assert_eq!(glitches.len(), 2, "{:?}", s.log);
        assert!(glitches[0].contains("(1 since start-up)") && glitches[1].contains("(2 since start-up)"), "{glitches:?}");
        assert!(glitches.iter().all(|g| g.contains("the board stopped at Z30.5000") && g.contains("off again at rest")), "{glitches:?}");
        assert_eq!(s.log.iter().filter(|l| l.contains("after riding through 1 glitch")).count(), 2, "{:?}", s.log);
        // the touches are where the setter is, not where the glitch was
        assert!(s.log.iter().any(|l| l.contains("Setter touches at Z 30.0000, 30.0000, 30.0000")), "{:?}", s.log);
        assert!((s.machine[2] - s.work[2] - (30.0 - 13.31)).abs() < 1e-6, "{:?} {:?}", s.machine, s.work);
    }

    #[test]
    fn a_touch_counts_only_once_the_input_has_held() {
        // with a confirm time far longer than a poll, the touch is taken after it, at the same place
        let (mut c, clock) = probing_setup();
        let mut config = c.snapshot().config.clone();
        config.probing.trip_confirm_ms = 500.0;
        c.handle(Command::SetConfig(Box::new(config)));
        c.handle(Command::Mdi("G53 G0 X130 Y130".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Mdi("G38.2 Z-200 F100".into()));
        let mut touched_at = None;
        for _ in 0..40_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            if touched_at.is_none() && s.probe_active {
                touched_at = Some(s.time);
            }
            if c.mode() == Mode::Idle || c.mode() == Mode::Alarm {
                break;
            }
        }
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
        let waited = s.time - touched_at.unwrap();
        assert!(waited >= 0.5 - 0.011, "the result waits for the confirm time: {waited}");
        // (the sim's block top, at X130 Y130)
        assert!(close(s.machine[2], 100.0), "{:?}", s.machine);
    }

    #[test]
    fn too_many_glitches_fail_the_probe() {
        // three spikes on the way down from Z103 to the block's top at Z100: at Z102, Z101.5 and
        // Z101; two are allowed
        let (mut c, clock) = probing_setup_with(|sim| sim.world.glitches = vec![(2, 20_400), (2, 20_300), (2, 20_200)]);
        let mut config = c.snapshot().config.clone();
        config.probing.max_glitches = 2;
        c.handle(Command::SetConfig(Box::new(config)));
        c.handle(Command::Mdi("G53 G0 X130 Y130".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Mdi("G38.2 Z-200 F500".into()));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm, "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("glitch 3 on this move")), "{:?}", s.log);
        assert!(s.alarm.as_deref().is_some_and(|a| a.contains("noisy probe input (3 glitches on one move)")), "{:?}", s.alarm);
        assert!(close(s.machine[2], 101.0), "stopped where the last glitch stopped it: {:?}", s.machine);
    }

    #[test]
    fn runs_cad_rust_app_output() {
        // Straight from cad-rust-app's rcnc post: G53 retracts, T1 M6, arcs, dwell, coolant.
        let (mut c, clock) = setup();
        let mut config = MachineConfig::dmc2();
        config.tool_change.guided = false;
        config.tool_change_touch_off = false;
        c.handle(Command::SetConfig(Box::new(config)));
        // Its retracts are G53 Z0: unhomed, the simulated Z would hit its stop.
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 120.0);
        assert!(c.snapshot().homed[2]);
        // Work zero somewhere inside the simulated travel (Y homes at 512, 260 mm of travel).
        c.handle(Command::Mdi("G10 L2 P1 X100 Y350 Z-50".into()));
        run_until_idle(&mut c, &clock, 1.0);
        c.handle(Command::Load {
            name: "cad".into(),
            text: include_str!("../../../examples/cad-rust-app-contour.nc").into(),
        });
        c.handle(Command::CycleStart);
        for _ in 0..200_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            if s.paused.is_some() {
                c.handle(Command::CycleStart);
            }
            if s.mode != Mode::Running {
                break;
            }
        }
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert_eq!(s.tool, 1);
    }

    #[test]
    fn reset_while_jogging_enters_estop() {
        let (mut c, clock) = setup();
        c.handle(Command::Jog {
            axis: 0,
            positive: true,
            step: None,
        });
        assert_eq!(c.mode(), Mode::Jog);
        clock.advance(0.1);
        c.update();
        c.handle(Command::EStop);
        assert_eq!(c.mode(), Mode::EStop);
        assert!(!c.snapshot().homed[0]);
        // Reset leaves E-stop once; a second (double click) does nothing more.
        c.handle(Command::Reset);
        assert_eq!(c.mode(), Mode::Idle);
        c.handle(Command::Reset);
        assert_eq!(c.mode(), Mode::Idle);
        // Connect while connected doesn't reconnect.
        c.handle(Command::Connect);
        assert_eq!(c.mode(), Mode::Idle);
    }

    #[test]
    fn continuous_jog_needs_keepalives_and_is_bounded() {
        let (mut c, clock, wire) = flaky_setup();
        c.handle(Command::Jog { axis: 0, positive: true, step: None });
        let m = wire.lock().unwrap().moves.last().unwrap().clone();
        // No further than the axis is long (500 mm of soft-limit span + 10 mm), even unhomed.
        assert!(m.steps <= 510 * 200, "{}", m.steps);
        for _ in 0..40 {
            c.handle(Command::JogAlive);
            tick(&mut c, &clock, 5);
        }
        assert_eq!(c.mode(), Mode::Jog);
        assert_eq!(wire.lock().unwrap().axis_stops, 0);
        // The UI goes quiet (lost key-up, window hung): the controller stops the jog.
        tick(&mut c, &clock, 120);
        assert!(wire.lock().unwrap().axis_stops >= 1);
        assert!(c.snapshot().log.iter().any(|l| l.contains("no longer held")));
    }

    #[test]
    fn jog_stop_is_sent_even_if_the_jog_looks_finished() {
        let (mut c, _clock, wire) = flaky_setup();
        c.handle(Command::JogStop);
        assert_eq!(wire.lock().unwrap().axis_stops, 1);
    }

    #[test]
    fn homing_seek_is_bounded() {
        let (mut c, _clock, wire) = flaky_setup();
        c.handle(Command::Home(Some(0)));
        let m = wire.lock().unwrap().moves.last().unwrap().clone();
        assert!(m.steps <= 510 * 200, "{}", m.steps);
    }

    #[test]
    fn homing_finds_the_switch_fast_then_again_slowly() {
        let (mut c, clock, wire) = flaky_setup();
        c.handle(Command::Home(Some(0)));
        run_until_idle(&mut c, &clock, 60.0);
        assert_eq!(c.mode(), Mode::Idle, "{:?}", c.snapshot().alarm);
        let moves = wire.lock().unwrap().moves.clone();
        let [seek, pulloff, latch, backoff, clear] = &moves[..] else { panic!("{moves:?}") };
        let toward = c.config.axes[0].home_positive;
        assert!(seek.positive == toward && seek.stop_on.is_some());
        assert!(pulloff.positive != toward && pulloff.stop_on.is_none());
        assert_eq!(pulloff.steps, 400, "2 mm at 200 steps/mm");
        assert!(latch.positive == toward && latch.stop_on.is_some());
        assert!((latch.velocity - seek.velocity * 0.1).abs() < 1e-9, "the second approach is slow");
        assert!(backoff.positive != toward && backoff.velocity == latch.velocity);
        assert!(clear.stop_on.is_none());
        assert!((c.snapshot().machine[0] - -8.0).abs() < 1e-9);
    }

    #[test]
    fn homing_test_reports_each_rehome_shift() {
        let (mut c, clock) = setup();
        c.handle(Command::Home(Some(0)));
        run_until_idle(&mut c, &clock, 60.0);
        // Lose 3 steps: the first re-home must see them.
        let mut p = c.status.position;
        p[0] += 3;
        c.backend.set_position(p).unwrap();
        c.status.position = p;
        c.handle(Command::HomeTest { axis: 0, cycles: 4, away: 50.0 });
        assert_eq!(c.mode(), Mode::Homing);
        run_until_idle(&mut c, &clock, 240.0);
        assert_eq!(c.mode(), Mode::Idle, "{:?}", c.snapshot().alarm);
        let t = c.snapshot().home_test.clone().unwrap();
        assert!(!t.running);
        assert_eq!(t.shifts.len(), 4);
        assert!((t.shifts[0] - 0.015).abs() < 1e-9, "{:?}", t.shifts);
        assert!(t.shifts[1..].iter().all(|d| d.abs() < 1e-9), "{:?}", t.shifts);
        assert_eq!(t.hysteresis.len(), 4);
        assert!((c.snapshot().machine[0] - -8.0).abs() < 1e-9);
        assert!(c.snapshot().log.iter().any(|l| l.contains("homing test, 4 re-homes")));
    }

    #[test]
    fn homing_test_homes_an_unhomed_axis_first() {
        let (mut c, clock) = setup();
        c.handle(Command::HomeTest { axis: 1, cycles: 2, away: 30.0 });
        run_until_idle(&mut c, &clock, 240.0);
        let t = c.snapshot().home_test.clone().unwrap();
        assert_eq!(t.shifts.len(), 2, "the first home has nothing to compare with");
        assert_eq!(t.hysteresis.len(), 3);
    }

    #[test]
    fn estop_forgets_homing() {
        let (mut c, clock) = setup();
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 120.0);
        assert!(c.snapshot().homed[0]);
        c.handle(Command::EStop);
        assert_eq!(c.snapshot().homed, [false; 6]);
    }

    #[test]
    fn stop_slows_down_before_aborting() {
        let (mut c, clock) = setup();
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 120.0);
        c.handle(Command::Mdi("G53 G0 X100".into()));
        tick(&mut c, &clock, 60);
        assert!(c.snapshot().velocity > 1000.0);
        c.handle(Command::Stop);
        assert_eq!(c.mode(), Mode::Running);
        assert!(c.snapshot().stopping);
        run_until_idle(&mut c, &clock, STOP_TIMEOUT);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l == "Stopped"), "{:?}", s.log);
        // A controlled stop keeps the homes; nothing was lost.
        assert!(s.homed[0], "{:?}", s.log);
    }

    #[test]
    fn errors_ahead_alarm_once_the_machine_is_at_rest() {
        let (mut c, clock) = setup();
        c.handle(Command::Load { name: "t".into(), text: "G91 G1 X10 F600\nG1 X10\nG1 X[SQRT[-1]]\nM30".into() });
        let x = c.snapshot().machine[0];
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 10.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm, "{:?}", s.log);
        assert!(s.alarm.as_deref().unwrap_or("").contains("line 3"), "{:?}", s.alarm);
        // The two good moves ran to the end before the alarm.
        assert!(close(s.machine[0], x + 20.0), "{} {}", s.machine[0], x);
    }

    #[test]
    fn lost_steps_raise_an_alarm() {
        let (mut c, clock) = setup();
        // Unhomed, the simulated Z hits its hard stop: the board counts fewer steps than were sent.
        c.handle(Command::Mdi("G91 G0 Z200".into()));
        run_until_idle(&mut c, &clock, 10.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm);
        assert!(s.alarm.unwrap().contains("steps off"));
    }

    #[test]
    fn tool_table_is_locked_while_running() {
        let (mut c, clock) = setup();
        c.handle(Command::Mdi("G91 G1 X20 F600".into()));
        tick(&mut c, &clock, 10);
        c.handle(Command::SetTool(1, Some(Tool { length: 5.0, ..Default::default() })));
        assert!(!c.snapshot().tools.contains_key(&1));
        run_until_idle(&mut c, &clock, 10.0);
        c.handle(Command::SetTool(1, Some(Tool { length: 5.0, ..Default::default() })));
        assert!(c.snapshot().tools.contains_key(&1));
    }

    #[test]
    fn probing_while_paused_goes_back_before_carrying_on() {
        let (mut c, clock) = probing_setup();
        c.handle(Command::Mdi("G53 G0 X130 Y130".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Load { name: "t".into(), text: "M0\nG91 G0 X1\nM30".into() });
        c.handle(Command::CycleStart);
        tick(&mut c, &clock, 5);
        assert!(c.snapshot().paused.is_some());
        let start = c.snapshot().machine;
        c.handle(Command::Probe(ProbeJob::ZSurface));
        for _ in 0..40_000 {
            clock.advance(0.005);
            c.update();
            if c.mode() == Mode::Running {
                break;
            }
        }
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("going back")), "{:?}", s.log);
        for i in 0..2 {
            assert!(close(s.machine[i], start[i]), "{:?} vs {:?}", s.machine, start);
        }
    }

    #[test]
    fn tool_change_without_return_restores_the_spindle() {
        let (mut c, clock) = guided_setup();
        let mut config = c.snapshot().config;
        config.tool_change.return_to_start = false;
        // Changing settings is refused while running; set it on the controller directly.
        c.config = config;
        if let Some(t) = &mut c.tool_change {
            t.view.return_to_start = false;
        }
        c.handle(Command::ToolChangeContinue { measure: Some(false) });
        for _ in 0..40_000 {
            clock.advance(0.005);
            c.update();
            if c.snapshot().tool_change.is_none() {
                break;
            }
        }
        let s = c.snapshot();
        assert_eq!(s.spindle, Spindle::Cw, "{:?}", s.log);
        assert!(!s.flood, "the coolant waits for the program's M8");
    }

    #[test]
    fn stop_stops_a_probe_in_a_program() {
        let (mut c, clock) = setup();
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 120.0);
        c.handle(Command::Mdi("G53 G31 Z-150 F300".into()));
        tick(&mut c, &clock, 20);
        c.handle(Command::Stop);
        tick(&mut c, &clock, 60);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle, "the board's own deceleration, not the 1.5 s timeout");
        assert!(s.homed[2], "stopped at rest, so the position is still trusted");
    }

    #[test]
    fn a_panic_while_stopping_stays_in_estop() {
        let (mut c, clock) = setup();
        c.handle(Command::Mdi("G91 G1 X100 F3000".into()));
        tick(&mut c, &clock, 100);
        c.handle(Command::Stop);
        c.recover("test");
        tick(&mut c, &clock, 400);
        assert_eq!(c.mode(), Mode::EStop);
    }

    #[test]
    fn rcnc_stops_a_probe_the_board_does_not() {
        let clock = Arc::new(ManualClock::default());
        let mut sim = Simulator::new(clock.clone());
        sim.ignore_stop_pin = true;
        let mut c = Controller::new(MachineConfig::dmc2(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 120.0);
        // The simulated plate is at machine Z -127 (8 - (33000 - 6000) / 200).
        c.handle(Command::Mdi("G53 G31 Z-150 F300".into()));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("rcnc stopped it")), "{:?}", s.log);
        assert_eq!(s.mode, Mode::Alarm, "the overrun position must not be used as a probe result");
        // A poll or two at 5 mm/s is a fraction of a millimetre; it must not run on towards Z-150.
        tick(&mut c, &clock, 100);
        let z = c.snapshot().machine[2];
        assert!(z > -127.5, "ran on to {z}");
    }

    #[test]
    fn a_normal_probe_is_not_stopped_by_rcnc() {
        let (mut c, clock) = setup();
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 120.0);
        c.handle(Command::Mdi("G53 G31 Z-150 F300".into()));
        run_until_idle(&mut c, &clock, 60.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle);
        assert!(!s.log.iter().any(|l| l.contains("rcnc stopped it")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.starts_with("Probe: touched Z between")), "{:?}", s.log);
    }

    fn run_until(c: &mut Controller, clock: &ManualClock, max_seconds: f64, what: &str, done: impl Fn(&Snapshot) -> bool) {
        let mut t = 0.0;
        while !done(&c.snapshot()) {
            clock.advance(0.005);
            c.update();
            t += 0.005;
            assert!(t < max_seconds, "never got to {what}: {:?} {:?}", c.mode(), c.snapshot().log);
        }
    }

    /// The probing sim (60 mm block X/Y 100..160, top Z100, setter plane at
    /// Z30) running `program` up to the Find stock wizard, with the probe
    /// (a point in the sim, so a 0 mm ball) loaded and measured.
    fn find_stock_setup(program: &str) -> (Controller, Arc<ManualClock>) {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        config.probing.stylus_diameter = 0.0;
        config.tool_change = crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, ..Default::default() };
        c.handle(Command::SetConfig(Box::new(config)));
        c.homed = [true; 6];
        c.handle(Command::Mdi("G53 G0 Z110\nG53 G0 X130 Y130".into()));
        run_until_idle(&mut c, &clock, 10.0);
        c.handle(Command::Load { name: "t".into(), text: program.into() });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 60.0, "loading the probe", |s| s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 120.0, "the Find stock wizard", |s| s.find_stock.is_some());
        (c, clock)
    }

    /// Tap the stylus on the block's top by jogging down onto it, back off,
    /// and jog to `x`, `y`, off the middle.
    fn locate(c: &mut Controller, clock: &ManualClock, dx: f64, dy: f64) {
        let jog = |c: &mut Controller, axis: usize, by: f64| {
            c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
            run_until(c, clock, 30.0, "the end of a jog", |s| s.mode == Mode::Probing);
        };
        jog(c, 2, -40.0);
        let s = c.snapshot();
        assert!(close(s.machine[2], 100.0), "the jog stops on the probe: {:?}", s.machine);
        assert!(s.find_stock.as_ref().unwrap().tapped);
        // Touching, it still jogs off the stock.
        jog(c, 2, 4.0);
        assert!(close(c.snapshot().machine[2], 104.0), "{:?}", c.snapshot().machine);
        jog(c, 0, dx);
        jog(c, 1, dy);
    }

    #[test]
    fn find_stock_sets_the_work_offset_and_zeroes_later_tools_on_the_top() {
        let (mut c, clock) = find_stock_setup(
            "T99 M6\n(RCNC FIND_STOCK SIZE=60,60,70 AT=0,0,0 TOL=0.5)\nG0 Z20\nT3 M6\nG0 X-10 Y5 Z2\nM30",
        );
        let s = c.snapshot();
        assert!(s.tool_measured);
        assert_eq!(s.find_stock.as_ref().unwrap().stage, FindStockStage::Locate);
        // the stylus was tapped at the probe's tool change: Find stock only waits for the jog
        assert!(s.find_stock.as_ref().unwrap().tapped);
        assert!(s.log.back().unwrap().contains("Find stock: jog the probe over the middle"), "{:?}", s.log);
        locate(&mut c, &clock, 4.0, -3.0);
        c.handle(Command::FindStockContinue);
        run_until(&mut c, &clock, 300.0, "the end of Find stock", |s| s.find_stock.is_none());
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.starts_with("Stock found: X 60.000 × Y 60.000")), "{:?}", s.log);
        assert!(close(s.machine[0], 130.0) && close(s.machine[1], 130.0), "ends over the centre: {:?}", s.machine);
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0), "{:?}", s.work);
        assert!(close(s.work[2] - s.machine[2], -100.0), "Z zero on the top: {:?} {:?}", s.work, s.machine);
        assert_eq!(s.config.probing.setter.reference, STOCK_REFERENCE);
        // The next tool is zeroed on the stock top too (the sim's tools are all the same length).
        run_until(&mut c, &clock, 120.0, "loading T3", |s| s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 120.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert!(close(s.machine[0], 120.0) && close(s.machine[1], 135.0) && close(s.machine[2], 102.0), "{:?}", s.machine);
    }

    /// XFACE=-1: only the stock's -X face is touched, and X is set from it with the job's X size.
    /// The block is 60 wide; the job says 64, so the middle is taken 32 in from the face, and the
    /// size check passes on Y alone.
    #[test]
    fn find_stock_from_one_x_face() {
        let (mut c, clock) = find_stock_setup("T99 M6\n(RCNC FIND_STOCK SIZE=64,60,70 AT=0,0,0 TOL=0.5 XFACE=-1)\nG0 Z20\nM30");
        locate(&mut c, &clock, 0.0, -3.0);
        c.handle(Command::FindStockContinue);
        run_until(&mut c, &clock, 300.0, "the end of Find stock", |s| s.find_stock.is_none());
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.starts_with("Stock found: Y 60.000 (job: 60.000), X from its -X face alone, taken as the job's 64.000 wide")), "{:?}", s.log);
        // the -X face is at machine X100: work X-32 there, so work X0 is machine X132
        assert!(close(s.machine[0], 132.0) && close(s.machine[1], 130.0), "ends over the job's centre: {:?}", s.machine);
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0), "{:?}", s.work);
        // the +X face (machine X160) was never approached
        assert!(s.log.iter().all(|l| !l.contains("more than")), "{:?}", s.log);
    }

    /// CLEAR=14: bolts stand on the stock, so once the top is found every move across it is at
    /// least 14 above the top (machine Z114), not the setting's 5.
    #[test]
    fn find_stock_crosses_the_stock_at_the_programs_clear_height() {
        for (clear, lowest) in [("", 105.0), (" CLEAR=14", 114.0)] {
            let (mut c, clock) = find_stock_setup(&format!("T99 M6\n(RCNC FIND_STOCK SIZE=60,60,70 AT=0,0,0 TOL=0.5{clear})\nG0 Z20\nM30"));
            locate(&mut c, &clock, 0.0, 0.0);
            c.handle(Command::FindStockContinue);
            let low = std::cell::Cell::new(f64::MAX);
            run_until(&mut c, &clock, 300.0, "the end of Find stock", |s| {
                // over the stock (100..160), away from the middle it was tapped at, after the top was found
                let m = s.machine;
                let off_middle = (m[0] - 130.0).abs() > 1.0 || (m[1] - 130.0).abs() > 1.0;
                if off_middle && (101.0..159.0).contains(&m[0]) && (101.0..159.0).contains(&m[1]) && s.log.iter().any(|l| l.contains("Find stock: top at machine Z")) {
                    low.set(low.get().min(m[2]));
                }
                s.find_stock.is_none()
            });
            assert!(close(low.get(), lowest), "crossed the stock at machine Z{} with '{clear}', expected Z{lowest}", low.get());
            assert!(c.snapshot().log.iter().any(|l| l.starts_with("Stock found: X 60.000 × Y 60.000")), "{:?}", c.snapshot().log);
        }
    }

    /// Find stock in a program that touches nothing (the probe jogged off the stock) holds the
    /// program instead of an alarm; Probe again starts the wizard over.
    #[test]
    fn find_stock_that_touches_nothing_holds_for_probe_again() {
        let (mut c, clock) = find_stock_setup("T99 M6\n(RCNC FIND_STOCK SIZE=60,60,70 AT=0,0,0 TOL=0.5)\nG0 Z20\nM30");
        let before = c.snapshot().work_offsets[0];
        locate(&mut c, &clock, 40.0, 0.0);
        c.handle(Command::FindStockContinue);
        run_until(&mut c, &clock, 300.0, "the hold", |s| s.probe_retry.is_some() && s.mode == Mode::Running);
        run_until(&mut c, &clock, 30.0, "the probe lifted", |s| s.velocity == 0.0);
        let s = c.snapshot();
        let r = s.probe_retry.clone().unwrap();
        assert_eq!((r.name.as_str(), r.accept.is_none()), ("Find stock", true));
        assert!(r.reason.contains("without touching"), "{}", r.reason);
        assert!(s.alarm.is_none() && s.work_offsets[0] == before);
        assert!(close(s.machine[2], 104.0), "back up where it started: {:?}", s.machine);
        // only a tolerance failure can be accepted; Cycle Start doesn't skip it either
        c.handle(Command::ProbeAccept);
        c.handle(Command::CycleStart);
        assert!(c.snapshot().probe_retry.is_some());
        c.handle(Command::ProbeAgain);
        let s = c.snapshot();
        assert!(s.probe_retry.is_none() && s.find_stock.as_ref().unwrap().stage == FindStockStage::Locate);
        let jog = |c: &mut Controller, axis: usize, by: f64| {
            c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
            run_until(c, &clock, 30.0, "the end of a jog", |s| s.mode == Mode::Probing);
        };
        jog(&mut c, 0, -40.0);
        locate(&mut c, &clock, 0.0, 0.0);
        c.handle(Command::FindStockContinue);
        run_until_idle(&mut c, &clock, 300.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert!(s.last_probe.as_ref().unwrap().starts_with("Stock found: X 60.000 × Y 60.000"), "{:?}", s.last_probe);
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0), "{:?}", s.work);
    }

    #[test]
    fn find_stock_stops_when_the_size_is_off() {
        let (mut c, clock) = find_stock_setup("T99 M6\n(RCNC FIND_STOCK SIZE=58,60,70 AT=29,30,0)\nM30");
        let before = c.snapshot().work_offsets[0];
        locate(&mut c, &clock, -2.0, 2.0);
        c.handle(Command::FindStockContinue);
        run_until(&mut c, &clock, 300.0, "the size check", |s| {
            s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Mismatch)
        });
        let s = c.snapshot();
        assert!(s.find_stock.as_ref().unwrap().problem.as_ref().unwrap().contains("X 60.000 × Y 60.000 (job: 58.000 × 60.000)"));
        assert_eq!(s.work_offsets[0], before, "nothing set");
        // It moves back over the middle, then waits.
        tick(&mut c, &clock, 400);
        c.handle(Command::Stop);
        let s = c.snapshot();
        assert!(s.find_stock.is_none());
        assert_eq!(s.mode, Mode::Idle);
    }

    #[test]
    fn find_stock_with_corner_origin_and_no_probe_loaded() {
        // Front-left corner of the top as zero.
        let (mut c, clock) = find_stock_setup("T99 M6\n(RCNC FIND_STOCK SIZE=60,60,70 AT=30,30,0)\nM30");
        locate(&mut c, &clock, 0.0, 0.0);
        c.handle(Command::FindStockContinue);
        run_until_idle(&mut c, &clock, 300.0);
        let s = c.snapshot();
        assert!(close(s.work[0], 30.0) && close(s.work[1], 30.0) && close(s.work[2] - s.machine[2], -100.0), "{:?}", s.work);

        let (mut c, clock) = probing_setup();
        c.homed = [true; 6];
        c.handle(Command::Load { name: "t".into(), text: "(RCNC FIND_STOCK SIZE=60,60,70)\nM30".into() });
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 10.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm);
        assert!(s.alarm.as_ref().unwrap().contains("load the touch probe first (T99 M6)"), "{:?}", s.alarm);
    }

    #[test]
    fn the_spindle_does_not_start_with_the_probe_loaded() {
        let (mut c, clock) = find_stock_setup("S1000 M3\nT99 M6\n(RCNC FIND_STOCK SIZE=60,60,70)\nM30");
        let s = c.snapshot();
        assert_eq!(s.spindle, Spindle::Off, "the change back doesn't restart it");
        assert!(s.log.iter().any(|l| l.contains("spindle stays off")), "{:?}", s.log);
        c.handle(Command::Stop);
        run_until_idle(&mut c, &clock, 10.0);
        c.handle(Command::Mdi("M3 S1000".into()));
        run_until_idle(&mut c, &clock, 10.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm);
        assert_eq!(s.spindle, Spindle::Off);
        assert!(s.alarm.as_ref().unwrap().contains("touch probe (T99) is in the spindle"), "{:?}", s.alarm);
    }

    /// The whole wizard as on the simulator's screen: home, load the probe,
    /// measure it, jog over a 77 × 39 block and find it.
    #[test]
    fn find_stock_on_the_homed_simulator() {
        let clock = Arc::new(ManualClock::default());
        let config = crate::sim::dmc2_sim_config();
        let mut sim = Simulator::new(clock.clone());
        sim.add_stock(&config, 77.0, 39.0, 20.0);
        let world = sim.world.clone();
        let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        assert_eq!(c.snapshot().homed[..3], [true; 3], "{:?}", c.snapshot().log);
        c.handle(Command::Load { name: "t".into(), text: "T99 M6\n(RCNC FIND_STOCK SIZE=77,39,20)\nG0 Z10\nM30".into() });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 120.0, "loading the probe", |s| s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 300.0, "the Find stock wizard", |s| s.find_stock.is_some() || s.mode == Mode::Alarm);
        assert!(c.snapshot().find_stock.is_some(), "{:?}", c.snapshot().log);
        let spu = |a: usize| config.axes[a].steps_per_unit;
        let middle = |a: usize| crate::sim::homed_position(&config, &world, a, world.travel[a] as f64 / 2.0 / spu(a));
        let top = crate::sim::homed_position(&config, &world, 2, world.block.unwrap().2 as f64 / spu(2));
        let pos = c.snapshot().machine;
        let mdi_free = |c: &mut Controller, axis: usize, to: f64| {
            let by = to - c.snapshot().machine[axis];
            c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
            run_until(c, &clock, 120.0, "the end of a jog", |s| s.mode == Mode::Probing);
        };
        // Over the block, 3 mm and 2 mm off its middle; tap the top; then 5 mm above it.
        mdi_free(&mut c, 2, pos[2].max(top + 30.0));
        mdi_free(&mut c, 0, middle(0) + 3.0);
        mdi_free(&mut c, 1, middle(1) - 2.0);
        mdi_free(&mut c, 2, top - 5.0);
        assert!(c.snapshot().find_stock.as_ref().unwrap().tapped);
        mdi_free(&mut c, 2, top + 5.0);
        c.handle(Command::FindStockContinue);
        run_until_idle(&mut c, &clock, 600.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        let found = s.log.iter().find(|l| l.starts_with("Stock found")).unwrap();
        assert!(found.contains("X 77.0") && found.contains("Y 39.0"), "{found}");
        // Ends at work X0 Y0 Z10: over the middle (to within the home switch's
        // release, which this test's idea of the middle doesn't know), 10 above the top.
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0) && close(s.work[2], 10.0), "{:?}", s.work);
        assert!((s.machine[0] - middle(0)).abs() < 2.0 && (s.machine[1] - middle(1)).abs() < 2.0, "{:?}", s.machine);
        assert!((s.machine[2] - (top + 10.0)).abs() < 2.0, "{:?} top {top}", s.machine);
    }

    /// Run a CAM job file on the homed simulator from start to M30, answering the tool changes and
    /// the Find stock wizard as the operator would: `RCNC_JOB=path RCNC_STOCK=x,y,h cargo test --release
    /// -p cnc-machine runs_a_job_file -- --ignored --nocapture`.
    /// A plate bolted to the bed: add `RCNC_ON_TABLE=10`; a side that relies on the work zero of the one
    /// before: `RCNC_G54=0,0`.
    #[test]
    #[ignore]
    fn runs_a_job_file() {
        let Ok(path) = std::env::var("RCNC_JOB") else { return };
        let stock: Vec<f64> = std::env::var("RCNC_STOCK").unwrap_or("39,77,20".into()).split(',').map(|v| v.parse().unwrap()).collect();
        let text = std::fs::read_to_string(&path).unwrap();
        let clock = Arc::new(ManualClock::default());
        let mut config = crate::sim::dmc2_sim_config();
        let mut sim = Simulator::new(clock.clone());
        // RCNC_ON_TABLE=mm: the stock is a plate bolted to the bed, which is that far below the setter's top
        // (jobs with `(RCNC Z_REFERENCE Table)`). The setter is then a pad in the front left corner, clear of
        // the plate, and the Table reference is that height. At most 14: the bed has to stay inside Z travel.
        if let Some(below) = std::env::var("RCNC_ON_TABLE").ok().and_then(|v| v.parse::<f64>().ok()) {
            let setter = [8.0, 8.0];
            config.probing.setter.x = crate::sim::homed_position(&config, &sim.world, 0, setter[0]);
            config.probing.setter.y = crate::sim::homed_position(&config, &sim.world, 1, setter[1]);
            for r in &mut config.probing.setter.references {
                if r.name == "Table" {
                    r.setter_top = below;
                }
            }
            sim.add_stock_on_table(&config, stock[0], stock[1], stock[2], below, setter, 12.0);
        } else {
            sim.add_stock(&config, stock[0], stock[1], stock[2]);
        }
        // RCNC_BORES="x,y;x,y": Ø8 bores through the block, from its middle
        if let Ok(b) = std::env::var("RCNC_BORES") {
            let (bx, by, _) = sim.world.block.unwrap();
            let spu = config.axes[0].steps_per_unit;
            for xy in b.split(';').filter(|v| !v.is_empty()) {
                let v: Vec<f64> = xy.split(',').map(|n| n.trim().parse().unwrap()).collect();
                sim.world.bores.push(([(bx[0] + bx[1]) / 2 + (v[0] * spu) as i64, (by[0] + by[1]) / 2 + (v[1] * spu) as i64], (4.0 * spu) as i64));
            }
        }
        // RCNC_STEP="x,h": a stepped top: past x (mm from the middle, toward +X) the block is only h tall
        if let Ok(st) = std::env::var("RCNC_STEP") {
            let v: Vec<f64> = st.split(',').map(|n| n.trim().parse().unwrap()).collect();
            let (bx, by, top) = sim.world.block.unwrap();
            let spu = config.axes[0].steps_per_unit;
            let xs = (bx[0] + bx[1]) / 2 + (v[0] * spu) as i64;
            let low = sim.world.probe_z + (v[1] * config.axes[2].steps_per_unit) as i64;
            sim.world.block = Some((bx, by, low));
            sim.world.blocks.push(([bx[0], xs], by, top));
        }
        let world = sim.world.clone();
        let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        let spu = |a: usize| config.axes[a].steps_per_unit;
        let middle = |a: usize| crate::sim::homed_position(&config, &world, a, world.travel[a] as f64 / 2.0 / spu(a));
        // the stock's highest top (a stepped bar's full-height part)
        let high = world.blocks.iter().map(|b| b.2).chain(world.block.map(|b| b.2)).max().unwrap();
        let top = crate::sim::homed_position(&config, &world, 2, high as f64 / spu(2));
        // RCNC_LOCATE_X: where across the stock (mm from its middle) the operator puts the probe for Find stock
        let locate_x: f64 = std::env::var("RCNC_LOCATE_X").ok().and_then(|v| v.parse().ok()).unwrap_or(2.5);
        // RCNC_LOCATE_Y: and along it
        let locate_y: f64 = std::env::var("RCNC_LOCATE_Y").ok().and_then(|v| v.parse().ok()).unwrap_or(-3.0);
        if let Some(l) = std::env::var("RCNC_AIR_CUT").ok().filter(|l| !l.is_empty()) {
            c.handle(Command::SetAirCut(Some(l.parse().unwrap())));
        }
        // RCNC_G54="x,y": the work zero an earlier program left (a second side that only corrects it with
        // Find bores), mm from the stock's middle
        if let Ok(g) = std::env::var("RCNC_G54") {
            let v: Vec<f64> = g.split(',').map(|n| n.trim().parse().unwrap()).collect();
            c.handle(Command::Mdi(format!("G10 L2 P1 X{:.4} Y{:.4}", middle(0) + v[0], middle(1) + v[1])));
            run_until_idle(&mut c, &clock, 30.0);
        }
        c.handle(Command::Load { name: path.clone(), text });
        c.handle(Command::CycleStart);
        let mut t = 0.0;
        let limit: f64 = std::env::var("RCNC_MAX_S").ok().and_then(|v| v.parse().ok()).unwrap_or(4000.0);
        let mut changes = vec![];
        let mut lowest_cut = f64::INFINITY;
        let mut lowest_work = f64::INFINITY;
        loop {
            clock.advance(0.005);
            c.update();
            t += 0.005;
            let s = c.snapshot();
            if s.mode == Mode::Alarm {
                panic!("alarm after {t:.0}s: {:?}\n{:#?}", s.alarm, s.log);
            }
            if s.mode == Mode::Running && s.spindle != Spindle::Off {
                lowest_cut = lowest_cut.min(s.machine[2] - top);
                lowest_work = lowest_work.min(s.work[2]);
            }
            if s.paused.as_deref().is_some_and(|p| p.starts_with("Program paused (M0)")) {
                println!("{} at {t:.0} s", s.paused.as_deref().unwrap_or_default());
                c.handle(Command::CycleStart);
            }
            if let Some(tc) = &s.tool_change {
                if tc.stage == ToolChangeStage::Loading && c.routine_waiting {
                    println!("T{} at {t:.0} s", tc.to);
                    changes.push(tc.to);
                    c.handle(Command::ToolChangeContinue { measure: None });
                }
            }
            if s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Locate) && c.routine_waiting && s.mode == Mode::Probing {
                // the operator: over the middle (a few mm off), tap the top, then 5 above it
                let go = |c: &mut Controller, axis: usize, to: f64| {
                    let by = to - c.snapshot().machine[axis];
                    c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
                    run_until(c, &clock, 120.0, "the end of a jog", |s| s.mode == Mode::Probing);
                };
                go(&mut c, 2, s.machine[2].max(top + 30.0));
                go(&mut c, 0, middle(0) + locate_x);
                go(&mut c, 1, middle(1) + locate_y);
                go(&mut c, 2, top - 5.0);
                go(&mut c, 2, top + 5.0);
                c.handle(Command::FindStockContinue);
            }
            if s.mode == Mode::Idle && s.log.iter().any(|l| l.contains("Program finished")) {
                break;
            }
            assert!(t < limit, "still running after {t:.0}s: {:?}", s.log);
        }
        let s = c.snapshot();
        for l in s.log.iter().filter(|l| l.contains("Stock found") || l.contains("Bores found") || l.contains("touched off") || l.starts_with("Warning")) {
            println!("{l}");
        }
        if std::env::var("RCNC_FULL_LOG").is_ok() {
            for l in s.log.iter() {
                println!("log: {l}");
            }
        }
        println!("{path}: finished after {t:.0} s simulated, tool changes {changes:?}, work offset {:?}", s.work_offsets[0]);
        println!("lowest the tool went with the spindle on: {lowest_cut:.3} mm from the stock top");
        println!("and in work coordinates: Z{lowest_work:.3}");
    }

    #[test]
    fn g64_blends_short_moves_that_g61_stops_after() {
        // a 3D finishing path: many short moves along a gentle curve
        let mut path = String::from("G90 G0 X0 Y0 Z-10\n");
        for k in 1..=400 {
            let x = k as f64 * 0.25;
            path += &format!("G1 X{x:.3} Y{:.3} F1500\n", (x / 8.0).sin() * 3.0);
        }
        let time = |mode: &str| {
            let clock = Arc::new(ManualClock::default());
            let mut c = Controller::new(crate::sim::dmc2_sim_config(), Box::new(Simulator::new(clock.clone())), clock.clone());
            c.handle(Command::Connect);
            c.handle(Command::Reset);
            c.handle(Command::Home(None));
            run_until_idle(&mut c, &clock, 600.0);
            c.handle(Command::Mdi("G53 G0 X100 Y300 Z-20\nG10 L2 P1 X100 Y300 Z-100".into()));
            run_until_idle(&mut c, &clock, 30.0);
            c.handle(Command::Load { name: "t".into(), text: format!("{mode}\n{path}M30") });
            let start = clock.now();
            c.handle(Command::CycleStart);
            run_until_idle(&mut c, &clock, 600.0);
            assert!(c.snapshot().log.iter().any(|l| l.contains("Program finished")), "{:?}", c.snapshot().log);
            clock.now() - start
        };
        let (blended, stopping) = (time("G64"), time("G61"));
        // about 105 mm at 25 mm/s is 4.2 s, plus the rapid to the start; stopping dead 400 times takes far longer
        assert!(blended < 6.0, "G64: {blended} s");
        assert!(stopping > 1.5 * blended, "G61 {stopping} s, G64 {blended} s");
    }

    #[test]
    fn air_cut_runs_the_program_higher_but_not_g53_tops() {
        let clock = Arc::new(ManualClock::default());
        let mut c = Controller::new(crate::sim::dmc2_sim_config(), Box::new(Simulator::new(clock.clone())), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        c.handle(Command::Mdi("G53 G0 X100 Y300 Z-20\nG10 L2 P1 X100 Y300 Z-100".into()));
        run_until_idle(&mut c, &clock, 30.0);
        c.handle(Command::SetAirCut(Some(25.0)));
        assert_eq!(c.snapshot().air_cut, Some(25.0), "{:?} {:?}", c.mode(), c.snapshot().log);
        c.handle(Command::Load { name: "t".into(), text: "G0 X0 Y0 Z5\nG1 Z-3 F300\nG2 X10 Y0 I5 J0 F300\nG91 G1 Z-1\nG90 G53 G0 Z0\nM30".into() });
        c.handle(Command::CycleStart);
        let mut lowest = f64::INFINITY;
        for _ in 0..40_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            lowest = lowest.min(s.machine[2]);
            if s.mode == Mode::Idle {
                break;
            }
        }
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        // Work Z-4 (after the incremental move) is machine -104; 25 higher, -79.
        assert!(close(lowest, -79.0), "{lowest}");
        // The machine-coordinate retract to Z0 goes no higher than just under the home switch (Z8).
        assert!(close(s.machine[2], 7.5), "{:?}", s.machine);
        c.handle(Command::SetAirCut(None));
        assert_eq!(c.snapshot().air_cut, None);
    }

    #[test]
    fn reads_the_tools_a_program_lists() {
        let text = "(Op1 top - made by rCAD)\n(work zero: stock top, centre)\n\
            (T99 YIDOFENG 3D touch probe - touch probe, D2 stylus ball, flute length 20, stickout 40)\n\
            (T24 3 FLUTE DLC 1/4 - D6.35 flat end mill, 3 flutes, flute length 19.05, stickout 24)\n\
            (T1 ALUMINUM chamfer 90 - D6.35 90deg chamfer mill)\n(estimated time 3:13)\nG21\n(T5 later - D3)\nM30";
        let t = header_tools(text);
        assert_eq!(t.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![99, 24, 1]);
        assert_eq!((t[1].1.diameter, t[1].1.flute_length, t[1].1.stickout, t[1].1.flutes), (6.35, 19.05, 24.0, 3));
        assert_eq!(t[1].1.description, "3 FLUTE DLC 1/4 - D6.35 flat end mill, 3 flutes");
        assert_eq!((t[2].1.diameter, t[2].1.stickout), (6.35, 0.0));

        // a fresh tool table gets them; an existing tool keeps its measured length
        let (mut c, _clock) = setup();
        c.handle(Command::SetTool(24, Some(Tool { length: 41.5, diameter: 6.0, description: "old".into(), ..Default::default() })));
        c.handle(Command::Load { name: "op1.nc".into(), text: text.into() });
        let s = c.snapshot();
        assert_eq!(s.tools[&99].shape(), gcode::ToolKind::Probe);
        assert_eq!(s.tools[&1].shape(), gcode::ToolKind::Chamfer);
        assert_eq!((s.tools[&24].length, s.tools[&24].diameter, s.tools[&24].kind), (41.5, 6.35, gcode::ToolKind::Flat));
        assert!(!s.tools.contains_key(&5));
        assert!(s.log.iter().any(|l| l == "Tool table: added T99, T1 from the program"), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("updated T24")), "{:?}", s.log);
    }

    /// Op 2 of the test part: find the stock roughly, then the two locating
    /// bores op 1 left, and set X/Y from them; a part turned too far stops.
    #[test]
    fn finds_two_bores_and_sets_x_y_from_them() {
        let run = |turn_deg: f64| {
            let clock = Arc::new(ManualClock::default());
            let config = crate::sim::dmc2_sim_config();
            let mut sim = Simulator::new(clock.clone());
            sim.add_stock(&config, 39.0, 77.0, 20.0);
            // the bores at (-10, -28) and (11, 22) from the block's middle, the part turned `turn_deg`
            let (bx, by, _) = sim.world.block.unwrap();
            let mid = [(bx[0] + bx[1]) / 2, (by[0] + by[1]) / 2];
            let spu = config.axes[0].steps_per_unit;
            let (sn, cs) = turn_deg.to_radians().sin_cos();
            for (x, y) in [(-10.0, -28.0), (11.0, 22.0)] {
                let (rx, ry) = (x * cs - y * sn, x * sn + y * cs);
                sim.world.bores.push(([mid[0] + (rx * spu) as i64, mid[1] + (ry * spu) as i64], (4.0 * spu) as i64));
            }
            let world = sim.world.clone();
            let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
            c.handle(Command::Connect);
            c.handle(Command::Reset);
            c.handle(Command::Home(None));
            run_until_idle(&mut c, &clock, 600.0);
            c.handle(Command::Load {
                name: "t".into(),
                text: "T99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 TOL=1)\n(RCNC FIND_BORES A=-10,-28 B=11,22 D=8 TOP=0 DEPTH=3 TOL=0.1 ROT=0.2)\nG0 X0 Y0 Z10\nG0 X11 Y22\nM0\nM30".into(),
            });
            c.handle(Command::CycleStart);
            let spu2 = |a: usize| config.axes[a].steps_per_unit;
            let middle = |a: usize| crate::sim::homed_position(&config, &world, a, world.travel[a] as f64 / 2.0 / spu2(a));
            let top = crate::sim::homed_position(&config, &world, 2, world.block.unwrap().2 as f64 / spu2(2));
            for _ in 0..400_000 {
                clock.advance(0.005);
                c.update();
                let s = c.snapshot();
                if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                    c.handle(Command::ToolChangeContinue { measure: None });
                }
                if s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Locate) && c.routine_waiting && s.mode == Mode::Probing {
                    let go = |c: &mut Controller, axis: usize, to: f64| {
                        let by = to - c.snapshot().machine[axis];
                        c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
                        run_until(c, &clock, 120.0, "the end of a jog", |s| s.mode == Mode::Probing);
                    };
                    go(&mut c, 2, s.machine[2].max(top + 30.0));
                    go(&mut c, 0, middle(0) + 2.0);
                    go(&mut c, 1, middle(1) + 1.0);
                    go(&mut c, 2, top - 5.0);
                    go(&mut c, 2, top + 5.0);
                    c.handle(Command::FindStockContinue);
                }
                // stop at the M0 over bore B, with the work rotation still in force
                if s.paused.as_deref().is_some_and(|p| p.starts_with("Program paused (M0)")) && c.status.idle {
                    break;
                }
                if matches!(s.mode, Mode::Idle | Mode::Alarm) && s.tool_change.is_none() && s.find_stock.is_none() || s.probe_retry.is_some() && c.status.idle {
                    break;
                }
            }
            (c, world, clock)
        };
        let config = crate::sim::dmc2_sim_config();
        let (c, _, _) = run(0.0);
        let s = c.snapshot();
        let found = s.log.iter().find(|l| l.starts_with("Bores found")).unwrap();
        assert!(found.contains("Ø8.000 and Ø8.000") && found.contains("(should be 54.231)") && found.contains("turned 0.000°"), "{found}");
        assert!(close(s.work[0], 11.0) && close(s.work[1], 22.0) && s.rotation == 0.0, "{:?}", s.work);

        // turned 0.1° and 0.19° (inside ROT=0.2): the program's X/Y turn with the part, so the move to bore B's
        // work position lands on the bore itself: it moves on the machine exactly as far as the bore did, from
        // where it was with the part square
        let spu = |a: usize| config.axes[a].steps_per_unit;
        let bore_b = |world: &crate::sim::SimWorld| -> [f64; 2] { std::array::from_fn(|a| crate::sim::homed_position(&config, world, a, world.bores[1].0[a] as f64 / spu(a))) };
        let (square, world0, _) = run(0.0);
        let (m0, b0) = (square.snapshot().machine, bore_b(&world0));
        for turn in [0.1, 0.19] {
            let (mut c, world, clock) = run(turn);
            let s = c.snapshot();
            let found = s.log.iter().find(|l| l.starts_with("Bores found")).unwrap();
            assert!(found.contains("rotation applied"), "{found}");
            assert!((s.rotation - turn).abs() < 0.01, "{} {turn}", s.rotation);
            let b = bore_b(&world);
            for a in 0..2 {
                let (moved, bore_moved) = (s.machine[a] - m0[a], b[a] - b0[a]);
                // within 0.005 mm: the simulator's whole steps (0.005 mm) put the bores and the tool on a grid
                assert!((moved - bore_moved).abs() <= 0.005 + 1e-6, "turned {turn}°: axis {a} moved {moved}, the bore {bore_moved}");
            }
            assert!(close(s.work[0], 11.0) && close(s.work[1], 22.0), "{:?}", s.work);
            // it is saved with the work offset: the program's end keeps it, and so do a Stop and another program
            c.handle(Command::CycleStart);
            run_until(&mut c, &clock, 30.0, "the end", |s| s.mode == Mode::Idle);
            let kept = c.snapshot().rotation;
            assert!((kept - turn).abs() < 0.01, "{kept} {turn}");
            assert_eq!(c.interpreter().params.persistent().get(&5230), Some(&kept), "saved with G54");
            c.handle(Command::Stop);
            c.handle(Command::Load { name: "next.nc".into(), text: "G4 P0.1\nM30".into() });
            assert_eq!(c.snapshot().rotation, kept);
            // the next program says so when it starts
            c.handle(Command::CycleStart);
            run_until(&mut c, &clock, 30.0, "the next program's end", |s| s.mode == Mode::Idle);
            let s = c.snapshot();
            assert!(s.log.iter().any(|l| l.starts_with("G54 is turned")), "{:?}", s.log);
            assert_eq!(s.rotation, kept);
            // editing G54's Z keeps it; setting X or Y drops it, and says so
            let mut o = s.work_offsets[0];
            o[2] -= 1.0;
            c.handle(Command::SetWorkOffset { system: 0, offset: o });
            assert_eq!(c.snapshot().rotation, kept);
            o[0] += 1.0;
            c.handle(Command::SetWorkOffset { system: 0, offset: o });
            let s = c.snapshot();
            assert_eq!(s.rotation, 0.0);
            assert!(s.log.iter().any(|l| l.starts_with("Work rotation cleared (G54 was turned")), "{:?}", s.log);
            // typed in by hand, cleared by the button's command, and dropped when X is zeroed
            c.handle(Command::Mdi("G10 L2 P1 R0.07".into()));
            run_until(&mut c, &clock, 10.0, "the MDI line", |s| s.mode == Mode::Idle && s.rotation == 0.07);
            c.handle(Command::ClearRotation);
            assert_eq!(c.snapshot().rotation, 0.0);
            c.handle(Command::Mdi("G10 L2 P1 R0.07".into()));
            run_until(&mut c, &clock, 10.0, "the MDI line", |s| s.mode == Mode::Idle && s.rotation == 0.07);
            c.handle(Command::ZeroAxis(0));
            assert_eq!(c.snapshot().rotation, 0.0);
        }

        // turned 0.5°: more than 0.2° off square, it holds for Probe again with nothing set
        let (c, _, _) = run(0.5);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Running);
        let r = s.probe_retry.unwrap();
        assert!(r.reason.contains("off square") && r.reason.contains("square the part in the vise and Probe again"), "{}", r.reason);
        let off = r.accept.unwrap();
        assert!(off.contains("turned 0.502°, 0.302° over the 0.200° allowed"), "{off}");
    }

    /// A chip in a locating bore: Find bores fails its check, lifts the probe and holds the program
    /// with nothing set. Probe again (the chip knocked off) carries on with the right offsets; Stop
    /// leaves the offsets as they were; Accept anyway sets what it measured.
    #[test]
    fn a_failed_find_bores_holds_for_probe_again() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Answer {
            Again,
            Stop,
            Accept,
        }
        let run = |answer: Answer| {
            let clock = Arc::new(ManualClock::default());
            let config = crate::sim::dmc2_sim_config();
            let mut sim = Simulator::new(clock.clone());
            sim.add_stock(&config, 39.0, 77.0, 20.0);
            let (bx, by, top_steps) = sim.world.block.unwrap();
            let mid = [(bx[0] + bx[1]) / 2, (by[0] + by[1]) / 2];
            let spu = config.axes[0].steps_per_unit;
            let st = |mm: f64| (mm * spu) as i64;
            for (x, y) in [(-10.0, -28.0), (11.0, 22.0)] {
                sim.world.bores.push(([mid[0] + st(x), mid[1] + st(y)], st(4.0)));
            }
            // a 0.6 mm chip on the +X wall of the first bore, gone after the two touches on it
            let c = [mid[0] + st(-10.0), mid[1] + st(-28.0)];
            sim.world.chips.push((([c[0] + st(3.4), c[0] + st(5.0)], [c[1] - st(1.0), c[1] + st(1.0)], top_steps), 2));
            let world = sim.world.clone();
            let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
            c.handle(Command::Connect);
            c.handle(Command::Reset);
            c.handle(Command::Home(None));
            run_until_idle(&mut c, &clock, 600.0);
            c.handle(Command::Load {
                name: "t".into(),
                text: "T99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 TOL=1)\n(RCNC FIND_BORES A=-10,-28 B=11,22 D=8 TOP=0 DEPTH=3 TOL=0.1 ROT=0.2)\nG0 X0 Y0 Z10\nM30".into(),
            });
            c.handle(Command::CycleStart);
            let spu2 = |a: usize| config.axes[a].steps_per_unit;
            let middle = |a: usize| crate::sim::homed_position(&config, &world, a, world.travel[a] as f64 / 2.0 / spu2(a));
            let top = crate::sim::homed_position(&config, &world, 2, world.block.unwrap().2 as f64 / spu2(2));
            let (mut before, mut held) = (None, None);
            for _ in 0..400_000 {
                clock.advance(0.005);
                c.update();
                let s = c.snapshot();
                if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                    c.handle(Command::ToolChangeContinue { measure: None });
                }
                if s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Locate) && c.routine_waiting && s.mode == Mode::Probing {
                    let go = |c: &mut Controller, axis: usize, to: f64| {
                        let by = to - c.snapshot().machine[axis];
                        c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
                        run_until(c, &clock, 120.0, "the end of a jog", |s| s.mode == Mode::Probing);
                    };
                    go(&mut c, 2, s.machine[2].max(top + 30.0));
                    go(&mut c, 0, middle(0) + 2.0);
                    go(&mut c, 1, middle(1) + 1.0);
                    go(&mut c, 2, top - 5.0);
                    go(&mut c, 2, top + 5.0);
                    c.handle(Command::FindStockContinue);
                }
                if c.auto_probe && before.is_none() {
                    before = Some(s.work_offsets[0]);
                }
                if let (Some(r), true, None) = (&s.probe_retry, s.mode == Mode::Running && s.velocity == 0.0 && c.status.idle, &held) {
                    held = Some((r.clone(), s.clone()));
                    match answer {
                        Answer::Again => c.handle(Command::ProbeAgain),
                        Answer::Stop => c.handle(Command::Stop),
                        Answer::Accept => c.handle(Command::ProbeAccept),
                    }
                }
                if matches!(s.mode, Mode::Idle | Mode::Alarm) && s.tool_change.is_none() && s.find_stock.is_none() {
                    break;
                }
            }
            let (r, at) = held.expect("held for Probe again");
            (c, r, at, before.unwrap(), top)
        };

        let (c, r, at, before, top) = run(Answer::Again);
        assert_eq!(r.name, "Find bores");
        assert!(r.reason.contains("One bore reads small") && r.reason.contains("clean the bores and Probe again"), "{}", r.reason);
        assert!(r.accept.is_some(), "a tolerance failure can be accepted");
        // held: nothing set, the probe lifted back out of the bores, the program at its line
        assert_eq!(at.work_offsets[0], before);
        assert!(at.machine[2] > top, "{} {top}", at.machine[2]);
        assert_eq!(at.line, Some(2));
        assert!(at.alarm.is_none() && at.last_probe.as_ref().unwrap().starts_with("Find bores failed"), "{:?}", at.last_probe);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?} {:?}", s.alarm, s.log);
        assert!(s.last_probe.as_ref().unwrap().starts_with("Bores found: bores Ø8.000 and Ø8.000"), "{:?}", s.last_probe);
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0), "{:?}", s.work);
        assert!(s.probe_retry.is_none());

        let (c, _, _, before, _) = run(Answer::Stop);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle);
        assert!(s.alarm.is_none() && s.probe_retry.is_none());
        assert_eq!(s.work_offsets[0], before, "Stop leaves the offsets as they were");
        assert!(!s.log.iter().any(|l| l.contains("Program finished") || l.starts_with("Bores found")), "{:?}", s.log);

        let (c, _, _, before, _) = run(Answer::Accept);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert!(s.last_probe.as_ref().unwrap().contains("accepted outside the tolerance"), "{:?}", s.last_probe);
        // the chip pushed the first bore's middle 0.3 mm to -X: the accepted middle is 0.15 off
        assert!((s.work_offsets[0][0] - before[0] + 0.15).abs() < 0.03, "{:?} {before:?}", s.work_offsets[0]);
    }

    #[test]
    fn find_stock_can_keep_z_from_the_vise_reference() {
        // Z0 on the vise: the probe is measured against it, Find stock only sets X/Y
        // and checks the top. The sim's setter is the table at Z30 and the block top
        // is Z100, so with the vise reference (setter top 40.61 above Z0) the top reads 110.61.
        let (mut c, clock) = find_stock_setup(
            "(RCNC Z_REFERENCE vise)\nT99 M6\n(RCNC FIND_STOCK SIZE=60,60,70 AT=0,0,110 KEEPZ=1)\nM30",
        );
        let z_before = c.snapshot().work_offsets[0][2];
        assert_eq!(c.snapshot().config.probing.setter.reference, "Vise");
        locate(&mut c, &clock, 1.0, -1.0);
        c.handle(Command::FindStockContinue);
        run_until_idle(&mut c, &clock, 300.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert_eq!(s.work_offsets[0][2], z_before, "Z kept");
        assert!(close(s.work[0], 0.0) && close(s.work[1], 0.0), "{:?}", s.work);
        let found = s.log.iter().find(|l| l.starts_with("Stock found")).unwrap();
        assert!(found.contains("Warning: the top is at Z110.610, 0.610 mm from the Z110"), "{found}");
        assert_eq!(s.config.probing.setter.reference, "Vise");
    }

    /// A probe loaded and measured over the sim's block (X/Y 100..160, top Z100)
    /// with a 2 mm stylus, the setter at Z30 and the Vise reference at -70
    /// (where the setter's top really is above the block top).
    fn probe_cal_setup(world: impl FnOnce(&mut Simulator)) -> (Controller, Arc<ManualClock>) {
        let (mut c, clock) = probing_setup_with(world);
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        config.probing.stylus_diameter = 2.0;
        config.tool_change = crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, ..Default::default() };
        c.handle(Command::SetConfig(Box::new(config)));
        c.homed = [true; 6];
        c.handle(Command::Mdi("G53 G0 Z110\nG53 G0 X130 Y130".into()));
        run_until_idle(&mut c, &clock, 10.0);
        c.handle(Command::Load { name: "t".into(), text: "T99 M6\nM30".into() });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 60.0, "loading the probe", |s| s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 120.0);
        c.handle(Command::Mdi("G53 G0 Z110".into()));
        run_until_idle(&mut c, &clock, 10.0);
        assert!(close(c.snapshot().machine[2], 110.0));
        (c, clock)
    }

    fn probe_cal_jog(c: &mut Controller, clock: &ManualClock, axis: usize, by: f64) {
        c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
        run_until(c, clock, 60.0, "the end of a jog", |s| s.mode == Mode::Probing);
    }

    fn probe_cal_result(c: &mut Controller, clock: &ManualClock) -> ProbeCalView {
        run_until(c, clock, 300.0, "the result", |s| s.probe_cal.as_ref().is_some_and(|p| p.stage == ProbeCalStage::Result) && s.mode == Mode::Probing);
        tick(c, clock, 400);
        c.snapshot().probe_cal.clone().unwrap()
    }

    /// The sim's probe is a point, so a Ø20 bore measured as Ø21.9 means a 1.9 mm ball.
    /// Turned half a turn the centre doesn't move (no runout). Saved, Find stock-style
    /// edges then use the 0.95 mm radius.
    #[test]
    fn calibrates_the_probe_in_an_inner_bore_and_turned() {
        let (mut c, clock) = probe_cal_setup(|sim| sim.world.bores.push(([26_000, 26_000], 2_000)));
        c.handle(Command::CalibrateProbe(ProbeCalTarget::Shape { shape: ProbeCalShape::InnerBore, size: [21.9; 2], depth: 3.0 }));
        assert_eq!(c.snapshot().probe_cal.as_ref().unwrap().stage, ProbeCalStage::Locate);
        // Continue does nothing before the stylus is tapped
        c.handle(Command::CalibrateProbeContinue);
        assert_eq!(c.snapshot().probe_cal.as_ref().unwrap().stage, ProbeCalStage::Locate);
        // tap on the block top beside the bore, then into the bore, 3 off its middle
        probe_cal_jog(&mut c, &clock, 0, -18.0);
        probe_cal_jog(&mut c, &clock, 2, -20.0);
        assert!(c.snapshot().probe_cal.as_ref().unwrap().tapped);
        probe_cal_jog(&mut c, &clock, 2, 2.0);
        probe_cal_jog(&mut c, &clock, 0, 21.0);
        probe_cal_jog(&mut c, &clock, 1, -2.0);
        probe_cal_jog(&mut c, &clock, 2, -5.0);
        c.handle(Command::CalibrateProbeContinue);
        let p = probe_cal_result(&mut c, &clock);
        let d = p.new.as_ref().unwrap().diameter;
        assert!(close(d[0], 1.9) && close(d[1], 1.9), "{p:?}");
        assert!(p.repeat.unwrap() < 0.02 && p.runout.is_none(), "{p:?}");
        assert!(close(p.centres[0][0], 130.0) && close(p.centres[0][1], 130.0), "{p:?}");
        // turn it and measure again
        c.handle(Command::CalibrateProbeTurn);
        assert_eq!(c.snapshot().probe_cal.as_ref().unwrap().stage, ProbeCalStage::Turn);
        c.handle(Command::CalibrateProbeContinue);
        let p = probe_cal_result(&mut c, &clock);
        let r = p.runout.unwrap();
        assert!(close(r[0], 0.0) && close(r[1], 0.0), "{p:?}");
        // only once round
        c.handle(Command::CalibrateProbeTurn);
        assert_eq!(c.snapshot().probe_cal.as_ref().unwrap().stage, ProbeCalStage::Result);
        c.handle(Command::CalibrateProbeContinue);
        run_until_idle(&mut c, &clock, 30.0);
        let s = c.snapshot();
        assert!(s.probe_cal.is_none());
        let cal = &s.config.probing.calibration;
        assert!(close(cal.diameter[0], 1.9) && close(cal.diameter[1], 1.9) && cal.diameter_on == "Ø21.900 inner bore", "{cal:?}");
        assert!(s.probe_runout.is_some());
        assert!((s.config.probing.ball_radius(0) - cal.diameter[0] / 2.0).abs() < 1e-12);
        assert!(s.log.iter().any(|l| l.starts_with("Probe calibrated: ball X 1.9")), "{:?}", s.log);
    }

    /// The block is 60 × 60: told it's 58.1, the ball measures 1.9. Cancel keeps what was stored.
    #[test]
    fn calibrates_the_probe_on_an_outer_rectangle_and_cancel_keeps_the_old() {
        let (mut c, clock) = probe_cal_setup(|_| {});
        c.handle(Command::CalibrateProbe(ProbeCalTarget::Shape { shape: ProbeCalShape::OuterRectangle, size: [58.1; 2], depth: 3.0 }));
        probe_cal_jog(&mut c, &clock, 2, -20.0);
        probe_cal_jog(&mut c, &clock, 2, 4.0);
        probe_cal_jog(&mut c, &clock, 1, 3.0);
        c.handle(Command::CalibrateProbeContinue);
        let p = probe_cal_result(&mut c, &clock);
        let d = p.new.as_ref().unwrap().diameter;
        assert!(close(d[0], 1.9) && close(d[1], 1.9), "{p:?}");
        assert!(close(p.centres[0][0], 130.0) && close(p.centres[0][1], 130.0), "{p:?}");
        c.handle(Command::Stop);
        run_until_idle(&mut c, &clock, 10.0);
        let s = c.snapshot();
        assert!(s.probe_cal.is_none());
        assert_eq!(s.config.probing.calibration, crate::probing::ProbeCalibration::default());
    }

    /// An outer cylinder (a Ø40 boss standing on the table) and an inner rectangle (a 30 × 20 pocket).
    #[test]
    fn calibrates_the_probe_on_an_outer_cylinder_and_an_inner_rectangle() {
        // the cylinder: a box the sim can't make round, so measure a square boss as a "cylinder"
        // off-centre in Y: the chord trick still lands the X span on the full width
        let (mut c, clock) = probe_cal_setup(|_| {});
        c.handle(Command::CalibrateProbe(ProbeCalTarget::Shape { shape: ProbeCalShape::OuterCylinder, size: [58.0; 2], depth: 3.0 }));
        probe_cal_jog(&mut c, &clock, 2, -20.0);
        probe_cal_jog(&mut c, &clock, 2, 4.0);
        c.handle(Command::CalibrateProbeContinue);
        let p = probe_cal_result(&mut c, &clock);
        assert!(close(p.new.as_ref().unwrap().diameter[0], 2.0), "{p:?}");
        assert_eq!(p.on, "Ø58.000 outer cylinder");
        c.handle(Command::Stop);
        run_until_idle(&mut c, &clock, 10.0);

        // a pocket: the sim's bores are round, so a Ø20 bore stands in for a 20 × 20 pocket
        let (mut c, clock) = probe_cal_setup(|sim| sim.world.bores.push(([26_000, 26_000], 2_000)));
        c.handle(Command::CalibrateProbe(ProbeCalTarget::Shape { shape: ProbeCalShape::InnerRectangle, size: [21.95, 21.95], depth: 3.0 }));
        probe_cal_jog(&mut c, &clock, 0, -18.0);
        probe_cal_jog(&mut c, &clock, 2, -20.0);
        probe_cal_jog(&mut c, &clock, 2, 2.0);
        probe_cal_jog(&mut c, &clock, 0, 18.0);
        probe_cal_jog(&mut c, &clock, 2, -5.0);
        c.handle(Command::CalibrateProbeContinue);
        let p = probe_cal_result(&mut c, &clock);
        assert!(close(p.new.as_ref().unwrap().diameter[1], 1.95), "{p:?}");
        assert_eq!(p.on, "21.950 × 21.950 inner rectangle");
    }

    /// The Vise reference stored 0.05 lower than the probe sees it: the probe's Z offset is +0.05,
    /// and Calibrate Z with the probe then lands on the stored value.
    #[test]
    fn calibrates_the_probe_z_offset_on_a_trusted_reference() {
        let (mut c, clock) = probe_cal_setup(|_| {});
        let mut config = c.snapshot().config.clone();
        let vise = config.probing.setter.references.iter().position(|r| r.name == "Vise").unwrap();
        config.probing.setter.references[vise].setter_top = -70.05;
        c.handle(Command::SetConfig(Box::new(config)));
        c.handle(Command::CalibrateProbe(ProbeCalTarget::ZReference(vise)));
        probe_cal_jog(&mut c, &clock, 2, -20.0);
        probe_cal_jog(&mut c, &clock, 2, 4.0);
        c.handle(Command::CalibrateProbeContinue);
        let p = probe_cal_result(&mut c, &clock);
        let n = p.new.clone().unwrap();
        assert!(close(n.z_offset, 0.05) && n.z_offset_on == "Vise" && n.diameter == [0.0; 2], "{p:?}");
        // a turn is only for shapes
        c.handle(Command::CalibrateProbeTurn);
        assert_eq!(c.snapshot().probe_cal.as_ref().unwrap().stage, ProbeCalStage::Result);
        c.handle(Command::CalibrateProbeContinue);
        run_until_idle(&mut c, &clock, 30.0);
        assert!(close(c.snapshot().config.probing.calibration.z_offset, 0.05));
        // Calibrate Z with the probe now agrees with the stored -70.05
        c.handle(Command::CalibrateZ { reference: vise, gauge: None });
        probe_cal_jog(&mut c, &clock, 2, -8.0);
        probe_cal_jog(&mut c, &clock, 2, 4.0);
        c.handle(Command::CalibrateContinue);
        run_until(&mut c, &clock, 120.0, "the result", |s| s.calibrate.as_ref().is_some_and(|k| k.stage == CalibrateStage::Result) && s.mode == Mode::Probing);
        tick(&mut c, &clock, 400);
        let k = c.snapshot().calibrate.clone().unwrap();
        assert!(close(k.new.unwrap(), -70.05), "{k:?}");
    }

    /// Two vise stations in one program: G54 zeroed on the vise, G55 on another reference. One measurement
    /// per tool sets Z in both, and a reference named for G55 after the tool was measured zeroes G55 at once.
    #[test]
    fn each_work_offset_keeps_its_z_reference_through_tool_changes() {
        let clock = Arc::new(ManualClock::default());
        let config = crate::sim::dmc2_sim_config();
        let sim = Simulator::new(clock.clone());
        let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        let top = |c: &Controller, name: &str| c.snapshot().config.probing.setter.references.iter().find(|r| r.name == name).unwrap().setter_top;
        let (vise, table) = (top(&c, "Vise"), top(&c, "Table"));
        assert!((vise - table).abs() > 1.0, "the two references differ");
        let mut zs = vec![];
        for program in ["G54\n(RCNC Z_REFERENCE Vise)\nT24 M6\nG55\n(RCNC Z_REFERENCE Table)\nG54\nM30", "G54\nT1 M6\nM30"] {
            c.handle(Command::Load { name: "t".into(), text: program.into() });
            c.handle(Command::CycleStart);
            for _ in 0..200_000 {
                clock.advance(0.005);
                c.update();
                let s = c.snapshot();
                if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                    c.handle(Command::ToolChangeContinue { measure: None });
                }
                if matches!(s.mode, Mode::Idle | Mode::Alarm) && s.tool_change.is_none() {
                    break;
                }
            }
            let s = c.snapshot();
            assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?} {:?}", s.alarm, s.log);
            zs.push((s.work_offsets[0][2], s.work_offsets[1][2]));
        }
        // after T24: G55 was zeroed on the table as soon as it was named
        assert!(close(zs[0].0 - zs[0].1, table - vise), "{zs:?}");
        // after T1 (measured with G54 active): both moved by the new tool's length and kept their references
        assert!(close(zs[1].0 - zs[1].1, table - vise), "{zs:?}");
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Tool touched off") && l.contains("(also G55)")), "{:?}", s.log);
    }

    /// The probe (and a gauge block) measure how far the setter's top is above
    /// a surface, here the sim's block top (Z100) with the setter at Z30: -70.
    #[test]
    fn calibrates_a_z_reference_with_the_probe_and_with_a_gauge_block() {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        config.probing.stylus_diameter = 0.0;
        config.tool_change = crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, ..Default::default() };
        c.handle(Command::SetConfig(Box::new(config)));
        c.homed = [true; 6];
        c.handle(Command::Mdi("G53 G0 Z110\nG53 G0 X130 Y130".into()));
        run_until_idle(&mut c, &clock, 10.0);
        c.handle(Command::Load { name: "t".into(), text: "T99 M6\nM30".into() });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 60.0, "loading the probe", |s| s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 120.0);
        let vise = c.snapshot().config.probing.setter.references.iter().position(|r| r.name == "Vise").unwrap();
        let jog = |c: &mut Controller, by: f64| {
            c.handle(Command::Jog { axis: 2, positive: by > 0.0, step: Some(by.abs()) });
            run_until(c, &clock, 30.0, "the end of a jog", |s| s.mode == Mode::Probing);
        };

        // with the probe: tap, over the block, Continue, then Save
        c.handle(Command::CalibrateZ { reference: vise, gauge: None });
        assert_eq!(c.snapshot().calibrate.as_ref().unwrap().stage, CalibrateStage::Locate);
        jog(&mut c, -40.0);
        jog(&mut c, 4.0);
        c.handle(Command::CalibrateContinue);
        run_until(&mut c, &clock, 120.0, "the result", |s| s.calibrate.as_ref().is_some_and(|k| k.stage == CalibrateStage::Result) && s.mode == Mode::Probing);
        tick(&mut c, &clock, 400);
        let k = c.snapshot().calibrate.clone().unwrap();
        assert!(close(k.new.unwrap(), -70.0) && close(k.old, 40.61), "{k:?}");
        c.handle(Command::CalibrateContinue);
        run_until_idle(&mut c, &clock, 30.0);
        let s = c.snapshot();
        assert!(s.calibrate.is_none());
        assert!(close(s.config.probing.setter.references[vise].setter_top, -70.0), "{:?}", s.config.probing.setter.references);

        // with a 10 mm gauge block on the block: the tip just on it at Z110; Stop keeps the stored value
        c.handle(Command::Mdi("G53 G0 Z111".into()));
        run_until_idle(&mut c, &clock, 10.0);
        c.handle(Command::CalibrateZ { reference: vise, gauge: Some(10.0) });
        jog(&mut c, -1.0);
        c.handle(Command::CalibrateContinue);
        run_until(&mut c, &clock, 30.0, "the result", |s| s.calibrate.as_ref().is_some_and(|k| k.stage == CalibrateStage::Result));
        assert!(close(c.snapshot().calibrate.unwrap().new.unwrap(), -70.0));
        tick(&mut c, &clock, 400);
        c.handle(Command::Stop);
        run_until_idle(&mut c, &clock, 10.0);
        assert!(c.snapshot().calibrate.is_none());
    }

    /// What Jonas hit: stopped mid-job with a short tool in, restarted, and the
    /// change to the longer probe started at G53 Z0. Going back to the same work
    /// Z put the spindle 16 mm higher, past the top of Z into the limit.
    #[test]
    fn nothing_takes_z_above_the_top_of_its_travel() {
        let clock = Arc::new(ManualClock::default());
        let config = crate::sim::dmc2_sim_config();
        let mut sim = Simulator::new(clock.clone());
        let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        let top = config.axes[2].home_position;
        assert!(close(c.snapshot().machine[2], top));
        c.handle(Command::Load {
            name: "t".into(),
            // The Z zero before the second change is 30 mm lower than the one it
            // measures: the same work Z is then 30 mm higher, as with a tool 30 mm longer.
            text: "G53 G0 Z0\nT24 M6\nG10 L2 P1 Z-221.8\nG53 G0 Z0\nT99 M6\nG53 G0 Z0\nM30".into(),
        });
        c.handle(Command::CycleStart);
        let mut highest = f64::NEG_INFINITY;
        for _ in 0..200_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            highest = highest.max(s.machine[2]);
            if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                c.handle(Command::ToolChangeContinue { measure: None });
            }
            if matches!(s.mode, Mode::Idle | Mode::Alarm) && s.tool_change.is_none() {
                break;
            }
        }
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert!(highest <= top + 0.01, "Z went to {highest}, above the top ({top})");

        // A program move above the top stops with an alarm instead of hitting the limit.
        c.handle(Command::Mdi("G53 G0 Z20".into()));
        run_until_idle(&mut c, &clock, 10.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm, "{:?}", s.log);
        assert!(s.alarm.as_ref().unwrap().contains("above the top of its travel"), "{:?}", s.alarm);
        assert!(s.machine[2] <= top + 0.01);
        // A jog up stops at the top too.
        c.handle(Command::Reset);
        c.handle(Command::Jog { axis: 2, positive: true, step: Some(30.0) });
        run_until_idle(&mut c, &clock, 30.0);
        assert!(c.snapshot().machine[2] <= top + 0.01, "{:?}", c.snapshot().machine);
    }

    /// A side depth deeper than the stylus is long: the wizard waits with the
    /// problem shown until the depth is one the stylus can reach.
    #[test]
    fn find_stock_waits_for_a_depth_the_stylus_can_reach() {
        let clock = Arc::new(ManualClock::default());
        let config = crate::sim::dmc2_sim_config();
        let mut sim = Simulator::new(clock.clone());
        sim.add_stock(&config, 39.0, 77.0, 20.0);
        let mut c = Controller::new(config, Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        c.handle(Command::Load {
            name: "t".into(),
            text: "(T99 probe - touch probe, D2 stylus ball, flute length 12, stickout 40)\n(RCNC Z_REFERENCE Vise)\nT99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 AT=0,0,20 DEPTH=20 KEEPZ=1)\nM30".into(),
        });
        c.handle(Command::CycleStart);
        for _ in 0..200_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                c.handle(Command::ToolChangeContinue { measure: None });
            }
            if s.find_stock.is_some() && c.routine_waiting || s.mode == Mode::Alarm {
                break;
            }
        }
        // the wizard waits with the problem shown, and won't go on until the depth fits the stylus
        let s = c.snapshot();
        let f = s.find_stock.clone().expect("the wizard is up");
        assert_eq!(f.depth, 20.0);
        let p = f.problem.clone().unwrap_or_default();
        assert!(p.contains("20.000 mm below the top") && p.contains("stylus (T99) is only 12.000 mm long"), "{p}");
        c.handle(Command::FindStockSettings { depth: 12.5, tolerance: 2.0 });
        assert!(c.snapshot().find_stock.unwrap().problem.is_some(), "12.5 is past the 12 mm stylus (the simulator's ball is a point)");
        c.handle(Command::FindStockSettings { depth: 10.0, tolerance: 2.0 });
        let f = c.snapshot().find_stock.unwrap();
        assert_eq!((f.depth, f.request.depth, f.tolerance, f.problem), (10.0, Some(10.0), 2.0, None));
        assert_eq!(c.snapshot().mode, Mode::Probing);
    }

    /// Runs `program` on a 39 x 77 x 20 block whose -X face sits 0.5 mm off a
    /// fixed jaw on its left; returns the snapshot at the end.
    fn find_stock_beside_a_jaw(program: &str) -> Snapshot {
        let clock = Arc::new(ManualClock::default());
        let config = crate::sim::dmc2_sim_config();
        let mut sim = Simulator::new(clock.clone());
        sim.add_stock(&config, 39.0, 77.0, 20.0);
        let (bx, by, _) = sim.world.block.unwrap();
        let spu = config.axes[0].steps_per_unit;
        let mm = |v: f64| (v * spu) as i64;
        // jaw: 12.7 thick, 95.5 long, 4.7 above the parallels, its face 0.5 mm left of the stock
        let face = bx[0] - mm(0.5);
        let mid_y = (by[0] + by[1]) / 2;
        sim.world.blocks.push(([face - mm(12.7), face], [mid_y - mm(47.75), mid_y + mm(47.75)], sim.world.probe_z + (4.7 * config.axes[2].steps_per_unit) as i64));
        let world = sim.world.clone();
        let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        c.handle(Command::Load {
            name: "t".into(),
            text: program.into(),
        });
        c.handle(Command::CycleStart);
        let spu2 = |a: usize| config.axes[a].steps_per_unit;
        let middle = |a: usize| crate::sim::homed_position(&config, &world, a, world.travel[a] as f64 / 2.0 / spu2(a));
        let top = crate::sim::homed_position(&config, &world, 2, world.block.unwrap().2 as f64 / spu2(2));
        for _ in 0..400_000 {
            clock.advance(0.005);
            c.update();
            let s = c.snapshot();
            if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                c.handle(Command::ToolChangeContinue { measure: None });
            }
            if s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Locate) && c.routine_waiting && s.mode == Mode::Probing {
                let go = |c: &mut Controller, axis: usize, to: f64| {
                    let by = to - c.snapshot().machine[axis];
                    c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
                    run_until(c, &clock, 120.0, "the end of a jog", |s| s.mode == Mode::Probing);
                };
                go(&mut c, 2, s.machine[2].max(top + 30.0));
                go(&mut c, 0, middle(0));
                go(&mut c, 1, middle(1));
                go(&mut c, 2, top - 5.0);
                go(&mut c, 2, top + 5.0);
                c.handle(Command::FindStockContinue);
            }
            if matches!(s.mode, Mode::Idle | Mode::Alarm) && s.tool_change.is_none() && s.find_stock.is_none() {
                break;
            }
        }
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?} {:?}", s.alarm, s.log);
        s
    }

    /// X from the fixed jaw on the left: the raw stock's -X face sits 0.5 mm off
    /// it (not square), so the jaw, not the stock, gives the X it is clamped at.
    #[test]
    fn find_stock_takes_x_from_the_fixed_jaw() {
        let s = find_stock_beside_a_jaw("(RCNC Z_REFERENCE Vise)\nT99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 AT=0,0,20 KEEPZ=1 JAWX=-1 JAWZ=2.5)\nM30");
        let jaw = s.log.iter().find(|l| l.starts_with("Fixed jaw")).unwrap();
        assert!(jaw.contains("the stock's own face was 0.500 mm from it"), "{jaw}");
        // the jaw's face reads X-19.5: the stock's middle is 0.5 mm further right than its own faces say
        let jaw_machine: f64 = jaw["Fixed jaw at machine X".len()..].split(':').next().unwrap().parse().unwrap();
        assert!(close(jaw_machine - s.work_offsets[0][0], -19.5), "jaw at work X{}", jaw_machine - s.work_offsets[0][0]);
        // and that is 0.5 mm left of where the stock's own -X face was found
        let stock = s.log.iter().find(|l| l.starts_with("Stock found")).unwrap();
        let centre: f64 = stock[stock.find("centre machine X").unwrap() + 16..].split(' ').next().unwrap().parse().unwrap();
        assert!(close(centre - 19.5 - jaw_machine, 0.5), "{stock} / {jaw}");
    }

    /// JAWAT: the face against the jaw is a wall machined inside the wider block
    /// the sides are touched on (a part flipped onto its finished walls): work X
    /// comes from the jaw and that face's place, not from the block's width.
    #[test]
    fn find_stock_jaw_at_a_machined_wall() {
        let s = find_stock_beside_a_jaw("(RCNC Z_REFERENCE Vise)\nT99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 AT=0,0,20 KEEPZ=1 JAWX=-1 JAWZ=2.5 JAWAT=-16.6)\nM30");
        let jaw = s.log.iter().find(|l| l.starts_with("Fixed jaw")).unwrap();
        assert!(jaw.contains("the stock's face against it is X-16.6"), "{jaw}");
        let jaw_machine: f64 = jaw["Fixed jaw at machine X".len()..].split(':').next().unwrap().parse().unwrap();
        assert!(close(jaw_machine - s.work_offsets[0][0], -16.6), "jaw at work X{}", jaw_machine - s.work_offsets[0][0]);
    }

    /// The homed simulator with the vise's centre block (33.3 between its faces, 144.5 long,
    /// its top 12 above the table) and (`stock`) a 39 × 77 × 20 stock in the right station, its
    /// -X face `gap` mm off the block's +X face; the block leans `lean` (X steps per Y step).
    /// Returns the controller with the probe loaded and measured, and the block's +X face,
    /// middle Y and top in machine coordinates (to within the home switch's release).
    fn vise_setup(config: &MachineConfig, stock: bool, gap: f64, lean: f64) -> (Controller, Arc<ManualClock>, [f64; 3]) {
        let clock = Arc::new(ManualClock::default());
        let config = config.clone();
        let mut sim = Simulator::new(clock.clone());
        sim.add_stock(&config, 39.0, 77.0, 20.0);
        let (bx, by, _) = sim.world.block.unwrap();
        let spu = config.axes[0].steps_per_unit;
        let mm = |v: f64| (v * spu) as i64;
        let face = bx[0] - mm(gap);
        let mid_y = (by[0] + by[1]) / 2;
        let top = sim.world.probe_z + (12.0 * config.axes[2].steps_per_unit) as i64;
        // the centre block as in vise.step: two 12.7 insert bars 33.27 apart over their outer
        // faces, 95.5 long, standing 4.13 above the web between them and the 1.9 ledges
        // outside them; past the bars' ends the block steps down to 9.97 below their top
        let zmm = |v: f64| (v * config.axes[2].steps_per_unit) as i64;
        let (half, end) = (mm(95.5 / 2.0), mm(72.26));
        let (left, ledge) = (face - mm(33.27), mm(1.9));
        let jaws = [mid_y - half, mid_y + half];
        sim.world.blocks.push(([left, left + mm(12.7)], jaws, top));
        sim.world.blocks.push(([face - mm(12.7), face], jaws, top));
        sim.world.blocks.push(([left - ledge, face + ledge], jaws, top - zmm(4.13)));
        sim.world.blocks.push(([left - ledge, face + ledge], [mid_y - end, mid_y + end], top - zmm(9.97)));
        sim.world.lean = lean;
        sim.world.lean_about = mid_y;
        if !stock {
            sim.world.block = None;
        }
        let world = sim.world.clone();
        let mut c = Controller::new(config.clone(), Box::new(sim), clock.clone());
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::Home(None));
        run_until_idle(&mut c, &clock, 600.0);
        c.handle(Command::Load { name: "t".into(), text: "T99 M6\nM30".into() });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 120.0, "loading the probe", |s| s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        c.handle(Command::ToolChangeContinue { measure: None });
        run_until_idle(&mut c, &clock, 300.0);
        assert!(c.snapshot().tool_measured, "{:?}", c.snapshot().log);
        let at = |axis: usize, steps: i64| crate::sim::homed_position(&config, &world, axis, steps as f64 / config.axes[axis].steps_per_unit);
        let truth = [at(0, face), at(1, mid_y), at(2, top)];
        (c, clock, truth)
    }

    /// Jog (stopping on the probe) to machine `to` on `axis`.
    fn jog_to(c: &mut Controller, clock: &ManualClock, axis: usize, to: f64) {
        let by = to - c.snapshot().machine[axis];
        c.handle(Command::Jog { axis, positive: by > 0.0, step: Some(by.abs()) });
        run_until(c, clock, 120.0, "the end of a jog", |s| s.mode == Mode::Probing);
    }

    /// Start Find vise location with the probe `x` off the +X face, 4 mm off the block's
    /// middle in Y, and run it to the result (or an alarm).
    fn find_vise_from(c: &mut Controller, clock: &ManualClock, truth: [f64; 3], x: f64) {
        c.handle(Command::FindVise);
        assert_eq!(c.snapshot().find_vise.as_ref().map(|v| v.stage), Some(FindViseStage::Locate), "{:?}", c.snapshot().log);
        let z = c.snapshot().machine[2].max(truth[2] + 30.0);
        jog_to(c, clock, 2, z);
        jog_to(c, clock, 0, truth[0] + x);
        jog_to(c, clock, 1, truth[1] - 4.0);
        jog_to(c, clock, 2, truth[2] - 6.0);
        assert!(c.snapshot().find_vise.as_ref().unwrap().tapped, "the jog stops on the block");
        jog_to(c, clock, 2, truth[2] + 3.0);
        c.handle(Command::FindViseContinue);
        run_until(c, clock, 600.0, "the vise result", |s| s.find_vise.as_ref().is_some_and(|v| v.stage == FindViseStage::Result) || s.mode == Mode::Alarm || s.find_vise.is_none());
    }

    /// Find vise location from 2 mm off the web's middle; saves it and returns it.
    fn find_vise(c: &mut Controller, clock: &ManualClock, truth: [f64; 3]) -> (FindViseView, crate::probing::ViseLocation) {
        find_vise_from(c, clock, truth, -33.27 / 2.0 + 2.0);
        let view = c.snapshot().find_vise.clone().unwrap_or_else(|| panic!("{:?}", c.snapshot().log));
        tick(c, clock, 400);
        assert!(view.old.is_none() && c.snapshot().config.probing.vise.location.is_none(), "nothing saved before Save");
        c.handle(Command::FindViseContinue);
        run_until(c, clock, 60.0, "the end of Find vise location", |s| s.find_vise.is_none());
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.starts_with("Vise location saved")), "{:?}", s.log);
        (view, s.config.probing.vise.location.unwrap())
    }

    /// Find stock with VISE=, the operator only tapping the stylus where the probe stands and
    /// pressing Continue: rcnc moves over the stock from the saved vise location and probes it.
    fn run_find_stock_on_vise_hands_off(c: &mut Controller, clock: &ManualClock, program: &str) -> Snapshot {
        c.handle(Command::Load { name: "t".into(), text: program.into() });
        c.handle(Command::CycleStart);
        run_until(c, clock, 300.0, "the Find stock wizard", |s| s.find_stock.is_some() || s.mode == Mode::Alarm);
        assert!(c.snapshot().find_stock.is_some(), "{:?}", c.snapshot().log);
        // a finger on the stylus, without moving the machine
        c.find_stock.as_mut().unwrap().tapped = true;
        c.handle(Command::FindStockContinue);
        run_until(c, clock, 600.0, "the end of Find stock", |s| {
            s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Mismatch && s.mode == Mode::Probing) || s.find_stock.is_none()
        });
        tick(c, clock, 400);
        c.snapshot()
    }

    fn run_find_stock_on_vise(c: &mut Controller, clock: &ManualClock, program: &str, top: f64) -> Snapshot {
        c.handle(Command::Load { name: "t".into(), text: program.into() });
        c.handle(Command::CycleStart);
        run_until(c, clock, 300.0, "the Find stock wizard", |s| s.find_stock.is_some() || s.mode == Mode::Alarm);
        assert!(c.snapshot().find_stock.is_some(), "{:?}", c.snapshot().log);
        // tap the stylus, and let the saved vise location take it over the stock
        c.handle(Command::FindStockOverStock);
        assert!(c.snapshot().log.back().unwrap().contains("Find stock"));
        for _ in 0..60_000 {
            if c.routine_waiting {
                break;
            }
            tick(c, clock, 1);
        }
        assert!(c.routine_waiting, "over the stock: {:?}", c.snapshot().log);
        jog_to(c, clock, 2, top - 5.0);
        assert!(c.snapshot().find_stock.as_ref().unwrap().tapped);
        jog_to(c, clock, 2, top + 5.0);
        c.handle(Command::FindStockContinue);
        run_until(c, clock, 600.0, "the end of Find stock", |s| {
            s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Mismatch && s.mode == Mode::Probing) || s.find_stock.is_none()
        });
        tick(c, clock, 400);
        c.snapshot()
    }

    /// Find vise location measures the centre block (both fixed jaw faces, its Y middle, the jaw
    /// top), saves it, and Find stock VISE=-1 then takes work X from the saved +X face: the
    /// stock's own -X face sits 0.5 mm off it.
    #[test]
    fn find_vise_location_then_find_stock_from_it() {
        let config = crate::sim::dmc2_sim_config();
        let (mut c, clock, truth) = vise_setup(&config, false, 0.5, 0.0);
        let (view, loc) = find_vise(&mut c, &clock, truth);
        assert!(view.warnings.is_empty(), "{:?}", view.warnings);
        assert!(close(loc.gap, 33.27) && close(loc.length.unwrap(), 95.5) && close(loc.web_below_top, 4.13), "{loc:?}");
        assert!(loc.angle.abs() < 0.005, "{loc:?}");
        // to within the home switch's release, which `truth` doesn't know
        assert!((loc.faces[1] - truth[0]).abs() < 2.0 && (loc.y - truth[1]).abs() < 2.0, "{loc:?} {truth:?}");
        // the jaw top is 12 above the table, which is the setter's top here
        assert!(close(loc.setter_above_top, -12.0), "{loc:?}");
        // later, homed again, with stock in the right station
        let (mut c, clock, _) = vise_setup(&c.snapshot().config, true, 0.5, 0.0);
        let stock_top = truth[2] + 8.0;
        let s = run_find_stock_on_vise(
            &mut c,
            &clock,
            "(RCNC Z_REFERENCE Vise)\nT99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 AT=0,0,20 KEEPZ=1 VISE=-1)\nG0 Z5\nM30",
            stock_top,
        );
        run_until_idle(&mut c, &clock, 300.0);
        let s2 = c.snapshot();
        assert!(s2.log.iter().any(|l| l.contains("Program finished")), "{:?} {:?}", s.find_stock, s2.log);
        let jaw = s2.log.iter().find(|l| l.starts_with("Fixed jaw")).unwrap();
        assert!(jaw.contains("(saved vise location)") && jaw.contains("the stock's own face was 0.500 mm from it"), "{jaw}");
        // the saved face is work X-19.5, the stock's own middle 0.5 further right
        assert!(close(loc.faces[1] - s2.work_offsets[0][0], -19.5), "jaw at work X{}", loc.faces[1] - s2.work_offsets[0][0]);
        assert!(close(s2.work[0], 0.0) && close(s2.work[1], 0.0) && close(s2.work[2], 5.0), "ends over work X0 Y0: {:?}", s2.work);
    }

    /// A vise that has moved since its location was saved: the stock reads inside the saved jaw,
    /// so Find stock sets nothing and waits.
    #[test]
    fn find_stock_on_a_vise_that_moved() {
        let (mut c, clock, truth) = vise_setup(&crate::sim::dmc2_sim_config(), false, 0.0, 0.0);
        let (_, mut loc) = find_vise(&mut c, &clock, truth);
        loc.faces[1] += 2.0;
        let mut config = c.snapshot().config.clone();
        config.probing.vise.location = Some(loc);
        let (mut c, clock, _) = vise_setup(&config, true, 0.0, 0.0);
        let before = c.snapshot().work_offsets[0];
        let s = run_find_stock_on_vise(&mut c, &clock, "T99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 AT=0,0,20 KEEPZ=1 VISE=-1)\nM30", truth[2] + 8.0);
        let f = s.find_stock.clone().unwrap_or_else(|| panic!("{:?}", s.log));
        assert_eq!(f.stage, FindStockStage::Mismatch);
        assert!(f.problem.as_ref().unwrap().contains("2.000 mm inside the fixed jaw"), "{:?}", f.problem);
        assert_eq!(s.work_offsets[0][0], before[0], "X not set");
        c.handle(Command::Stop);
    }

    /// A vise turned 0.03° and a probe started off the middle: the angle comes out, with a
    /// tramming warning, and the faces' X is where the middle is.
    #[test]
    fn find_vise_location_measures_the_angle() {
        let lean = 0.0005;
        let (mut c, clock, truth) = vise_setup(&crate::sim::dmc2_sim_config(), false, 0.0, lean);
        let (view, loc) = find_vise(&mut c, &clock, truth);
        assert!((loc.angle - lean.atan().to_degrees()).abs() < 0.002, "{loc:?}");
        assert!(view.warnings.iter().any(|w| w.contains("tram the vise")), "{:?}", view.warnings);
        assert!(close(loc.gap, 33.27), "{loc:?}");
        // where the block's middle is the lean adds nothing
        assert!((loc.faces[1] - truth[0]).abs() < 2.0, "{loc:?}");
        assert!(close(loc.jaw_x(-1.0, loc.y + 40.0) - loc.jaw_x(-1.0, loc.y), 40.0 * lean), "{loc:?}");
    }

    /// Started over a jaw bar instead of the web between them: the second touch, over the web,
    /// is lower than the first, so it stops and says where to start.
    #[test]
    fn find_vise_location_started_over_a_jaw() {
        let (mut c, clock, truth) = vise_setup(&crate::sim::dmc2_sim_config(), false, 0.0, 0.0);
        find_vise_from(&mut c, &clock, truth, -33.27 + 6.35);
        let s = c.snapshot();
        assert!(s.find_vise.is_none() && s.config.probing.vise.location.is_none(), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("between the two jaw bars") && l.contains("nothing was changed")), "{:?}", s.log);
    }

    /// With a saved vise location, Find stock VISE= needs no jogging: Continue from wherever the
    /// probe is goes over the stock and finds it.
    #[test]
    fn find_stock_from_the_vise_needs_no_jog() {
        let (mut c, clock, truth) = vise_setup(&crate::sim::dmc2_sim_config(), false, 0.5, 0.0);
        let (_, loc) = find_vise(&mut c, &clock, truth);
        let (mut c, clock, _) = vise_setup(&c.snapshot().config, true, 0.5, 0.0);
        let s = run_find_stock_on_vise_hands_off(&mut c, &clock, "T99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 AT=0,0,20 KEEPZ=1 VISE=-1)\nG0 Z5\nM30");
        assert!(s.log.iter().any(|l| l.starts_with("Find stock: moving over the stock")), "{:?}", s.log);
        run_until_idle(&mut c, &clock, 300.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
        assert!(close(loc.faces[1] - s.work_offsets[0][0], -19.5), "jaw at work X{}", loc.faces[1] - s.work_offsets[0][0]);
    }

    #[test]
    fn find_stock_vise_needs_a_saved_location() {
        let (mut c, clock, _) = vise_setup(&crate::sim::dmc2_sim_config(), true, 0.0, 0.0);
        c.handle(Command::Load { name: "t".into(), text: "T99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 VISE=-1)\nM30".into() });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 120.0, "the alarm", |s| s.mode == Mode::Alarm || s.find_stock.is_some());
        let s = c.snapshot();
        assert!(s.find_stock.is_none() && s.log.iter().any(|l| l.contains("run Find vise location")), "{:?}", s.log);
    }

    /// The operator's finger on the stylus: the probe input on for one update.
    fn tap_stylus(c: &mut Controller) {
        let probe = c.config.probe.unwrap();
        let before = c.status.inputs;
        c.status.inputs = if probe.active_low { before & !(1 << probe.pin) } else { before | (1 << probe.pin) };
        c.tool_change_watch();
        c.status.inputs = before;
    }

    fn checks(c: &Controller) -> ProbeChecksView {
        c.snapshot().tool_change.and_then(|t| t.checks).expect("the probe's checks")
    }

    /// Loading the touch probe with Find stock VISE= and Find bores to come: the tool change asks for
    /// the tap, the clean bores and the vise location all at once, and won't go on without them;
    /// then Find stock goes over the stock from the saved vise location by itself.
    #[test]
    fn the_probe_tool_change_makes_every_check_then_find_stock_runs_on() {
        let (mut c, clock, truth) = vise_setup(&crate::sim::dmc2_sim_config(), false, 0.5, 0.0);
        let _ = find_vise(&mut c, &clock, truth);
        let (mut c, clock, _) = vise_setup(&c.snapshot().config, true, 0.5, 0.0);
        c.loaded_tool = 0;
        c.test_operator_checks = false;
        c.handle(Command::Load {
            name: "t".into(),
            text: "T99 M6\n(RCNC FIND_STOCK SIZE=39,77,20 AT=0,0,20 KEEPZ=1 VISE=-1)\n(MSG,Blow the chips out of the bores)\nM0\n(RCNC FIND_BORES A=-5,0 B=5,0 D=8 TOP=20 DEPTH=1 TOL=0.1)\nG0 Z5\nM30".into(),
        });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 120.0, "loading the probe", |s| s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading));
        let k = checks(&c);
        assert_eq!((k.tapped, k.bores, k.vise, k.jog_over_stock), (false, Some(false), Some(false), false), "{k:?}");
        assert_eq!(k.bore_stops, vec![3]);
        assert!(c.snapshot().log.back().unwrap().contains("tap the stylus, clean out the bores, check the vise location"));
        // each missing check holds Continue (and Cycle Start)
        c.handle(Command::ToolChangeContinue { measure: None });
        assert!(c.snapshot().log.back().unwrap().contains("Tap the probe's stylus first"));
        tap_stylus(&mut c);
        assert!(checks(&c).tapped);
        c.handle(Command::CycleStart);
        assert!(c.snapshot().log.back().unwrap().contains("Clean out the bores"));
        c.handle(Command::ToolChangeChecks { bores: true, vise: false });
        c.handle(Command::ToolChangeContinue { measure: None });
        assert!(c.snapshot().log.back().unwrap().contains("vise hasn't moved"));
        assert_eq!(c.snapshot().tool_change.unwrap().stage, ToolChangeStage::Loading);
        c.handle(Command::ToolChangeChecks { bores: true, vise: true });
        c.handle(Command::ToolChangeContinue { measure: None });
        // Find stock: straight over the stock and probing, nothing to press
        run_until(&mut c, &clock, 600.0, "Find stock done", |s| {
            s.log.iter().any(|l| l.starts_with("Stock found")) || s.find_stock.as_ref().is_some_and(|f| f.stage == FindStockStage::Mismatch) || s.mode == Mode::Alarm
        });
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("checked at the tool change: moving over the stock")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.starts_with("Stock found")), "{:?}", s.log);
        // and the stop to clean the bores is skipped on the way to Find bores (the sim's stock has no bores)
        run_until(&mut c, &clock, 600.0, "Find bores", |s| s.probe_retry.is_some() || s.paused.is_some() || matches!(s.mode, Mode::Alarm | Mode::Idle));
        let s = c.snapshot();
        assert!(s.paused.is_none(), "{:?}", s.paused);
        assert!(s.log.iter().any(|l| l.contains("Line 4: skipped the stop to clean out the bores")), "{:?}", s.log);
    }

    /// Without the probe's tool change checks (the probe already in the spindle), the stop before
    /// Find bores stays.
    #[test]
    fn the_bores_stop_stays_without_the_tool_change_checks() {
        let (mut c, clock, _) = vise_setup(&crate::sim::dmc2_sim_config(), true, 0.5, 0.0);
        c.handle(Command::Load {
            name: "t".into(),
            text: "T99 M6\n(MSG,Blow the chips out of the bores)\nM0\n(RCNC FIND_BORES A=-5,0 B=5,0 D=8 TOP=20 DEPTH=1 TOL=0.1)\nM30".into(),
        });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 60.0, "the stop", |s| s.paused.is_some() || s.mode == Mode::Alarm);
        assert!(c.snapshot().paused.unwrap().contains("Blow the chips out of the bores"));
    }
    // ---- coolant at the tool change, and the touch probe's coolant interlock ----

    /// One controller tick, as the tests below see it.
    #[derive(Debug, Clone)]
    struct Tick {
        t: f64,
        flood: bool,
        mist: bool,
        probe: bool,
        machine: Axes,
        /// The tool the running tool change loads, if one runs.
        changing_to: Option<u32>,
    }

    /// The probing sim (setter = table plane at machine Z30, at X50 Y50) with a guided tool change, running
    /// `program` to the end, pressing Continue at every tool change; every tick recorded.
    fn coolant_run(program: &str, settings: impl FnOnce(&mut MachineConfig)) -> (Controller, Arc<ManualClock>, Vec<Tick>) {
        let (mut c, clock) = probing_setup();
        let mut config = MachineConfig::dmc2();
        config.probing.setter = crate::probing::ToolSetter { x: 50.0, y: 50.0, travel_z: 120.0, offset: 13.31, reference: String::new(), ..Default::default() };
        config.tool_change = crate::config::ToolChangeSettings { x: 10.0, y: Some(20.0), z: 120.0, centre_x: false, ..Default::default() };
        settings(&mut config);
        c.handle(Command::SetConfig(Box::new(config)));
        c.homed = [true; 6];
        c.handle(Command::Mdi("G53 G0 X130 Y130 Z110".into()));
        run_until_idle(&mut c, &clock, 5.0);
        c.handle(Command::Load { name: "t".into(), text: program.into() });
        c.handle(Command::CycleStart);
        let mut ticks = vec![];
        let mut t = 0.0;
        loop {
            clock.advance(0.005);
            c.update();
            t += 0.005;
            let s = c.snapshot();
            if s.tool_change.as_ref().is_some_and(|t| t.stage == ToolChangeStage::Loading) && c.routine_waiting {
                c.handle(Command::ToolChangeContinue { measure: None });
            }
            ticks.push(Tick { t, flood: s.flood, mist: s.mist, probe: s.probe_active, machine: s.machine, changing_to: s.tool_change.as_ref().map(|t| t.to) });
            if matches!(s.mode, Mode::Idle | Mode::Alarm) {
                break;
            }
            assert!(t < 600.0, "still {:?}: {:?}", s.mode, s.log);
        }
        (c, clock, ticks)
    }

    /// Times the probe input came on (a touch on the setter) during the change to `tool`.
    fn touches(ticks: &[Tick], tool: u32) -> Vec<usize> {
        (1..ticks.len()).filter(|&i| ticks[i].changing_to == Some(tool) && ticks[i].probe && !ticks[i - 1].probe).collect()
    }

    #[test]
    fn a_cutters_fast_touch_runs_with_coolant_and_the_slow_ones_dry() {
        let (c, _, ticks) = coolant_run("T3 M6\nM30", |c| c.tool_change.setter_drain = 2.0);
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Tool touched off")), "{:?}", s.log);
        let hits = touches(&ticks, 3);
        assert_eq!(hits.len(), 4, "a fast touch, then three slow ones");
        // flood on for the fast touch, off for the slow ones
        // (the touch ends the move and the coolant goes off in the same tick: on right up to it)
        assert!(ticks[hits[0] - 1].flood, "coolant on down to the fast touch");
        assert!(hits[1..].iter().all(|&h| !ticks[h].flood), "dry slow touches");
        // it came on over the setter, at the travel height, for the move down; not on the way there
        let on = (1..ticks.len()).find(|&i| ticks[i].flood && !ticks[i - 1].flood).expect("coolant came on");
        let m = ticks[on].machine;
        assert!(close(m[0], 50.0) && close(m[1], 50.0) && close(m[2], 120.0), "came on at {m:?}");
        assert_eq!(ticks.iter().filter(|k| k.flood).count(), (on..).take_while(|&i| ticks[i].flood).count(), "on once only");
        // off at the fast touch (once it has held for the confirm time, plus a tick or two), never on again
        let confirm = (crate::trip::DEFAULT_CONFIRM_MS / 5.0).ceil() as usize;
        let off = (on..ticks.len()).find(|&i| !ticks[i].flood).unwrap();
        assert!(off <= hits[0] + confirm + 2, "off at the touch: tick {off}, touch {}", hits[0]);
        assert!(ticks[off..].iter().all(|k| !k.flood && !k.mist));
        // then the drain: backed off the setter and still for 2 s before the slow touch starts down
        let z = ticks[off..hits[1]].iter().map(|k| k.machine[2]).collect::<Vec<_>>();
        let mut still = 0.0f64;
        let mut best = 0.0f64;
        for w in z.windows(2) {
            still = if (w[1] - w[0]).abs() < 1e-9 { still + 0.005 } else { 0.0 };
            best = best.max(still);
        }
        assert!(best >= 2.0 - 0.02, "the setter drains for 2 s, still for {best} s");
        let i = s.log.iter().position(|l| l.contains("Coolant on: washing the tool setter")).expect("logged");
        assert!(s.log.iter().skip(i).any(|l| l.contains("Coolant off for the slow touches")), "{:?}", s.log);
        // the readings are as good as dry ones: the sim's setter is at Z30, top 13.31
        assert!(close(s.work[2] - s.machine[2], 13.31 - 30.0) || s.tool_measured, "{:?}", s.log);
    }

    #[test]
    fn the_setter_wash_can_be_switched_off() {
        let (c, _, ticks) = coolant_run("T3 M6\nM30", |c| c.tool_change.setter_coolant = false);
        assert!(c.snapshot().log.iter().any(|l| l.contains("Tool touched off")));
        assert_eq!(touches(&ticks, 3).len(), 4);
        assert!(ticks.iter().all(|k| !k.flood), "dry all the way");
    }

    #[test]
    fn the_probes_touch_off_is_dry_and_its_coolant_is_interlocked() {
        // cutter -> probe -> cutter, every one with M8 after it, and the coolant left on into the probe's M6
        let program = "T3 M6\nS1000 M3\nM8\nG1 X100 F1000\nM5\nT99 M6\nM8\nG0 X120\nM7\nG0 X110\nM9\nT4 M6\nS1000 M3\nM8\nG1 X100 F1000\nM5 M9\nM30";
        let (c, _, ticks) = coolant_run(program, |_| {});
        let s = c.snapshot();
        assert!(s.log.iter().any(|l| l.contains("Program finished")), "the program runs to the end: {:?}", s.log);
        // the cutters' fast touches are washed, the probe's are all dry
        for tool in [3, 4] {
            let h = touches(&ticks, tool);
            assert_eq!(h.len(), 4, "T{tool}");
            assert!(ticks[h[0] - 1].flood && h[1..].iter().all(|&i| !ticks[i].flood), "T{tool}");
        }
        assert_eq!(touches(&ticks, 99).len(), 4, "the probe is measured too");
        assert!(ticks.iter().filter(|k| k.changing_to == Some(99)).all(|k| !k.flood && !k.mist), "never coolant at the probe's change");
        // the coolant on from the cutter is switched off when the probe's change starts
        let start = ticks.iter().position(|k| k.changing_to == Some(99)).unwrap();
        assert!(ticks[start - 1].flood && !ticks[start].flood);
        assert!(s.log.iter().any(|l| l.contains("Coolant off: T99 is a touch probe")), "{:?}", s.log);
        // with the probe in: the M8 and M7 are refused, logged, and the program carries on dry
        let (done, next) = (ticks.iter().rposition(|k| k.changing_to == Some(99)).unwrap(), ticks.iter().position(|k| k.changing_to == Some(4)).unwrap());
        assert!(next > done + 10);
        assert!(ticks[done..next].iter().all(|k| !k.flood && !k.mist), "dry from the probe's change to the next");
        assert!(s.log.iter().any(|l| l.contains("Warning: line 7: M8 (flood) refused, the touch probe (T99) is in the spindle")), "{:?}", s.log);
        assert!(s.log.iter().any(|l| l.contains("Warning: line 9: M7/M8 (mist and flood) refused")), "{:?}", s.log);
        // the cutter after it gets its coolant back where the program asks for it (line 14's M8)
        let after = ticks.iter().rposition(|k| k.changing_to == Some(4)).unwrap();
        assert!(!ticks[after + 1].flood, "off at the end of the change");
        assert!(ticks[after..].iter().any(|k| k.flood), "back on at the program's M8");
    }

    #[test]
    fn no_coolant_from_mdi_with_the_probe_in() {
        let (mut c, clock) = setup();
        c.loaded_tool = 99;
        for code in ["M8", "M7", "M7 M8"] {
            c.handle(Command::Mdi(code.into()));
            run_until_idle(&mut c, &clock, 2.0);
            let s = c.snapshot();
            assert!(!s.flood && !s.mist, "{code}");
            assert!(s.log.iter().rev().take(3).any(|l| l.contains("Warning: MDI:") && l.contains("refused")), "{code}: {:?}", s.log);
            assert_eq!(s.mode, Mode::Idle, "refused, not an alarm");
        }
        // M9 still works, and a cutter gets its coolant
        c.handle(Command::Mdi("M9".into()));
        run_until_idle(&mut c, &clock, 2.0);
        c.loaded_tool = 3;
        c.handle(Command::Mdi("M8".into()));
        run_until_idle(&mut c, &clock, 2.0);
        assert!(c.snapshot().flood);
    }

    #[test]
    fn every_probe_tool_number_is_interlocked() {
        let (mut c, clock) = setup();
        let mut config = c.snapshot().config;
        config.probing.probe_tools = vec![98];
        c.handle(Command::SetConfig(Box::new(config)));
        assert!(c.config.probing.is_probe(98) && c.config.probing.is_probe(99), "probe_tool always counts");
        assert!(!c.config.probing.is_probe(0) && !c.config.probing.is_probe(3));
        c.loaded_tool = 98;
        c.handle(Command::Mdi("M8".into()));
        run_until_idle(&mut c, &clock, 2.0);
        assert!(!c.snapshot().flood);
        // and the spindle won't start with it either
        c.handle(Command::Mdi("S1000 M3".into()));
        run_until_idle(&mut c, &clock, 2.0);
        assert_eq!(c.snapshot().spindle, Spindle::Off);
        // the default list is [99]
        assert_eq!(crate::probing::ProbeSettings::default().probe_tools, vec![99]);
    }

    #[test]
    fn the_coolant_goes_off_whatever_turned_it_on_with_the_probe_in() {
        // anything that sets the output directly (a button, a routine restoring it) is caught before the board sees it
        let (mut c, clock, wire) = flaky_setup();
        c.loaded_tool = 99;
        c.outputs.flood = true;
        c.outputs.mist = true;
        clock.advance(0.005);
        c.update();
        let sent = wire.lock().unwrap().last_poll.unwrap();
        assert!(!sent.flood && !sent.mist, "the board never got the coolant");
        assert!(c.snapshot().log.back().unwrap().contains("Warning: coolant switched off: the touch probe (T99) is in the spindle"));
    }

    #[test]
    fn wash_down_refuses_the_probe() {
        let (mut c, clock) = setup();
        c.homed = [true; 6];
        c.loaded_tool = 99;
        c.handle(Command::WashDown);
        let s = c.snapshot();
        assert!(!c.washing() && !s.flood && s.mode == Mode::Idle);
        assert!(s.log.back().unwrap().contains("Wash down: the touch probe (T99) is in the spindle"), "{:?}", s.log);
        // from a program: holds it, like any wash down that can't run
        c.handle(Command::Load { name: "t".into(), text: "(RCNC WASH_DOWN)\nM30".into() });
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 5.0);
        let s = c.snapshot();
        assert_eq!(s.mode, Mode::Alarm);
        assert!(!s.flood);
        assert!(s.alarm.unwrap().contains("touch probe"));
    }

    #[test]
    fn an_unguided_probe_change_turns_the_coolant_off() {
        let (mut c, clock) = setup();
        let mut config = c.snapshot().config;
        config.tool_change.guided = false;
        config.tool_change_touch_off = false;
        c.handle(Command::SetConfig(Box::new(config)));
        c.handle(Command::Load { name: "t".into(), text: "M8\nT99 M6\nM8\nM30".into() });
        c.handle(Command::CycleStart);
        run_until(&mut c, &clock, 5.0, "the M6 wait", |s| s.paused.is_some());
        let s = c.snapshot();
        assert!(!s.flood, "off at the M6");
        assert_eq!(s.loaded_tool, 99);
        assert!(s.log.iter().any(|l| l.contains("Coolant off: T99 is a touch probe")), "{:?}", s.log);
        c.handle(Command::CycleStart);
        run_until_idle(&mut c, &clock, 5.0);
        let s = c.snapshot();
        assert!(!s.flood);
        assert!(s.log.iter().any(|l| l.contains("M8 (flood) refused")), "{:?}", s.log);
    }
}
