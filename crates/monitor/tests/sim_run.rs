//! A program run on the simulator, start to end and stopped partway, recorded by the monitor: the journal
//! must say which ops and lines ran and the right last line done.

use std::path::PathBuf;
use std::sync::Arc;

use machine::sim::{ManualClock, Simulator};
use machine::{Command, Controller, MachineConfig, Mode, Snapshot};
use monitor::{journal, report, Recorder};
use serde_json::Value;

/// Two rCAD-style ops, many short lines each.
fn program() -> String {
    let mut p = String::from("(Made by rCAD test)\n(T1 D6 flat endmill)\nG21 G90 G17\nG54\nM3 S8000\n\n(Face top - Face)\nG0 X0 Y0 Z2\nG1 Z-0.2 F300\n");
    for i in 0..40 {
        p.push_str(&format!("G1 X{:.1} Y{:.1} F900\n", (i % 2) as f64 * 20.0, i as f64 * 0.5));
    }
    p.push_str("G0 Z2\n\n(Pocket 10x10 - Pocket)\nG0 X30 Y0\nG1 Z-1 F300\n");
    for i in 0..60 {
        p.push_str(&format!("G1 X{:.2} Y{:.2} F600\n", 30.0 + (i % 2) as f64 * 10.0, i as f64 * 0.2));
    }
    p.push_str("G0 Z5\nM5\nM30\n");
    p
}

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rcnc-monitor-sim-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Done {
    dir: PathBuf,
    id: String,
    records: Vec<Value>,
    /// The board's line (0-based) when the E-stop was pressed.
    stopped_on: Option<usize>,
    /// Read-ahead was seen ahead of the executing line.
    read_ahead_seen: bool,
}

/// Run `program` on the simulator, feeding every snapshot to a recorder. `estop_at`: press E-stop when the
/// board reaches this 0-based line.
fn run(name: &str, program: &str, estop_at: Option<usize>) -> Done {
    let dir = temp(name);
    let clock = Arc::new(ManualClock::default());
    let mut c = Controller::new(MachineConfig::dmc2(), Box::new(Simulator::new(clock.clone())), clock.clone());
    c.handle(Command::Connect);
    c.handle(Command::Reset);
    assert_eq!(c.mode(), Mode::Idle);
    let base = 1_795_980_000.0;
    let mut rec = Recorder::new(Some(dir.clone()), "test");
    let observe = |rec: &mut Recorder, s: Snapshot, t: f64| rec.observe(Arc::new(s), base + t);
    let mut t = 0.0;
    observe(&mut rec, c.snapshot(), t);
    c.handle(Command::Load { name: format!("{name}.nc"), text: program.into() });
    c.handle(Command::CycleStart);
    let mut stopped_on = None;
    let mut read_ahead_seen = false;
    let mut started = false;
    loop {
        clock.advance(0.005);
        t += 0.005;
        c.update();
        let s = c.snapshot();
        if let (Some(l), Some(q)) = (s.line, s.queued_line) {
            assert!(q + 1 >= l, "queued {q} behind executing {l}");
            read_ahead_seen |= q > l + 3;
        }
        started |= s.mode == Mode::Running;
        if let (Some(at), Some(l), None) = (estop_at, s.line, stopped_on) {
            if l >= at {
                stopped_on = Some(l);
                observe(&mut rec, s, t);
                c.handle(Command::EStop);
                c.update();
                observe(&mut rec, c.snapshot(), t + 0.001);
                break;
            }
        }
        let idle = started && matches!(s.mode, Mode::Idle | Mode::Alarm | Mode::EStop);
        observe(&mut rec, s, t);
        if idle {
            break;
        }
        assert!(t < 600.0, "still running after 600 s");
    }
    rec.tick(base + t + 5.0);
    let files: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
    let jsonl = files.iter().find(|f| f.ends_with(".jsonl")).expect("a journal was written").clone();
    assert!(files.contains(&jsonl.replace(".jsonl", ".nc")), "the program copy is beside it: {files:?}");
    let records = journal::read(&dir.join(&jsonl)).unwrap().records;
    Done { dir, id: jsonl.trim_end_matches(".jsonl").into(), records, stopped_on, read_ahead_seen }
}

fn of<'a>(r: &'a [Value], ev: &str) -> Vec<&'a Value> {
    r.iter().filter(|x| x["ev"] == ev).collect()
}

