//! The run journal and the remote monitor, from the window's side: what only the UI knows (the opened
//! file's path, the VFD's readings) goes to the monitor each frame without waiting, and the Settings page
//! section that switches it on. The monitor itself (the `monitor` crate) never gets the controller's
//! handle: it can't move the machine or change anything.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, Button, DragValue, RichText};
use machine::{Command, ControllerHandle, Mode, MonitorSettings, Snapshot};
use monitor::{Monitor, MonitorLink, VfdSample};

use super::palette::*;
use super::vfd::SpindleVfd;

pub struct Remote {
    monitor: Arc<Monitor>,
    link: MonitorLink,
    sent_path: Option<Option<PathBuf>>,
    sent_vfd: Option<Option<VfdSample>>,
    /// The settings being edited (None: as saved).
    draft: Option<MonitorSettings>,
}

impl Remote {
    pub fn new(monitor: Arc<Monitor>) -> Remote {
        Remote { link: monitor.link(), monitor, sent_path: None, sent_vfd: None, draft: None }
    }

    /// Each frame: tell the monitor what changed.
    pub fn poll(&mut self, program: Option<&Path>, vfd: &SpindleVfd) {
        let path = program.map(Path::to_path_buf);
        if self.sent_path.as_ref() != Some(&path) {
            self.link.program_path(path.clone());
            self.sent_path = Some(path);
        }
        let sample = vfd.connected().then_some(()).and(vfd.last.as_ref()).map(|r| VfdSample {
            rpm: vfd.rpm(),
            hz: r.out_hz,
            set_hz: r.set_hz,
            amps: r.amps,
            va: r.apparent_va(),
        });
        if self.sent_vfd != Some(sample) {
            self.link.vfd(sample);
            self.sent_vfd = Some(sample);
        }
    }

    pub fn settings_ui(&mut self, ui: &mut egui::Ui, s: &Snapshot, machine: &ControllerHandle) {
        ui.label(RichText::new("Run journal and remote monitor").size(16.0).strong());
        ui.label(
            RichText::new(
                "Every program run is journalled (lines, ops, tool changes, spindle and VFD, holds, alarms) in the runs folder, written as it happens. The monitor serves a read-only page of it: nothing on it can move the machine or change a setting.",
            )
            .size(12.0)
            .color(MUTED),
        );
        let saved = &s.config.monitor;
        let d = self.draft.get_or_insert_with(|| saved.clone());
        ui.checkbox(&mut d.journal, "Keep a journal of each run");
        ui.checkbox(&mut d.server, "Serve the monitor page (needs a token; restart rcnc to start or stop it)");
        egui::Grid::new("monitor").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
            ui.label(RichText::new("Listen on").color(MUTED));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut d.bind).desired_width(120.0).hint_text("0.0.0.0"));
                ui.label("port");
                ui.add(DragValue::new(&mut d.port).range(1024..=65535));
            });
            ui.end_row();
            ui.label(RichText::new("Token (the page's password)").color(MUTED));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut d.token).desired_width(260.0).hint_text("at least 12 characters"));
                if ui.button("New token").on_hover_text("A random 32-character token").clicked() {
                    d.token = monitor::new_token();
                }
            });
            ui.end_row();
            ui.label(RichText::new("Journals kept").color(MUTED));
            ui.add(DragValue::new(&mut d.keep_runs).range(0..=100_000)).on_hover_text("The oldest are deleted when a run starts; 0 keeps them all");
            ui.end_row();
        });
        let idle = matches!(s.mode, Mode::Idle | Mode::EStop | Mode::Disconnected | Mode::Alarm);
        let dirty = d != saved;
        let short = d.server && d.token.trim().len() < monitor::MIN_TOKEN;
        ui.horizontal(|ui| {
            if ui.add_enabled(dirty && idle && !short, Button::new("Save")).clicked() {
                let mut c = s.config.clone();
                d.token = d.token.trim().to_string();
                c.monitor = d.clone();
                machine.send(Command::SetConfig(Box::new(c)));
            }
            if ui.add_enabled(dirty, Button::new("Revert")).clicked() {
                *d = saved.clone();
            }
            if short {
                ui.label(RichText::new(format!("The token needs at least {} characters", monitor::MIN_TOKEN)).color(AMBER));
            } else if dirty && !idle {
                ui.label(RichText::new("Stop the machine to save").color(MUTED));
            }
        });
        if !dirty {
            self.draft = None;
        }
        let status = self.monitor.server_status();
        let color = if status.starts_with("listening") { GREEN } else { MUTED };
        ui.label(RichText::new(format!("Server: {status}")).color(color));
        ui.label(
            RichText::new(format!(
                "Journals: {}. A new token applies at once; the server, address and port at the next start. Open http://<this PC>:{}/ (any user name, the token as password), or /?token=<token> once.",
                super::ears::DATA.get().cloned().unwrap_or_default().join("runs").display(),
                saved.port
            ))
            .size(12.0)
            .color(MUTED),
        );
    }
}
