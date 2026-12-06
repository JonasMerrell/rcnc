//! The toolpath of a run's program, for the page's done / not-done view: a polyline in work coordinates
//! with each point's line, cut down to a size a phone can draw.

use std::collections::BTreeMap;

use gcode::Op;
use machine::planner::op_to_moves;
use machine::runfrom::Setup;
use serde_json::{json, Value};

/// Points sent at most.
const MAX_POINTS: usize = 120_000;
/// Program steps read at most.
const MAX_STEPS: usize = 3_000_000;

/// `program` run from the state in a journal's `run_start` record.
pub fn build(program: &str, start: &Value) -> Value {
    let setup = setup_from(start);
    let mut interp = setup.interpreter(program);
    let mut pos = interp.position;
    // x, y, z, line (1-based), rapid
    let mut pts: Vec<[f64; 5]> = vec![];
    let mut error = None;
    let mut steps = 0;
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
        if steps > MAX_STEPS || pts.len() > 40 * MAX_POINTS {
            error = Some("program too long to draw whole".into());
            break;
        }
        let (off, rot) = (interp.program_offset(), interp.rotation());
        let work = |p: &gcode::Axes| gcode::interp::work_of(&off, rot, p);
        for op in &step.ops {
            if let Op::Probe { to, .. } = op {
                interp.probe_result(*to);
            }
            let rapid = matches!(op, Op::Rapid { .. });
            let moves: Vec<gcode::Axes> = match op {
                Op::Probe { to, .. } => vec![*to],
                _ => op_to_moves(op, &pos, step.line, 0.02).into_iter().map(|m| m.to).collect(),
            };
            for to in moves {
                if pts.is_empty() {
                    let a = work(&pos);
                    pts.push([a[0], a[1], a[2], (step.line + 1) as f64, 1.0]);
                }
                let b = work(&to);
                pts.push([b[0], b[1], b[2], (step.line + 1) as f64, if rapid { 1.0 } else { 0.0 }]);
                pos = to;
            }
        }
    }
    // thin it out, keeping every point where the line or rapid/feed changes
    let n = pts.len();
    let keep_every = n.div_ceil(MAX_POINTS).max(1);
    let mut flat: Vec<f64> = Vec::with_capacity(n.min(MAX_POINTS * 2) * 5);
    for (i, p) in pts.iter().enumerate() {
        let edge = i == 0 || i + 1 == n || pts[i - 1][3] != p[3] || pts[i - 1][4] != p[4] || (i + 1 < n && (pts[i + 1][3] != p[3] || pts[i + 1][4] != p[4]));
        if edge || i % keep_every == 0 {
            flat.extend([r3(p[0]), r3(p[1]), r3(p[2]), p[3], p[4]]);
        }
    }
    json!({"points": flat, "stride": 5, "fields": ["x", "y", "z", "line", "rapid"], "of": n, "error": error})
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// The interpreter state the run started from, as its `run_start` record has it.
pub fn setup_from(start: &Value) -> Setup {
    let tools = serde_json::from_value(start["tools"].clone()).unwrap_or_default();
    let params: BTreeMap<u32, f64> = start["params"]
        .as_object()
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v.as_f64()?))).collect())
        .unwrap_or_default();
    let coord_system = start["coord_system"].as_str().and_then(|s| s.strip_prefix('G')).and_then(|n| n.parse::<usize>().ok()).map(|n| n.saturating_sub(54).min(5)).unwrap_or(0);
    let mut machine = [0.0; 6];
    if let Some(m) = start["position"]["machine"].as_array() {
        for (i, v) in m.iter().take(3).enumerate() {
            machine[i] = v.as_f64().unwrap_or(0.0);
        }
    }
    Setup {
        tools,
        params,
        coord_system,
        tool: start["tool"].as_u64().unwrap_or(0) as u32,
        tool_length_offset: start["tool_length_offset"].as_f64().unwrap_or(0.0),
        macros: Default::default(),
        machine,
        spindle_reversible: start["config"]["spindle_reversible"].as_bool().unwrap_or(false),
        // the journal doesn't record the rack's state
        rack: None,
    }
}
