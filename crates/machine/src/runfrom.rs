//! The operations in a program, and starting a run partway through it.
//!
//! **Where the ops are.** rCAD's post writes a comment `(<name> - <kind>)` (e.g. `(Pocket 10x28x5 -
//! Pocket)`) after a blank line at the start of every toolpath. An op starts there, or earlier when what
//! comes right before belongs to it: a station switch (`(station 2: …)`, `G53 G0 Z0`, `G55`, `(RCNC
//! Z_REFERENCE …)`) and an operator stop (`(PAUSE before …)` … `(END PAUSE)`, or `(BORES PAUSE)` … `M0`
//! straight before the header). An op ends where the next one starts. The proposed
//! `(RCNC OP …)` marker (docs/rcad-op-marker.md) wins when a file has it. Programs from anywhere else
//! are split at their tool changes (M6).
//!
//! **Starting partway.** [`plan`] works out the machine state the program has at a line by running the
//! interpreter up to it (tool, length offset, work offset, units, plane, distance and feed modes, F, S
//! and the spindle, coolant, the Z reference of each work offset, G61/G64) and writes a start-up
//! preamble that gets the machine there safely: the tool change if the wrong tool is in (the controller's
//! own M6 routine), Z up to the top in machine coordinates, the spindle on and up to speed, a rapid over
//! to where the program next moves in X/Y, then down to its Z. "Only this op" ends with an epilogue
//! at the op's end: Z up, spindle and coolant off. The controller runs both through
//! [`gcode::Interpreter::start_window`], so line numbers stay the program's own.

use std::collections::BTreeMap;
use std::sync::Arc;

use gcode::{interp::work_of, Axes, Interpreter, ModalState, MotionMode, Op, Plane, Spindle, Units};

use crate::config::MachineConfig;

/// How the op was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// An `(RCNC OP …)` comment.
    Rcnc,
    /// rCAD's `(<name> - <kind>)` comment.
    Header,
    /// A tool change (M6), in a program without op comments.
    ToolChange,
    /// The whole program: no op comments and no tool changes.
    Whole,
}

/// One operation of a program.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramOp {
    pub name: String,
    /// rCAD's kind (`Contour`, `Pocket`, …), if the comment says.
    pub kind: Option<String>,
    /// First line (0-based): its station switch or stop, if it has one, else its name comment.
    pub start: usize,
    /// The line naming it (its comment or M6).
    pub header: usize,
    /// One past its last line.
    pub end: usize,
    pub marker: Marker,
    /// The tool it cuts (or probes) with: the one in the spindle at its first move.
    pub tool: Option<u32>,
    /// The work offset (0 = G54) at its first move.
    pub coord_system: Option<usize>,
    /// Estimated time for its moves, dwells and spin-ups (tool changes and probing routines not counted).
    pub seconds: f64,
    /// It moves the machine (an op with no moves, like rCAD's second stock probe, does nothing alone).
    pub moves: bool,
}

impl ProgramOp {
    pub fn contains(&self, line: usize) -> bool {
        (self.start..self.end).contains(&line)
    }
}

/// rCAD's op kinds (`OpKind::label` in its cam.rs), the end of an op comment.
const KINDS: &[&str] = &[
    "Face", "Clearing", "Pocket", "Contour", "Chamfer", "Drill", "Bore", "Thread", "Tap", "Adaptive", "Parallel", "Waterline", "Scallop",
    "Deburr", "Pencil", "Trace", "V-carve", "Probe",
];

/// The text of a line that is nothing but one `( … )` comment.
fn whole_comment(line: &str) -> Option<&str> {
    let t = line.trim();
    let inner = t.strip_prefix('(')?.strip_suffix(')')?;
    (!inner.contains('(') && !inner.contains(')')).then_some(inner.trim())
}

/// The code of a line, upper-cased, without its comments.
fn code_of(line: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in line.chars() {
        match c {
            ';' if depth == 0 => break,
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c.to_ascii_uppercase()),
            _ => {}
        }
    }
    out
}

/// G/M words of a line's code as (letter, value).
fn words(line: &str) -> Vec<(char, f64)> {
    let code = code_of(line);
    let mut out = vec![];
    let mut chars = code.chars().filter(|c| !c.is_whitespace()).peekable();
    while let Some(c) = chars.next() {
        if !c.is_ascii_alphabetic() {
            continue;
        }
        let mut num = String::new();
        while let Some(&d) = chars.peek() {
            if d.is_ascii_digit() || d == '.' || d == '-' || d == '+' {
                num.push(d);
                chars.next();
            } else {
                break;
            }
        }
        if let Ok(v) = num.parse::<f64>() {
            out.push((c, v));
        }
    }
    out
}

fn has_word(line: &str, letter: char, value: f64) -> bool {
    words(line).iter().any(|(c, v)| *c == letter && (*v - value).abs() < 1e-6)
}

/// `(<name> - <kind>)` with a known kind.
fn header_of(line: &str) -> Option<(String, String)> {
    let inner = whole_comment(line)?;
    let (name, kind) = inner.rsplit_once(" - ")?;
    let kind = kind.trim();
    (KINDS.iter().any(|k| k.eq_ignore_ascii_case(kind)) && !name.trim().is_empty()).then(|| (name.trim().to_string(), kind.to_string()))
}

/// `(RCNC OP <name>)` or `(RCNC OP <name> - <kind>)`.
fn rcnc_marker(line: &str) -> Option<(String, Option<String>)> {
    let inner = whole_comment(line)?;
    let rest = inner.strip_prefix("RCNC OP ").or_else(|| inner.strip_prefix("rcnc op "))?.trim();
    // optional NAME= form: (RCNC OP NAME="Rough outline" KIND=Contour)
    match rest.rsplit_once(" - ") {
        Some((n, k)) if !n.trim().is_empty() => Some((n.trim().to_string(), Some(k.trim().to_string()))),
        _ => (!rest.is_empty()).then(|| (rest.to_string(), None)),
    }
}

fn is_rcad(lines: &[&str]) -> bool {
    lines.iter().take(3).any(|l| l.to_ascii_lowercase().contains("made by rcad"))
}

/// Where the op named on line `header` really starts: back over its stop and its station switch.
fn op_start(lines: &[&str], header: usize, floor: usize) -> usize {
    let blank = |i: usize| lines[i].trim().is_empty();
    let mut start = header;
    // (BORES PAUSE) … M0 straight before the header (no blank line between)
    let mut j = start;
    while j > floor && !blank(j - 1) {
        j -= 1;
    }
    if j < start && whole_comment(lines[j]).is_some_and(|c| c.to_ascii_uppercase().contains("PAUSE")) {
        start = j;
    }
    // (PAUSE before …) … (END PAUSE), then a blank line, then the header
    let mut k = start;
    while k > floor && blank(k - 1) {
        k -= 1;
    }
    if k > floor && whole_comment(lines[k - 1]).is_some_and(|c| c.eq_ignore_ascii_case("END PAUSE")) {
        if let Some(p) = (floor..k - 1).rev().take(40).find(|&i| whole_comment(lines[i]).is_some_and(|c| c.to_ascii_uppercase().starts_with("PAUSE BEFORE"))) {
            start = p;
        }
    }
    // a station switch just before: (station 2: …) G53 G0 Z0 / G55 / (RCNC Z_REFERENCE …)
    let mut k = start;
    while k > floor && blank(k - 1) {
        k -= 1;
    }
    let mut j = k;
    while j > floor && !blank(j - 1) && k - j < 6 {
        j -= 1;
    }
    if j < k && whole_comment(lines[j]).is_some_and(|c| c.to_ascii_lowercase().starts_with("station ")) {
        let setup = (j + 1..k).all(|i| {
            let l = lines[i];
            whole_comment(l).is_some_and(|c| c.to_ascii_uppercase().starts_with("RCNC Z_REFERENCE"))
                || words(l).iter().all(|(c, v)| matches!(c, 'G' | 'Z') && (*c != 'G' || [0.0, 53.0, 54.0, 55.0, 56.0, 57.0, 58.0, 59.0].contains(v)))
        });
        if setup {
            start = j;
        }
    }
    start
}