#[test]
fn a_whole_run_is_journalled_op_by_op_and_line_by_line() {
    let text = program();
    let d = run("whole", &text, None);
    let r = &d.records;
    assert_eq!(r[0]["ev"], "run_start");
    assert_eq!(r[0]["program"], "whole.nc");
    assert_eq!(r[0]["hash"], format!("fnv1a64:{}", journal::fnv64(text.as_bytes())));
    assert_eq!(r[0]["ops"].as_array().unwrap().len(), 2);
    assert!(r[0]["tools"].is_object() && r[0]["config"].is_object() && r[0]["work_offsets"].is_array());
    let starts: Vec<u64> = of(r, "op_start").iter().map(|e| e["op"].as_u64().unwrap()).collect();
    let ends: Vec<(u64, bool)> = of(r, "op_end").iter().map(|e| (e["op"].as_u64().unwrap(), e["completed"].as_bool().unwrap())).collect();
    assert_eq!(starts, vec![1, 2]);
    assert_eq!(ends, vec![(1, true), (2, true)]);
    // the lines: many records, every motion line of both ops counted done
    let lines = of(r, "lines");
    assert!(lines.len() > 5, "{} lines records", lines.len());
    let end = r.last().unwrap();
    assert_eq!(end["ev"], "run_end");
    assert_eq!(end["result"], "completed");
    let n = text.lines().count() as u64;
    let last_done = end["last_done"].as_u64().unwrap();
    assert!(last_done >= n - 2, "last done {last_done} of {n}");
    assert!(of(r, "spindle_command").iter().any(|e| e["state"] == "cw"));
    assert!(d.read_ahead_seen, "the planner reads ahead of the board");
    let rep = report::report(&d.dir, &d.id).unwrap();
    assert_eq!(rep["result"], "completed");
    assert!(rep["restart"].is_null());
    let motion: Vec<usize> = text.lines().enumerate().filter(|(_, l)| l.starts_with("G1")).map(|(i, _)| i + 1).collect();
    let ranges: Vec<[u64; 2]> = serde_json::from_value(rep["done_ranges"].clone()).unwrap();
    for l in motion {
        assert!(ranges.iter().any(|r| r[0] as usize <= l && l <= r[1] as usize), "line {l} not done: {ranges:?}");
    }
    assert!(rep["ops"].as_array().unwrap().iter().all(|o| o["state"] == "done"));
    let tp = monitor::toolpath::build(&text, &r[0]);
    assert!(tp["points"].as_array().unwrap().len() > 100 * 5);
    let _ = std::fs::remove_dir_all(&d.dir);
}

#[test]
fn an_estop_mid_op_gives_the_true_last_line_done_and_where_to_restart() {
    let text = program();
    let pocket = text.lines().position(|l| l.starts_with("(Pocket")).unwrap();
    // 0-based: a short G1 well into the pocket
    let at = pocket + 30;
    let d = run("estop", &text, Some(at));
    let on = d.stopped_on.unwrap();
    let r = &d.records;
    let end = r.last().unwrap();
    assert_eq!(end["ev"], "run_end");
    assert_eq!(end["result"], "estop");
    // the line the board was executing (1-based), not finished; the one before it is the last done
    assert_eq!(end["executing"].as_u64().unwrap() as usize, on + 1);
    assert_eq!(end["last_done"].as_u64().unwrap() as usize, on);
    assert!(of(r, "estop").len() == 1);
    assert_eq!(of(r, "estop")[0]["executing"].as_u64().unwrap() as usize, on + 1);
    assert!(of(r, "estop")[0]["position"]["work"].is_array());
    let ends: Vec<(u64, bool)> = of(r, "op_end").iter().map(|e| (e["op"].as_u64().unwrap(), e["completed"].as_bool().unwrap())).collect();
    assert_eq!(ends, vec![(1, true), (2, false)]);
    let rep = report::report(&d.dir, &d.id).unwrap();
    assert_eq!(rep["result"], "estop");
    assert_eq!(rep["last_done"].as_u64().unwrap() as usize, on);
    assert_eq!(rep["restart"]["line"].as_u64().unwrap() as usize, on + 1);
    assert_eq!(rep["restart"]["op"], 2);
    let states: Vec<&str> = rep["ops"].as_array().unwrap().iter().map(|o| o["state"].as_str().unwrap()).collect();
    assert_eq!(states, vec!["done", "interrupted"]);
    // the G-code around it, the executing line in the middle
    let g = rep["error"]["gcode"].as_array().unwrap();
    assert!(g.iter().any(|l| l[0].as_u64().unwrap() as usize == on + 1 && l[1] == text.lines().nth(on).unwrap()));

    // a power cut halfway through writing the last record: the rest still reads
    let path = d.dir.join(format!("{}.jsonl", d.id));
    let full = std::fs::read_to_string(&path).unwrap();
    let cut = full.len() - 20;
    std::fs::write(&path, &full[..cut]).unwrap();
    let rep = report::report(&d.dir, &d.id).unwrap();
    assert_eq!(rep["truncated"], true);
    assert_eq!(rep["result"], "no end recorded");
    assert_eq!(rep["executing"].as_u64().unwrap() as usize, on + 1);
    assert_eq!(rep["restart"]["line"].as_u64().unwrap() as usize, on + 1);
    let list = report::list(&d.dir);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["result"], "no end recorded");
    let _ = std::fs::remove_dir_all(&d.dir);
}

