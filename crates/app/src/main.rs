//! CNC controller desktop app: a modern replacement for Mach3.

mod app;
mod dialog;
mod link;
mod preview;
mod sheet;

use std::sync::Arc;
use std::time::Duration;

use blueskyt::protocol::BoardSetup;
use blueskyt::BlueSkyBoard;
use machine::backend::Backend;
use machine::sim::{RealClock, Simulator};
use machine::store;
use machine::{Controller, ControllerHandle, MachineConfig};

/// Which rcnc this is: the version, the git commit it was built from, and
/// "+dirty" if it was built with uncommitted changes. Shown in the top left
/// and the title bar, so it can be checked against the commit that should be running.
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " · ",
    env!("RCNC_COMMIT"),
);
/// Built with uncommitted changes, so the commit alone doesn't say what's running.
pub const DIRTY: bool = !env!("RCNC_DIRTY").is_empty();

const USAGE: &str = "usage: cnc-controller [--sim [--sim-stock=X,Y,H] [--sim-bores=X,Y;X,Y [--sim-chips]] [--sim-audio=cut.wav]] [program.nc]

  --sim                run against the built-in simulator instead of the DMC2's USB board
  -V, --version        print which rcnc build this is
  --sim-stock=X,Y,H    put an X by Y mm block, H mm tall, in the middle of the simulator's table
                       for the probe to find
  --sim-bores=X,Y;X,Y  Ø8 bores through that block, X,Y mm from its middle (for FIND_BORES)
  --sim-chips          a chip in the first of those bores, knocked off by the first try (for Probe again)
  --sim-audio=cut.wav  play a recording in place of the microphone";