/// The ops of a program, from its text alone (names, line ranges; no tool or time yet: see [`index`]).
pub fn split_ops(program: &str) -> Vec<ProgramOp> {
    let lines: Vec<&str> = program.lines().collect();
    let op = |name: String, kind: Option<String>, start: usize, header: usize, marker| ProgramOp {
        name,
        kind,
        start,
        header,
        end: 0,
        marker,
        tool: None,
        coord_system: None,
        seconds: 0.0,
        moves: false,
    };
    let mut ops: Vec<ProgramOp> = vec![];
    let rcnc: Vec<(usize, (String, Option<String>))> = lines.iter().enumerate().filter_map(|(i, l)| rcnc_marker(l).map(|m| (i, m))).collect();
    if !rcnc.is_empty() {
        for (i, (name, kind)) in rcnc {
            ops.push(op(name, kind, i, i, Marker::Rcnc));
        }
    } else if is_rcad(&lines) {
        let mut floor = 0;
        for i in 0..lines.len() {
            let Some((name, kind)) = header_of(lines[i]) else { continue };
            // a second toolpath of the same op, in the same station: one op
            if let Some(last) = ops.last() {
                let station_between = (last.header..i).any(|j| whole_comment(lines[j]).is_some_and(|c| c.to_ascii_lowercase().starts_with("station ")));
                if last.name == name && last.kind.as_deref() == Some(kind.as_str()) && !station_between {
                    continue;
                }
            }
            let start = op_start(&lines, i, floor);
            floor = i + 1;
            ops.push(op(name, Some(kind), start, i, Marker::Header));
        }
    }
    if ops.is_empty() {
        let changes: Vec<usize> = (0..lines.len()).filter(|&i| has_word(lines[i], 'M', 6.0)).collect();
        let first_motion = (0..lines.len()).find(|&i| words(lines[i]).iter().any(|(c, _)| matches!(c, 'X' | 'Y' | 'Z')) && !has_word(lines[i], 'G', 53.0));
        if changes.is_empty() {
            if !lines.is_empty() {
                ops.push(op("Whole program".into(), None, 0, 0, Marker::Whole));
            }
        } else {
            if first_motion.is_some_and(|m| m < changes[0]) {
                ops.push(op("Before the first tool change".into(), None, 0, 0, Marker::ToolChange));
            }
            let mut floor = 0;
            for &i in &changes {
                // back over the retract and spindle/coolant off before it, and the comments naming it
                let mut start = i;
                while start > floor {
                    let l = lines[start - 1];
                    let w = words(l);
                    let setup = whole_comment(l).is_some()
                        || (!w.is_empty()
                            && !w.iter().any(|(c, _)| matches!(c, 'X' | 'Y'))
                            && w.iter().all(|(c, v)| match c {
                                'G' => [0.0, 49.0, 53.0, 80.0].contains(v),
                                'M' => [5.0, 9.0].contains(v),
                                'Z' | 'T' => true,
                                _ => false,
                            }));
                    if !setup || l.trim().is_empty() {
                        break;
                    }
                    start -= 1;
                }
                let tool = words(lines[i]).iter().find(|(c, _)| *c == 'T').map(|(_, v)| *v as u32);
                let named = (start..=i)
                    .filter_map(|j| whole_comment(lines[j]).or_else(|| lines[j].split_once('(').map(|(_, c)| c.trim_end().trim_end_matches(')').trim())))
                    .find(|c| !c.is_empty() && !c.to_ascii_uppercase().starts_with("MSG"))
                    .map(str::to_string);
                let name = named.unwrap_or_else(|| match tool {
                    Some(t) => format!("Tool change to T{t}"),
                    None => "Tool change".into(),
                });
                floor = i + 1;
                ops.push(op(name, None, start, i, Marker::ToolChange));
            }
        }
    }
    let count = lines.len();
    for k in 0..ops.len() {
        ops[k].end = ops.get(k + 1).map(|o| o.start).unwrap_or(count);
    }
    ops
}

/// What the controller knows that the program runs with: tools, offsets, where the machine is.
#[derive(Debug, Clone, Default)]
pub struct Setup {
    pub tools: BTreeMap<u32, gcode::Tool>,
    pub params: BTreeMap<u32, f64>,
    pub coord_system: usize,
    pub tool: u32,
    pub tool_length_offset: f64,
    pub macros: std::collections::HashMap<u32, String>,
    pub machine: Axes,
    pub spindle_reversible: bool,
    /// The tool rack, when it is on.
    pub rack: Option<RackSetup>,
}

/// The tool rack as the controller knows it, so the preview can follow a program's tool changes.
#[derive(Debug, Clone)]
pub struct RackSetup {
    pub settings: crate::AtcSettings,
    pub state: crate::AtcState,
    /// The tool in the spindle (0: not known).
    pub loaded: u32,
    pub travel_feed: f64,
}

impl Setup {
    pub fn from_snapshot(s: &crate::Snapshot) -> Self {
        Setup {
            tools: s.tools.clone(),
            params: s.params.clone(),
            coord_system: s.coord_system,
            tool: s.tool,
            tool_length_offset: s.tool_length_offset,
            macros: (*s.macros).clone(),
            machine: s.machine,
            spindle_reversible: s.spindle_reversible,
            rack: s.config.atc.enabled.then(|| RackSetup {
                settings: s.config.atc.clone(),
                state: s.atc.clone(),
                loaded: s.loaded_tool,
                travel_feed: s.config.probing.travel_feed,
            }),
        }
    }

    /// An interpreter for `program` in this state, at the program's top.
    pub fn interpreter(&self, program: &str) -> Interpreter {
        let mut interp = Interpreter::new(program);
        interp.tools = self.tools.clone();
        for (&k, &v) in &self.params {
            interp.params.set(k, v);
        }
        interp.state.coord_system = self.coord_system;
        interp.state.tool = self.tool;
        interp.state.tool_length_offset = self.tool_length_offset;
        interp.macros = self.macros.clone();
        interp.spindle_reversible = self.spindle_reversible;
        interp.position = self.machine;
        interp
    }
}

/// Lines read at most by one pass (as the preview).
const MAX_STEPS: usize = 5_000_000;

