//! A finished (or cut-off) run, read back from its journal: what ran, what didn't, and what happened last.

use std::path::Path;

use serde_json::{json, Value};

use crate::journal::{self, Progress};

/// Events in a report's timeline at most (the last ones are kept).
const TIMELINE: usize = 4000;
/// Events before the end shown as the error context.
const CONTEXT_EVENTS: usize = 25;

/// The run in `dir/<id>.jsonl`, with the G-code around where it stopped from `dir/<id>.nc`.
pub fn report(dir: &Path, id: &str) -> std::io::Result<Value> {
    let read = journal::read(&dir.join(format!("{id}.jsonl")))?;
    let program = std::fs::read_to_string(dir.join(format!("{id}.nc"))).ok();
    Ok(build(id, &read, program.as_deref()))
}

pub fn build(id: &str, read: &journal::Read, program: Option<&str>) -> Value {
    let recs = &read.records;
    let start = recs.iter().find(|r| r["ev"] == "run_start");
    let end = recs.iter().rev().find(|r| r["ev"] == "run_end");
    let crash = recs.iter().rev().find(|r| r["ev"] == "crash");
    let mut progress = Progress::default();
    for r in recs.iter().filter(|r| r["ev"] == "lines") {
        for l in r["reached"].as_array().into_iter().flatten().filter_map(|v| v.as_u64()) {
            progress.reach(l as usize);
        }
    }
    let completed = end.is_some_and(|e| e["result"] == "completed");
    if completed {
        progress.complete();
    }
    let (result, message) = match (end, crash) {
        (Some(e), _) => (e["result"].as_str().unwrap_or("?").to_string(), e["message"].clone()),
        (None, Some(c)) => ("crash".into(), c["message"].clone()),
        (None, None) => (
            "no end recorded".into(),
            json!("The journal stops without a run end: rcnc was killed, crashed in a way it couldn't note, or the power went. The last records are the last moments it saw."),
        ),
    };
    // the ops: from the start record, with what the op records say
    let mut ops: Vec<Value> = start.and_then(|s| s["ops"].as_array().cloned()).unwrap_or_default();
    for o in ops.iter_mut() {
        let n = o["op"].clone();
        let started = recs.iter().any(|r| r["ev"] == "op_start" && r["op"] == n);
        let ended = recs.iter().rev().find(|r| r["ev"] == "op_end" && r["op"] == n);
        let state = match (started, ended) {
            (_, Some(e)) if e["completed"] == true => "done",
            (true, Some(_)) => "interrupted",
            (true, None) => "interrupted",
            _ => "not run",
        };
        o["state"] = json!(state);
    }
    let executing = progress.executing;
    let last_done = progress.last_done;
    let restart = if completed {
        None
    } else {
        executing.map(|line| {
            let op = ops.iter().find(|o| o["start"].as_u64().is_some_and(|s| s as usize <= line) && o["end"].as_u64().is_some_and(|e| line <= e as usize));
            json!({
                "line": line,
                "op": op.map(|o| o["op"].clone()),
                "op_name": op.map(|o| o["name"].clone()),
                "note": "The executing line was interrupted, so it hasn't finished: restart at it (run from that op, or from the line), not after it.",
            })
        })
    };
    let lines_of: Vec<&str> = program.map(|p| p.lines().collect()).unwrap_or_default();
    let around = |line: usize, n: usize| -> Vec<Value> {
        let lo = line.saturating_sub(n).max(1);
        let hi = (line + n).min(lines_of.len());
        (lo..=hi).map(|l| json!([l, lines_of[l - 1]])).collect()
    };
    let error = (!completed).then(|| {
        // what matters: not the periodic records, nor inputs toggling (a switch crossed many times), except
        // the E-stop input
        let quiet = |r: &&Value| !matches!(r["ev"].as_str(), Some("lines" | "spindle" | "mode" | "homed" | "coolant")) && (r["ev"] != "input" || r["name"] == "E-stop");
        let tail: Vec<&Value> = recs.iter().filter(quiet).collect();
        let tail: Vec<Value> = tail.iter().rev().take(CONTEXT_EVENTS).rev().map(|v| (*v).clone()).collect();
        json!({
            "events": tail,
            "gcode": executing.map(|l| around(l, 12)).unwrap_or_default(),
            "alarm": recs.iter().rev().find(|r| r["ev"] == "alarm").cloned(),
            "estop": recs.iter().rev().find(|r| r["ev"] == "estop").cloned(),
        })
    });
    let mut timeline: Vec<Value> = recs.iter().filter(|r| r["ev"] != "lines" && r["ev"] != "spindle").cloned().collect();
    let timeline_cut = timeline.len().saturating_sub(TIMELINE);
    timeline.drain(..timeline_cut);
    for t in timeline.iter_mut() {
        if let Value::Object(m) = t {
            for k in ["config", "tools", "params", "ops"] {
                m.remove(k);
            }
        }
    }
    let spindle: Vec<Value> = recs
        .iter()
        .filter(|r| r["ev"] == "spindle")
        .map(|r| json!([r["t"], r["commanded_rpm"], r["vfd_rpm"], r["amps"], r["va"], r["line"]]))
        .collect();
    json!({
        "id": id,
        "program": start.map(|s| s["program"].clone()),
        "path": start.map(|s| s["path"].clone()),
        "hash": start.map(|s| s["hash"].clone()),
        "started": start.map(|s| s["t"].clone()),
        "ended": end.map(|e| e["t"].clone()),
        "seconds": end.map(|e| e["seconds"].clone()),
        "lines": start.map(|s| s["lines"].clone()),
        "result": result,
        "message": message,
        "executing": executing,
        "last_done": last_done,
        "done_ranges": progress.done_ranges(),
        "lines_done": progress.done_count(),
        "restart": restart,
        "ops": ops,
        "start": start.map(|s| {
            let mut s = s.clone();
            if let Value::Object(m) = &mut s {
                m.remove("config");
                m.remove("params");
            }
            s
        }),
        "error": error,
        "timeline": timeline,
        "timeline_cut": timeline_cut,
        "spindle": spindle,
        "truncated": read.truncated,
        "bad_lines": read.bad_lines,
        "has_program": program.is_some(),
        "line_note": "Lines are the program's own (1-based). Done = the board played past it; the line it was executing when the run ended had not finished.",
    })
}

