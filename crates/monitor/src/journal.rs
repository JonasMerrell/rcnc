//! The run journal: one JSON object per line (`.jsonl`), appended as things happen.
//!
//! **Crash safety.** Each record is written whole with one `write` straight to the file (no buffer in
//! rcnc), so it is with the operating system the moment it happens: a crash or kill of rcnc loses nothing
//! written. For a power cut the file is also synced to the disk at most a second after a record, and at
//! once for an alarm, an E-stop, a crash note and the end of the run. The cut log, by comparison, is
//! saved every 10 s. A power cut can still leave the last line half-written: [`read`] skips a last line
//! that doesn't parse and says so.
//!
//! Line numbers in the journal are the program's own, 1-based, as the editor and the alarms show them.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

/// Longest a record waits in the OS before it's synced to the disk.
pub const SYNC_EVERY: Duration = Duration::from_secs(1);

pub struct Journal {
    file: File,
    path: PathBuf,
    synced: Instant,
    unsynced: bool,
}

impl Journal {
    /// A new journal at `path` (its folder is made if it isn't there).
    pub fn create(path: &Path) -> std::io::Result<Journal> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Journal { file, path: path.to_path_buf(), synced: Instant::now(), unsynced: false })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record: `{"t": <unix seconds>, "ev": <kind>, ..fields}`. `urgent` syncs it to the disk now.
    pub fn write(&mut self, t: f64, ev: &str, fields: Value, urgent: bool) -> std::io::Result<()> {
        let line = record_line(t, ev, fields);
        self.file.write_all(line.as_bytes())?;
        self.unsynced = true;
        if urgent || self.synced.elapsed() >= SYNC_EVERY {
            self.sync()?;
        }
        Ok(())
    }

    /// Sync to the disk if anything is waiting and it's been a second (the monitor calls this every tick).
    pub fn tick(&mut self) -> std::io::Result<()> {
        if self.unsynced && self.synced.elapsed() >= SYNC_EVERY {
            self.sync()?;
        }
        Ok(())
    }

    pub fn sync(&mut self) -> std::io::Result<()> {
        self.file.sync_data()?;
        self.synced = Instant::now();
        self.unsynced = false;
        Ok(())
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = self.file.sync_data();
    }
}

/// One record as a line, `t` and `ev` first.
pub fn record_line(t: f64, ev: &str, fields: Value) -> String {
    let mut m = Map::new();
    m.insert("t".into(), json!((t * 1000.0).round() / 1000.0));
    m.insert("ev".into(), json!(ev));
    if let Value::Object(f) = fields {
        for (k, v) in f {
            m.insert(k, v);
        }
    }
    let mut s = Value::Object(m).to_string();
    s.push('\n');
    s
}

/// A journal read back.
#[derive(Debug, Default)]
pub struct Read {
    pub records: Vec<Value>,
    /// The last line was cut short (rcnc stopped while writing it: a power cut), and was left out.
    pub truncated: bool,
    /// Lines before the last that didn't parse (shouldn't happen), left out.
    pub bad_lines: usize,
}

/// Read a journal, skipping a last line that was cut short.
pub fn read(path: &Path) -> std::io::Result<Read> {
    let bytes = std::fs::read(path)?;
    Ok(parse(&String::from_utf8_lossy(&bytes)))
}

pub fn parse(text: &str) -> Read {
    let mut out = Read::default();
    let lines: Vec<&str> = text.split('\n').collect();
    let n = lines.len();
    for (i, line) in lines.into_iter().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v @ Value::Object(_)) => out.records.push(v),
            _ if i + 1 == n => out.truncated = true,
            _ => out.bad_lines += 1,
        }
    }
    out
}

/// What has run, worked out from the executing lines as they were seen, in order. The board reports the
/// line of the segment it is playing; rcnc reads it every 25 ms or so, so a short line can go by between
/// two looks. The queue plays in program order, so when the executing line moves forward from `a` to `b`,
/// every line from `a` up to `b - 1` has run. When it goes back (a loop or a subprogram), `a` has run.
/// The line executing now has not finished: it's never counted done until the run completes.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    done: Vec<bool>,
    pub executing: Option<usize>,
    /// The last line known to have run to its end, in the order the program ran.
    pub last_done: Option<usize>,
}