/// Seconds for the ops of one step, from machine position `pos` (moved along).
fn op_seconds(op: &Op, pos: &mut Axes, config: &MachineConfig) -> f64 {
    let axis_time = |from: &Axes, to: &Axes| (0..3).map(|i| (to[i] - from[i]).abs() / config.axes[i].max_velocity.max(1e-6)).fold(0.0, f64::max);
    match op {
        Op::Rapid { to } => {
            let t = axis_time(pos, to);
            *pos = *to;
            t
        }
        Op::Linear { to, feed } | Op::Probe { to, feed } => {
            let len = gcode::interp::distance(pos, to);
            let t = (len / (feed / 60.0).max(1e-6)).max(axis_time(pos, to));
            *pos = *to;
            t
        }
        Op::Arc { to, center, plane, clockwise, turns, feed } => {
            let len = gcode::interp::arc_length(pos, to, center, *plane, *clockwise, *turns);
            *pos = *to;
            len / (feed / 60.0).max(1e-6)
        }
        Op::Dwell { seconds } => *seconds,
        _ => 0.0,
    }
}

/// The ops of a program with the tool, work offset and estimated time of each, from one run of the
/// interpreter (set up by `setup`). Fails only if the program does; the ops found from the text are
/// still returned.
pub fn index(program: &str, setup: &Setup, config: &MachineConfig) -> (Vec<ProgramOp>, Option<String>) {
    let mut ops = split_ops(program);
    if ops.is_empty() {
        return (ops, None);
    }
    let mut interp = setup.interpreter(program);
    let mut pos = interp.position;
    let mut spinning = false;
    let mut steps = 0;
    let mut error = None;
    let mut k = 0;
    loop {
        let step = match interp.next_step() {
            Ok(Some(s)) => s,
            Ok(None) => break,
            Err(e) => {
                error = Some(e.to_string());
                break;
            }
        };
        steps += 1;
        if steps > MAX_STEPS {
            error = Some("program too long, or it loops forever".into());
            break;
        }
        while k + 1 < ops.len() && step.line >= ops[k + 1].start {
            k += 1;
        }
        let in_op = ops[k].contains(step.line);
        for op in &step.ops {
            if let Op::Probe { to, .. } = op {
                interp.probe_result(*to);
            }
            let mut t = op_seconds(op, &mut pos, config);
            if let Op::Spindle { state, rpm } = op {
                let on = *state != Spindle::Off;
                if on && !spinning {
                    t += config.spindle_spin_up * (rpm.abs() / config.spindle_max_rpm.max(1.0)).clamp(0.0, 1.0);
                }
                spinning = on;
            }
            if !in_op {
                continue;
            }
            let o = &mut ops[k];
            o.seconds += t;
            let cuts = matches!(op, Op::Linear { .. } | Op::Arc { .. } | Op::Probe { .. } | Op::FindStock(_) | Op::FindBores(_) | Op::ProbeZ(_));
            // tool and work offset at its first cut (at its first rapid, until it cuts)
            if cuts && !o.moves || matches!(op, Op::Rapid { .. }) && o.coord_system.is_none() {
                o.tool = Some(interp.state.tool).filter(|t| *t != 0);
                o.coord_system = Some(interp.state.coord_system);
            }
            o.moves |= cuts;
        }
    }
    // an op that never moved: the tool its own lines load, else the one it carries on with
    for k in 0..ops.len() {
        if ops[k].tool.is_none() {
            ops[k].tool = tool_named(program, &ops[k]).or_else(|| ops[..k].iter().rev().find_map(|o| o.tool));
        }
        if ops[k].coord_system.is_none() {
            ops[k].coord_system = ops[..k].iter().rev().find_map(|o| o.coord_system);
        }
    }
    (ops, error)
}

/// The tool an op's own lines change to, if they do.
fn tool_named(program: &str, op: &ProgramOp) -> Option<u32> {
    program.lines().skip(op.start).take(op.end - op.start).find(|l| has_word(l, 'M', 6.0)).and_then(|l| words(l).iter().find(|(c, _)| *c == 'T').map(|(_, v)| *v as u32))
}

/// The machine state a program has when it reaches a line.
#[derive(Debug, Clone)]
pub struct StartState {
    pub line: usize,
    pub modal: ModalState,
    /// Machine position there (from the setup the program was run from).
    pub machine: Axes,
    /// The Z reference each work offset was given (`(RCNC Z_REFERENCE …)`), in program order.
    pub z_references: Vec<(usize, String)>,
    /// G64 (true) or G61 (false), if the program said.
    pub path_blend: Option<bool>,
    /// The dwell the program makes after starting the spindle (rCAD's in-air dwell, where the bog guard
    /// learns the no-load speed), if it does.
    pub spin_dwell: Option<f64>,
    /// The last move before the line was a rapid (or there was none), and no probing routine moved the
    /// machine since: the tool is in the air at `machine`.
    pub in_air: bool,
    /// What ran before the line that starting there doesn't do again (probing that set offsets, G10).
    pub skipped: Vec<String>,
}

/// Run `interp` (at its top) up to line `line`, not running it. Errors if the program never gets there
/// (it ends first, or jumps past it in a subprogram) or fails before it.
pub fn state_at(interp: &mut Interpreter, line: usize) -> Result<StartState, String> {
    let mut z_references: Vec<(usize, String)> = vec![];
    let mut path_blend = None;
    let mut spin_dwell = None;
    let mut spindle_started_last = false;
    let mut in_air = true;
    let mut skipped = vec![];
    let mut steps = 0;
    loop {
        if interp.pc() == line {
            return Ok(StartState {
                line,
                modal: interp.state.clone(),
                machine: interp.position,
                z_references,
                path_blend,
                spin_dwell,
                in_air,
                skipped,
            });
        }
        if interp.pc() > line {
            return Err(format!("the program jumps past line {} (a subprogram?): it can't start there", line + 1));
        }
        let step = interp.next_step().map_err(|e| e.to_string())?.ok_or_else(|| format!("the program ends before line {}", line + 1))?;
        steps += 1;
        if steps > MAX_STEPS {
            return Err("program too long, or it loops forever".into());
        }
        let n = step.line + 1;
        let mut started = false;
        for op in &step.ops {
            match op {
                Op::Probe { to, .. } => {
                    interp.probe_result(*to);
                    in_air = false;
                    skipped.push(format!("line {n}: a probe move (G31/G38) and what it set"));
                }
                Op::Rapid { .. } => in_air = true,
                Op::Linear { .. } | Op::Arc { .. } => in_air = false,
                Op::ZReference(name) => {
                    let cs = interp.state.coord_system;
                    z_references.retain(|(c, _)| *c != cs);
                    z_references.push((cs, name.clone()));
                }
                Op::PathMode { blend } => path_blend = Some(*blend),
                Op::Spindle { state, .. } => {
                    if *state == Spindle::Off {
                        spin_dwell = None;
                    } else {
                        started = true;
                    }
                }
                Op::Dwell { seconds } if spindle_started_last => spin_dwell = Some(*seconds),
                // these move the machine themselves: where it ends up isn't known here
                Op::FindStock(_) => {
                    in_air = false;
                    skipped.push(format!("line {n}: Find stock (the work offset it set is used as it is now)"));
                }
                Op::FindBores(_) => {
                    in_air = false;
                    skipped.push(format!("line {n}: Find bores (X/Y and the work rotation saved with them are used as they are now)"));
                }
                Op::ProbeZ(_) => {
                    in_air = false;
                    skipped.push(format!("line {n}: Probe Z (work Z is used as it is now)"));
                }
                Op::WashDown { .. } => {
                    in_air = false;
                    skipped.push(format!("line {n}: a coolant wash-down"));
                }
                _ => {}
            }
        }
        let text = interp_line(interp, step.line);
        if words(&text).iter().any(|(c, v)| *c == 'G' && [10.0, 92.0].contains(v)) {
            skipped.push(format!("line {n}: sets offsets (G10/G92): '{}'", text.trim()));
        }
        // a dwell straight after the spindle comes on (a line of its own or the next line)
        if started {
            spindle_started_last = true;
        } else if !step.ops.is_empty() {
            spindle_started_last = false;
        }
    }
}

