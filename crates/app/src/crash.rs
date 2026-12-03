//! When rcnc itself crashes: stop the machine first, then say so in the run's journal.
//!
//! The panic hook (main.rs) covers Rust panics. This covers what a panic hook can't: a Windows exception
//! nothing handles, such as the access violations in the Intel OpenGL driver (`ig9icd64.dll`) that ended
//! rcnc twice mid-cut on 2026-12-03. Windows calls the process's unhandled exception filter on the
//! faulting thread before Windows Error Reporting ends the process; this one has the controller thread
//! stop the board (abort, spindle, coolant and drives off, as when rcnc quits), waits for the journal's
//! `run_end` (`crashed`), and hands the exception on, so WER still writes its report and dump.
//!
//! A last-chance filter, not a first-chance (vectored) handler: those also see exceptions that some code
//! catches and carries on from, and stopping the machine mid-cut for one of those would be a crash of our
//! own making. What this can't catch at all (a fail-fast such as heap corruption `c0000374`, a kill, a
//! filter replaced by a DLL) is left to the crash guard (guard.rs), which stops the board from another
//! process once rcnc is gone.
//!
//! The filter runs on a thread that has just faulted, maybe inside the graphics driver with its locks held,
//! maybe because the heap is broken. So until the machine is stopped it allocates nothing and takes no
//! lock: it notes the crash as plain data, sets the controller's crash flag and polls.

// Only Windows has the filter; elsewhere the tests still run `on_fatal`.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;
use std::time::Duration;

use machine::ControllerHandle;
use monitor::{Crash, CrashNote};

/// How long the filter waits for the controller to stop the board (it takes a cycle and a USB exchange).
const STOP_WAIT: Duration = Duration::from_secs(2);
/// Then for the journal's end.
const JOURNAL_WAIT: Duration = Duration::from_secs(1);

pub struct Targets {
    pub handle: ControllerHandle,
    pub note: CrashNote,
}

static TARGETS: OnceLock<Targets> = OnceLock::new();
/// Set by the first fatal exception: a second one, from inside the handling, goes straight to Windows.
static FIRED: AtomicBool = AtomicBool::new(false);

/// What the filter does, on the faulting thread, given what faulted. Separate from the Windows part so the
/// tests can run it.
pub fn on_fatal(targets: &Targets, crash: Crash) -> bool {
    targets.note.mark(crash);
    // The controller thread can't wait for itself: the guard stops the board once the process is gone.
    if std::thread::current().name() == Some(machine::controller::CONTROLLER_THREAD) {
        return false;
    }
    let stopped = targets.handle.crash_stop(STOP_WAIT);
    targets.note.wait_closed(JOURNAL_WAIT);
    stopped
}

/// Install the filter for the controller `handle` and the run journal's `note`.
pub fn install(handle: ControllerHandle, note: CrashNote) {
    let _ = TARGETS.set(Targets { handle, note });
    imp::install();
}

