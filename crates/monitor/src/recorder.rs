//! Turns the controller's snapshots into journal records and the live view.
//!
//! It only ever reads snapshots: each one the controller publishes (every 5 ms) comes in over the tap, and
//! the recorder compares it with the one before to see what happened: a run starting and ending, the line
//! the board is on, an op starting, a tool change or measurement, the spindle, overrides, holds and pauses,
//! probe results, inputs changing, alarms and E-stop, and every message the controller logs (the
//! listening and VFD holds among them). Runs on the monitor thread, never on the controller's.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

use gcode::Spindle;
use machine::runfrom::{self, ProgramOp, Setup};
use machine::{Mode, Snapshot};
use serde_json::{json, Value};

use crate::journal::{self, Journal, Progress};

/// The spindle's VFD readings, from the UI (the RS-485 link lives there).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VfdSample {
    /// From the output frequency and the motor's poles.
    pub rpm: Option<f64>,
    pub hz: Option<f64>,
    pub set_hz: Option<f64>,
    pub amps: Option<f64>,
    /// Apparent power, √3 V I.
    pub va: Option<f64>,
}

/// Records kept for the live page's "recent events".
const RECENT: usize = 60;
/// Executing lines are written out at most this often (and before any other record).
const LINES_EVERY: f64 = 0.5;
/// The spindle's commanded and measured speed and load, while it runs.
const SPINDLE_EVERY: f64 = 1.0;
/// A gap this long between two controller snapshots is a stall worth writing down.
const GAP: f64 = 0.5;

struct Run {
    id: String,
    journal: Option<Journal>,
    start_wall: f64,
    start_ct: f64,
    program: Arc<String>,
    name: String,
    /// Byte offset of each line's start.
    line_starts: Vec<usize>,
    ops: Vec<ProgramOp>,
    /// The ops with their estimated times, worked out on a helper thread.
    timed: mpsc::Receiver<Vec<ProgramOp>>,
    op_seconds: Option<Vec<f64>>,
    cur_op: Option<usize>,
    /// 1-based lines.
    progress: Progress,
    pending: Vec<usize>,
    lines_at: f64,
    spindle_at: f64,
    adaptive: f64,
    adaptive_at: f64,
    finished: bool,
    queued: Option<usize>,
    window: Option<(usize, Option<usize>)>,
}

/// The last run, for the live page once it's over.
#[derive(Debug, Clone)]
pub struct Ended {
    pub id: String,
    pub program: String,
    pub result: String,
    pub message: Option<String>,
    pub last_done: Option<usize>,
    pub executing: Option<usize>,
    pub end_wall: f64,
}

pub struct Recorder {
    runs_dir: Option<PathBuf>,
    version: String,
    prev: Option<Arc<Snapshot>>,
    run: Option<Run>,
    program_path: Option<PathBuf>,
    vfd: Option<(f64, VfdSample)>,
    recent: VecDeque<Value>,
    dropped: Option<Arc<AtomicU64>>,
    dropped_seen: u64,
    pub last_run: Option<Ended>,
    /// Journal write errors, latest first (shown on the live page).
    pub error: Option<String>,
    /// The journal being written, for a crash note.
    pub current_path: Option<PathBuf>,
}

impl Recorder {
    /// Journals go in `runs_dir` (None: no journal, only the live view).
    pub fn new(runs_dir: Option<PathBuf>, version: &str) -> Recorder {
        Recorder {
            runs_dir,
            version: version.into(),
            prev: None,
            run: None,
            program_path: None,
            vfd: None,
            recent: VecDeque::new(),
            dropped: None,
            dropped_seen: 0,
            last_run: None,
            error: None,
            current_path: None,
        }
    }

    /// Count of snapshots the controller dropped because the monitor was behind.
    pub fn watch_dropped(&mut self, dropped: Arc<AtomicU64>) {
        self.dropped = Some(dropped);
    }

    pub fn set_program_path(&mut self, path: Option<PathBuf>) {
        self.program_path = path;
    }

    pub fn set_vfd(&mut self, now: f64, sample: Option<VfdSample>) {
        self.vfd = sample.map(|s| (now, s));
    }

    pub fn running(&self) -> bool {
        self.run.is_some()
    }

    pub fn latest(&self) -> Option<&Arc<Snapshot>> {
        self.prev.as_ref()
    }