fn interp_line(interp: &Interpreter, line: usize) -> String {
    interp.line_text(line).unwrap_or_default().to_string()
}

/// What the start-up assumes about the machine.
#[derive(Debug, Clone, Default)]
pub struct Now {
    /// The tool in the spindle (0: not known).
    pub loaded_tool: u32,
    /// It has been measured on the setter since it went in.
    pub tool_measured: bool,
    /// The touch probe's tool number (never spun).
    pub probe_tool: u32,
}

/// A run starting partway through a program, as shown to the operator and handed to the controller.
#[derive(Debug, Clone)]
pub struct RunFrom {
    /// The program it was worked out for: the controller refuses it for any other.
    pub program: Arc<String>,
    pub start: usize,
    /// End before this line, running `epilogue` there (None: run to the end).
    pub stop: Option<usize>,
    pub preamble: Vec<String>,
    pub epilogue: Vec<String>,
    /// The tool the plan assumed in the spindle: the controller refuses it if another is.
    pub loaded_tool: u32,
}

/// The start-up worked out for a line, with what the operator confirms.
#[derive(Debug, Clone)]
pub struct Plan {
    pub run: RunFrom,
    /// The tool the program cuts with from there (0: none named).
    pub tool: u32,
    /// The start-up loads it (the wrong tool is in).
    pub tool_change: bool,
    /// The program changes tool itself before it cuts.
    pub own_tool_change: bool,
    /// Work offset (0 = G54) at the first move.
    pub coord_system: usize,
    /// The first move, in words.
    pub first_move: String,
    pub warnings: Vec<String>,
    pub state: StartState,
}

/// Numbers as G-code: up to 4 decimals, no trailing zeros.
fn n(v: f64) -> String {
    let v = if v.abs() < 5e-5 { 0.0 } else { v };
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_string() }
}

fn g5x(cs: usize) -> String {
    format!("G{}", 54 + cs)
}

/// Where the lead-in (the lines from the start up to the first cut) goes first, and what it does itself.
#[derive(Debug, Default)]
struct LeadIn {
    /// It changes tool (M6), to this tool.
    tool_change: Option<u32>,
    /// It sets the spindle itself (M3, M4 or M5).
    spindle: bool,
    /// It sets the coolant itself (M7, M8 or M9).
    coolant: bool,
    /// Its first rapid in X/Y (not G53): machine position, work offset and length offset then, and
    /// whether a tool change, stop or spindle stop came before it.
    target: Option<(Axes, usize, f64, bool)>,
    /// What it cuts first, if it gets that far.
    cut: Option<Cut>,
    /// A tool change, stop or spindle stop comes before the first cut.
    stopped: bool,
    /// The tool at its first cutting move.
    cut_tool: Option<u32>,
    cut_cs: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    /// A feed move (G1, G2, G3, G38): the tool must be where the program has it.
    Feed,
    /// A probing routine or wash-down: it moves the machine itself.
    Routine,
}

fn lead_in(interp: &mut Interpreter, stop: usize) -> Result<LeadIn, String> {
    let mut li = LeadIn::default();
    let mut pos = interp.position;
    let mut stopped = false;
    for _ in 0..100_000 {
        if interp.pc() >= stop || interp.is_finished() {
            break;
        }
        let Some(step) = interp.next_step().map_err(|e| e.to_string())? else { break };
        let text = interp_line(interp, step.line);
        let w = words(&text);
        let m = |v: f64| w.iter().any(|(c, x)| *c == 'M' && (*x - v).abs() < 1e-6);
        let g53 = w.iter().any(|(c, x)| *c == 'G' && (*x - 53.0).abs() < 1e-6);
        if m(6.0) {
            li.tool_change = Some(interp.state.tool);
            stopped = true;
        }
        if m(3.0) || m(4.0) || m(5.0) {
            li.spindle = true;
        }
        if m(5.0) || m(0.0) || m(1.0) {
            stopped = true;
        }
        if m(7.0) || m(8.0) || m(9.0) {
            li.coolant = true;
        }
        for op in &step.ops {
            match op {
                Op::Rapid { to } => {
                    let xy = (to[0] - pos[0]).abs() > 1e-6 || (to[1] - pos[1]).abs() > 1e-6;
                    if xy && !g53 && li.target.is_none() {
                        li.target = Some((*to, interp.state.coord_system, interp.state.tool_length_offset, stopped));
                    }
                    pos = *to;
                }
                Op::Linear { .. } | Op::Arc { .. } | Op::Probe { .. } | Op::FindStock(_) | Op::FindBores(_) | Op::ProbeZ(_) | Op::WashDown { .. } => {
                    li.cut = Some(if matches!(op, Op::Linear { .. } | Op::Arc { .. } | Op::Probe { .. }) { Cut::Feed } else { Cut::Routine });
                    li.stopped = stopped;
                    li.cut_tool = Some(interp.state.tool);
                    li.cut_cs = Some(interp.state.coord_system);
                    return Ok(li);
                }
                _ => {}
            }
        }
    }
    Ok(li)
}