/// Put the filter back if something else (a DLL the window loads) has replaced it. Cheap; the window calls
/// it every frame.
pub fn keep_installed() {
    if TARGETS.get().is_some() {
        imp::install();
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    struct ExceptionRecord {
        code: u32,
        flags: u32,
        record: *mut ExceptionRecord,
        address: *mut c_void,
        parameters: u32,
        information: [usize; 15],
    }

    #[repr(C)]
    struct ExceptionPointers {
        record: *mut ExceptionRecord,
        context: *mut c_void,
    }

    type Filter = unsafe extern "system" fn(*mut ExceptionPointers) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetUnhandledExceptionFilter(filter: Option<Filter>) -> Option<Filter>;
        fn GetModuleHandleExW(flags: u32, address: *const u16, module: *mut *mut c_void) -> i32;
        fn GetModuleFileNameW(module: *mut c_void, name: *mut u16, size: u32) -> u32;
    }

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x2;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;

    pub fn install() {
        unsafe {
            SetUnhandledExceptionFilter(Some(filter));
        }
    }

    unsafe extern "system" fn filter(info: *mut ExceptionPointers) -> i32 {
        if FIRED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let Some(targets) = TARGETS.get() else { return EXCEPTION_CONTINUE_SEARCH };
        let (code, address) = match info.as_ref().and_then(|i| i.record.as_ref()) {
            Some(r) => (r.code, r.address as usize),
            None => (0, 0),
        };
        // The module the fault was in, by name (on the stack: nothing allocated).
        let mut module = [0u8; 64];
        let mut offset = 0;
        let mut handle: *mut c_void = std::ptr::null_mut();
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        if address != 0 && GetModuleHandleExW(flags, address as *const u16, &mut handle) != 0 {
            offset = address.wrapping_sub(handle as usize);
            let mut wide = [0u16; 260];
            let n = (GetModuleFileNameW(handle, wide.as_mut_ptr(), wide.len() as u32) as usize).min(wide.len());
            let path = &wide[..n];
            let name = &path[path.iter().rposition(|&c| c == b'\\' as u16).map_or(0, |i| i + 1)..];
            for (out, &c) in module.iter_mut().zip(name) {
                *out = if c < 128 { c as u8 } else { b'?' };
            }
        }
        on_fatal(targets, Crash::Exception { code, address, module, offset });
        EXCEPTION_CONTINUE_SEARCH
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn install() {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use machine::sim::{RealClock, Simulator};
    use machine::{Command, Controller, MachineConfig, Mode, MonitorSettings, SnapshotTap};
    use std::sync::Arc;
    use std::time::Instant;

    /// The filter's work on a crash in the window's thread mid-run: the machine stops, then the journal ends
    /// as `crashed`, naming the driver.
    #[test]
    fn a_driver_crash_stops_the_machine_and_ends_the_journal() {
        let data = std::env::temp_dir().join(format!("rcnc-crash-filter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let clock = Arc::new(RealClock::new());
        let settings = MonitorSettings::default();
        let config = MachineConfig { monitor: settings.clone(), ..MachineConfig::dmc2() };
        let c = Controller::new(config, Box::new(Simulator::new(clock.clone())), clock);
        let (tap, rx, dropped) = SnapshotTap::new(monitor::TAP_CAPACITY);
        let handle = ControllerHandle::spawn_with_tap(c, Some(tap));
        let mon = monitor::Monitor::start(rx, dropped, monitor::Options { data_dir: data.clone(), settings, version: "test".into() });
        handle.send(Command::Connect);
        handle.send(Command::Reset);
        handle.send(Command::Load { name: "edc-1.nc".into(), text: "M3 S8000\nM8\nG1 X100 F200\nM30".into() });
        let start = Instant::now();
        while handle.snapshot().mode != Mode::Idle {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.send(Command::CycleStart);
        while handle.snapshot().mode != Mode::Running {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        let targets = Targets { handle: handle.clone(), note: mon.crash_note() };
        let mut module = [0u8; 64];
        module[..12].copy_from_slice(b"ig9icd64.dll");
        let t = Instant::now();
        assert!(on_fatal(&targets, Crash::Exception { code: 0xC000_0005, address: 0x7ffa_0003_3171, module, offset: 0x33171 }));
        assert!(t.elapsed() < Duration::from_millis(500), "took {:?}", t.elapsed());
        // the controller let the board go: the last snapshot it published was still running, and it's done
        assert!(handle.shut_down(Duration::ZERO), "the controller isn't done");
        let journal = std::fs::read_dir(data.join("runs"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .unwrap();
        let end = monitor::journal::read(&journal).unwrap().records.pop().unwrap();
        assert_eq!((end["ev"].as_str(), end["result"].as_str()), (Some("run_end"), Some("crashed")), "{end}");
        assert!(end["message"].as_str().unwrap().contains("ig9icd64.dll+0x33171"), "{end}");
        let _ = std::fs::remove_dir_all(&data);
    }
}
