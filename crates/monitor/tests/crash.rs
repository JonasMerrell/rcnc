//! rcnc crashing mid-run (a graphics driver fault in the window's thread): the crash handler's stop ends the
//! run's journal with `run_end` `crashed`, saying what crashed, after the machine is stopped.

use std::sync::Arc;
use std::time::{Duration, Instant};

use machine::sim::{RealClock, Simulator};
use machine::{Command, Controller, ControllerHandle, MachineConfig, Mode, MonitorSettings, SnapshotTap};
use monitor::{journal, Crash, Monitor, Options};

fn wait_for(h: &ControllerHandle, mode: Mode) {
    let start = Instant::now();
    while h.snapshot().mode != mode {
        assert!(start.elapsed() < Duration::from_secs(5), "never got to {mode:?}: {:?}", h.snapshot().mode);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_crash_mid_run_ends_the_journal_as_crashed() {
    let data = std::env::temp_dir().join(format!("rcnc-monitor-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let clock = Arc::new(RealClock::new());
    let settings = MonitorSettings::default();
    let config = MachineConfig { monitor: settings.clone(), ..MachineConfig::dmc2() };
    let c = Controller::new(config, Box::new(Simulator::new(clock.clone())), clock);
    let (tap, rx, dropped) = SnapshotTap::new(monitor::TAP_CAPACITY);
    let h = ControllerHandle::spawn_with_tap(c, Some(tap));
    let mon = Monitor::start(rx, dropped, Options { data_dir: data.clone(), settings, version: "test".into() });
    h.send(Command::Connect);
    h.send(Command::Reset);
    wait_for(&h, Mode::Idle);
    h.send(Command::Load { name: "edc.nc".into(), text: "M3 S8000\nG1 X50 F100\nG1 Y50\nM30".into() });
    h.send(Command::CycleStart);
    wait_for(&h, Mode::Running);
    std::thread::sleep(Duration::from_millis(300));

    // what the exception filter does, on the window's thread
    let note = mon.crash_note();
    let mut module = [0u8; 64];
    module[..12].copy_from_slice(b"ig9icd64.dll");
    note.mark(Crash::Exception { code: 0xC000_0005, address: 0x7ffa_1234_5678, module, offset: 0x60_8273 });
    assert!(h.crash_stop(Duration::from_secs(2)), "the controller didn't stop");
    assert!(note.wait_closed(Duration::from_secs(2)), "the journal wasn't ended");

    let runs: Vec<_> = std::fs::read_dir(data.join("runs")).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "jsonl")).collect();
    assert_eq!(runs.len(), 1, "{runs:?}");
    let read = journal::read(&runs[0]).unwrap();
    let end = read.records.last().unwrap();
    assert_eq!(end["ev"], "run_end", "{end}");
    assert_eq!(end["result"], "crashed", "{end}");
    let message = end["message"].as_str().unwrap();
    assert!(message.contains("0xc0000005 (access violation) in ig9icd64.dll+0x608273"), "{message}");
    assert!(message.contains("stopped the machine"), "{message}");
    // nothing more is written after it: main's own shut_down, if the process gets that far, adds nothing
    assert!(h.shut_down(Duration::from_secs(1)));
    mon.shut_down(Duration::from_secs(1));
    assert_eq!(journal::read(&runs[0]).unwrap().records.len(), read.records.len());
    let _ = std::fs::remove_dir_all(&data);
}