    /// Take the next snapshot. `now` is the wall clock, unix seconds.
    pub fn observe(&mut self, snap: Arc<Snapshot>, now: f64) {
        let prev = self.prev.take();
        if let Some(d) = &self.dropped {
            let n = d.load(Ordering::Relaxed);
            if n > self.dropped_seen {
                let missed = n - self.dropped_seen;
                self.dropped_seen = n;
                self.event(now, "snapshots_dropped", json!({"count": missed, "note": "the monitor fell behind; lines in this gap may be missing"}), false);
            }
        }
        if let Some(p) = &prev {
            let gap = snap.time - p.time;
            if gap > GAP {
                let fields = json!({"seconds": round(gap, 3), "executing": self.run.as_ref().and_then(|r| r.progress.executing)});
                self.event(now, "controller_gap", fields, false);
            }
        }
        if self.run.is_none() && snap.mode == Mode::Running && snap.line.is_some() {
            self.start_run(&snap, now);
        }
        if let Some(p) = &prev {
            self.compare(p, &snap, now);
        }
        // the line, after the changes that came with it and before the messages it caused
        if let (Some(run), Some(line)) = (&mut self.run, snap.line) {
            run.queued = snap.queued_line.map(|q| q + 1);
            if run.progress.executing != Some(line + 1) {
                run.progress.reach(line + 1);
                run.pending.push(line + 1);
                let ops = op_changes(run, line);
                for (ev, fields) in ops {
                    self.event(now, ev, fields, false);
                }
            }
        }
        if let Some(p) = &prev {
            for msg in new_log_lines(&p.log, &snap.log) {
                if msg == "Program finished" {
                    if let Some(r) = &mut self.run {
                        r.finished = true;
                    }
                }
                let level = log_level(&msg);
                let urgent = level == "alarm";
                self.event(now, "log", json!({"level": level, "text": msg}), urgent);
            }
        }
        if let Some(run) = &mut self.run {
            run.window = snap.run_window.or(run.window);
            if let Ok(timed) = run.timed.try_recv() {
                run.op_seconds = Some(timed.iter().map(|o| o.seconds).collect());
            }
        }
        if self.run.is_some() {
            // after "Program finished" the job is done: what follows (the tool rack putting the tool away)
            // can still fail, but the run stays completed, with the alarm as its message
            let finished = self.run.as_ref().is_some_and(|r| r.finished);
            let ended = match snap.mode {
                Mode::Idle => Some(if finished { "completed" } else { "stopped" }),
                Mode::Alarm | Mode::EStop | Mode::Disconnected if finished => Some("completed"),
                Mode::Alarm => Some("alarm"),
                Mode::EStop => Some("estop"),
                Mode::Disconnected => Some("disconnected"),
                _ => None,
            };
            if let Some(result) = ended {
                let message = match result {
                    "alarm" | "estop" | "disconnected" => snap.alarm.clone(),
                    "completed" if snap.mode != Mode::Idle => {
                        Some(format!("the program finished; after it: {}", snap.alarm.clone().unwrap_or_else(|| format!("{:?}", snap.mode))))
                    }
                    "stopped" => Some("stopped before the end (Stop, or a run that ended early)".into()),
                    _ => None,
                };
                self.end_run(&snap, now, result, message);
            }
        }
        if self.run.is_some() {
            self.spindle_sample(&snap, now);
        }
        self.prev = Some(snap);
        self.tick(now);
    }

    /// Write out lines seen and sync the journal when they're due (the monitor calls this often).
    pub fn tick(&mut self, now: f64) {
        let due = self.run.as_ref().is_some_and(|r| !r.pending.is_empty() && now - r.lines_at >= LINES_EVERY);
        if due {
            self.flush_lines(now);
        }
        if let Some(Some(j)) = self.run.as_mut().map(|r| r.journal.as_mut()) {
            if let Err(e) = j.tick() {
                self.error = Some(format!("journal: {e}"));
            }
        }
    }

    /// rcnc is closing, or has crashed (`crashed`: what happened) and is closing.
    pub fn shut_down(&mut self, now: f64, crashed: Option<String>) {
        if let Some(snap) = self.prev.clone() {
            if self.run.is_some() {
                match crashed {
                    Some(m) => self.end_run(&snap, now, "crashed", Some(m)),
                    None => self.end_run(&snap, now, "quit", Some("rcnc closed while the program was running (the controller stops the machine when it closes)".into())),
                }
            }
        }
    }

