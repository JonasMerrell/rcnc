//! Tool length wear in the UI: the Tools tab's wear rows (nudge, type, clear) and the status bar's pill,
//! so a non-zero wear is never in force unnoticed. The controller clamps, logs and decides when a change
//! goes in (`machine::controller::wear`).

use eframe::egui::{self, Button, DragValue, RichText};
use gcode::Tool;
use machine::{Command, Snapshot};

use super::palette::*;
use super::{section_title, App};

/// One nudge of the − / + buttons, mm.
pub const NUDGE: f64 = 0.01;

/// How tool `tool`'s length wear stands.
#[derive(Debug, Clone, PartialEq)]
pub enum WearState {
    /// No wear set and none in force.
    None,
    /// The table's wear is the one in force (in work Z from the touch-off, or in G43).
    InEffect(f64),
    /// The table's wear goes in at the next tool change, touch-off, G43 or Cycle Start; `now` is in force.
    Pending { now: f64, next: f64 },
    /// The tool isn't loaded and measured: its wear goes in when it's measured (or by G43).
    AtTouchOff(f64),
}

/// The wear in force for `tool` from the snapshot, if any: work Z from its touch-off, else G43's.
fn in_force(s: &Snapshot, tool: u32) -> Option<f64> {
    match s.z_wear {
        Some((t, w)) if t == tool => Some(w),
        _ if s.tool == tool && s.tlo_wear != 0.0 => Some(s.tlo_wear),
        _ => None,
    }
}

pub fn state(s: &Snapshot, tool: u32) -> WearState {
    state_of(s.tools.get(&tool).map_or(0.0, |t| t.length_wear), in_force(s, tool))
}

/// From the table's wear and the one in force, if any.
fn state_of(table: f64, in_force: Option<f64>) -> WearState {
    match in_force {
        Some(now) if (now - table).abs() > 1e-9 => WearState::Pending { now, next: table },
        Some(now) if now == 0.0 && table == 0.0 => WearState::None,
        None if table == 0.0 => WearState::None,
        Some(now) => WearState::InEffect(now),
        None => WearState::AtTouchOff(table),
    }
}

/// The tool in the spindle as the status bar shows it (during a change, the one coming out).
fn spindle_tool(s: &Snapshot) -> u32 {
    s.tool_change.as_ref().map_or(s.loaded_tool, |t| t.from)
}

/// The status bar's wear pill for the tool in the spindle, when there's any wear to know about.
pub fn pill(ui: &mut egui::Ui, s: &Snapshot) {
    let tool = spindle_tool(s);
    let text = match state(s, tool) {
        WearState::None => return,
        WearState::InEffect(w) => format!("T{tool} Z wear {w:+.3}"),
        WearState::Pending { now, next } => format!("T{tool} Z wear {now:+.3} → {next:+.3} next change"),
        WearState::AtTouchOff(w) => format!("T{tool} Z wear {w:+.3} at touch-off"),
    };
    egui::Frame::new()
        .fill(AMBER.gamma_multiply(0.25))
        .stroke(egui::Stroke::new(1.0_f32, AMBER))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).font(egui::FontId::monospace(12.5)).color(AMBER).strong());
        })
        .response
        .on_hover_text("Tool length wear (Tools tab): + lifts the tool, − cuts deeper");
}

impl App {
    /// The Tools tab's wear rows: editable even while a program runs, as a change only goes in at the next
    /// tool change, touch-off or G43, with the machine at rest.
    pub(super) fn wear_section(&mut self, ui: &mut egui::Ui) {
        let s = self.snap.clone();
        section_title(ui, "Tool length wear");
        ui.label(
            RichText::new(format!(
                "On top of the measured length, kept when the tool is measured again. + lifts the tool (the part comes out taller), \
                 − cuts deeper. At most ±{} mm. Stopped, a change goes in at once; while a program runs, at its next tool change.",
                Tool::WEAR_LIMIT
            ))
            .size(12.0)
            .color(MUTED),
        );
        if s.tools.is_empty() {
            return;
        }
        let edit_id = egui::Id::new("wear-edit");
        for (n, tool) in &s.tools {
            let n = *n;
            let wear = tool.length_wear;
            let mut send = None;
            ui.horizontal(|ui| {
                let st = state(&s, n);
                let colour = if wear != 0.0 || matches!(st, WearState::Pending { .. }) { AMBER } else { TEXT };
                ui.add_sized([40.0, 22.0], egui::Label::new(RichText::new(format!("T{n}")).strong().color(colour)));
                let limit = Tool::WEAR_LIMIT;
                if ui.add_enabled(wear - NUDGE >= -limit - 1e-9, Button::new(format!("−{NUDGE}"))).on_hover_text("Cut deeper").clicked() {
                    send = Some(wear - NUDGE);
                }
                // typed or dragged: sent once, when the edit ends, so the log gets one line
                let mut v = ui.data(|d| d.get_temp::<(u32, f64)>(edit_id)).filter(|e| e.0 == n).map_or(wear, |e| e.1);
                let plus = if v > 0.0 { "+" } else { "" };
                let r = ui.add_sized(
                    [86.0, 22.0],
                    DragValue::new(&mut v).speed(0.001).range(-limit..=limit).fixed_decimals(3).prefix(plus).suffix(" mm"),
                );
                if r.changed() {
                    ui.data_mut(|d| d.insert_temp(edit_id, (n, v)));
                }
                if r.drag_stopped() || r.lost_focus() {
                    if let Some((e, v)) = ui.data_mut(|d| d.remove_temp::<(u32, f64)>(edit_id)) {
                        if e == n {
                            send = Some(v);
                        }
                    }
                }
                if ui.add_enabled(wear + NUDGE <= limit + 1e-9, Button::new(format!("+{NUDGE}"))).on_hover_text("Lift the tool").clicked() {
                    send = Some(wear + NUDGE);
                }
                if ui.add_enabled(wear != 0.0, Button::new("Clear").small()).clicked() {
                    send = Some(0.0);
                }
                let (text, c) = match st {
                    WearState::None => (String::new(), MUTED),
                    WearState::InEffect(_) => ("in effect".to_string(), AMBER),
                    WearState::Pending { now, .. } => (format!("{now:+.3} in effect until the next tool change"), AMBER),
                    WearState::AtTouchOff(_) => ("goes in when measured".to_string(), MUTED),
                };
                ui.label(RichText::new(text).size(12.0).color(c));
            });
            if let Some(v) = send {
                // the controller checks the range, rounds to 0.1 µm and logs it
                self.machine.send(Command::SetToolWear { tool: n, length: Some(v), diameter: None });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_whether_the_wear_is_in_force() {
        assert_eq!(state_of(0.0, None), WearState::None);
        assert_eq!(state_of(0.0, Some(0.0)), WearState::None);
        assert_eq!(state_of(-0.02, Some(-0.02)), WearState::InEffect(-0.02));
        assert_eq!(state_of(-0.03, Some(-0.02)), WearState::Pending { now: -0.02, next: -0.03 });
        assert_eq!(state_of(0.0, Some(-0.02)), WearState::Pending { now: -0.02, next: 0.0 });
        assert_eq!(state_of(0.05, None), WearState::AtTouchOff(0.05));
    }
}
