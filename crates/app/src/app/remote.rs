//! The run journal and the remote monitor, from the window's side: what only the UI knows (the opened
//! file's path, the VFD's readings) goes to the monitor each frame without waiting, and the Settings page
//! section that switches it on, and the files uploaded through the page, offered to open. The monitor itself
//! (the `monitor` crate) never gets the controller's handle: it can't move the machine or change anything,
//! and an upload is only a new file in its folder until someone here opens it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, Button, DragValue, RichText};
use machine::{Command, ControllerHandle, Mode, MonitorSettings, Snapshot};
use monitor::{Monitor, MonitorLink, Uploaded, VfdSample};

use super::palette::*;
use super::vfd::SpindleVfd;

pub struct Remote {
    monitor: Arc<Monitor>,
    link: MonitorLink,
    sent_path: Option<Option<PathBuf>>,
    sent_vfd: Option<Option<VfdSample>>,
    /// The settings being edited (None: as saved).
    draft: Option<MonitorSettings>,
    /// Uploads not dismissed yet, newest last.
    uploads: Vec<Uploaded>,
}

impl Remote {
    pub fn new(monitor: Arc<Monitor>) -> Remote {
        Remote { link: monitor.link(), monitor, sent_path: None, sent_vfd: None, draft: None, uploads: vec![] }
    }

    /// Each frame: tell the monitor what changed, and note new uploads in the log.
    pub fn poll(&mut self, program: Option<&Path>, vfd: &SpindleVfd, machine: &ControllerHandle) {
        for u in self.monitor.take_uploads() {
            machine.send(Command::Note(format!("Uploaded through the monitor from {}: {} ({}), saved as {}", u.from, u.name, size(u.bytes), u.path.display())));
            self.uploads.retain(|o| o.path != u.path);
            self.uploads.push(u);
            let cut = self.uploads.len().saturating_sub(5);
            self.uploads.drain(..cut);
        }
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

    /// The uploads not dismissed yet, over the program: Open (when the machine is stopped) or dismiss.
    /// Returns the program to open.
    pub fn uploads_ui(&mut self, ui: &mut egui::Ui, can_open: bool) -> Option<PathBuf> {
        let mut open = None;
        let mut dismiss = None;
        for (i, u) in self.uploads.iter().enumerate().rev() {
            egui::Frame::group(ui.style()).fill(ui.visuals().faint_bg_color).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Uploaded:").color(MUTED));
                    ui.label(RichText::new(&u.name).strong());
                    ui.label(RichText::new(format!("{}, {}", size(u.bytes), u.from)).size(12.0).color(MUTED));
                    if u.is_gcode() {
                        let b = ui.add_enabled(can_open, Button::new("Open")).on_disabled_hover_text("Stop the machine to open another program");
                        if b.clicked() {
                            open = Some(u.path.clone());
                            dismiss = Some(i);
                        }
                    } else {
                        ui.label(RichText::new(format!("in {}", u.path.parent().map(|p| p.display().to_string()).unwrap_or_default())).size(12.0).color(MUTED));
                    }
                    if ui.small_button("✕").on_hover_text("Dismiss (the file stays in the folder)").clicked() {
                        dismiss = Some(i);
                    }
                });
            });
        }
        if let Some(i) = dismiss {
            self.uploads.remove(i);
        }
        open
    }

    pub fn settings_ui(&mut self, ui: &mut egui::Ui, s: &Snapshot, machine: &ControllerHandle) {
        ui.label(RichText::new("Run journal and remote monitor").size(16.0).strong());
        ui.label(
            RichText::new(
                "Every program run is journalled (lines, ops, tool changes, spindle and VFD, holds, alarms) in the runs folder, written as it happens. The monitor serves a page of it and can take uploaded files: nothing on it can move the machine, load a program or change a setting.",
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
            ui.label(RichText::new("Uploads").color(MUTED));
            ui.horizontal(|ui| {
                ui.checkbox(&mut d.uploads, "Take files uploaded from the page")
                    .on_hover_text("They are only saved, never loaded or run: rcnc offers each one to open here. Applies at the next start.");
                ui.add(egui::TextEdit::singleline(&mut d.upload_dir).desired_width(220.0).hint_text("data folder\\uploads"));
            });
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
                "Journals: {}. Uploads: {}. A new token applies at once; the server, address, port and uploads at the next start. Open http://<this PC>:{}/ (any user name, the token as password), or /?token=<token> once.",
                super::ears::DATA.get().cloned().unwrap_or_default().join("runs").display(),
                self.monitor.upload_dir().map(|d| d.display().to_string()).unwrap_or_else(|| "off".into()),
                saved.port
            ))
            .size(12.0)
            .color(MUTED),
        );
    }
}

fn size(b: u64) -> String {
    match b {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / 1048576.0),
        b if b >= 1024 => format!("{} kB", b / 1024),
        b => format!("{b} B"),
    }
}