    fn start_run(&mut self, s: &Snapshot, now: f64) {
        let name = s.program_name.clone().unwrap_or_else(|| "program".into());
        let file = journal::file_name(now, &name);
        let id = file.trim_end_matches(".jsonl").to_string();
        let program = s.program.clone();
        let mut line_starts = vec![0];
        line_starts.extend(program.match_indices('\n').map(|(i, _)| i + 1).filter(|&i| i < program.len()));
        let ops = runfrom::split_ops(&program);
        // the ops' times need a pass of the interpreter: on a thread of its own, a big program takes seconds
        let (tx, timed) = mpsc::channel();
        {
            let (program, setup, config) = (program.clone(), Setup::from_snapshot(s), s.config.clone());
            let _ = std::thread::Builder::new().name("monitor-index".into()).spawn(move || {
                let _ = tx.send(runfrom::index(&program, &setup, &config).0);
            });
        }
        let mut journal = None;
        let mut copy = None;
        if let (Some(dir), true) = (&self.runs_dir, s.config.monitor.journal) {
            prune(dir, s.config.monitor.keep_runs);
            match Journal::create(&dir.join(&file)) {
                Ok(j) => {
                    self.current_path = Some(j.path().to_path_buf());
                    journal = Some(j);
                }
                Err(e) => self.error = Some(format!("journal {}: {e}", dir.join(&file).display())),
            }
            // the exact program that ran, beside its journal (the toolpath view and the error context read it)
            let nc = format!("{id}.nc");
            match std::fs::write(dir.join(&nc), program.as_bytes()) {
                Ok(()) => copy = Some(nc),
                Err(e) => self.error = Some(format!("program copy: {e}")),
            }
        }
        let path = self.program_path.as_ref().map(|p| p.display().to_string());
        let ops_json: Vec<Value> = ops.iter().enumerate().map(|(i, o)| op_json(i, o)).collect();
        let fields = json!({
            "id": id,
            "rcnc": self.version,
            "program": name,
            "path": path,
            "hash": format!("fnv1a64:{}", journal::fnv64(program.as_bytes())),
            "bytes": program.len(),
            "lines": line_starts.len(),
            "copy": copy,
            "air_cut": s.air_cut,
            "run_window": s.run_window.map(|(a, b)| json!({"start": a + 1, "stop_before": b.map(|b| b + 1)})),
            "start_line": s.line.map(|l| l + 1),
            "tool": s.tool,
            "loaded_tool": s.loaded_tool,
            "tool_measured": s.tool_measured,
            "tool_length_offset": round(s.tool_length_offset, 4),
            "coord_system": format!("G{}", 54 + s.coord_system),
            "work_offsets": s.work_offsets.iter().map(xyz).collect::<Vec<_>>(),
            "g92": xyz(&s.g92),
            "position": pos(s),
            "tools": s.tools,
            "params": s.params.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "ops": ops_json,
            "machine": machine_summary(s),
            "config": s.config,
        });
        self.run = Some(Run {
            id,
            journal,
            start_wall: now,
            start_ct: s.time,
            program,
            name,
            line_starts,
            ops,
            timed,
            op_seconds: None,
            cur_op: None,
            progress: Progress::default(),
            pending: vec![],
            lines_at: now,
            spindle_at: f64::NEG_INFINITY,
            adaptive: s.adaptive_feed,
            adaptive_at: now,
            finished: false,
            queued: None,
            window: s.run_window,
        });
        self.event(now, "run_start", fields, true);
    }

    fn end_run(&mut self, s: &Snapshot, now: f64, result: &str, message: Option<String>) {
        let Some(run) = self.run.as_mut() else { return };
        if result == "completed" {
            run.progress.complete();
        }
        self.flush_lines(now);
        let run = self.run.as_mut().unwrap();
        let mut evs = vec![];
        if let Some(c) = run.cur_op.take() {
            let o = &run.ops[c];
            evs.push(("op_end", json!({"op": c + 1, "name": o.name, "completed": result == "completed", "last_done": run.progress.last_done})));
        }
        for (ev, f) in evs {
            self.event(now, ev, f, false);
        }
        let run = self.run.as_ref().unwrap();
        let executing = run.progress.executing;
        let fields = json!({
            "result": result,
            "message": message,
            "executing": executing,
            "executing_text": executing.and_then(|l| line_text(run, l)),
            "last_done": run.progress.last_done,
            "queued": run.queued,
            "lines_done": run.progress.done_count(),
            "seconds": round(s.time - run.start_ct, 1),
            "position": pos(s),
            "tool": s.tool,
        });
        self.event(now, "run_end", fields, true);
        let run = self.run.take().unwrap();
        self.last_run = Some(Ended {
            id: run.id,
            program: run.name,
            result: result.into(),
            message,
            last_done: run.progress.last_done,
            executing,
            end_wall: now,
        });
        self.current_path = None;
    }