fn main() -> eframe::Result<()> {
    // a file dialog, in its own process (see dialog.rs)
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(dialog::PICK_FILE) {
        dialog::child_main(&args[2..]);
    }
    let mut simulate = false;
    let mut program = None;
    let mut stock = None;
    let mut bores: Vec<[f64; 2]> = vec![];
    let mut chips = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--sim" => simulate = true,
            "--sim-chips" => chips = true,
            _ if arg.starts_with("--sim-bores=") => {
                for xy in arg["--sim-bores=".len()..].split(';').filter(|v| !v.trim().is_empty()) {
                    let v: Vec<f64> = xy.split(',').filter_map(|v| v.trim().parse().ok()).collect();
                    let [x, y] = v[..] else {
                        eprintln!("--sim-bores needs X,Y;X,Y in mm\n{USAGE}");
                        std::process::exit(2);
                    };
                    bores.push([x, y]);
                }
            }
            _ if arg.starts_with("--sim-stock=") => {
                let v: Vec<f64> = arg["--sim-stock=".len()..].split(',').filter_map(|v| v.trim().parse().ok()).collect();
                let [x, y, h] = v[..] else {
                    eprintln!("--sim-stock needs X,Y,H in mm\n{USAGE}");
                    std::process::exit(2);
                };
                stock = Some([x, y, h]);
            }
            _ if arg.starts_with("--sim-audio=") => {
                let _ = app::ears::SIM_AUDIO.set(std::path::PathBuf::from(&arg["--sim-audio=".len()..]));
            }
            "-V" | "--version" => {
                println!("rcnc {VERSION}{}", if DIRTY { " +dirty" } else { "" });
                return Ok(());
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if arg.starts_with('-') => {
                eprintln!("unknown option {arg}\n{USAGE}");
                std::process::exit(2);
            }
            _ => program = Some(arg),
        }
    }

    let clock = Arc::new(RealClock::new());
    let backend: Box<dyn Backend> = if simulate {
        let mut sim = Simulator::new(clock.clone());
        if let Some([x, y, h]) = stock {
            sim.add_stock(&MachineConfig::dmc2(), x, y, h);
            for (i, [bx, by]) in bores.iter().enumerate() {
                sim.add_bore(&MachineConfig::dmc2(), *bx, *by, 8.0, chips && i == 0);
            }
        }
        Box::new(sim)
    } else {
        Box::new(BlueSkyBoard::new(BoardSetup::dmc2()))
    };
    // Settings, tool table and work offsets live in the data folder and are
    // saved as they change; the DMC2 defaults apply until something is saved.
    // The simulator keeps its own, so trying things out never changes the real machine's.
    let data = if simulate { store::data_dir().join("sim") } else { store::data_dir() };
    let _ = app::ears::DATA.set(data.clone());
    let mut settings_error = None;
    let config = match store::load::<MachineConfig>(&data.join("machine.json")) {
        Ok(Some(c)) => c,
        Ok(None) if simulate => machine::sim::dmc2_sim_config(),
        Ok(None) => MachineConfig::dmc2(),
        Err(e) => {
            // Kept aside, so saving the defaults doesn't overwrite it.
            let kept = store::set_aside(&data.join("machine.json"));
            settings_error = Some(format!("Alarm: the machine settings could not be loaded ({e}); using DMC2 defaults, {kept}"));
            MachineConfig::dmc2()
        }
    };
    // Windows sleeps in 15.6 ms ticks unless asked: the controller's 5 ms
    // loop would really run at 15.6 ms and eat into the board's motion buffer.
    #[cfg(windows)]
    unsafe {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(period: u32) -> u32;
        }
        timeBeginPeriod(1);
    }
    let monitor_settings = config.monitor.clone();
    let mut controller = Controller::new(config, backend, clock);
    controller.persist_to(data.clone());
    if let Some(e) = settings_error {
        controller.report_alarm(e);
    }
    // The run journal and the remote monitor get every snapshot the controller publishes, through a tap
    // it never waits on, and have no way to send it anything.
    let (tap, snapshots, dropped) = machine::SnapshotTap::new(monitor::TAP_CAPACITY);
    let handle = ControllerHandle::spawn_with_tap(controller, Some(tap));
    let version = format!("rcnc {VERSION}{}", if DIRTY { " +dirty" } else { "" });
    let monitor = Arc::new(monitor::Monitor::start(snapshots, dropped, monitor::Options { data_dir: data.clone(), settings: monitor_settings, version }));
    stop_machine_on_panic(handle.clone(), monitor.crash_note());
    let sheets = Arc::new(sheet::Sheets::new(data.join("sheets")));
    link::spawn(handle.clone(), sheets.clone());
    let web_data = data.join("webview");
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(format!("rcnc {VERSION}{}", if DIRTY { " +dirty" } else { "" }))
            .with_icon(icon())
            // Small enough for a 720p screen, even at 125% scaling (1024 × 576), if Windows doesn't maximize it.
            .with_inner_size([1000.0, 540.0])
            .with_min_inner_size([800.0, 480.0])
            .with_maximized(true),
        ..Default::default()
    };
    let ui_handle = handle.clone();
    let result = eframe::run_native(
        "CNC Controller",
        options,
        Box::new({
            let monitor = monitor.clone();
            move |cc| Ok(Box::new(app::App::new(cc, ui_handle, sheets, web_data, monitor).with_program(program.map(Into::into))))
        }),
    );
    // The window is gone, however it went: the machine must not keep going
    // with nobody watching it.
    if !handle.shut_down(SHUTDOWN_WAIT) {
        eprintln!("the controller did not confirm the machine was stopped");
    }
    // then the end of the run's journal, if one was going
    monitor.shut_down(Duration::from_secs(1));
    result
}

/// The window and taskbar icon (the .exe's own icon is set by build.rs).
fn icon() -> eframe::egui::IconData {
    let img = image::load_from_memory(include_bytes!("../assets/icon.png")).expect("icon.png is a valid PNG").into_rgba8();
    let (width, height) = img.dimensions();
    eframe::egui::IconData { rgba: img.into_raw(), width, height }
}

/// How long quitting waits for the controller to stop the board.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// If the window's thread panics, stop the machine before anything else.
/// The controller thread catches its own panics; other threads (the
/// preview, the CAM link) can fail without touching the machine. On Windows
/// a panic in the window's event loop aborts the process rather than
/// unwinding out of `run_native`, so this hook is the last chance to switch
/// the spindle and drives off.
fn stop_machine_on_panic(handle: ControllerHandle, crash: monitor::CrashNote) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        let thread = std::thread::current();
        if thread.name() == Some("main") {
            eprintln!("rcnc crashed: stopping the machine");
            handle.shut_down(SHUTDOWN_WAIT);
            // in the run's journal, after the machine is stopped
            crash.write(&format!("the window's thread panicked: {info}"));
        }
    }));
}

