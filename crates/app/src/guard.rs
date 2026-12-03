//! The crash guard: a second, tiny rcnc process that stops the board if rcnc dies without letting it go.
//!
//! The BlueSkyT board has no host watchdog. When rcnc dies it plays out the motion it already has (at most
//! `QUEUE_CAPACITY` segments of 4 ms, about a second) and then holds still, with the spindle, coolant and
//! drive enable left as they were, until something tells it otherwise. The crash filter (crash.rs) stops it
//! from inside rcnc for most crashes, but not for all: a fail-fast (heap corruption, `c0000374`, two of the
//! five crashes since 11/17), rcnc being killed, or the filter itself crashing.
//!
//! So rcnc starts `cnc-controller --crash-guard <data folder>` with a pipe to it. The guard does nothing but
//! wait on the pipe. When rcnc closes properly it says `bye` first (after it has stopped the board itself)
//! and the guard just ends. If the pipe closes without one, rcnc has died: the guard opens the board, sends
//! Mach3's goodbye (abort, every output off with reset on, disconnect), ends the run's journal as `crashed`
//! if nothing did, and notes it in `crash-guard.log`.
//!
//! The pipe closes when the process ends however it ends, so this needs nothing from rcnc at the time.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use blueskyt::board::Stopped;
use blueskyt::protocol::BoardSetup;
use blueskyt::BlueSkyBoard;
use machine::{store, MachineConfig};

pub const ARG: &str = "--crash-guard";
const BYE: &str = "bye";

/// rcnc's end of the guard.
pub struct Guard {
    stdin: Option<ChildStdin>,
    _child: Child,
}

impl Guard {
    /// Start the guard for the board, with rcnc's data folder (settings, journals, its log).
    pub fn spawn(data: &Path) -> std::io::Result<Guard> {
        Self::spawn_exe(&std::env::current_exe()?, &[], data)
    }

    fn spawn_exe(exe: &Path, pre: &[&str], data: &Path) -> std::io::Result<Guard> {
        let mut cmd = Command::new(exe);
        cmd.args(pre).arg(ARG).arg(data).arg(std::process::id().to_string());
        cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // no console window of its own, and not ended with rcnc's console
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn()?;
        Ok(Guard { stdin: child.stdin.take(), _child: child })
    }

    /// rcnc is closing properly and has let the board go: the guard can end without touching it.
    pub fn release(mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "{BYE}");
        }
    }
}

/// `cnc-controller --crash-guard <data folder> <rcnc's pid>`: wait for rcnc to end, and stop the board if
/// it didn't say goodbye.
pub fn child_main(args: &[String]) -> ! {
    let data = PathBuf::from(args.first().map(String::as_str).unwrap_or("."));
    let pid = args.get(1).cloned().unwrap_or_default();
    if !wait_for_parent(std::io::stdin().lock()) {
        let note = stop_board(&data, |config| BlueSkyBoard::new(BoardSetup::dmc2()).stop_after_host_died(config));
        log(&data, &format!("rcnc (process {pid}) ended without closing: {note}"));
    }
    std::process::exit(0)
}