    /// What changed from `p` to `s`.
    fn compare(&mut self, p: &Snapshot, s: &Snapshot, now: f64) {
        let at = self.where_now(s);
        if p.mode != s.mode {
            self.event(now, "mode", json!({"from": format!("{:?}", p.mode), "to": format!("{:?}", s.mode)}), false);
            if s.mode == Mode::EStop {
                let mut f = at.clone();
                f["input"] = json!(s.estop_input);
                f["message"] = json!(s.alarm);
                self.event(now, "estop", f, true);
            }
        }
        if s.alarm.is_some() && s.alarm != p.alarm {
            let mut f = at.clone();
            f["message"] = json!(s.alarm);
            f["mode"] = json!(format!("{:?}", s.mode));
            self.event(now, "alarm", f, true);
        }
        if p.hold != s.hold {
            let mut f = at.clone();
            f["on"] = json!(s.hold);
            self.event(now, "hold", f, false);
        }
        if p.paused != s.paused {
            match &s.paused {
                Some(m) => {
                    let mut f = at.clone();
                    f["message"] = json!(m);
                    self.event(now, "pause", f, false)
                }
                None => self.event(now, "resume", at.clone(), false),
            }
        }
        if s.stopping && !p.stopping {
            self.event(now, "stopping", at.clone(), false);
        }
        if s.last_probe != p.last_probe {
            if let Some(r) = &s.last_probe {
                self.event(now, "probe", json!({"result": r, "line": at["executing"]}), false);
            }
        }
        if s.loaded_tool != p.loaded_tool || s.tool != p.tool {
            let t = s.tools.get(&s.loaded_tool);
            let f = json!({
                "from": p.loaded_tool, "to": s.loaded_tool, "selected": s.tool,
                "length": t.map(|t| round(t.length, 4)), "length_wear": t.map(|t| t.length_wear),
                "diameter": t.map(|t| t.diameter), "diameter_wear": t.map(|t| t.diameter_wear),
                "measured": s.tool_measured, "line": at["executing"],
            });
            self.event(now, "tool_change", f, false);
        }
        if s.tool_measured && !p.tool_measured {
            let t = s.tools.get(&s.loaded_tool);
            let f = json!({
                "tool": s.loaded_tool, "length": t.map(|t| round(t.length, 4)), "length_wear": t.map(|t| t.length_wear),
                "z_wear": s.z_wear.map(|(_, w)| w), "line": at["executing"],
            });
            self.event(now, "tool_measured", f, false);
        }
        if (s.tool_length_offset - p.tool_length_offset).abs() > 1e-9 || (s.tlo_wear - p.tlo_wear).abs() > 1e-9 {
            let f = json!({"tool": s.tool, "tlo": round(s.tool_length_offset, 4), "wear": s.tlo_wear, "line": at["executing"]});
            self.event(now, "tool_length_offset", f, false);
        }
        if s.comp_wear != p.comp_wear {
            self.event(now, "comp_wear", json!({"radius": s.comp_wear, "line": at["executing"]}), false);
        }
        if s.coord_system != p.coord_system {
            self.event(now, "coord_system", json!({"system": format!("G{}", 54 + s.coord_system), "line": at["executing"]}), false);
        }
        if s.work_offsets != p.work_offsets {
            let changed: Vec<Value> = (0..6)
                .filter(|&i| s.work_offsets[i] != p.work_offsets[i])
                .map(|i| json!({"system": format!("G{}", 54 + i), "offset": xyz(&s.work_offsets[i])}))
                .collect();
            self.event(now, "work_offset", json!({"changed": changed, "line": at["executing"]}), false);
        }
        if p.spindle != s.spindle || (p.rpm - s.rpm).abs() > 0.5 {
            let f = json!({"state": spindle_name(s.spindle), "rpm": round(s.rpm, 0), "override": s.spindle_override, "line": at["executing"]});
            self.event(now, "spindle_command", f, false);
        }
        if p.flood != s.flood || p.mist != s.mist {
            self.event(now, "coolant", json!({"flood": s.flood, "mist": s.mist}), false);
        }
        if p.feed_override != s.feed_override || p.rapid_override != s.rapid_override || p.spindle_override != s.spindle_override {
            let f = json!({"feed": s.feed_override, "rapid": s.rapid_override, "spindle": s.spindle_override, "line": at["executing"]});
            self.event(now, "override", f, false);
        }
        if let Some(run) = &mut self.run {
            let moved = (s.adaptive_feed - run.adaptive).abs();
            if moved > 0.0 && (moved >= 0.05 || s.adaptive_feed == 1.0) && now - run.adaptive_at >= 0.5 {
                run.adaptive = s.adaptive_feed;
                run.adaptive_at = now;
                self.event(now, "adaptive_feed", json!({"share": round(s.adaptive_feed, 3), "line": at["executing"]}), false);
            }
        }
        if p.air_cut != s.air_cut {
            self.event(now, "air_cut", json!({"lift": s.air_cut}), false);
        }
        if p.inputs != s.inputs || p.config.input_rows(0).len() != s.config.input_rows(0).len() {
            let (a, b) = (p.config.input_rows(p.inputs), s.config.input_rows(s.inputs));
            for (x, y) in a.iter().zip(&b) {
                if x.name == y.name && x.active != y.active {
                    let mut f = at.clone();
                    f["name"] = json!(y.name);
                    f["active"] = json!(y.active);
                    // a home switch or the probe tripping in a program is worth a look
                    f["while"] = json!(format!("{:?}", s.mode));
                    self.event(now, "input", f, y.name == "E-stop" && y.active);
                }
            }
        }
        if s.homed != p.homed {
            self.event(now, "homed", json!({"axes": s.homed}), false);
        }
        if s.board != p.board {
            self.event(now, "board", json!({"connected": s.board.is_some(), "firmware": s.board.as_ref().map(|b| b.firmware.clone())}), false);
        }
    }

