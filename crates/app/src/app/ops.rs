//! The op index on the Program page (each operation of the loaded program, its tool, lines and time, and
//! which one is running) and starting partway: from an op to the end, or that op alone. Nothing moves
//! until the operator has seen the start-up and ticked the op, the tool, the work offset and the first
//! move (see `machine::runfrom`).

use eframe::egui::{self, Align2, Button, Color32, FontId, RichText, ScrollArea, Vec2};
use machine::runfrom::{self, Now, Plan};
use machine::{Command, Mode, Snapshot};

use super::palette::*;
use super::{shims, App};

/// The confirm window for a start partway.
pub(super) struct RunFromDialog {
    /// The program it was opened for.
    program: usize,
    /// Which op, and only that op.
    op: usize,
    only: bool,
    /// What the plan was worked out from: the program, the tool in the spindle and whether it's measured.
    key: (usize, u32, bool),
    plan: Result<Plan, String>,
    /// Ticked: the op, the tool, the work offset, the first move.
    checks: [bool; 4],
}

/// Why the run buttons are off, if they are.
pub(super) fn cannot_run(s: &Snapshot) -> Option<&'static str> {
    match s.mode {
        Mode::Disconnected => Some("Not connected to the board"),
        Mode::EStop => Some("E-stop: press Reset first"),
        Mode::Alarm => Some("Alarm: press Reset first"),
        Mode::Running if s.paused.is_some() || s.hold => Some("A program is paused: stop it first"),
        Mode::Running | Mode::Probing | Mode::Homing | Mode::Jog => Some("The machine is busy: wait until it is idle"),
        Mode::Idle if s.tool_change.is_some() => Some("A tool change is in progress"),
        Mode::Idle if (0..3).any(|a| s.config.axes[a].enabled && !s.homed[a]) => Some("Home the machine first: the start-up lifts Z in machine coordinates"),
        Mode::Idle => None,
    }
}