impl Progress {
    /// The board is on `line` now.
    pub fn reach(&mut self, line: usize) {
        match self.executing {
            Some(a) if line == a => return,
            Some(a) if line > a => {
                self.mark(a, line - 1);
                self.last_done = Some(line - 1);
            }
            Some(a) => {
                self.mark(a, a);
                self.last_done = Some(a);
            }
            None => {}
        }
        self.executing = Some(line);
    }

    /// The program ran to its end: the line it ended on is done too.
    pub fn complete(&mut self) {
        if let Some(a) = self.executing {
            self.mark(a, a);
            self.last_done = Some(a);
        }
    }

    fn mark(&mut self, from: usize, to: usize) {
        if to >= self.done.len() {
            self.done.resize(to + 1, false);
        }
        for d in &mut self.done[from..=to] {
            *d = true;
        }
    }

    pub fn is_done(&self, line: usize) -> bool {
        self.done.get(line).copied().unwrap_or(false)
    }

    /// The lines done, as `[first, last]` ranges.
    pub fn done_ranges(&self) -> Vec<[usize; 2]> {
        let mut out: Vec<[usize; 2]> = vec![];
        for (i, d) in self.done.iter().enumerate() {
            if !*d {
                continue;
            }
            match out.last_mut() {
                Some(r) if r[1] + 1 == i => r[1] = i,
                _ => out.push([i, i]),
            }
        }
        out
    }

    pub fn done_count(&self) -> usize {
        self.done.iter().filter(|d| **d).count()
    }
}

/// `2026-11-29T19:35:12Z` from unix seconds.
pub fn iso_time(unix: f64) -> String {
    let secs = unix.floor() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil from days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

/// A journal's file name: `20261129-193512Z-<program>.jsonl`, the program's name cut down to letters,
/// digits, `-` and `_`.
pub fn file_name(unix: f64, program: &str) -> String {
    // a Windows path on any system
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let stem = Path::new(base).file_stem().and_then(|s| s.to_str()).unwrap_or("program");
    let mut clean: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    clean.truncate(60);
    if clean.is_empty() {
        clean = "program".into();
    }
    let t = iso_time(unix).replace(['-', ':'], "");
    // 20261129T193512Z -> 20261129-193512Z
    format!("{}-{}-{clean}.jsonl", &t[..8], &t[9..])
}

/// For the crash guard, once rcnc has died: if the newest journal in `dir` was being written in the last
/// `recent` and has no `run_end`, end it with `result` and `message`. Returns the journal it ended. A
/// journal that already ended (the crash handler got that far, or no run was going) is left alone, and so
/// is an older one left without an end by an earlier kill: it can't be this death's.
pub fn end_unended(dir: &Path, now: f64, recent: Duration, result: &str, message: &str) -> std::io::Result<Option<PathBuf>> {
    let newest = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .max_by(|a, b| a.file_name().cmp(&b.file_name()));
    let Some(path) = newest else { return Ok(None) };
    let fresh = std::fs::metadata(&path)?.modified()?.elapsed().map_or(true, |age| age <= recent);
    if !fresh || read(&path)?.records.iter().any(|r| r["ev"] == "run_end") {
        return Ok(None);
    }
    let mut f = OpenOptions::new().append(true).open(&path)?;
    // on a line of its own, whatever the last write left
    let line = record_line(now, "run_end", json!({"result": result, "message": message}));
    f.write_all(format!("\n{line}").as_bytes())?;
    f.sync_data()?;
    Ok(Some(path))
}

/// A name the server may open: a journal or program copy file name, nothing that leaves the folder.
pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 120
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with('.')
        && !name.contains("..")
}