    fn spindle_sample(&mut self, s: &Snapshot, now: f64) {
        let vfd = self.vfd.filter(|(t, _)| now - t < 3.0).map(|(_, v)| v);
        let spinning = s.spindle != Spindle::Off || vfd.is_some_and(|v| v.hz.unwrap_or(0.0) > 1.0);
        let Some(run) = &mut self.run else { return };
        if !spinning || now - run.spindle_at < SPINDLE_EVERY {
            return;
        }
        run.spindle_at = now;
        let f = json!({
            "commanded_rpm": if s.spindle == Spindle::Off { 0.0 } else { round(s.rpm, 0) },
            "override": s.spindle_override,
            "vfd_rpm": vfd.and_then(|v| v.rpm).map(|v| round(v, 0)),
            "vfd_hz": vfd.and_then(|v| v.hz).map(|v| round(v, 1)),
            "vfd_set_hz": vfd.and_then(|v| v.set_hz).map(|v| round(v, 1)),
            "amps": vfd.and_then(|v| v.amps).map(|v| round(v, 2)),
            "va": vfd.and_then(|v| v.va).map(|v| round(v, 0)),
            "feed": round(s.velocity, 0),
            "line": run.progress.executing,
        });
        self.event(now, "spindle", f, false);
    }

    /// The line and position fields that go with an event.
    fn where_now(&self, s: &Snapshot) -> Value {
        let run = self.run.as_ref();
        let executing = run.and_then(|r| r.progress.executing);
        json!({
            "executing": executing,
            "executing_text": run.zip(executing).and_then(|(r, l)| line_text(r, l)),
            "last_done": run.and_then(|r| r.progress.last_done),
            "queued": run.and_then(|r| r.queued),
            "position": pos(s),
            "tool": s.tool,
            "spindle_rpm": if s.spindle == Spindle::Off { 0.0 } else { round(s.rpm, 0) },
            "feed": round(s.velocity, 0),
        })
    }

    fn flush_lines(&mut self, now: f64) {
        let Some(run) = self.run.as_mut() else { return };
        if run.pending.is_empty() {
            return;
        }
        let reached = std::mem::take(&mut run.pending);
        run.lines_at = now;
        let s = self.prev.as_ref();
        let f = json!({
            "reached": reached,
            "executing": run.progress.executing,
            "last_done": run.progress.last_done,
            "queued": run.queued,
            "work": s.map(|s| xyz3(&s.work)),
            "feed": s.map(|s| round(s.velocity, 0)),
        });
        self.write(now, "lines", f, false);
    }

    /// A record: in the run's journal (after any lines waiting), and in the recent events.
    fn event(&mut self, now: f64, ev: &str, fields: Value, urgent: bool) {
        if ev != "lines" {
            self.flush_lines(now);
        }
        self.write(now, ev, fields, urgent);
    }

