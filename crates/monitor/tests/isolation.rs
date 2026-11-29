//! Nothing at the monitor's end can hold up the controller: not a monitor that stops reading, not web
//! clients that connect and never send, nor ones that ask for a big answer and never read it.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use machine::sim::{RealClock, Simulator};
use machine::{Command, Controller, ControllerHandle, MachineConfig, Mode, MonitorSettings, SnapshotTap};
use monitor::{Monitor, Options, VfdSample};

const TOKEN: &str = "test-token-0123456789";

fn controller(monitor: MonitorSettings) -> Controller {
    let clock = Arc::new(RealClock::new());
    let config = MachineConfig { monitor, ..MachineConfig::dmc2() };
    Controller::new(config, Box::new(Simulator::new(clock.clone())), clock)
}

/// The longest the controller went without publishing a new snapshot, watched for `secs`.
fn longest_gap(h: &ControllerHandle, secs: f64) -> f64 {
    let start = Instant::now();
    let (mut last, mut seen_at, mut worst) = (h.snapshot().time, Instant::now(), 0.0f64);
    while start.elapsed().as_secs_f64() < secs {
        let t = h.snapshot().time;
        if t != last {
            worst = worst.max(seen_at.elapsed().as_secs_f64());
            last = t;
            seen_at = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    worst.max(seen_at.elapsed().as_secs_f64())
}

fn wait_for(h: &ControllerHandle, mode: Mode) {
    let start = Instant::now();
    while h.snapshot().mode != mode {
        assert!(start.elapsed() < Duration::from_secs(5), "never got to {mode:?}: {:?}", h.snapshot().mode);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_monitor_that_never_reads_cannot_hold_up_the_controller() {
    let (tap, _rx, dropped) = SnapshotTap::new(4);
    let h = ControllerHandle::spawn_with_tap(controller(MonitorSettings::default()), Some(tap));
    h.send(Command::Connect);
    h.send(Command::Reset);
    wait_for(&h, Mode::Idle);
    h.send(Command::Load { name: "t.nc".into(), text: "M3 S8000\nG1 X50 F100\nM30".into() });
    h.send(Command::CycleStart);
    wait_for(&h, Mode::Running);
    let gap = longest_gap(&h, 1.0);
    assert!(gap < 0.15, "the controller stalled {gap:.3} s");
    assert!(dropped.load(std::sync::atomic::Ordering::Relaxed) > 50, "snapshots were dropped, not waited for");
    assert!(h.shut_down(Duration::from_secs(2)));
}

#[test]
fn hung_web_clients_cannot_hold_up_the_controller_or_the_monitor() {
    let data = std::env::temp_dir().join(format!("rcnc-monitor-iso-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(data.join("runs")).unwrap();
    // a journal far bigger than the socket buffers: its answer can't be written unless the client reads
    let big = "{\"t\":1,\"ev\":\"lines\",\"reached\":[1,2,3,4,5,6,7,8,9]}\n".repeat(1_400_000);
    std::fs::write(data.join("runs").join("20200101-000000Z-big.jsonl"), &big).unwrap();

    let (tap, rx, dropped) = SnapshotTap::new(monitor::TAP_CAPACITY);
    // the same settings in machine.json as the monitor starts with (it follows the token there)
    let settings = MonitorSettings { server: true, bind: "127.0.0.1".into(), port: 0, token: TOKEN.into(), ..Default::default() };
    let h = ControllerHandle::spawn_with_tap(controller(settings.clone()), Some(tap));
    let mon = Monitor::start(rx, dropped.clone(), Options { data_dir: data.clone(), settings, version: "test".into() });
    let status = mon.server_status();
    let addr = status.strip_prefix("listening on http://").unwrap_or_else(|| panic!("{status}")).to_string();
    h.send(Command::Connect);
    h.send(Command::Reset);
    wait_for(&h, Mode::Idle);
    h.send(Command::Load { name: "t.nc".into(), text: "M3 S8000\nG1 X50 F100\nM30".into() });
    h.send(Command::CycleStart);
    wait_for(&h, Mode::Running);
    let baseline = longest_gap(&h, 0.5);

    let get = |path: &str| -> String {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\r\n").unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    assert!(get("/api/live").starts_with("HTTP/1.1 200"));

    let mut hung = vec![];
    // connect and never send a request
    for _ in 0..4 {
        hung.push(TcpStream::connect(&addr).unwrap());
    }
    // ask for the big journal and never read it
    for _ in 0..3 {
        let mut s = TcpStream::connect(&addr).unwrap();
        write!(s, "GET /api/runs/20200101-000000Z-big/journal HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\r\n").unwrap();
        hung.push(s);
    }
    std::thread::sleep(Duration::from_millis(300));
    // the silent ones hold a thread each until the timeout. The unread answers may too, or not: Windows can
    // take a whole 70 MB answer into the socket's buffer, and then that thread is done.
    assert!(mon.shared.connections() >= 4, "the hung clients hold {} server threads", mon.shared.connections());
    // the server still answers others, and the monitor still follows the machine
    let live = get("/api/live");
    assert!(live.starts_with("HTTP/1.1 200"), "{}", &live[..live.len().min(200)]);
    assert!(live.contains("\"state\":\"Running\""), "{}", &live[..live.len().min(400)]);
    // more than the server takes: the rest are turned away, nothing waits
    for _ in 0..monitor::server::MAX_CONNECTIONS + 5 {
        if let Ok(s) = TcpStream::connect(&addr) {
            hung.push(s);
        }
    }
    // the UI's updates to the monitor never block either
    let link = mon.link();
    let t = Instant::now();
    for i in 0..20_000 {
        link.vfd(Some(VfdSample { rpm: Some(i as f64), ..Default::default() }));
    }
    assert!(t.elapsed() < Duration::from_millis(200), "sending VFD readings took {:?}", t.elapsed());

    let gap = longest_gap(&h, 1.5);
    assert!(gap < 0.15 && gap < baseline + 0.1, "the controller stalled {gap:.3} s with hung clients (baseline {baseline:.3} s)");
    assert_eq!(h.snapshot().mode, Mode::Running);
    assert_eq!(dropped.load(std::sync::atomic::Ordering::Relaxed), 0, "the monitor kept up");

    // the clients go away: the server is free again
    drop(hung);
    let start = Instant::now();
    loop {
        let r = get("/api/live");
        if r.starts_with("HTTP/1.1 200") {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(3), "server still busy after the clients left");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(h.shut_down(Duration::from_secs(2)));
    mon.shut_down(Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(&data);
}

/// Uploads go to the upload folder and nowhere else, while the machine runs, without it noticing: a whole
/// one is saved under a new name, one cut off or stalled leaves nothing, and the program running stays.
#[test]
fn uploads_while_running_only_add_files_and_cannot_stall_anything() {
    let data = std::env::temp_dir().join(format!("rcnc-monitor-upload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let (tap, rx, dropped) = SnapshotTap::new(monitor::TAP_CAPACITY);
    let settings = MonitorSettings { server: true, bind: "127.0.0.1".into(), port: 0, token: TOKEN.into(), ..Default::default() };
    let h = ControllerHandle::spawn_with_tap(controller(settings.clone()), Some(tap));
    let mon = Monitor::start(rx, dropped, Options { data_dir: data.clone(), settings, version: "test".into() });
    let status = mon.server_status();
    let addr = status.strip_prefix("listening on http://").unwrap_or_else(|| panic!("{status}")).to_string();
    let uploads = mon.upload_dir().unwrap();
    assert_eq!(uploads, data.join("uploads"));
    h.send(Command::Connect);
    h.send(Command::Reset);
    wait_for(&h, Mode::Idle);
    h.send(Command::Load { name: "t.nc".into(), text: "M3 S8000\nG1 X50 F100\nM30".into() });
    h.send(Command::CycleStart);
    wait_for(&h, Mode::Running);
    let head = |name: &str, len: usize, expect: bool| {
        format!(
            "POST /api/uploads/{name} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\nX-Rcnc-Upload: 1\r\nContent-Length: {len}\r\n{}\r\n",
            if expect { "Expect: 100-continue\r\n" } else { "" }
        )
    };
    let body: Vec<u8> = "G1 X1 Y1 F500\n".repeat(80_000).into_bytes(); // ~1.1 MB

    // one that stalls halfway, and one that hangs up halfway
    let mut stalled = TcpStream::connect(&addr).unwrap();
    stalled.write_all(head("stalled.nc", body.len(), false).as_bytes()).unwrap();
    stalled.write_all(&body[..body.len() / 2]).unwrap();
    {
        let mut cut = TcpStream::connect(&addr).unwrap();
        cut.write_all(head("cut.nc", body.len(), false).as_bytes()).unwrap();
        cut.write_all(&body[..1000]).unwrap();
    }

    // a whole one, the way curl sends it: headers, wait for the go-ahead, then the body
    let mut s = TcpStream::connect(&addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(head("part.nc", body.len(), true).as_bytes()).unwrap();
    let mut go = [0u8; 25];
    s.read_exact(&mut go).unwrap();
    assert_eq!(&go, b"HTTP/1.1 100 Continue\r\n\r\n");
    s.write_all(&body).unwrap();
    let mut answer = String::new();
    let _ = s.read_to_string(&mut answer);
    assert!(answer.starts_with("HTTP/1.1 201"), "{answer}");
    assert_eq!(std::fs::read(uploads.join("part.nc")).unwrap(), body);

    // the controller didn't notice: same program, still running, no stall
    let gap = longest_gap(&h, 1.0);
    assert!(gap < 0.15, "the controller stalled {gap:.3} s");
    let snap = h.snapshot();
    assert_eq!((snap.mode, snap.program_name.as_deref()), (Mode::Running, Some("t.nc")));
    let got = mon.take_uploads();
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].name.as_str(), got[0].bytes), ("part.nc", body.len() as u64));

    // the stalled one is dropped at the timeout, and neither half-file ever shows up
    std::thread::sleep(monitor::server::IO_TIMEOUT + Duration::from_secs(1));
    let mut names: Vec<String> = std::fs::read_dir(&uploads).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["part.nc"]);
    let mut rest = vec![];
    stalled.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let _ = stalled.read_to_end(&mut rest);
    let rest = String::from_utf8_lossy(&rest);
    assert!(rest.is_empty() || rest.starts_with("HTTP/1.1 408"), "{rest}");
    assert!(mon.take_uploads().is_empty());
    assert!(h.shut_down(Duration::from_secs(2)));
    mon.shut_down(Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(&data);
}