/// FNV-1a, 64 bits: names the exact program text that ran (to tell two versions of a file apart, not
/// to guard against tampering).
pub fn fnv64(text: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_crash_guard_ends_only_a_fresh_unended_journal() {
        let dir = std::env::temp_dir().join(format!("rcnc-journal-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let recent = Duration::from_secs(120);
        assert_eq!(end_unended(&dir, 1.0, recent, "crashed", "m").unwrap(), None, "no journals");
        // an older run that ended, and the newest cut off mid-line by the crash
        let old = dir.join("20261203-010000Z-edc-1.jsonl");
        std::fs::write(&old, format!("{}{}", record_line(1.0, "run_start", json!({})), record_line(2.0, "run_end", json!({"result": "completed"})))).unwrap();
        let new = dir.join("20261203-020000Z-edc-1.jsonl");
        std::fs::write(&new, format!("{}{{\"t\": 4, \"ev\": \"li", record_line(3.0, "run_start", json!({})))).unwrap();
        assert_eq!(end_unended(&dir, 5.0, recent, "crashed", "rcnc died").unwrap(), Some(new.clone()));
        let r = read(&new).unwrap();
        let end = r.records.last().unwrap();
        assert_eq!((end["ev"].as_str(), end["result"].as_str(), end["message"].as_str()), (Some("run_end"), Some("crashed"), Some("rcnc died")));
        assert_eq!(r.bad_lines, 1, "the half line stays as it was, on its own");
        // once is enough
        assert_eq!(end_unended(&dir, 6.0, recent, "crashed", "again").unwrap(), None);
        assert_eq!(read(&new).unwrap().records.len(), r.records.len());
        // the newest without an end but not written lately: an earlier kill's, not this one's
        let stale = dir.join("20261203-030000Z-other.jsonl");
        std::fs::write(&stale, record_line(7.0, "run_start", json!({}))).unwrap();
        assert_eq!(end_unended(&dir, 8.0, Duration::ZERO, "crashed", "m").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rcnc-journal-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_cut_short_last_line_is_skipped_and_the_rest_reads() {
        let dir = temp("trunc");
        let path = dir.join("run.jsonl");
        {
            let mut j = Journal::create(&path).unwrap();
            j.write(1.0, "run_start", json!({"program": "a.nc"}), true).unwrap();
            j.write(2.0, "lines", json!({"reached": [1, 2, 3]}), false).unwrap();
            j.write(3.0, "alarm", json!({"message": "E-stop", "line": 3}), true).unwrap();
        }
        // a power cut halfway through the next record
        let full = std::fs::read_to_string(&path).unwrap();
        let next = record_line(4.0, "lines", json!({"reached": [4, 5, 6], "executing": 6}));
        std::fs::write(&path, format!("{full}{}", &next[..next.len() / 2])).unwrap();
        let r = read(&path).unwrap();
        assert!(r.truncated);
        assert_eq!(r.bad_lines, 0);
        assert_eq!(r.records.len(), 3);
        assert_eq!(r.records[2]["ev"], "alarm");
        assert_eq!(r.records[2]["line"], 3);
        // every possible cut point parses to whole records only
        for cut in 0..full.len() {
            let r = parse(&full[..cut]);
            assert_eq!(r.bad_lines, 0, "cut at {cut}");
            assert!(r.records.len() <= 3);
            let whole = full[..cut].matches('\n').count();
            assert!(r.records.len() >= whole, "cut at {cut}: {} of {whole}", r.records.len());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_record_is_in_the_file_as_soon_as_it_is_written() {
        let dir = temp("flush");
        let path = dir.join("run.jsonl");
        let mut j = Journal::create(&path).unwrap();
        for i in 0..5 {
            j.write(i as f64, "lines", json!({"reached": [i]}), false).unwrap();
            // read by another handle, the journal still open: as a crash would leave it
            let r = read(&path).unwrap();
            assert_eq!(r.records.len(), i + 1);
            assert!(!r.truncated);
        }
        drop(j);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_counts_lines_passed_between_looks_and_never_the_one_running() {
        let mut p = Progress::default();
        p.reach(5);
        assert_eq!(p.last_done, None);
        p.reach(6);
        assert_eq!(p.last_done, Some(5));
        // short lines 7..9 went by between two looks
        p.reach(10);
        assert_eq!(p.last_done, Some(9));
        assert!((5..=9).all(|l| p.is_done(l)));
        assert!(!p.is_done(10));
        // a loop back
        p.reach(7);
        assert_eq!(p.last_done, Some(10));
        assert_eq!(p.done_ranges(), vec![[5, 10]]);
        p.reach(8);
        p.complete();
        assert_eq!(p.last_done, Some(8));
    }

    #[test]
    fn names() {
        assert_eq!(iso_time(0.0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_time(1_795_980_912.0), "2026-11-29T19:35:12Z");
        assert_eq!(file_name(1_795_980_912.0, r"C:\jobs\op 1 (top).nc"), "20261129-193512Z-op_1__top_.jsonl");
        assert!(safe_name("20261129-193512Z-op1.jsonl"));
        for bad in ["", "../x.jsonl", "a/b", r"a\b", ".hidden", "a..b", "x y"] {
            assert!(!safe_name(bad), "{bad}");
        }
    }
}