    fn write(&mut self, now: f64, ev: &str, fields: Value, urgent: bool) {
        // the periodic records stay in the journal only
        if !matches!(ev, "lines" | "spindle") {
            let mut r = fields.clone();
            if let Value::Object(m) = &mut r {
                m.remove("config");
                m.remove("tools");
                m.remove("params");
                m.remove("ops");
                m.insert("t".into(), json!(now));
                m.insert("ev".into(), json!(ev));
            }
            self.recent.push_back(r);
            while self.recent.len() > RECENT {
                self.recent.pop_front();
            }
        }
        if let Some(Some(j)) = self.run.as_mut().map(|r| r.journal.as_mut()) {
            if let Err(e) = j.write(now, ev, fields, urgent) {
                self.error = Some(format!("journal: {e}"));
            }
        }
    }

    /// The live view, as the page shows it.
    pub fn live(&self, now: f64, server: &str) -> Value {
        let Some(s) = self.prev.as_ref() else {
            return json!({"rcnc": self.version, "connected": false, "state": "starting", "server": server, "now": now});
        };
        let run = self.run.as_ref().map(|r| {
            let executing = r.progress.executing;
            let context = executing.map(|l| context(r, l, 8)).unwrap_or_default();
            let (fraction, total, left) = progress(r);
            let ops: Vec<Value> = r
                .ops
                .iter()
                .enumerate()
                .map(|(i, o)| {
                    let state = if Some(i) == r.cur_op {
                        "running"
                    } else if r.progress.is_done(o.end) {
                        "done"
                    } else if executing.is_some_and(|e| e > o.end) {
                        "passed"
                    } else {
                        "pending"
                    };
                    let mut v = op_json(i, o);
                    v["state"] = json!(state);
                    v["seconds"] = json!(r.op_seconds.as_ref().and_then(|t| t.get(i)).map(|t| round(*t, 0)));
                    v
                })
                .collect();
            json!({
                "id": r.id,
                "program": r.name,
                "started": r.start_wall,
                "elapsed": round(s.time - r.start_ct, 1),
                "executing": executing,
                "executing_text": executing.and_then(|l| line_text(r, l)),
                "queued": r.queued,
                "last_done": r.progress.last_done,
                "lines": r.line_starts.len(),
                "done_ranges": r.progress.done_ranges(),
                "context": context,
                "op": r.cur_op.map(|i| op_json(i, &r.ops[i])),
                "ops": ops,
                "fraction": fraction.map(|f| round(f, 4)),
                "estimate_total": total.map(|t| round(t, 0)),
                "estimate_left": left.map(|t| round(t, 0)),
                "window": r.window.map(|(a, b)| json!({"start": a + 1, "stop_before": b.map(|b| b + 1)})),
            })
        });
        let vfd = self.vfd.filter(|(t, _)| now - t < 3.0).map(|(_, v)| {
            json!({"rpm": v.rpm.map(|x| round(x, 0)), "hz": v.hz.map(|x| round(x, 1)), "set_hz": v.set_hz.map(|x| round(x, 1)), "amps": v.amps.map(|x| round(x, 2)), "va": v.va.map(|x| round(x, 0))})
        });
        let inputs: Vec<Value> = s.config.input_rows(s.inputs).into_iter().map(|r| json!({"name": r.name, "active": r.active, "pin": r.input.pin})).collect();
        let log: Vec<&String> = s.log.iter().rev().take(30).collect();
        let t = s.tools.get(&s.loaded_tool);
        json!({
            "rcnc": self.version,
            "now": now,
            "server": server,
            "journal_error": self.error,
            "connected": s.mode != Mode::Disconnected,
            "board": s.board.as_ref().map(|b| format!("{} {}", b.name, b.firmware)),
            "state": format!("{:?}", s.mode),
            "alarm": s.alarm,
            "hold": s.hold,
            "paused": s.paused,
            "stopping": s.stopping,
            "program": s.program_name,
            "line_note": "executing = the board's own line, from the segments it has played; queued = read ahead into the planner and the board's queue, not cut yet",
            "run": run,
            "last_run": self.last_run.as_ref().map(|e| json!({"id": e.id, "program": e.program, "result": e.result, "message": e.message, "last_done": e.last_done, "executing": e.executing, "ended": e.end_wall})),
            "machine": xyz(&s.machine),
            "work": xyz(&s.work),
            "coord_system": format!("G{}", 54 + s.coord_system),
            "homed": s.homed[..3].to_vec(),
            "modal": s.modal,
            "tool": s.tool,
            "loaded_tool": s.loaded_tool,
            "tool_description": t.map(|t| t.description.clone()),
            "tool_diameter": t.map(|t| t.diameter),
            "tool_measured": s.tool_measured,
            "tlo": round(s.tool_length_offset, 4),
            "tlo_wear": s.tlo_wear,
            "spindle": {"state": spindle_name(s.spindle), "rpm": round(s.rpm, 0), "override": s.spindle_override, "vfd": vfd},
            "feed": {"programmed": round(s.feed_rate, 0), "actual": round(s.velocity, 0), "override": s.feed_override, "rapid_override": s.rapid_override, "adaptive": round(s.adaptive_feed, 3)},
            "coolant": {"flood": s.flood, "mist": s.mist},
            "air_cut": s.air_cut,
            "inputs": inputs,
            "estop_input": s.estop_input,
            "probe_active": s.probe_active,
            "last_probe": s.last_probe,
            "tool_change": s.tool_change.as_ref().map(|t| format!("{:?}", t.stage)),
            "log": log,
            "events": self.recent.iter().rev().take(40).collect::<Vec<_>>(),
            "controller_time": s.time,
        })
    }
}

