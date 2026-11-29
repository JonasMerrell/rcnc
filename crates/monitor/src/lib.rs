//! The run journal and the remote monitor.
//!
//! Data goes one way only:
//!
//! ```text
//! controller thread ──try_send──▶ snapshot tap ──▶ monitor thread ──▶ journal (disk)
//!   (never waits)                 (bounded)          (recorder)    └─▶ live view (Arc<String>) ◀── HTTP threads
//! UI thread (VFD, program path) ──try_send──▶ ┘
//! ```
//!
//! Nothing in this crate holds the controller's handle or can send it a command: the monitor gets snapshots
//! and has no channel back. The HTTP server reads the live view and the journal files. The one thing it
//! writes is an uploaded file, as a new file in the upload folder ([`uploads`]); the window is told, and
//! opening it is done at the machine.

pub mod journal;
pub mod recorder;
pub mod report;
pub mod server;
pub mod toolpath;
pub mod uploads;

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use machine::{MonitorSettings, Snapshot};
use serde_json::json;

pub use recorder::{Recorder, VfdSample};
pub use uploads::Uploaded;

/// The shortest token the server accepts.
pub const MIN_TOKEN: usize = 12;
/// Snapshots the tap holds for the monitor (5 ms each: 5 s of the controller's time).
pub const TAP_CAPACITY: usize = 1024;
/// The live view is rendered at most this often.
const LIVE_EVERY: Duration = Duration::from_millis(250);

/// Unix seconds now.
pub fn unix_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub struct Options {
    /// The data folder: journals go in its `runs` folder.
    pub data_dir: PathBuf,
    pub settings: MonitorSettings,
    /// The rcnc build, written into each journal.
    pub version: String,
}

enum UiInput {
    ProgramPath(Option<PathBuf>),
    Vfd(Option<VfdSample>),
    Quit(SyncSender<()>),
}

/// What the UI thread sends the monitor (the opened file's path, the VFD's readings). Never blocks: when
/// the monitor is behind, the update is dropped.
#[derive(Clone)]
pub struct MonitorLink {
    tx: SyncSender<UiInput>,
}

impl MonitorLink {
    pub fn program_path(&self, path: Option<PathBuf>) {
        let _ = self.tx.try_send(UiInput::ProgramPath(path));
    }

    pub fn vfd(&self, sample: Option<VfdSample>) {
        let _ = self.tx.try_send(UiInput::Vfd(sample));
    }
}

/// Lets the panic hook note a crash in the journal of the run going on, from any thread.
#[derive(Clone, Default)]
pub struct CrashNote(Arc<Mutex<Option<PathBuf>>>);

impl CrashNote {
    /// Append a `crash` record to the current journal, if a run is going (and the lock is free).
    pub fn write(&self, message: &str) {
        let Ok(guard) = self.0.try_lock() else { return };
        let Some(path) = guard.clone() else { return };
        drop(guard);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&path) {
            // on a line of its own, even if the monitor was halfway through one
            let line = journal::record_line(unix_now(), "crash", json!({"message": message}));
            let _ = f.write_all(format!("\n{line}").as_bytes());
            let _ = f.sync_data();
        }
    }

    fn set(&self, path: Option<PathBuf>) {
        if let Ok(mut g) = self.0.lock() {
            if *g != path {
                *g = path;
            }
        }
    }
}

pub struct Monitor {
    link: MonitorLink,
    crash: CrashNote,
    status: Arc<Mutex<String>>,
    done: Arc<AtomicBool>,
    pub shared: Arc<server::Shared>,
}

impl Monitor {
    /// Start the monitor thread on the controller's snapshots (`rx`, from a [`machine::SnapshotTap`]), and
    /// the web server if the settings switch it on.
    pub fn start(rx: Receiver<Arc<Snapshot>>, dropped: Arc<AtomicU64>, opts: Options) -> Monitor {
        let runs_dir = opts.settings.journal.then(|| opts.data_dir.join("runs"));
        // the server lists journals even if new ones are off for now
        let shared = server::Shared::new(&opts.settings.token, Some(opts.data_dir.join("runs")), upload_dir(&opts.settings, &opts.data_dir));
        let status = Arc::new(Mutex::new(start_server(&opts.settings, &shared)));
        let (tx, ui_rx) = mpsc::sync_channel::<UiInput>(64);
        let crash = CrashNote::default();
        let done = Arc::new(AtomicBool::new(false));
        let mut recorder = Recorder::new(runs_dir, &opts.version);
        recorder.watch_dropped(dropped);
        {
            let (shared, status, crash, done) = (shared.clone(), status.clone(), crash.clone(), done.clone());
            std::thread::Builder::new()
                .name("monitor".into())
                .spawn(move || run(recorder, rx, ui_rx, shared, status, crash, done))
                .expect("spawn monitor thread");
        }
        Monitor { link: MonitorLink { tx }, crash, status, done, shared }
    }

    pub fn link(&self) -> MonitorLink {
        self.link.clone()
    }

    pub fn crash_note(&self) -> CrashNote {
        self.crash.clone()
    }