/// A program with a rack tool change on the simulator's demo rack, recorded: (journal records, the
/// controller's log, its mode at the end). `stuck`: how far each release unscrews the nut (Z steps),
/// for releases that fail.
fn rack_run(name: &str, stuck: &[i64]) -> (Vec<Value>, Vec<String>, Mode) {
    let dir = temp(name);
    let clock = Arc::new(ManualClock::default());
    let mut config = machine::sim::dmc2_sim_config();
    machine::sim::add_demo_rack(&mut config);
    let mut sim = Simulator::new(clock.clone());
    let rack = sim.add_rack(&config, &[(1, 5.0), (2, 8.0)]);
    rack.lock().unwrap().stuck.extend(stuck.iter().copied());
    let mut c = Controller::new(config, Box::new(sim), clock.clone());
    c.handle(Command::Connect);
    c.handle(Command::Reset);
    c.handle(Command::Home(None));
    let mut t = 0.0;
    while c.mode() != Mode::Idle || !c.snapshot().homed[2] {
        clock.advance(0.005);
        t += 0.005;
        c.update();
        assert!(t < 600.0, "homing");
    }
    c.handle(Command::AtcSetPocket { tool: 1, full: true });
    c.handle(Command::AtcSetPocket { tool: 2, full: true });
    c.handle(Command::AtcSetSpindle { tool: 0, empty: true });
    let base = 1_795_980_000.0;
    let mut rec = Recorder::new(Some(dir.clone()), "test");
    rec.observe(Arc::new(c.snapshot()), base + t);
    c.handle(Command::Load { name: format!("{name}.nc"), text: "G21 G90\nT1 M6\nG4 P0.2\nM30\n".into() });
    c.handle(Command::CycleStart);
    let mut started = false;
    loop {
        clock.advance(0.005);
        t += 0.005;
        c.update();
        let s = c.snapshot();
        started |= s.mode == Mode::Running;
        let done = started && matches!(s.mode, Mode::Idle | Mode::Alarm);
        rec.observe(Arc::new(s), base + t);
        if done {
            break;
        }
        assert!(t < 1200.0, "still running: {:?}", c.snapshot().log);
    }
    rec.tick(base + t + 5.0);
    let jsonl = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).find(|f| f.ends_with(".jsonl")).expect("a journal");
    let records = journal::read(&dir.join(&jsonl)).unwrap().records;
    let s = c.snapshot();
    let _ = std::fs::remove_dir_all(&dir);
    (records, s.log.iter().cloned().collect(), s.mode)
}

#[test]
fn the_tool_put_away_at_the_end_is_in_the_journal_and_the_run_is_completed() {
    let (r, log, mode) = rack_run("put-away", &[]);
    assert_eq!(mode, Mode::Idle, "{log:?}");
    let end = r.last().unwrap();
    assert_eq!(end["ev"], "run_end");
    assert_eq!(end["result"], "completed", "{end}");
    let texts: Vec<&str> = of(&r, "log").iter().filter_map(|e| e["text"].as_str()).collect();
    let finished = texts.iter().position(|t| *t == "Program finished").expect("finished");
    let away = texts.iter().position(|t| t.contains("T1 is in its pocket; the spindle is empty")).unwrap_or_else(|| panic!("{texts:?}"));
    assert!(finished < away, "the put-away comes after the program's end: {texts:?}");

    // the release fails twice: an alarm after the program's end, and the run still counts as completed
    let (r, log, mode) = rack_run("put-away-fails", &[400, 400, 400]);
    assert_eq!(mode, Mode::Alarm, "{log:?}");
    assert!(log.iter().any(|l| l.contains("Tool change failed: T1 is still in the spindle after 2 releases")), "{log:?}");
    let end = r.last().unwrap();
    assert_eq!(end["result"], "completed", "{end}");
    assert!(end["message"].as_str().is_some_and(|m| m.starts_with("the program finished; after it: Tool change failed")), "{end}");
}