/// Work out the start-up for a run from line `start` of `program` (0-based; an op's `start` for the op
/// index), to the end or (`stop`) ending before line `stop`. `name` is what the run is called in the
/// preamble's first comment. `setup`: the controller's tools, offsets and position; `now`: the tool in
/// the spindle.
pub fn plan(program: &Arc<String>, setup: &Setup, now: &Now, start: usize, stop: Option<usize>, name: &str) -> Result<Plan, String> {
    let mut interp = setup.interpreter(program);
    let count = interp.line_count();
    if start >= count {
        return Err(format!("line {} is past the end of the program", start + 1));
    }
    let stop = stop.filter(|&s| s < count);
    if program.lines().any(|l| words(l).iter().any(|(c, v)| *c == 'M' && (*v == 98.0 || *v == 99.0))) {
        return Err("this program calls subprograms (M98): it can only run from the top".into());
    }
    let state = state_at(&mut interp, start)?;
    let st = &state.modal;
    if matches!(st.motion, MotionMode::Canned(_)) {
        return Err(format!("a canned cycle (G8x) is still active at line {}: start from a line after its G80", start + 1));
    }
    if st.cutter_comp != 400 {
        return Err(format!("cutter compensation (G41/G42) is on at line {}: start where it is off (G40)", start + 1));
    }
    if interp.params.get_axes(gcode::params::num::G92).iter().any(|v| v.abs() > 1e-9) {
        return Err(format!("a G92 offset is in force at line {}: rcnc can't start there", start + 1));
    }
    let li = lead_in(&mut interp, stop.unwrap_or(count))?;

    let mut warnings = vec![];
    let tool_at = st.tool;
    let own_change = li.tool_change.is_some();
    let tool = li.cut_tool.or(li.tool_change).unwrap_or(tool_at);
    // no cut before the end: nothing to load the tool for
    let cuts = li.cut.is_some();
    let change = cuts && !own_change && tool_at != 0 && tool_at != now.loaded_tool;
    if !cuts {
        warnings.push("Nothing is cut or probed from here to the end of the run.".into());
    }
    if cuts && !own_change && tool_at == 0 {
        warnings.push(format!(
            "The program loads no tool before line {}: whatever is in the spindle ({}) cuts.",
            start + 1,
            if now.loaded_tool == 0 { "not known".to_string() } else { format!("T{}", now.loaded_tool) }
        ));
    }
    if cuts && !own_change && !change && tool_at != 0 && !now.tool_measured {
        warnings.push(format!("T{tool_at} has not been measured on the tool setter since it went in: work Z is from its last measurement."));
    }
    for s in &state.skipped {
        warnings.push(format!("Not run again: {s}."));
    }

    let mut p: Vec<String> = vec![];
    p.push(format!("(rcnc start-up: start at line {}, {})", start + 1, name.replace(['(', ')'], "")));
    // known modes for the start-up's own moves
    p.push("G21 G17 G40 G80 G90 G91.1 G94".into());
    // each work offset's Z reference, so tools measured from here zero where the program's would
    for (cs, r) in &state.z_references {
        p.push(g5x(*cs));
        p.push(format!("(RCNC Z_REFERENCE {r})"));
    }
    if state.z_references.last().is_none_or(|(cs, _)| *cs != st.coord_system) {
        p.push(g5x(st.coord_system));
    }
    match st.tlo_tool {
        Some(h) => p.push(format!("G43 H{h}")),
        None => p.push("G49".into()),
    }
    if change {
        p.push(format!("T{tool_at} M6"));
    }
    p.push("G53 G0 Z0".into());
    let probe_in = now.probe_tool != 0 && tool == now.probe_tool;
    if !li.spindle {
        match st.spindle {
            _ if !cuts => p.push("M5".into()),
            Spindle::Off => p.push("M5".into()),
            _ if probe_in => {
                warnings.push(format!("The program has the spindle on at line {}, but T{tool} is the touch probe: it stays off.", start + 1));
                p.push("M5".into());
            }
            s => {
                p.push(format!("S{} {}", n(st.rpm), if s == Spindle::Ccw { "M4" } else { "M3" }));
                if let Some(d) = state.spin_dwell {
                    p.push(format!("G4 P{}", n(d)));
                }
            }
        }
    }
    if !li.coolant {
        match (st.flood, st.mist) {
            _ if !cuts || probe_in => p.push("M9".into()),
            (false, false) => p.push("M9".into()),
            (f, m) => {
                if m {
                    p.push("M7".into());
                }
                if f {
                    p.push("M8".into());
                }
            }
        }
    }
    // over to where the program goes first, at the top; then down, unless the program goes back up
    // (a tool change, a stop) before it cuts
    let first_move;
    let target = match (li.target, li.cut) {
        (Some(t), _) => Some(t),
        // it feeds without moving over first: straight down where the program has the tool, if it is in
        // the air there
        (None, Some(Cut::Feed)) if state.in_air => Some((state.machine, st.coord_system, st.tool_length_offset, li.stopped)),
        (None, Some(Cut::Feed)) => {
            return Err(format!("line {} starts in the cut (the move before it is a feed, or the machine was last moved by a probing routine): start from a line where the program has the tool up", start + 1));
        }
        // nothing to cut, or a probing routine that moves the machine itself: Z up is all
        (None, _) => None,
    };
    let cs_now = st.coord_system;
    match target {
        Some((to, cs, tlo, stopped)) => {
            let mut off = interp.params.coord_offset(cs);
            off[2] += tlo;
            let w = work_of(&off, 0.0, &to);
            let mut line = String::new();
            if cs != cs_now {
                line.push_str(&format!("{} ", g5x(cs)));
            }
            line.push_str(&format!("G0 X{} Y{}", n(w[0]), n(w[1])));
            p.push(line);
            let down = !stopped && cs == st.coord_system && (tlo - st.tool_length_offset).abs() < 1e-9;
            if down {
                p.push(format!("G0 Z{}", n(w[2])));
                first_move = format!("Rapid to X{} Y{} ({}) at the top, then down to Z{}", n(w[0]), n(w[1]), g5x(cs), n(w[2]));
            } else {
                first_move = format!(
                    "Rapid to X{} Y{} ({}) at the top; the program then comes down itself, after its {}",
                    n(w[0]),
                    n(w[1]),
                    g5x(cs),
                    if li.tool_change.is_some() { "tool change" } else { "stop" }
                );
            }
        }
        None if li.cut == Some(Cut::Routine) => first_move = "None: Z goes up, then the program's probing routine moves the machine itself".into(),
        None => first_move = "None: Z goes up; nothing is cut".into(),
    }
    // the program's own modes at the start line
    let mut modes = vec![
        if st.units == Units::Inch { "G20" } else { "G21" }.to_string(),
        match st.plane {
            Plane::XY => "G17",
            Plane::ZX => "G18",
            Plane::YZ => "G19",
        }
        .to_string(),
        if st.absolute { "G90" } else { "G91" }.into(),
        if st.arc_absolute { "G90.1" } else { "G91.1" }.into(),
        if st.inverse_time { "G93" } else { "G94" }.into(),
    ];
    modes.push(g5x(st.coord_system));
    if let Some(b) = state.path_blend {
        modes.push(if b { "G64" } else { "G61" }.into());
    }
    p.push(modes.join(" "));
    if st.feed > 0.0 {
        let f = if st.inverse_time || st.units == Units::Mm { st.feed } else { st.feed / 25.4 };
        p.push(format!("F{}", n(f)));
    }
    p.push(
        match st.motion {
            MotionMode::Rapid => "G0",
            MotionMode::Linear => "G1",
            MotionMode::ArcCw => "G2",
            MotionMode::ArcCcw => "G3",
            MotionMode::Probe => "G38.2",
            _ => "G80",
        }
        .into(),
    );
    let epilogue = match stop {
        Some(_) => vec![format!("(rcnc: end of {})", name.replace(['(', ')'], "")), "G53 G0 Z0".into(), "M5".into(), "M9".into(), "M30".into()],
        None => vec![],
    };
    let coord_system = li.cut_cs.unwrap_or(st.coord_system);
    Ok(Plan {
        run: RunFrom { program: program.clone(), start, stop, preamble: p, epilogue, loaded_tool: now.loaded_tool },
        tool,
        tool_change: change,
        own_tool_change: own_change,
        coord_system,
        first_move,
        warnings,
        state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gcode::params::num;

    const OP1_TOP: &str = include_str!("../../../jobs/dmc2-testpart/op1-top.nc");
    const BASE_CYCLE: &str = include_str!("../../../jobs/ingot-slider/base-cycle.nc");
    const CHAMFER_RESTART: &str = include_str!("../../../jobs/phone-stand/op1-chamfer.nc");

    /// The controller's state: G54 at machine X100 Y120 Z-120, G55 60 mm further in X, the machine parked
    /// low and off to the side (so a start-up that moved over before lifting would show).
    fn setup() -> Setup {
        let mut params = BTreeMap::new();
        for (cs, x) in [(0u32, 100.0), (1, 160.0)] {
            params.insert(num::G54 + num::COORD_STRIDE * cs, x);
            params.insert(num::G54 + num::COORD_STRIDE * cs + 1, 120.0);
            params.insert(num::G54 + num::COORD_STRIDE * cs + 2, -120.0);
        }
        Setup { params, machine: [20.0, 30.0, -100.0, 0.0, 0.0, 0.0], ..Default::default() }
    }

    fn now(tool: u32) -> Now {
        Now { loaded_tool: tool, tool_measured: true, probe_tool: 99 }
    }

    fn names(ops: &[ProgramOp]) -> Vec<(&str, usize, usize)> {
        ops.iter().map(|o| (o.name.as_str(), o.start + 1, o.end)).collect()
    }

    #[test]
    fn splits_an_rcad_program_at_its_op_comments() {
        let ops = split_ops(OP1_TOP);
        assert_eq!(
            names(&ops),
            vec![
                ("Probe stock top", 15, 20),
                ("Probe stock centre", 21, 22),
                ("Face top 1 mm", 23, 96),
                ("Rough outline 35x72 to 11 deep", 97, 255),
                ("Finish outline, one full-height pass 35x72 to 11 deep", 256, 308),
                ("Pocket 10x28x5", 309, 381),
                ("2x locating bore 8 [to 1 mm into the back stock; op 2 opens them]", 382, 527),
                ("Slot 3.5 wide", 528, 638),
                ("Chamfer 0.5 top edges", 639, 701),
            ]
        );
        assert!(ops.iter().all(|o| o.marker == Marker::Header && o.header == o.start));
        assert_eq!(ops[3].kind.as_deref(), Some("Contour"));
    }

    #[test]
    fn a_two_station_op_starts_at_its_station_switch_and_its_stop() {
        let ops = split_ops(BASE_CYCLE);
        let at = |name: &str, n: usize| ops.iter().filter(|o| o.name == name).nth(n).unwrap_or_else(|| panic!("{name}"));
        // station 2's stock probe: from "(station 2: Base op2 top)" (line 29), its header on line 34
        let s2 = at("Probe stock top", 1);
        assert_eq!((s2.start + 1, s2.header + 1), (29, 34));
        // the bores' stop, straight before the header, is the bore probe's
        let bore = at("Probe carrier bore A", 0);
        assert_eq!((bore.start + 1, bore.header + 1), (40, 45));
        assert_eq!(BASE_CYCLE.lines().nth(bore.start).unwrap(), "(BORES PAUSE)");
        // back to station 1 for the facing
        let face = at("Face the bar top [the bases' bottoms] 0.5", 0);
        assert_eq!((face.start + 1, face.header + 1), (51, 55));
        // every line after the program's own header belongs to exactly one op, in order
        for w in ops.windows(2) {
            assert_eq!(w[0].end, w[1].start);
        }
        assert_eq!(ops.last().unwrap().end, BASE_CYCLE.lines().count());
        assert_eq!(ops.len(), 22);
    }

    #[test]
    fn a_pause_before_an_op_belongs_to_it_and_a_repeated_header_is_one_op() {
        let p = "(T - made by rCAD)\nG21\n\n(Face - Face)\nG0 X0\nG1 X1 F100\n\n(Face - Face)\nG1 X2\n\n(PAUSE before Pocket: delete down to END PAUSE to skip it)\nG53 G0 Z0\nM5\nM9\n(MSG,Turn the clamps)\nM0\n(END PAUSE)\n\n(Pocket - Pocket)\nG1 X3\nM30";
        let ops = split_ops(p);
        assert_eq!(names(&ops), vec![("Face", 4, 10), ("Pocket", 11, 21)]);
        assert_eq!(ops[1].header + 1, 19);
    }

    #[test]
    fn a_program_without_op_comments_splits_at_its_tool_changes() {
        let ops = split_ops(CHAMFER_RESTART);
        assert_eq!(
            names(&ops),
            vec![("Rough X/Y from the finished plinth: jog the probe over the middle, a few mm above it [the recess floor is Z32]", 13, 21), ("Chamfer 0.5 underside edges - Chamfer", 22, 67)]
        );
        assert!(ops.iter().all(|o| o.marker == Marker::ToolChange));
        assert_eq!(ops[1].header + 1, 26, "named by its M6");
        // moves before the first change are an op of their own; no change at all: one op
        let ops = split_ops("G0 X1\nG1 X2 F100\nT3 M6\nG1 X3\nM30");
        assert_eq!(names(&ops), vec![("Before the first tool change", 1, 2), ("Tool change to T3", 3, 5)]);
        let ops = split_ops("G0 X1\nM30");
        assert_eq!(names(&ops), vec![("Whole program", 1, 2)]);
        assert_eq!(ops[0].marker, Marker::Whole);
    }

    #[test]
    fn rcnc_op_markers_win() {
        let p = "(T - made by rCAD)\n(RCNC OP Face top - Face)\n\n(Face top - Face)\nG1 X1 F100\n(RCNC OP Slot)\nT2 M6\nG1 X2\nM30";
        let ops = split_ops(p);
        assert_eq!(names(&ops), vec![("Face top", 2, 5), ("Slot", 6, 9)]);
        assert_eq!(ops[0].kind.as_deref(), Some("Face"));
        assert!(ops.iter().all(|o| o.marker == Marker::Rcnc));
    }

    #[test]
    fn the_index_has_each_ops_tool_work_offset_and_time() {
        let (ops, err) = index(OP1_TOP, &setup(), &MachineConfig::dmc2());
        assert_eq!(err, None);
        let tools: Vec<Option<u32>> = ops.iter().map(|o| o.tool).collect();
        assert_eq!(tools, vec![Some(99), Some(99), Some(24), Some(24), Some(24), Some(24), Some(24), Some(20), Some(1)]);
        assert!(!ops[1].moves, "the second stock probe does nothing by itself");
        assert!(ops.iter().filter(|o| o.name != "Probe stock centre").all(|o| o.moves));
        assert!(ops.iter().all(|o| o.coord_system.unwrap_or(0) == 0));
        // the facing: 2400 mm/min over its passes plus the 12 s spin-up at 24000 rpm
        assert!(ops[2].seconds > 30.0 && ops[2].seconds < 90.0, "{}", ops[2].seconds);
        // rCAD's estimate for the whole program is 3:24; ours (moves, dwells, spin-ups) is in that region
        let total: f64 = ops.iter().map(|o| o.seconds).sum();
        assert!((150.0..300.0).contains(&total), "{total}");
        let (ops, _) = index(BASE_CYCLE, &setup(), &MachineConfig::dmc2());
        let g: Vec<Option<usize>> = ops.iter().filter(|o| o.moves).map(|o| o.coord_system).collect();
        assert_eq!(g.iter().filter(|c| **c == Some(1)).count(), 11, "{g:?}");
    }

    /// A hand-written program that sets every mode the start-up has to rebuild.
    const MODES: &str = "\
G20 G18 G91 G90.1 G93
G55
(RCNC Z_REFERENCE Vise)
G56
(RCNC Z_REFERENCE Gauge)
G55 G61
T3 M6
G43 H3
S12000 M4
G4 P3
M7
M8
G0 X0.1 Y0.2
G1 X0.2 F2
G1 X0.3 Z0.1 F3
G0 Y0.3
G1 Z-0.05 F4
M30
";

    fn modes_setup() -> Setup {
        let mut s = setup();
        s.tools.insert(3, gcode::Tool { length: 12.5, ..Default::default() });
        s
    }

    #[test]
    fn the_state_at_any_line_is_the_programs() {
        let mut interp = modes_setup().interpreter(MODES);
        let st = state_at(&mut interp, 16).unwrap();
        let m = &st.modal;
        assert_eq!((m.units, m.plane, m.absolute, m.arc_absolute, m.inverse_time), (Units::Inch, Plane::ZX, false, true, true));
        assert_eq!((m.coord_system, m.tool, m.tlo_tool, m.tool_length_offset), (1, 3, Some(3), 12.5));
        assert_eq!((m.spindle, m.rpm, m.flood, m.mist), (Spindle::Ccw, 12000.0, true, true));
        assert_eq!((m.motion, m.feed), (MotionMode::Rapid, 3.0), "G93: the F as written");
        assert_eq!(st.z_references, vec![(1, "Vise".to_string()), (2, "Gauge".to_string())]);
        assert_eq!((st.path_blend, st.spin_dwell, st.in_air), (Some(false), Some(3.0), true));

        // in the middle of an rCAD pocket (before its "Y21.938"): G1 at 2400 mm/min, T24 at 24000 rpm, flood on
        let mut interp = setup().interpreter(OP1_TOP);
        let st = state_at(&mut interp, 336).unwrap();
        let m = &st.modal;
        assert_eq!((m.motion, m.feed, m.tool, m.rpm, m.spindle, m.flood), (MotionMode::Linear, 2400.0, 24, 24000.0, Spindle::Cw, true));
        assert_eq!((m.units, m.coord_system, m.absolute, m.tlo_tool), (Units::Mm, 0, true, None));
        assert_eq!(st.z_references, vec![(0, "Vise".to_string())]);
        assert!(!st.in_air);
        assert_eq!(st.skipped, vec!["line 19: Find stock (the work offset it set is used as it is now)".to_string()]);
    }

    /// Run the prelude in a fresh interpreter: the modal state it leaves is the program's at the start line.
    #[test]
    fn the_preamble_rebuilds_every_mode() {
        let program = Arc::new(MODES.to_string());
        // from the G0 Y0.3 (line 16), T3 in the spindle
        let plan = plan(&program, &modes_setup(), &now(3), 15, None, "test").unwrap();
        let mut interp = modes_setup().interpreter(MODES);
        let want = state_at(&mut interp, 15).unwrap().modal;
        let mut fresh = modes_setup().interpreter(MODES);
        for l in &plan.run.preamble {
            fresh.execute_line(l).unwrap_or_else(|e| panic!("{l}: {e}"));
        }
        let got = &fresh.state;
        assert_eq!(
            (got.units, got.plane, got.absolute, got.arc_absolute, got.inverse_time, got.coord_system),
            (want.units, want.plane, want.absolute, want.arc_absolute, want.inverse_time, want.coord_system)
        );
        assert_eq!((got.tlo_tool, got.tool_length_offset, got.feed, got.motion), (want.tlo_tool, want.tool_length_offset, want.feed, want.motion));
        assert_eq!((got.spindle, got.rpm, got.flood, got.mist), (want.spindle, want.rpm, want.flood, want.mist));
        assert_eq!(got.cutter_comp, 400);
        assert!(plan.run.preamble.contains(&"(RCNC Z_REFERENCE Gauge)".to_string()));
        assert!(plan.run.preamble.contains(&"G61".to_string()) || plan.run.preamble.iter().any(|l| l.ends_with(" G61")));
        assert!(plan.run.preamble.contains(&"G4 P3".to_string()), "the program's dwell after M4");
    }

    #[test]
    fn the_preamble_for_an_op_in_the_middle_of_a_tool() {
        let program = Arc::new(OP1_TOP.to_string());
        let ops = split_ops(OP1_TOP);
        let pocket = &ops[5];
        let p = plan(&program, &setup(), &now(24), pocket.start, Some(pocket.end), &pocket.name).unwrap();
        assert_eq!(
            p.run.preamble,
            [
                "(rcnc start-up: start at line 309, Pocket 10x28x5)",
                "G21 G17 G40 G80 G90 G91.1 G94",
                "G54",
                "(RCNC Z_REFERENCE Vise)",
                "G49",
                "G53 G0 Z0",
                "S24000 M3",
                "M8",
                "G0 X-1.825 Y2.062",
                "G0 Z25",
                "G21 G17 G90 G91.1 G94 G54",
                "F2400",
                "G0",
            ]
        );
        assert_eq!(p.run.epilogue, ["(rcnc: end of Pocket 10x28x5)", "G53 G0 Z0", "M5", "M9", "M30"]);
        assert_eq!((p.run.start, p.run.stop), (308, Some(381)));
        assert_eq!((p.tool, p.tool_change, p.own_tool_change, p.coord_system), (24, false, false, 0));
        assert_eq!(p.first_move, "Rapid to X-1.825 Y2.062 (G54) at the top, then down to Z25");
        assert_eq!(p.warnings, ["Not run again: line 19: Find stock (the work offset it set is used as it is now)."]);

        // the wrong tool in: the tool change first, then Z up
        let p = plan(&program, &setup(), &now(20), pocket.start, None, &pocket.name).unwrap();
        let i = p.run.preamble.iter().position(|l| l == "T24 M6").expect("changes to T24");
        assert_eq!(p.run.preamble[i + 1], "G53 G0 Z0");
        assert!(p.tool_change && p.run.epilogue.is_empty() && p.run.stop.is_none());
    }

    #[test]
    fn an_op_that_changes_tool_itself_gets_no_second_change_and_no_spindle() {
        let program = Arc::new(OP1_TOP.to_string());
        let ops = split_ops(OP1_TOP);
        let slot = &ops[7];
        let p = plan(&program, &setup(), &now(24), slot.start, Some(slot.end), &slot.name).unwrap();
        assert!(!p.run.preamble.iter().any(|l| l.contains("M6") || l.contains("M3")), "{:#?}", p.run.preamble);
        assert!(p.own_tool_change && !p.tool_change);
        assert_eq!(p.tool, 20);
        // over at the top, not down: the program goes up for its own change first
        let xy = p.run.preamble.iter().position(|l| l == "G0 X-0.162 Y-22.268").unwrap();
        assert_eq!(p.run.preamble[xy - 1], "G53 G0 Z0");
        assert!(!p.run.preamble.iter().any(|l| l.starts_with("G0 Z")));
        // the probe op: its own M6; a probing routine moves the machine, so Z up is all
        let p = plan(&program, &setup(), &now(24), ops[0].start, None, &ops[0].name).unwrap();
        assert!(!p.run.preamble.iter().any(|l| l.contains("G0 X")));
        assert!(p.run.preamble.contains(&"M5".to_string()) && p.run.preamble.contains(&"M9".to_string()));
        // station 2's stock probe with a cutter in: the probe goes in first (its checks come from line 29 on)
        let program = Arc::new(BASE_CYCLE.to_string());
        let ops = split_ops(BASE_CYCLE);
        let s2 = ops.iter().filter(|o| o.name == "Probe stock top").nth(1).unwrap();
        let p = plan(&program, &setup(), &now(24), s2.start, Some(s2.end), &s2.name).unwrap();
        assert!(p.tool_change && p.tool == 99);
        assert!(!p.run.preamble.iter().any(|l| l.contains("M3") || l.contains("M8")));
    }

    #[test]
    fn refuses_to_start_in_the_cut_or_under_compensation() {
        let program = Arc::new(OP1_TOP.to_string());
        let e = plan(&program, &setup(), &now(24), 336, None, "x").unwrap_err();
        assert!(e.contains("starts in the cut"), "{e}");
        let program = Arc::new("G0 X0 Y0\nG41 D0 G1 X1 F100\nG1 X2\nG40\nM30".to_string());
        let e = plan(&program, &setup(), &now(0), 2, None, "x").unwrap_err();
        assert!(e.contains("cutter compensation"), "{e}");
        let program = Arc::new("G0 X0\nM98 P100\nM30\nO100\nG0 X1\nM99".to_string());
        assert!(plan(&program, &setup(), &now(0), 2, None, "x").unwrap_err().contains("subprograms"));
    }

    /// Ops (with their lines) a program makes, run from the top or from a window.
    fn run_ops(program: &str, window: Option<&RunFrom>) -> Vec<(usize, Op)> {
        let mut interp = setup().interpreter(program);
        if let Some(r) = window {
            interp.start_window(r.start, r.preamble.clone(), r.stop, r.epilogue.clone()).unwrap();
        }
        let mut out = vec![];
        while let Some(step) = interp.next_step().unwrap() {
            for op in step.ops {
                if let Op::Probe { to, .. } = &op {
                    interp.probe_result(*to);
                }
                out.push((step.line, op));
            }
        }
        out
    }

    fn cuts(op: &Op) -> bool {
        matches!(op, Op::Linear { .. } | Op::Arc { .. } | Op::Probe { .. } | Op::FindStock(_) | Op::FindBores(_) | Op::ProbeZ(_))
    }

    /// Spindle, coolant and the last position from a list of ops.
    fn machine_state(ops: &[(usize, Op)], from: Axes) -> (Spindle, f64, bool, bool, Axes) {
        let mut s = (Spindle::Off, 0.0, false, false, from);
        for (_, op) in ops {
            match op {
                Op::Spindle { state, rpm } => (s.0, s.1) = (*state, *rpm),
                Op::Coolant { flood, mist } => (s.2, s.3) = (*flood, *mist),
                Op::ProgramEnd => (s.0, s.2, s.3) = (Spindle::Off, false, false),
                Op::Rapid { to } | Op::Linear { to, .. } | Op::Arc { to, .. } | Op::Probe { to, .. } => s.4 = *to,
                _ => {}
            }
        }
        s
    }

    /// From every op of the real files, to the end and op by op: from the first cut on, the run from
    /// the op makes exactly the moves the whole program makes there, with the spindle, coolant and
    /// position the same when it gets there. Before it, the start-up moves only at the top (machine Z0)
    /// or straight down from there.
    #[test]
    fn a_run_from_any_op_cuts_what_the_whole_program_cuts_from_there() {
        for program in [OP1_TOP, BASE_CYCLE, CHAMFER_RESTART] {
            let text = Arc::new(program.to_string());
            let full = run_ops(program, None);
            for op in split_ops(program) {
                for stop in [None, Some(op.end)] {
                    let full_tail: Vec<(usize, Op)> =
                        full.iter().filter(|(l, _)| *l >= op.start && stop.is_none_or(|s| *l < s)).cloned().collect();
                    let Some(cut) = full_tail.iter().position(|(_, o)| cuts(o)) else { continue };
                    let full_cut_at = full.iter().position(|(l, _)| *l >= op.start).unwrap() + cut;
                    // the tool the program has at the cut is in the spindle: no tool change in either
                    let tool_then = full[..full_cut_at].iter().rev().find_map(|(_, o)| if let Op::ToolChange { tool } = o { Some(*tool) } else { None }).unwrap_or(0);
                    let loaded = if op.start == 0 { 0 } else { tool_then };
                    let p = plan(&text, &setup(), &now(loaded), op.start, stop, &op.name).unwrap_or_else(|e| panic!("{}: {e}", op.name));
                    let mine = run_ops(program, Some(&p.run));
                    let my_cut = mine.iter().position(|(_, o)| cuts(o)).unwrap_or_else(|| panic!("{}: never cuts", op.name));
                    let what = format!("{} ({:?})", op.name, stop);
                    // the same from the first cut to the op's end (to the program's end: all of it)
                    let theirs: Vec<&(usize, Op)> = full_tail[cut..].iter().collect();
                    let ours: Vec<&(usize, Op)> = mine[my_cut..].iter().take(theirs.len()).collect();
                    assert_eq!(ours, theirs, "{what}");
                    let at_full = machine_state(&full[..full_cut_at], setup().machine);
                    let at_mine = machine_state(&mine[..my_cut], setup().machine);
                    // the probe's spindle and coolant: the probe ops' own M5/M9 leave both off in both
                    assert_eq!((at_mine.0, at_mine.1, at_mine.2, at_mine.3), (at_full.0, at_full.1, at_full.2, at_full.3), "{what}");
                    for i in 0..3 {
                        assert!((at_mine.4[i] - at_full.4[i]).abs() < 1e-9, "{what}: at {:?}, the program at {:?}", at_mine.4, at_full.4);
                    }
                    // the start-up (the ops reported on the start line): Z up before anything else moves, X/Y
                    // only at the top
                    let mut pos = setup().machine;
                    for (_, o) in mine[..my_cut].iter().take_while(|(l, _)| *l == op.start) {
                        if let Op::Rapid { to } = o {
                            let xy = (to[0] - pos[0]).abs() > 1e-9 || (to[1] - pos[1]).abs() > 1e-9;
                            assert!(!xy || pos[2].abs() < 1e-9, "{what}: X/Y move at machine Z{}", pos[2]);
                            pos = *to;
                        }
                    }
                    // only this op: it ends at the top with the spindle and coolant off
                    if stop.is_some() && op.end < program.lines().count() {
                        let end = machine_state(&mine, setup().machine);
                        assert_eq!((end.0, end.2, end.3), (Spindle::Off, false, false), "{what}");
                        assert!(end.4[2].abs() < 1e-9, "{what}: ends at machine Z{}", end.4[2]);
                        assert!(mine.iter().all(|(l, _)| *l < op.end), "{what}: ran past the op");
                    }
                }
            }
        }
    }
}