/// Op starts and ends when the board went on to `line` (0-based).
fn op_changes(run: &mut Run, line: usize) -> Vec<(&'static str, Value)> {
    let mut out = vec![];
    let new = run.ops.iter().position(|o| o.contains(line));
    if new == run.cur_op {
        return out;
    }
    let last_done = run.progress.last_done;
    if let Some(c) = run.cur_op {
        let o = &run.ops[c];
        out.push(("op_end", json!({"op": c + 1, "name": o.name, "completed": new.is_some_and(|n| n > c), "last_done": last_done})));
        // ops too short to be seen between two looks, passed going forward
        if let Some(n) = new {
            for i in c + 1..n {
                let o = &run.ops[i];
                out.push(("op_start", json!({"op": i + 1, "name": o.name, "kind": o.kind, "tool": o.tool, "start": o.start + 1, "end": o.end, "seen": false})));
                out.push(("op_end", json!({"op": i + 1, "name": o.name, "completed": true, "last_done": last_done})));
            }
        }
    }
    if let Some(n) = new {
        let o = &run.ops[n];
        out.push(("op_start", json!({"op": n + 1, "name": o.name, "kind": o.kind, "tool": o.tool, "start": o.start + 1, "end": o.end})));
    }
    run.cur_op = new;
    out
}

fn op_json(i: usize, o: &ProgramOp) -> Value {
    json!({"op": i + 1, "name": o.name, "kind": o.kind, "tool": o.tool, "start": o.start + 1, "end": o.end, "coord_system": o.coord_system.map(|c| format!("G{}", 54 + c))})
}

/// How far through the run, the estimated total and the time left (seconds), from the op times.
fn progress(r: &Run) -> (Option<f64>, Option<f64>, Option<f64>) {
    let lines = r.line_starts.len().max(1) as f64;
    let Some(exec) = r.progress.executing else { return (None, None, None) };
    let (from, to) = match r.window {
        Some((a, b)) => (a, b.unwrap_or(usize::MAX)),
        None => (0, usize::MAX),
    };
    let Some(secs) = &r.op_seconds else {
        let span = (to.min(lines as usize) - from) as f64;
        return (Some(((exec - 1).saturating_sub(from) as f64 / span.max(1.0)).clamp(0.0, 1.0)), None, None);
    };
    let (mut total, mut done) = (0.0, 0.0);
    for (o, t) in r.ops.iter().zip(secs) {
        if o.end <= from || o.start >= to {
            continue;
        }
        total += t;
        let line0 = exec - 1;
        if line0 >= o.end {
            done += t;
        } else if o.contains(line0) {
            done += t * (line0 - o.start.max(from)) as f64 / (o.end - o.start.max(from)).max(1) as f64;
        }
    }
    if total <= 0.0 {
        return (None, None, None);
    }
    (Some((done / total).clamp(0.0, 1.0)), Some(total), Some((total - done).max(0.0)))
}

/// The text of a 1-based line.
fn line_text(r: &Run, line: usize) -> Option<String> {
    let i = line.checked_sub(1)?;
    let start = *r.line_starts.get(i)?;
    let end = r.line_starts.get(i + 1).copied().unwrap_or(r.program.len());
    Some(r.program[start..end].trim_end().chars().take(200).collect())
}