/// Read rcnc's pipe until it closes; true if rcnc said goodbye first.
fn wait_for_parent(input: impl BufRead) -> bool {
    let mut bye = false;
    for line in input.lines() {
        match line {
            Ok(l) if l.trim() == BYE => bye = true,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    bye
}

/// Stop the board (`stop`: the real one, or a fake in tests) and end the run's journal; what happened.
fn stop_board(data: &Path, stop: impl FnOnce(&MachineConfig) -> machine::backend::Result<Stopped>) -> String {
    let config = store::load::<MachineConfig>(&data.join("machine.json")).ok().flatten().unwrap_or_else(MachineConfig::dmc2);
    let board = match stop(&config) {
        Ok(Stopped::Answered) => "the guard stopped the board: abort, spindle, coolant and drives off".to_string(),
        Ok(Stopped::Reconnected) => {
            "the guard stopped the board (it answered only after a new handshake): abort, spindle, coolant and drives off".to_string()
        }
        Err(e) => format!("the guard could not reach the board to stop it ({e}): check the machine"),
    };
    let message = format!("rcnc ended without closing (a crash it couldn't catch, or it was killed); {board}.");
    let journal = match monitor::journal::end_unended(&data.join("runs"), monitor::unix_now(), Duration::from_secs(120), "crashed", &message) {
        Ok(Some(p)) => format!("; ended the journal {}", p.display()),
        Ok(None) => String::new(),
        Err(e) => format!("; the journal: {e}"),
    };
    format!("{board}{journal}")
}

fn log(data: &Path, line: &str) {
    let t = monitor::journal::iso_time(monitor::unix_now());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(data.join("crash-guard.log")) {
        let _ = writeln!(f, "{t} {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goodbye_or_not() {
        assert!(wait_for_parent(&b"bye\n"[..]));
        assert!(wait_for_parent(&b"\r\nbye\r\n"[..]));
        assert!(!wait_for_parent(&b""[..]), "the pipe closed with no goodbye: rcnc died");
        assert!(!wait_for_parent(&b"by"[..]), "cut off mid-word");
    }

    #[test]
    fn a_death_mid_run_stops_the_board_and_ends_the_journal() {
        let data = std::env::temp_dir().join(format!("rcnc-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(data.join("runs")).unwrap();
        let journal = data.join("runs").join("20261203-190000Z-edc-1.jsonl");
        std::fs::write(&journal, monitor::journal::record_line(1.0, "run_start", serde_json::json!({}))).unwrap();
        let mut asked = None;
        let note = stop_board(&data, |c| {
            asked = Some(c.name.clone());
            Ok(Stopped::Answered)
        });
        assert_eq!(asked, Some(MachineConfig::dmc2().name), "no machine.json: the DMC2's settings");
        assert!(note.contains("stopped the board") && note.contains("ended the journal"), "{note}");
        let end = monitor::journal::read(&journal).unwrap().records.pop().unwrap();
        assert_eq!(end["result"], "crashed");
        // a board it can't reach is said plainly
        let note = stop_board(&data, |_| Err(machine::backend::BackendError::NotFound));
        assert!(note.contains("could not reach the board"), "{note}");
        assert!(!note.contains("ended the journal"), "the journal had already ended: {note}");
        let _ = std::fs::remove_dir_all(&data);
    }

    /// The real thing, as processes: a guard whose parent goes away without a goodbye logs it (here it
    /// finds no board, as on any PC without one); one told goodbye logs nothing.
    #[test]
    fn the_guard_process_acts_only_when_rcnc_dies() {
        let exe = std::env::current_exe().unwrap();
        for (bye, expect_log) in [(true, false), (false, true)] {
            let data = std::env::temp_dir().join(format!("rcnc-guard-proc-{}-{bye}", std::process::id()));
            let _ = std::fs::remove_dir_all(&data);
            std::fs::create_dir_all(&data).unwrap();
            // the test binary runs this module's `guard_child` test as the guard
            let mut g = Guard::spawn_exe(&exe, &["guard::tests::guard_child", "--exact", "--ignored", "--nocapture", "--"], &data).unwrap();
            if bye {
                g.stdin.as_mut().map(|s| writeln!(s, "{BYE}"));
            }
            drop(g.stdin.take());
            let _ = g._child.wait();
            let log = std::fs::read_to_string(data.join("crash-guard.log")).unwrap_or_default();
            assert_eq!(!log.is_empty(), expect_log, "bye {bye}: {log}");
            if expect_log {
                assert!(log.contains("ended without closing"), "{log}");
            }
            let _ = std::fs::remove_dir_all(&data);
        }
    }

    /// The guard's side of the test above (run by it, not on its own).
    #[test]
    #[ignore]
    fn guard_child() {
        let args: Vec<String> = std::env::args().collect();
        let Some(i) = args.iter().position(|a| a == ARG) else { return };
        if !wait_for_parent(std::io::stdin().lock()) {
            // no board here: the real stop, which reports it can't find one
            let note = stop_board(Path::new(&args[i + 1]), |config| BlueSkyBoard::new(BoardSetup::dmc2()).stop_after_host_died(config));
            log(Path::new(&args[i + 1]), &format!("rcnc (process {}) ended without closing: {note}", args[i + 2]));
        }
    }
}
