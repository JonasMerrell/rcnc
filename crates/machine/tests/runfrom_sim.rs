//! Starting a real posted program partway, in the simulator (as `cnc-controller --sim` sets it up): the
//! controller, its planner and the simulated board run the start-up and the op, and every position the
//! machine passes through from the first cut on lies on the path the whole program takes there.
//!
//! `cargo test -p cnc-machine --test runfrom_sim -- --nocapture` prints what each run did.

use std::sync::Arc;

use gcode::{Axes, Op, Spindle};
use machine::controller::{Command, Controller, Mode, Snapshot, ToolChangeStage};
use machine::planner::op_to_moves;
use machine::runfrom::{plan, split_ops, Now, Setup};
use machine::sim::{dmc2_sim_config, ManualClock, Simulator};

const OP1_TOP: &str = include_str!("../../../jobs/dmc2-testpart/op1-top.nc");

struct Sample {
    t: f64,
    line: Option<usize>,
    machine: Axes,
    spindle: Spindle,
    rpm: f64,
    flood: bool,
    changing: bool,
}

fn step(c: &mut Controller, clock: &ManualClock) {
    clock.advance(0.005);
    c.update();
}

/// The simulator homed, work X/Y zero in the middle of the table (Z comes from the setter at each M6).
fn homed() -> (Controller, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::default());
    let config = dmc2_sim_config();
    let sim = Simulator::new(clock.clone());
    let middle = |axis: usize| machine::sim::homed_position(&config, &sim.world, axis, sim.world.travel[axis] as f64 / config.axes[axis].steps_per_unit / 2.0);
    let (mx, my) = (middle(0), middle(1));
    let mut c = Controller::new(config, Box::new(sim), clock.clone());
    c.handle(Command::Connect);
    c.handle(Command::Reset);
    c.handle(Command::Home(None));
    for _ in 0..200_000 {
        step(&mut c, &clock);
        if c.snapshot().homed[..3].iter().all(|h| *h) && c.mode() == Mode::Idle {
            break;
        }
    }
    assert!(c.snapshot().homed[..3].iter().all(|h| *h), "homed");
    c.handle(Command::SetWorkOffset { system: 0, offset: [mx, my, 0.0, 0.0, 0.0, 0.0] });
    c.handle(Command::Load { name: "op1-top.nc".into(), text: OP1_TOP.into() });
    (c, clock)
}

/// Run until Idle, pressing Continue at every tool change; every tick recorded.
fn run(c: &mut Controller, clock: &ManualClock) -> Vec<Sample> {
    let mut samples = vec![];
    let mut t = 0.0;
    loop {
        step(c, clock);
        t += 0.005;
        let s = c.snapshot();
        if s.tool_change.as_ref().is_some_and(|v| v.stage == ToolChangeStage::Loading) {
            c.handle(Command::ToolChangeContinue { measure: None });
        }
        samples.push(Sample { t, line: s.line, machine: s.machine, spindle: s.spindle, rpm: s.rpm, flood: s.flood, changing: s.tool_change.is_some() || s.mode == Mode::Probing });
        if matches!(s.mode, Mode::Idle | Mode::Alarm) && t > 0.1 {
            return samples;
        }
        assert!(t < 900.0, "still running: {:?}", s.log);
    }
}

/// The whole program's path (machine coordinates, chords as the controller makes them), per line, with the
/// offsets the controller has now (the tools measured during the run set work Z).
fn full_path(s: &Snapshot) -> Vec<(usize, Axes, Axes, bool)> {
    let setup = Setup::from_snapshot(s);
    let mut interp = setup.interpreter(OP1_TOP);
    let mut pos = interp.position;
    let mut segs = vec![];
    while let Some(step) = interp.next_step().unwrap() {
        for op in &step.ops {
            let feed = matches!(op, Op::Linear { .. } | Op::Arc { .. });
            for m in op_to_moves(op, &pos, step.line, s.config.arc_tolerance) {
                segs.push((step.line, pos, m.to, feed));
                pos = m.to;
            }
        }
    }
    segs
}

fn off_segment(p: &Axes, a: &Axes, b: &Axes) -> f64 {
    let d: [f64; 3] = std::array::from_fn(|i| b[i] - a[i]);
    let len2 = d.iter().map(|v| v * v).sum::<f64>();
    let t = if len2 == 0.0 { 0.0 } else { ((0..3).map(|i| (p[i] - a[i]) * d[i]).sum::<f64>() / len2).clamp(0.0, 1.0) };
    (0..3).map(|i| (a[i] + d[i] * t - p[i]).powi(2)).sum::<f64>().sqrt()
}