    /// The server's state for the Settings page: where it listens, or why it doesn't.
    pub fn server_status(&self) -> String {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Files uploaded through the page since the last call.
    pub fn take_uploads(&self) -> Vec<Uploaded> {
        self.shared.take_uploaded()
    }

    /// Where uploads are saved, if they're on.
    pub fn upload_dir(&self) -> Option<PathBuf> {
        self.shared.uploads.as_ref().map(|f| f.dir.clone())
    }

    /// rcnc is closing: end the run's journal (after the controller has stopped the machine).
    pub fn shut_down(&self, timeout: Duration) {
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        let (ack, wait) = mpsc::sync_channel(1);
        if self.link.tx.send(UiInput::Quit(ack)).is_ok() {
            let _ = wait.recv_timeout(timeout);
        }
    }
}

/// The upload folder the settings name (None: uploads are off).
pub fn upload_dir(s: &MonitorSettings, data_dir: &std::path::Path) -> Option<PathBuf> {
    s.uploads.then(|| if s.upload_dir.trim().is_empty() { data_dir.join("uploads") } else { PathBuf::from(s.upload_dir.trim()) })
}

fn start_server(s: &MonitorSettings, shared: &Arc<server::Shared>) -> String {
    if !s.server {
        return "off (Settings: Remote monitor)".into();
    }
    if s.token.trim().len() < MIN_TOKEN {
        return format!("not started: it needs a token of at least {MIN_TOKEN} characters");
    }
    match TcpListener::bind((s.bind.as_str(), s.port)) {
        Ok(l) => {
            let at = l.local_addr().map(|a| a.to_string()).unwrap_or_default();
            match server::spawn(l, shared.clone()) {
                Ok(_) => format!("listening on http://{at}"),
                Err(e) => format!("not started: {e}"),
            }
        }
        Err(e) => format!("not started: can't listen on {}:{}: {e}", s.bind, s.port),
    }
}

fn run(
    mut rec: Recorder,
    rx: Receiver<Arc<Snapshot>>,
    ui: Receiver<UiInput>,
    shared: Arc<server::Shared>,
    status: Arc<Mutex<String>>,
    crash: CrashNote,
    done: Arc<AtomicBool>,
) {
    let mut published = Instant::now() - LIVE_EVERY;
    let mut last_snapshot = Instant::now();
    let publish = |rec: &Recorder, last_snapshot: Instant| {
        let server = status.lock().map(|s| s.clone()).unwrap_or_default();
        let mut live = rec.live(unix_now(), &server);
        live["snapshot_age"] = json!((last_snapshot.elapsed().as_secs_f64() * 10.0).round() / 10.0);
        shared.set_live(live.to_string());
    };
    let quit = |rec: &mut Recorder| {
        rec.shut_down(unix_now());
        crash.set(None);
        done.store(true, Ordering::SeqCst);
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(s) => {
                last_snapshot = Instant::now();
                rec.observe(s, unix_now());
                // catch up with what came in meanwhile
                while let Ok(s) = rx.try_recv() {
                    rec.observe(s, unix_now());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // the controller thread has ended (rcnc is closing)
                quit(&mut rec);
                publish(&rec, last_snapshot);
                return;
            }
        }
        while let Ok(u) = ui.try_recv() {
            match u {
                UiInput::ProgramPath(p) => rec.set_program_path(p),
                UiInput::Vfd(v) => rec.set_vfd(unix_now(), v),
                UiInput::Quit(ack) => {
                    quit(&mut rec);
                    publish(&rec, last_snapshot);
                    let _ = ack.try_send(());
                    return;
                }
            }
        }
        rec.tick(unix_now());
        crash.set(rec.current_path.clone());
        if let Some(s) = rec.latest() {
            shared.set_token(s.config.monitor.token.trim());
        }
        if published.elapsed() >= LIVE_EVERY {
            published = Instant::now();
            publish(&rec, last_snapshot);
        }
    }
}

/// A token for the monitor: 128 bits from the operating system's random source (through std's hash
/// keys), as 32 hex digits.
pub fn new_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

#[cfg(test)]
mod tests {
    /// Read-only by construction: nothing in this crate can reach the controller's command channel.
    #[test]
    fn nothing_here_can_send_the_controller_a_command() {
        let sources = [
            include_str!("lib.rs"),
            include_str!("recorder.rs"),
            include_str!("server.rs"),
            include_str!("journal.rs"),
            include_str!("report.rs"),
            include_str!("toolpath.rs"),
            include_str!("uploads.rs"),
        ];
        // spelled in pieces so this test doesn't find itself
        let forbidden = [["Controller", "Handle"].concat(), ["Command", "::"].concat(), ["mpsc::Sender<", "Command"].concat(), [".send(", "Command"].concat()];
        for (i, src) in sources.iter().enumerate() {
            for f in &forbidden {
                assert!(!src.contains(f.as_str()), "source {i} mentions {f}");
            }
        }
    }

    #[test]
    fn tokens_are_long_and_differ() {
        let (a, b) = (super::new_token(), super::new_token());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }
}