fn clock(seconds: f64) -> String {
    let s = seconds.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

impl App {
    /// The op index, above the program listing.
    pub(super) fn op_index(&mut self, ui: &mut egui::Ui) {
        let s = self.snap.clone();
        let ops = &self.toolpath.ops;
        if ops.is_empty() {
            return;
        }
        let blocked = cannot_run(&s);
        let running = s.line.and_then(|l| ops.iter().position(|o| o.contains(l)));
        let header = match (running, s.run_window) {
            (Some(k), Some((_, Some(_)))) => format!("Operations ({}): running op {} only", ops.len(), k + 1),
            (Some(k), Some((_, None))) => format!("Operations ({}): running op {}, started partway", ops.len(), k + 1),
            (Some(k), None) => format!("Operations ({}): running op {}", ops.len(), k + 1),
            (None, _) => format!("Operations ({})", ops.len()),
        };
        let mut open_dialog = None;
        let mut show_line = None;
        egui::CollapsingHeader::new(RichText::new(header).strong())
            .id_salt("op-index")
            .default_open(true)
            .show(ui, |ui| {
                if let Some(why) = blocked {
                    ui.label(RichText::new(why).size(12.0).color(MUTED));
                }
                ScrollArea::vertical().id_salt("op-index-rows").max_height(230.0).show(ui, |ui| {
                    egui::Grid::new("op-index-grid").num_columns(6).spacing([8.0, 3.0]).striped(true).show(ui, |ui| {
                        for (k, op) in ops.iter().enumerate() {
                            let active = running == Some(k);
                            let tint = |t: RichText| if active { t.color(Color32::BLACK).background_color(AMBER) } else if op.moves { t.color(TEXT) } else { t.color(MUTED) };
                            ui.label(tint(RichText::new(format!("{}", k + 1)).font(FontId::monospace(12.0))));
                            let name = ui
                                .add(egui::Label::new(tint(RichText::new(&op.name).size(13.0))).truncate().sense(egui::Sense::click()))
                                .on_hover_text(format!(
                                    "{}{}\nlines {}-{}{}\nClick to show it in the listing",
                                    op.name,
                                    op.kind.as_deref().map(|k| format!(" ({k})")).unwrap_or_default(),
                                    op.start + 1,
                                    op.end,
                                    if op.moves { "" } else { "\nNothing moves in this op by itself" }
                                ));
                            if name.clicked() {
                                show_line = Some(op.header);
                            }
                            let tool = op.tool.map(|t| format!("T{t}")).unwrap_or_else(|| "-".into());
                            let cs = op.coord_system.filter(|c| *c != 0).map(|c| format!(" G{}", 54 + c)).unwrap_or_default();
                            ui.label(RichText::new(format!("{tool}{cs}")).size(12.0).color(MUTED));
                            ui.label(RichText::new(format!("{}-{}", op.start + 1, op.end)).font(FontId::monospace(11.0)).color(MUTED));
                            ui.label(RichText::new(if op.moves { clock(op.seconds) } else { String::new() }).size(12.0).color(MUTED))
                                .on_hover_text("Estimated from the moves, dwells and spin-ups; tool changes and probing not counted");
                            ui.horizontal(|ui| {
                                let why = blocked.unwrap_or("");
                                if ui
                                    .add_enabled(blocked.is_none(), Button::new(RichText::new("From here").size(12.0)))
                                    .on_hover_text("Start at this op and run to the end of the program")
                                    .on_disabled_hover_text(why)
                                    .clicked()
                                {
                                    open_dialog = Some((k, false));
                                }
                                let why_only = if op.moves { why } else { "Nothing moves in this op by itself" };
                                if ui
                                    .add_enabled(blocked.is_none() && op.moves, Button::new(RichText::new("Only").size(12.0)))
                                    .on_hover_text("Run this op alone, then Z up, spindle and coolant off")
                                    .on_disabled_hover_text(why_only)
                                    .clicked()
                                {
                                    open_dialog = Some((k, true));
                                }
                            });
                            ui.end_row();
                        }
                    });
                });
            });
        if let Some(line) = show_line {
            self.follow_line = false;
            self.scroll_to_line = Some(line);
        }
        if let Some((op, only)) = open_dialog {
            let program = Self::program_id(&s);
            self.run_from = Some(RunFromDialog { program, op, only, key: (0, u32::MAX, false), plan: Err(String::new()), checks: [false; 4] });
        }
    }

    /// Work out the start-up for the dialog's op, again whenever the program or the tool in the spindle changes.
    fn refresh_plan(&mut self) {
        let s = self.snap.clone();
        let Some(d) = &mut self.run_from else { return };
        let key = (Self::program_id(&s), s.loaded_tool, s.tool_measured);
        if d.key == key {
            return;
        }
        let Some(op) = self.toolpath.ops.get(d.op) else {
            self.run_from = None;
            return;
        };
        let now = Now { loaded_tool: s.loaded_tool, tool_measured: s.tool_measured, probe_tool: s.config.probing.probe_tool };
        d.plan = runfrom::plan(&s.program, &runfrom::Setup::from_snapshot(&s), &now, op.start, d.only.then_some(op.end), &op.name);
        // what was ticked was for the old plan
        if d.key.0 != 0 {
            d.checks = [false; 4];
        }
        d.key = key;
    }

    /// The confirm window: what will happen, the start-up G-code, four ticks, then Start.
    pub(super) fn run_from_window(&mut self, ctx: &egui::Context) {
        if self.run_from.is_none() {
            return;
        }
        // something started, the machine can't run now or another program was loaded: forget it
        if cannot_run(&self.snap).is_some() || self.run_from.as_ref().is_some_and(|d| d.program != Self::program_id(&self.snap)) {
            self.run_from = None;
            return;
        }
        self.refresh_plan();
        let s = self.snap.clone();
        let Some(d) = self.run_from.as_mut() else { return };
        let Some(op) = self.toolpath.ops.get(d.op).cloned() else {
            self.run_from = None;
            return;
        };
        let count = self.toolpath.ops.len();
        let mut close = false;
        let mut start = None;
        let screen = ctx.content_rect();
        egui::Window::new(if d.only { "Run one op" } else { "Start partway" })
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .max_width((screen.width() * 0.9).min(760.0))
            .max_height(screen.height() * 0.9)
            .show(ctx, |ui| {
                ui.label(RichText::new(format!("Op {} of {count}: {}", d.op + 1, op.name)).strong().size(16.0));
                ui.label(if d.only {
                    format!("Lines {}-{} only, then Z up to the top, spindle and coolant off.", op.start + 1, op.end)
                } else {
                    format!("From line {} to the end of the program.", op.start + 1)
                });
                ui.add_space(6.0);
                let plan = match &d.plan {
                    Ok(p) => p,
                    Err(e) => {
                        ui.label(RichText::new(format!("Can't start here: {e}")).color(RED).strong());
                        ui.add_space(8.0);
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                        return;
                    }
                };
                let tool_name = |t: u32| s.tools.get(&t).map(|x| x.description.clone()).filter(|d| !d.is_empty()).map(|d| format!("T{t} {d}")).unwrap_or(format!("T{t}"));
                let tool_line = if plan.tool == 0 {
                    "No tool named: whatever is in the spindle".to_string()
                } else if plan.own_tool_change {
                    format!("{}: the op changes to it itself (tool change routine, measured on the setter)", tool_name(plan.tool))
                } else if plan.tool_change {
                    format!(
                        "{}: {} is in the spindle, so the start-up changes to it first (tool change routine, measured on the setter)",
                        tool_name(plan.tool),
                        if s.loaded_tool == 0 { "no known tool".to_string() } else { format!("T{}", s.loaded_tool) }
                    )
                } else {
                    format!("{}: in the spindle{}", tool_name(plan.tool), if s.tool_measured { ", measured" } else { ", NOT measured since it went in" })
                };
                let cs = plan.coord_system.min(5);
                let o = s.work_offsets[cs];
                let offset_line = format!("G{} at machine X{:.3} Y{:.3} Z{:.3}{}", 54 + cs, o[0], o[1], o[2], if s.rotation != 0.0 { format!(", turned {:.3} deg", s.rotation) } else { String::new() });
                let rows = [
                    ("Op", format!("{} (op {}), from line {}", op.name, d.op + 1, op.start + 1)),
                    ("Tool", tool_line),
                    ("Work offset", offset_line),
                    ("First move", plan.first_move.clone()),
                ];
                for (i, (what, text)) in rows.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut d.checks[i], RichText::new(format!("{what}:")).strong());
                        ui.label(text);
                    });
                }
                let mut notes = plan.warnings.clone();
                for sh in shims::required(&s.program) {
                    notes.push(format!("Shims: {sh}"));
                }
                if !notes.is_empty() {
                    ui.add_space(4.0);
                    for n in &notes {
                        ui.label(RichText::new(format!("  •  {n}")).color(AMBER));
                    }
                }
                ui.add_space(6.0);
                egui::CollapsingHeader::new(format!("Start-up G-code ({} lines)", plan.run.preamble.len() + plan.run.epilogue.len()))
                    .default_open(true)
                    .show(ui, |ui| {
                        ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                            let mono = |t: &str, c: Color32| RichText::new(t.to_string()).font(FontId::monospace(12.5)).color(c);
                            for l in &plan.run.preamble {
                                ui.label(mono(l, TEXT));
                            }
                            ui.label(mono(
                                &match plan.run.stop {
                                    Some(stop) => format!("... the program, lines {}-{} ...", plan.run.start + 1, stop),
                                    None => format!("... the program, line {} to the end ...", plan.run.start + 1),
                                },
                                MUTED,
                            ));
                            for l in &plan.run.epilogue {
                                ui.label(mono(l, TEXT));
                            }
                        });
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ready = d.checks.iter().all(|c| *c);
                    if ui
                        .add_enabled(ready, Button::new(RichText::new(format!("Start at line {}", plan.run.start + 1)).color(GREEN).strong()))
                        .on_disabled_hover_text("Tick the op, the tool, the work offset and the first move once you've checked them")
                        .clicked()
                    {
                        start = Some(plan.run.clone());
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if let Some(run) = start {
            self.run_from = None;
            if self.guard_refuses() {
                return;
            }
            self.machine.send(Command::RunFrom(Box::new(run)));
        } else if close {
            self.run_from = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_as_a_clock() {
        assert_eq!(clock(9.4), "0:09");
        assert_eq!(clock(204.0), "3:24");
        assert_eq!(clock(3725.0), "1:02:05");
    }

    #[test]
    fn the_run_buttons_are_off_unless_idle_and_homed() {
        let mut s = machine::Controller::new(
            machine::MachineConfig::dmc2(),
            Box::new(machine::sim::Simulator::new(std::sync::Arc::new(machine::sim::ManualClock::default()))),
            std::sync::Arc::new(machine::sim::ManualClock::default()),
        )
        .snapshot();
        assert_eq!(cannot_run(&s), Some("Not connected to the board"));
        s.mode = Mode::EStop;
        assert!(cannot_run(&s).unwrap().contains("E-stop"));
        s.mode = Mode::Idle;
        assert!(cannot_run(&s).unwrap().contains("Home the machine"));
        s.homed = [true; 6];
        assert_eq!(cannot_run(&s), None);
        s.mode = Mode::Running;
        assert!(cannot_run(&s).unwrap().contains("busy"));
        s.paused = Some("Program paused (M0)".into());
        assert!(cannot_run(&s).unwrap().contains("paused"));
    }
}