/// From the first sample on a line that feeds, every position lies on the whole program's path for that line
/// (or the lines either side of it: the board reports the segment it plays); every feeding line in
/// `lines` is passed through. Returns the index of that first sample.
fn check_on_path(what: &str, samples: &[Sample], path: &[(usize, Axes, Axes, bool)], lines: std::ops::Range<usize>) -> usize {
    let feeding: std::collections::BTreeSet<usize> = path.iter().filter(|s| s.3 && lines.contains(&s.0)).map(|s| s.0).collect();
    let first_line = *feeding.first().expect("the op feeds");
    let first = samples.iter().position(|s| s.line == Some(first_line) && !s.changing).expect("reaches its first cut");
    let mut seen = std::collections::BTreeSet::new();
    let mut worst = (0.0f64, 0usize);
    // the epilogue (only this op) reports the op's last line; when the program has no move of its own
    // there, what moves on it is the epilogue's retract, checked apart
    let last = lines.end - 1;
    let epilogue_line = !path.iter().any(|g| g.0 == last);
    for s in &samples[first..] {
        let Some(line) = s.line.filter(|l| lines.contains(l)) else { continue };
        if line == last && epilogue_line {
            continue;
        }
        if s.changing {
            continue;
        }
        seen.insert(line);
        let off = path
            .iter()
            .filter(|g| g.0 + 1 >= line && g.0 <= line + 1)
            .map(|g| off_segment(&s.machine, &g.1, &g.2))
            .fold(f64::INFINITY, f64::min);
        if off > 1.0 && std::env::var("DEBUG_RUNFROM").is_ok() {
            println!("off {off:.3} line {} t {:.3} at {:?}", line + 1, s.t, &s.machine[..3]);
        }
        if off > worst.0 {
            worst = (off, line);
        }
    }
    println!("{what}: {} samples from line {}, furthest off the program's path {:.4} mm (line {})", samples.len() - first, first_line + 1, worst.0, worst.1 + 1);
    assert!(worst.0 < 0.02, "{what}: {:.4} mm off the program's path at line {}", worst.0, worst.1 + 1);
    let missed: Vec<usize> = feeding.difference(&seen).map(|l| l + 1).collect();
    assert!(missed.is_empty(), "{what}: never ran lines {missed:?}");
    first
}

/// The start-up's X/Y moves (outside a tool change) all happen at the top: machine Z0 or above.
fn check_xy_at_top(what: &str, samples: &[Sample], until: usize) {
    for w in samples[..until].windows(2) {
        let (a, b) = (&w[0], &w[1]);
        if a.changing || b.changing {
            continue;
        }
        let xy = (b.machine[0] - a.machine[0]).abs() > 1e-6 || (b.machine[1] - a.machine[1]).abs() > 1e-6;
        assert!(!xy || b.machine[2] > -0.01, "{what}: X/Y moved at machine Z{:.3} (t {:.2})", b.machine[2], b.t);
    }
}

#[test]
fn only_the_pocket_with_the_wrong_tool_in_then_from_the_chamfer_to_the_end() {
    let (mut c, clock) = homed();
    let program = c.snapshot().program.clone();
    let ops = split_ops(&program);
    let probe_tool = c.snapshot().config.probing.probe_tool;

    // 1. Only "Pocket 10x28x5", nothing in the spindle: the start-up loads T24 (the tool change routine
    // measures it), lifts, starts the spindle, goes over and down; the pocket; then up, spindle and coolant off.
    let pocket = ops.iter().find(|o| o.name == "Pocket 10x28x5").unwrap();
    let s = c.snapshot();
    let now = Now { loaded_tool: s.loaded_tool, tool_measured: s.tool_measured, probe_tool };
    let p = plan(&program, &Setup::from_snapshot(&s), &now, pocket.start, Some(pocket.end), &pocket.name).unwrap();
    assert!(p.tool_change, "{:?}", p.run.preamble);
    println!("--- start-up ---\n{}\n--- end ---\n{}", p.run.preamble.join("\n"), p.run.epilogue.join("\n"));
    c.handle(Command::RunFrom(Box::new(p.run.clone())));
    assert_eq!(c.mode(), Mode::Running);
    assert_eq!(c.snapshot().run_window, Some((pocket.start, Some(pocket.end))));
    let samples = run(&mut c, &clock);
    if std::env::var("DEBUG_RUNFROM").is_ok() {
        let mut last = (None, false, Spindle::Off);
        for x in &samples {
            if (x.line, x.changing, x.spindle) != last {
                println!("t {:.3} line {:?} changing {} spindle {:?} at {:?}", x.t, x.line.map(|l| l + 1), x.changing, x.spindle, &x.machine[..3]);
                last = (x.line, x.changing, x.spindle);
            }
        }
    }
    let s = c.snapshot();
    assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
    assert!(s.log.iter().any(|l| l.contains("Starting at line 309, ending before line 382")), "{:?}", s.log);
    assert!(s.log.iter().any(|l| l.contains("Tool 24 loaded")), "{:?}", s.log);
    assert!(s.log.iter().any(|l| l.contains("Program finished")), "{:?}", s.log);
    assert_eq!(s.loaded_tool, 24);
    let path = full_path(&s);
    let first = check_on_path("only the pocket", &samples, &path, pocket.start..pocket.end);
    check_xy_at_top("only the pocket", &samples, first);
    // spindle up to speed and coolant on before the first cut
    let cut = &samples[first];
    assert_eq!((cut.spindle, cut.rpm, cut.flood), (Spindle::Cw, 24000.0, true));
    let on = samples.iter().position(|s| s.spindle == Spindle::Cw).unwrap();
    let wait = s.config.spindle_spin_up * 24000.0 / s.config.spindle_max_rpm;
    assert!(cut.t - samples[on].t >= wait - 0.01, "spun up {:.2} s before cutting, needs {wait:.2}", cut.t - samples[on].t);
    // nothing of the next op; the end: Z at the top, spindle and coolant off
    assert!(samples.iter().all(|s| s.line.is_none_or(|l| l < pocket.end)));
    let end = samples.last().unwrap();
    assert!(end.machine[2].abs() < 0.01, "ends at machine Z{}", end.machine[2]);
    assert_eq!((s.spindle, s.flood, s.mist), (Spindle::Off, false, false));
    assert_eq!(s.run_window, None, "idle again");

    // 2. From "Chamfer 0.5 top edges" to the end with T24 in: no tool change in the start-up (the op
    // changes to T1 itself, through the same routine), over at the top, then the program's own way down.
    let chamfer = ops.iter().find(|o| o.name == "Chamfer 0.5 top edges").unwrap();
    let now = Now { loaded_tool: s.loaded_tool, tool_measured: s.tool_measured, probe_tool };
    let p = plan(&program, &Setup::from_snapshot(&s), &now, chamfer.start, None, &chamfer.name).unwrap();
    assert!(!p.tool_change && p.own_tool_change && p.tool == 1, "{:?}", p.run.preamble);
    c.handle(Command::RunFrom(Box::new(p.run)));
    let samples = run(&mut c, &clock);
    let s = c.snapshot();
    assert_eq!(s.mode, Mode::Idle, "{:?}", s.log);
    assert!(s.log.iter().any(|l| l.contains("Tool 1 loaded")), "{:?}", s.log);
    assert_eq!(s.loaded_tool, 1);
    let path = full_path(&s);
    let first = check_on_path("chamfer to the end", &samples, &path, chamfer.start..chamfer.end);
    check_xy_at_top("chamfer to the end", &samples, first);
    assert_eq!((s.spindle, s.flood), (Spindle::Off, false), "the program's own M30");
}