/// The lines around a 1-based line: `[[line, text], ..]`.
fn context(r: &Run, line: usize, around: usize) -> Vec<Value> {
    let lo = line.saturating_sub(around).max(1);
    let hi = (line + around).min(r.line_starts.len());
    (lo..=hi).filter_map(|l| line_text(r, l).map(|t| json!([l, t]))).collect()
}

/// Lines added to the controller's message log since `old` (it adds at the back and drops from the front).
pub fn new_log_lines(old: &Arc<VecDeque<String>>, new: &Arc<VecDeque<String>>) -> Vec<String> {
    if Arc::ptr_eq(old, new) {
        return vec![];
    }
    // the fewest new lines k for which the lines before them are the end of `old`
    for k in 0..=new.len() {
        let before = new.len() - k;
        if before <= old.len() && new.iter().take(before).eq(old.iter().skip(old.len() - before)) {
            return new.iter().skip(before).cloned().collect();
        }
    }
    new.iter().cloned().collect()
}

pub fn log_level(msg: &str) -> &'static str {
    let l = msg.to_ascii_lowercase();
    if l.starts_with("alarm") || l.starts_with("e-stop") || l.contains("internal error") {
        "alarm"
    } else if l.contains("feed hold") || l.starts_with("hold") {
        "hold"
    } else if l.starts_with("warning") {
        "warning"
    } else if l.starts_with("probe") || l.contains("probing") {
        "probe"
    } else {
        "info"
    }
}

fn spindle_name(s: Spindle) -> &'static str {
    match s {
        Spindle::Off => "off",
        Spindle::Cw => "cw",
        Spindle::Ccw => "ccw",
    }
}

fn machine_summary(s: &Snapshot) -> Value {
    let c = &s.config;
    json!({
        "name": c.name,
        "board": s.board.as_ref().map(|b| format!("{} {}", b.name, b.firmware)),
        "axes": c.axes.iter().enumerate().filter(|(_, a)| a.enabled).map(|(i, a)| json!({
            "axis": gcode::AXIS_LETTERS[i].to_string(), "steps_per_mm": a.steps_per_unit, "max_mm_s": a.max_velocity,
            "accel": a.acceleration, "soft_min": a.soft_min, "soft_max": a.soft_max,
        })).collect::<Vec<_>>(),
        "soft_limits": c.soft_limits,
        "constant_velocity": c.constant_velocity,
        "spindle_max_rpm": c.spindle_max_rpm,
        "homed": s.homed[..3].to_vec(),
    })
}

fn pos(s: &Snapshot) -> Value {
    json!({"machine": xyz3(&s.machine), "work": xyz3(&s.work)})
}

fn xyz3(a: &gcode::Axes) -> [f64; 3] {
    [round(a[0], 3), round(a[1], 3), round(a[2], 3)]
}

fn xyz(a: &gcode::Axes) -> Vec<f64> {
    a.iter().map(|v| round(*v, 4)).collect()
}

fn round(v: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    if v.is_finite() {
        (v * m).round() / m
    } else {
        0.0
    }
}

/// Delete the oldest journals (and their program copies) beyond `keep`.
fn prune(dir: &Path, keep: usize) {
    if keep == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".jsonl")).collect();
    names.sort();
    // the new run makes one more
    while names.len() >= keep {
        let n = names.remove(0);
        let _ = std::fs::remove_file(dir.join(&n));
        let _ = std::fs::remove_file(dir.join(n.replace(".jsonl", ".nc")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(lines: &[&str]) -> Arc<VecDeque<String>> {
        Arc::new(lines.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn new_log_lines_finds_what_was_added_even_after_old_ones_fell_off() {
        let a = log(&["a", "b", "c"]);
        assert!(new_log_lines(&a, &a).is_empty());
        assert_eq!(new_log_lines(&a, &log(&["a", "b", "c", "d"])), vec!["d"]);
        assert_eq!(new_log_lines(&a, &log(&["b", "c", "d", "e"])), vec!["d", "e"]);
        // a repeated message is still new
        assert_eq!(new_log_lines(&a, &log(&["a", "b", "c", "c"])), vec!["c"]);
        assert_eq!(new_log_lines(&log(&[]), &log(&["x"])), vec!["x"]);
    }

    #[test]
    fn levels() {
        assert_eq!(log_level("Alarm: line 12: probe reached the end of its move without touching"), "alarm");
        assert_eq!(log_level("E-stop: input"), "alarm");
        assert_eq!(log_level("Feed hold: the spindle can't keep its speed"), "hold");
        assert_eq!(log_level("Program finished"), "info");
    }
}