/// The journals in `dir`, newest first: id, program, start, result.
pub fn list(dir: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".jsonl") && journal::safe_name(n)).collect();
    names.sort();
    names.reverse();
    names
        .into_iter()
        .take(1000)
        .map(|n| {
            let id = n.trim_end_matches(".jsonl").to_string();
            let path = dir.join(&n);
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let (first, last) = ends(&path);
            let first = first.and_then(|l| serde_json::from_str::<Value>(&l).ok());
            let last = last.and_then(|l| serde_json::from_str::<Value>(&l).ok());
            let end = last.as_ref().filter(|l| l["ev"] == "run_end");
            json!({
                "id": id,
                "bytes": size,
                "program": first.as_ref().map(|f| f["program"].clone()),
                "started": first.as_ref().map(|f| f["t"].clone()),
                "result": end.map(|e| e["result"].clone()).unwrap_or(json!(if last.as_ref().is_some_and(|l| l["ev"] == "crash") { "crash" } else { "no end recorded" })),
                "seconds": end.map(|e| e["seconds"].clone()),
                "last_done": end.map(|e| e["last_done"].clone()),
            })
        })
        .collect()
}

/// The first and last whole lines of a file, reading only its two ends.
fn ends(path: &Path) -> (Option<String>, Option<String>) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return (None, None) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // run_start holds the tool table and settings: a few tens of kB
    let mut head = vec![0; len.min(1 << 20) as usize];
    let _ = f.read_exact(&mut head);
    let head = String::from_utf8_lossy(&head);
    let first = head.split('\n').next().map(str::to_string);
    let tail_len = len.min(64 << 10);
    let _ = f.seek(SeekFrom::Start(len - tail_len));
    let mut tail = vec![0; tail_len as usize];
    let _ = f.read_exact(&mut tail);
    let tail = String::from_utf8_lossy(&tail);
    let last = tail.trim_end_matches('\n').rsplit('\n').next().map(str::to_string);
    (first, last)
}