#[test]
fn a_start_is_refused_when_the_plan_is_stale_or_the_machine_isnt_ready() {
    let (mut c, clock) = homed();
    let program = c.snapshot().program.clone();
    let ops = split_ops(&program);
    let pocket = ops.iter().find(|o| o.name == "Pocket 10x28x5").unwrap();
    let s = c.snapshot();
    let now = Now { loaded_tool: s.loaded_tool, tool_measured: false, probe_tool: 99 };
    let p = plan(&program, &Setup::from_snapshot(&s), &now, pocket.start, None, &pocket.name).unwrap();
    // worked out for another tool
    let mut other = p.run.clone();
    other.loaded_tool = 7;
    c.handle(Command::RunFrom(Box::new(other)));
    assert_eq!(c.mode(), Mode::Idle);
    assert!(c.snapshot().log.back().unwrap().contains("worked out with T7 in the spindle"));
    // for another program
    let mut other = p.run.clone();
    other.program = Arc::new(format!("{program}\n(changed)"));
    c.handle(Command::RunFrom(Box::new(other)));
    assert_eq!(c.mode(), Mode::Idle);
    assert!(c.snapshot().log.back().unwrap().contains("the program changed"));
    // while running
    c.handle(Command::RunFrom(Box::new(p.run.clone())));
    assert_eq!(c.mode(), Mode::Running, "{:?}", c.snapshot().log);
    step(&mut c, &clock);
    c.handle(Command::RunFrom(Box::new(p.run.clone())));
    assert!(c.snapshot().log.back().unwrap().contains("must be idle"), "{:?}", c.snapshot().log);
    c.handle(Command::Stop);
    for _ in 0..2000 {
        step(&mut c, &clock);
    }
    assert_eq!(c.mode(), Mode::Idle);
    assert_eq!(c.snapshot().run_window, None);
    // in E-stop (which also loses the homing), and not homed
    c.handle(Command::EStop);
    c.handle(Command::RunFrom(Box::new(p.run.clone())));
    assert_eq!(c.mode(), Mode::EStop);
    assert!(c.snapshot().log.back().unwrap().contains("must be idle"));
    c.handle(Command::Reset);
    step(&mut c, &clock);
    c.handle(Command::RunFrom(Box::new(p.run.clone())));
    assert_eq!(c.mode(), Mode::Idle);
    assert!(c.snapshot().log.back().unwrap().contains("home the machine first"), "{:?}", c.snapshot().log);
    // disconnected
    c.handle(Command::Disconnect);
    c.handle(Command::RunFrom(Box::new(p.run)));
    assert_eq!(c.mode(), Mode::Disconnected);
}
