//! Try the monitor page without the mill: the simulator runs a two-op program over and over (E-stopping it
//! partway every other run, to show an interrupted journal), with the monitor serving on 127.0.0.1.
//!
//! `cargo run -p cnc-monitor --example sim_monitor -- [port] [data-folder]`, then open
//! `http://127.0.0.1:<port>/?token=sim-monitor-token`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use machine::sim::{RealClock, Simulator};
use machine::{Command, Controller, ControllerHandle, MachineConfig, Mode, MonitorSettings, SnapshotTap};
use monitor::{Monitor, Options};

fn program() -> String {
    let mut p = String::from("(Made by rCAD demo)\n(T1 D6 flat endmill)\nG21 G90 G17\nG54\nM3 S8000\n\n(Face top - Face)\nG0 X0 Y0 Z2\nG1 Z-0.2 F300\n");
    for i in 0..30 {
        p.push_str(&format!("G1 X{:.1} Y{:.1} F1500\n", (i % 2) as f64 * 30.0, i as f64 * 0.8));
    }
    p.push_str("G0 Z2\n\n(Pocket 10x10 - Pocket)\nG0 X40 Y0\nG1 Z-1 F300\n");
    for i in 0..40 {
        p.push_str(&format!("G1 X{:.2} Y{:.2} F900\n", 40.0 + (i % 2) as f64 * 10.0, i as f64 * 0.5));
    }
    p.push_str("G0 Z5\nM5\nM30\n");
    p
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(7351);
    let data = args.get(2).map(Into::into).unwrap_or_else(|| std::env::temp_dir().join("rcnc-sim-monitor"));
    let token = "sim-monitor-token".to_string();
    let settings = MonitorSettings { server: true, bind: "127.0.0.1".into(), port, token: token.clone(), ..Default::default() };
    let clock = Arc::new(RealClock::new());
    let config = MachineConfig { monitor: settings.clone(), ..MachineConfig::dmc2() };
    let c = Controller::new(config, Box::new(Simulator::new(clock.clone())), clock);
    let (tap, rx, dropped) = SnapshotTap::new(monitor::TAP_CAPACITY);
    let h = ControllerHandle::spawn_with_tap(c, Some(tap));
    let mon = Monitor::start(rx, dropped, Options { data_dir: data.clone(), settings, version: "rcnc sim-monitor example".into() });
    println!("{} — open http://127.0.0.1:{port}/?token={token}  (journals in {})", mon.server_status(), data.join("runs").display());
    h.send(Command::Connect);
    h.send(Command::Reset);
    let text = program();
    let mut run = 0u64;
    loop {
        run += 1;
        while h.snapshot().mode != Mode::Idle {
            if matches!(h.snapshot().mode, Mode::EStop | Mode::Alarm) {
                h.send(Command::Reset);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(3));
        h.send(Command::Load { name: "demo-part.nc".into(), text: text.clone() });
        h.send(Command::CycleStart);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) || h.snapshot().mode == Mode::Running {
            // every other run: E-stop in the pocket
            if run % 2 == 1 && h.snapshot().line.is_some_and(|l| l > 60) {
                h.send(Command::EStop);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
