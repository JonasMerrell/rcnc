//! Tools page: the tool rack (automatic tool change). Its pockets and how to teach them, what rcnc
//! believes is in the spindle and in each pocket (and correcting that), and the sequence's settings.

use eframe::egui::{self, Button, DragValue, RichText};
use machine::{Command, Mode, Pocket, PocketKind};

use super::pages::{labelled, num};
use super::palette::*;
use super::{section_title, App};

impl App {
    pub(super) fn tool_rack_settings(&mut self, ui: &mut egui::Ui) {
        let s = self.snap.clone();
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        let idle = s.mode == Mode::Idle;
        section_title(ui, "Tool rack (automatic tool change)");
        let mut c = s.config.clone();
        let mut changed = false;
        changed |= ui
            .checkbox(&mut c.atc.enabled, "M6 changes tools in the rack by itself when both tools have a pocket")
            .on_hover_text("Between a rack tool and one without a pocket (the touch probe), the rack does its half and you do the other at the change position: take the old tool out, or put the new one in. Set the pockets up first: turning this on checks them.")
            .changed();
        changed |= ui
            .add_enabled(c.atc.enabled, egui::Checkbox::new(&mut c.atc.put_away_at_end, "Put the tool away at the end of a program"))
            .on_hover_text("At the program's own M2/M30 the rack puts the tool in the spindle into its pocket and checks the spindle is empty, so the next program starts with a pickup. Not after Stop, an alarm, an air cut, MDI or \"only this op\"; the probe or a tool with no pocket stays in.")
            .changed();
        if !c.spindle_reversible {
            ui.label(RichText::new("The release needs the spindle to run in reverse: wire the reverse output (pin 12 to the VFD's REV terminal) and tick \"Spindle can run in reverse\" on the Settings page.").size(12.0).color(AMBER));
        }

        // what is where, and correcting it
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let now = match (s.loaded_tool, s.atc.spindle_empty) {
                (0, true) => "empty".to_string(),
                (0, false) => "not known".to_string(),
                (t, _) => format!("T{t}"),
            };
            ui.label("In the spindle:");
            ui.label(RichText::new(now).strong().color(if s.loaded_tool == 0 && !s.atc.spindle_empty { AMBER } else { GREEN }));
            ui.separator();
            let id = ui.id().with("rack-spindle-tool");
            let mut t: u32 = ui.data(|d| d.get_temp(id)).unwrap_or(1);
            ui.label("it is T");
            if ui.add(DragValue::new(&mut t).range(1..=999)).changed() {
                ui.data_mut(|d| d.insert_temp(id, t));
            }
            if ui.add_enabled(idle, Button::new("Set")).on_hover_text("Say which tool is in the spindle now").clicked() {
                self.machine.send(Command::AtcSetSpindle { tool: t, empty: false });
            }
            if ui.add_enabled(idle, Button::new("Empty")).on_hover_text("No nut on the spindle").clicked() {
                self.machine.send(Command::AtcSetSpindle { tool: 0, empty: true });
            }
            if ui.add_enabled(idle, Button::new("Not known")).clicked() {
                self.machine.send(Command::AtcSetSpindle { tool: 0, empty: false });
            }
        });

        // the pockets
        ui.add_space(4.0);
        let mut remove = None;
        let empty_touch = s.config.tool_change.empty_touch_z;
        egui::Grid::new("rack-pockets").num_columns(9).spacing([10.0, 4.0]).show(ui, |ui| {
            for h in ["Tool (T0: not used)", "Kind", "X", "Y", "Seat Z", "In its pocket", "Sticks out", "", ""] {
                ui.label(RichText::new(h).color(MUTED));
            }
            ui.end_row();
            for (i, p) in c.atc.pockets.iter_mut().enumerate() {
                changed |= ui.add(DragValue::new(&mut p.tool).range(0..=999).prefix("T")).changed();
                egui::ComboBox::from_id_salt(("rack-kind", i))
                    .width(70.0)
                    .selected_text(if p.kind == PocketKind::Probe { "Probe" } else { "Cutter" })
                    .show_ui(ui, |ui| {
                        changed |= ui.selectable_value(&mut p.kind, PocketKind::Tool, "Cutter").changed();
                        changed |= ui.selectable_value(&mut p.kind, PocketKind::Probe, "Probe").changed();
                    });
                changed |= num(ui, &mut p.x, 0.05, "");
                changed |= num(ui, &mut p.y, 0.05, "");
                changed |= num(ui, &mut p.seat_z, 0.05, "");
                let mut full = s.atc.in_pocket.contains(&p.tool);
                let in_spindle = p.tool != 0 && s.loaded_tool == p.tool;
                if ui.add_enabled(idle && !in_spindle, egui::Checkbox::new(&mut full, if in_spindle { "in the spindle" } else { "" })).changed() {
                    self.machine.send(Command::AtcSetPocket { tool: p.tool, full });
                }
                // measured at its last pickup, from the empty collet's touch
                match (s.atc.setter_hit.get(&p.tool), empty_touch) {
                    (Some(hit), Some(empty)) => ui.label(format!("{:.2} mm", hit - empty)).on_hover_text("Measured on the tool setter at this tool's last pickup, from where the empty collet touches"),
                    (Some(_), None) => ui.label(RichText::new("not calibrated").color(MUTED)).on_hover_text("Touch the empty collet off on the setter (below) to see each tool's stick-out"),
                    (None, _) => ui.label(RichText::new("not measured").color(MUTED)),
                };
                if ui
                    .add_enabled(idle, Button::new("Teach here"))
                    .on_hover_text("With a nut screwed fully onto the spindle by hand, jog it down into this pocket until the nut just rests on the pocket's floor, then press this: X, Y and the seat Z are taken from where the spindle is")
                    .clicked()
                {
                    (p.x, p.y, p.seat_z) = (s.machine[0], s.machine[1], s.machine[2]);
                    changed = true;
                }
                if ui.add_enabled(idle, Button::new("Remove")).clicked() {
                    remove = Some(i);
                }
                ui.end_row();
            }
        });
        if let Some(i) = remove {
            c.atc.pockets.remove(i);
            changed = true;
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(idle, Button::new("Add a pocket")).clicked() {
                // the next pocket along X: the same step as between the last two, or 50 mm (the rev G rack's pitch)
                let step = match c.atc.pockets.as_slice() {
                    [.., a, b] if (b.x - a.x).abs() > 1.0 => b.x - a.x,
                    _ => 50.0,
                };
                let next = c.atc.pockets.last().map(|p| Pocket { tool: 0, x: p.x + step, kind: PocketKind::Tool, ..p.clone() }).unwrap_or_else(|| Pocket {
                    x: s.machine[0],
                    y: s.machine[1],
                    seat_z: s.machine[2],
                    ..Default::default()
                });
                c.atc.pockets.push(next);
                changed = true;
            }
        });
        // which of the program's changes the rack makes, which are part by hand, and which by hand
        let changes = machine::atc::ProgramChanges {
            auto: self.toolpath.rack_changes,
            mixed: self.toolpath.mixed_changes.clone(),
            hand: self.toolpath.hand_changes.clone(),
            put_away: self.toolpath.put_away,
        };
        if changes.summary().is_some() {
            ui.label(RichText::new(format!("This program: {} change{} by the rack by itself", changes.auto, if changes.auto == 1 { "" } else { "s" })).color(MUTED));
            // the others in program order: part by hand (amber), wholly by hand (grey)
            let mut others: Vec<(usize, String, egui::Color32)> = changes.mixed.iter().map(|(line, tool, what)| (*line, format!("T{tool} (line {}): part by hand: {what}", line + 1), AMBER)).collect();
            others.extend(changes.hand.iter().map(|(line, tool, why)| {
                let why = if why.is_empty() { String::new() } else { format!(": {why}") };
                (*line, format!("T{tool} (line {}): by hand{why}", line + 1), MUTED)
            }));
            if let Some((line, tool)) = changes.put_away {
                others.push((line, format!("T{tool} (line {}): put away by the rack at the end of the program", line + 1), MUTED));
            }
            others.sort_by_key(|o| o.0);
            for (_, text, color) in others {
                ui.label(RichText::new(format!("  {text}")).color(color));
            }
        }

        let a = &mut c.atc;
        egui::CollapsingHeader::new("Rack travel and checks").id_salt("rack-travel").show(ui, |ui| {
            egui::Grid::new("rack-travel-grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                changed |= labelled(ui, "Clearance Z (travel height)", &mut a.clearance_z, 0.5, " mm");
                changed |= labelled(ui, "Longest tool below the nut", &mut a.max_stickout, 0.5, " mm");
                changed |= labelled(ui, "Approach from (Y offset, opens the lid)", &mut a.approach_dy, 0.5, " mm");
                changed |= labelled(ui, "Feed under the lid", &mut a.lid_feed, 10.0, " mm/min");
                changed |= labelled(ui, "Feed down over a pocket", &mut a.approach_feed, 10.0, " mm/min");
                changed |= labelled(ui, "Empty check: search below the pickup touch", &mut a.empty_check_depth, 0.1, " mm");
                changed |= labelled(ui, "Stop when a tool has moved in its collet by over", &mut a.slip_limit, 0.05, " mm");
            });
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(idle && !s.probe_active, Button::new("Touch the empty collet off on the setter"))
                    .on_hover_text("With a collet nut and an EMPTY collet screwed on by hand, this touches it on the tool setter (twice, like a tool) and remembers where. Every tool measured after that reports its true stick-out. Z zero is not changed.")
                    .clicked()
                {
                    self.machine.send(Command::Probe(machine::ProbeJob::EmptyCollet));
                }
                match empty_touch {
                    Some(z) => ui.label(RichText::new(format!("Empty collet touches at machine Z{z:.3}")).size(12.0).color(MUTED)),
                    None => ui.label(RichText::new("Stick-out is not calibrated yet").size(12.0).color(AMBER)),
                };
            });
            changed |= ui.checkbox(&mut a.verify_dropoff, "Check on the tool setter that the spindle is empty after a drop-off").changed();
            ui.horizontal(|ui| {
                ui.label("Try a failed drop-off again");
                changed |= ui.add(DragValue::new(&mut a.retries).range(0..=3)).changed();
                ui.label("time(s)");
            });
            changed |= ui
                .checkbox(&mut a.heard_rpm_check, "Stop if the transducer hears the spindle far from the asked speed before a hit")
                .on_hover_text("Needs the listening on and able to hear ~1500 rpm: try it before relying on it")
                .changed();
            if let Some(need) = a.needed_clearance() {
                ui.label(RichText::new(format!("The clearance Z must be at least {need:.1} to carry the longest tool over the rack.")).size(12.0).color(if a.clearance_z < need { AMBER } else { MUTED }));
            }
        });
        egui::CollapsingHeader::new("Spin sequence").id_salt("rack-seq").show(ui, |ui| {
            egui::Grid::new("rack-seq-grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                changed |= labelled(ui, "Cutter: thread-on speed (tightens it too)", &mut a.tool.start_rpm, 10.0, " rpm");
                changed |= labelled(ui, "Cutter: speed of extra taps", &mut a.tool.load_rpm, 10.0, " rpm");
                changed |= labelled(ui, "Cutter: release speed (unload, reverse)", &mut a.tool.unload_rpm, 10.0, " rpm");
                ui.label(RichText::new("Cutter: extra taps").color(MUTED));
                changed |= ui.add(DragValue::new(&mut a.tool.taps).range(0..=5)).changed();
                ui.end_row();
                changed |= labelled(ui, "Probe: thread-on speed", &mut a.probe.start_rpm, 10.0, " rpm");
                changed |= labelled(ui, "Probe: tap speed", &mut a.probe.load_rpm, 10.0, " rpm");
                changed |= labelled(ui, "Probe: release speed (reverse)", &mut a.probe.unload_rpm, 10.0, " rpm");
                ui.label(RichText::new("Probe: taps").color(MUTED));
                changed |= ui.add(DragValue::new(&mut a.probe.taps).range(0..=5)).changed();
                ui.end_row();
                changed |= labelled(ui, "No speed above", &mut a.max_rpm, 10.0, " rpm");
                changed |= labelled(ui, "Z feed, share of pitch x rpm", &mut a.feed_ratio, 0.01, "");
                changed |= labelled(ui, "Thread pitch", &mut a.pitch, 0.01, " mm");
                changed |= labelled(ui, "Thread length (start to fully on)", &mut a.thread_length, 0.1, " mm");
                changed |= labelled(ui, "Start above the thread's first touch", &mut a.thread_start_gap, 0.1, " mm");
                changed |= labelled(ui, "Engage depth below the seat", &mut a.engage_depth, 0.05, " mm");
                changed |= labelled(ui, "Lock height above the pocket floor", &mut a.lock_height, 0.1, " mm");
                changed |= labelled(ui, "Tap depth below the lock's top", &mut a.tap_below_top, 0.1, " mm");
                changed |= labelled(ui, "Lift between taps", &mut a.tap_retract, 0.1, " mm");
                changed |= labelled(ui, "Ring travel (how far the pocket floor gives)", &mut a.ring_travel, 0.1, " mm");
                changed |= labelled(ui, "Release: start above the lock's top", &mut a.release_start_gap, 0.1, " mm");
                changed |= labelled(ui, "Release: stop above the pocket floor", &mut a.release_floor_gap, 0.1, " mm");
                changed |= labelled(ui, "Release: plunge feed", &mut a.release_feed, 50.0, " mm/min");
                changed |= labelled(ui, "Release: lift after the wait", &mut a.unload_lift, 0.1, " mm");
                changed |= labelled(ui, "Release: lift feed", &mut a.release_lift_feed, 50.0, " mm/min");
                changed |= labelled(ui, "Wait at the top of a tap", &mut a.tap_top_dwell, 0.01, " s");
                changed |= labelled(ui, "Wait at the bottom of a tap", &mut a.tap_bottom_dwell, 0.01, " s");
                changed |= labelled(ui, "Release: wait at the bottom", &mut a.unload_dwell, 0.01, " s");
                changed |= labelled(ui, "Spin-up wait", &mut a.spin_up, 0.1, " s");
                changed |= labelled(ui, "Spin-down wait", &mut a.spin_down, 0.1, " s");
            });
            let f = |rpm: f64| a.feed_ratio * a.pitch * rpm;
            ui.label(
                RichText::new(format!(
                    "Z feeds: thread-on {:.0}, extra taps {:.0}, release plunge {:.0} mm/min. These keep their feed whatever the feed override says.",
                    f(a.tool.start_rpm),
                    f(a.tool.load_rpm),
                    a.release_feed
                ))
                .size(12.0)
                .color(MUTED),
            );
        });
        ui.label(
            RichText::new("Positions are machine coordinates. Seat Z: the spindle's Z with a fully screwed-on nut resting on the pocket's floor. docs/atc-nut-spinner.md has the setup steps.")
                .size(12.0)
                .color(MUTED),
        );
        if changed && idle {
            self.machine.send(Command::SetConfig(Box::new(c)));
        }
    }
}
