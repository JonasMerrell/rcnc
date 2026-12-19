//! ATC page: the tool rack (automatic tool change). A picture of the rack as seen from the front of
//! the machine (which tool is in which pocket, which pockets are empty or not taught, what the program
//! needs), the pocket picked in it to change, what rcnc believes is in the spindle (and correcting
//! that), and the sequence's settings.

use std::collections::BTreeMap;

use eframe::egui::{self, pos2, text::LayoutJob, Align2, Button, CornerRadius, DragValue, FontId, Rect, RichText, Sense, Shape, Stroke, StrokeKind, Vec2};
use gcode::{Tool, ToolKind};
use machine::{Command, Mode, Pocket, PocketKind, Snapshot};

use super::pages::{labelled, num};
use super::palette::*;
use super::toolchange::{cutter_outline, trim, Proportions, NUT, STEEL, STEEL_DARK};
use super::{section_title, App};

/// Where a tool the program needs is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    InSpindle,
    InRack,
    /// It has a pocket, but the pocket is marked empty.
    PocketEmpty,
    /// No pocket: it goes in by hand.
    NoPocket,
}

fn need(s: &Snapshot, tool: u32) -> Need {
    if s.loaded_tool == tool {
        Need::InSpindle
    } else if s.config.atc.pocket(tool).is_none() {
        Need::NoPocket
    } else if s.atc.in_pocket.contains(&tool) {
        Need::InRack
    } else {
        Need::PocketEmpty
    }
}

/// The pockets' indexes in left-to-right order as seen from the front of the machine (by machine X).
fn left_to_right(pockets: &[Pocket]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..pockets.len()).collect();
    order.sort_by(|a, b| pockets[*a].x.total_cmp(&pockets[*b].x).then(a.cmp(b)));
    order
}

/// The tool's length is known: measured on the setter at a pickup, or in the tool table.
fn length_known(s: &Snapshot, tool: u32) -> bool {
    s.atc.setter_hit.contains_key(&tool) || s.tools.get(&tool).is_some_and(|t| t.length != 0.0)
}

impl App {
    pub(super) fn atc_page(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.tool_rack(ui));
    }

    fn tool_rack(&mut self, ui: &mut egui::Ui) {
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

        // the rack as seen from the front, the spindle beside it, and what the program needs
        ui.add_space(6.0);
        let sel_id = egui::Id::new("atc-selected-pocket");
        // kept even while out of range: a pocket just added is picked before the settings come back with it
        let mut selected: Option<usize> = ui.data(|d| d.get_temp::<usize>(sel_id));
        let program_tools = self.toolpath.tools.clone();
        ui.horizontal_top(|ui| {
            spindle_card(ui, &s, &program_tools);
            ui.vertical(|ui| {
                ui.horizontal_wrapped(|ui| {
                    let now = match (s.loaded_tool, s.atc.spindle_empty) {
                        (0, true) => "empty".to_string(),
                        (0, false) => "not known".to_string(),
                        (t, _) => format!("T{t}"),
                    };
                    ui.label("In the spindle:");
                    ui.label(RichText::new(now).strong().color(if s.loaded_tool == 0 && !s.atc.spindle_empty { AMBER } else { GREEN }));
                });
                ui.horizontal_wrapped(|ui| {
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
                if !program_tools.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new("This program needs").size(12.0).color(MUTED));
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for t in &program_tools {
                            let (color, why) = match need(&s, *t) {
                                Need::InSpindle => (GREEN, "in the spindle"),
                                Need::InRack => (GREEN, "in its pocket"),
                                Need::PocketEmpty => (AMBER, "has a pocket, but it is marked empty: the change is made by hand"),
                                Need::NoPocket => (RED, "not in the rack: the change is made by hand (or part by hand)"),
                            };
                            chip(ui, &format!("T{t}"), color).on_hover_text(format!("T{t}: {why}"));
                        }
                    });
                }
            });
        });
        ui.add_space(6.0);
        if c.atc.pockets.is_empty() {
            ui.label(RichText::new("No pockets yet: add one below, then teach it.").color(MUTED));
        } else if let Some(i) = rack_picture(ui, &s, &c.atc.pockets, &program_tools, selected) {
            selected = if selected == Some(i) { None } else { Some(i) };
        }
        legend(ui);

        // the picked pocket: its tool, kind, position, and what is in it
        let mut remove = None;
        let empty_touch = s.config.tool_change.empty_touch_z;
        let order = left_to_right(&c.atc.pockets);
        if let Some(i) = selected.filter(|i| *i < c.atc.pockets.len()) {
            let number = order.iter().position(|o| *o == i).unwrap_or(i) + 1;
            ui.add_space(6.0);
            egui::Frame::new().fill(RAISED).corner_radius(CornerRadius::same(6)).inner_margin(egui::Margin::same(10)).stroke(Stroke::new(1.0_f32, ACCENT)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Pocket {number}")).strong().size(15.0));
                    ui.label(RichText::new("(from the left, seen from the front)").size(12.0).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            selected = None;
                        }
                    });
                });
                if !idle {
                    ui.label(RichText::new("The rack can be changed when the machine is idle").size(12.0).color(AMBER));
                }
                let probe_tool = s.config.probing.probe_tool;
                let tools = &s.tools;
                let before = c.atc.pockets[i].tool;
                let mut pick = before;
                ui.add_enabled_ui(idle, |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    egui::Grid::new("rack-pocket-edit").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.label(RichText::new("Tool").color(MUTED));
                        ui.horizontal(|ui| {
                            egui::ComboBox::from_id_salt("rack-pick-tool")
                                .width(170.0)
                                .selected_text(tool_name(tools, pick))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut pick, 0, "None (pocket not used)");
                                    for n in tools.keys() {
                                        let elsewhere = c.atc.pockets.iter().enumerate().find(|(j, p)| *j != i && p.tool == *n).map(|(j, _)| order.iter().position(|o| *o == j).unwrap_or(j) + 1);
                                        let mut text = tool_name(tools, *n);
                                        if let Some(o) = elsewhere {
                                            text.push_str(&format!("  (pocket {o})"));
                                        }
                                        ui.selectable_value(&mut pick, *n, text);
                                    }
                                })
                                .response
                                .on_hover_text("The tool that lives in this pocket. Picking one that lives in another pocket moves it here.");
                            ui.add(DragValue::new(&mut pick).range(0..=999).prefix("T")).on_hover_text("Or type a tool number");
                        });
                        ui.end_row();
                        let p = &mut c.atc.pockets[i];
                        ui.label(RichText::new("Kind").color(MUTED));
                        egui::ComboBox::from_id_salt("rack-kind")
                            .width(90.0)
                            .selected_text(if p.kind == PocketKind::Probe { "Probe" } else { "Cutter" })
                            .show_ui(ui, |ui| {
                                changed |= ui.selectable_value(&mut p.kind, PocketKind::Tool, "Cutter").changed();
                                changed |= ui.selectable_value(&mut p.kind, PocketKind::Probe, "Probe").changed();
                            });
                        ui.end_row();
                        ui.label(RichText::new("X, Y, seat Z").color(MUTED)).on_hover_text("Machine coordinates of the pocket's axis, and the spindle's Z with a fully screwed-on nut resting on the pocket's floor");
                        ui.horizontal(|ui| {
                            let mut moved = false;
                            moved |= num(ui, &mut p.x, 0.05, "");
                            moved |= num(ui, &mut p.y, 0.05, "");
                            moved |= num(ui, &mut p.seat_z, 0.05, "");
                            if moved {
                                p.guessed = false;
                                changed = true;
                            }
                        });
                        ui.end_row();
                        if !p.taught() {
                            ui.label("");
                            ui.label(RichText::new(if p.guessed { "Not taught: a guess, one pitch along" } else { "Not taught" }).size(12.0).color(AMBER));
                            ui.end_row();
                        }
                        ui.label(RichText::new("In its pocket").color(MUTED));
                        let mut full = p.tool != 0 && s.atc.in_pocket.contains(&p.tool);
                        let in_spindle = p.tool != 0 && s.loaded_tool == p.tool;
                        if ui
                            .add_enabled(p.tool != 0 && !in_spindle, egui::Checkbox::new(&mut full, if in_spindle { "no: it is in the spindle" } else { "the tool is in this pocket now" }))
                            .changed()
                        {
                            self.machine.send(Command::AtcSetPocket { tool: p.tool, full });
                        }
                        ui.end_row();
                        // measured at its last pickup, from the empty collet's touch
                        ui.label(RichText::new("Sticks out").color(MUTED));
                        match (s.atc.setter_hit.get(&p.tool), empty_touch) {
                            (Some(hit), Some(empty)) => ui.label(format!("{:.2} mm", hit - empty)).on_hover_text("Measured on the tool setter at this tool's last pickup, from where the empty collet touches"),
                            (Some(_), None) => ui.label(RichText::new("not calibrated").color(MUTED)).on_hover_text("Touch the empty collet off on the setter (under Rack travel and checks) to see each tool's stick-out"),
                            (None, _) => ui.label(RichText::new("not measured").color(MUTED)),
                        };
                        ui.end_row();
                    });
                    ui.horizontal(|ui| {
                        let p = &mut c.atc.pockets[i];
                        if ui
                            .button("Teach here")
                            .on_hover_text("With a nut screwed fully onto the spindle by hand, jog it down into this pocket until the nut just rests on the pocket's floor, then press this: X, Y and the seat Z are taken from where the spindle is")
                            .clicked()
                        {
                            (p.x, p.y, p.seat_z) = (s.machine[0], s.machine[1], s.machine[2]);
                            p.guessed = false;
                            changed = true;
                        }
                        if ui.button("Remove this pocket").clicked() {
                            remove = Some(i);
                        }
                    });
                });
                if pick != before {
                    // a tool lives in one pocket: picking one from another pocket moves it here
                    for (j, other) in c.atc.pockets.iter_mut().enumerate() {
                        if j != i && pick != 0 && other.tool == pick {
                            other.tool = 0;
                        }
                    }
                    let p = &mut c.atc.pockets[i];
                    p.tool = pick;
                    if pick != 0 && probe_tool != 0 {
                        p.kind = if pick == probe_tool { PocketKind::Probe } else { PocketKind::Tool };
                    }
                    changed = true;
                }
            });
        } else if !c.atc.pockets.is_empty() {
            ui.label(RichText::new("Click a pocket to put a tool in it, teach it or say whether its tool is there.").size(12.0).color(MUTED));
        }
        if let Some(i) = remove {
            c.atc.pockets.remove(i);
            selected = None;
            changed = true;
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(idle, Button::new("Add a pocket"))
                .on_hover_text("Added to the right of the rightmost pocket, one pitch along (not taught yet)")
                .clicked()
            {
                // the next pocket along X: the same step as between the two rightmost, or 50 mm (the rev G rack's pitch)
                let order = left_to_right(&c.atc.pockets);
                let right: Vec<&Pocket> = order.iter().rev().take(2).map(|i| &c.atc.pockets[*i]).collect();
                let step = match right.as_slice() {
                    [b, a] if (b.x - a.x).abs() > 1.0 => b.x - a.x,
                    _ => 50.0,
                };
                let next = right.first().map(|p| Pocket { tool: 0, x: p.x + step, kind: PocketKind::Tool, guessed: true, ..(*p).clone() }).unwrap_or_else(|| Pocket {
                    x: s.machine[0],
                    y: s.machine[1],
                    seat_z: s.machine[2],
                    guessed: true,
                    ..Default::default()
                });
                c.atc.pockets.push(next);
                selected = Some(c.atc.pockets.len() - 1);
                changed = true;
            }
        });
        ui.data_mut(|d| match selected {
            Some(i) => d.insert_temp(sel_id, i),
            None => d.remove::<usize>(sel_id),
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

/// "T3  6 mm flat end mill" for the tool picker.
fn tool_name(tools: &BTreeMap<u32, Tool>, n: u32) -> String {
    if n == 0 {
        return "None (pocket not used)".into();
    }
    match tools.get(&n) {
        Some(t) if !t.description.trim().is_empty() => format!("T{n}  {}", t.description.trim()),
        Some(t) => format!("T{n}  Ø{} {}", trim(t.diameter), short_kind(t.shape())),
        None => format!("T{n}  (not in the tool table)"),
    }
}

fn short_kind(k: ToolKind) -> &'static str {
    match k {
        ToolKind::Auto | ToolKind::Flat => "flat",
        ToolKind::Ball => "ball",
        ToolKind::Bull => "bull nose",
        ToolKind::Chamfer => "chamfer",
        ToolKind::Drill => "drill",
        ToolKind::Probe => "probe",
    }
}

/// A small outlined tag.
fn chip(ui: &mut egui::Ui, text: &str, color: egui::Color32) -> egui::Response {
    egui::Frame::new()
        .stroke(Stroke::new(1.0_f32, color))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| ui.label(RichText::new(text).strong().color(color)))
        .response
}

/// What the colours in the rack's picture mean.
fn legend(ui: &mut egui::Ui) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let small = |t: &str, c| RichText::new(t).size(11.0).color(c);
        ui.label(small("Seen from the front.", MUTED));
        ui.label(small("Solid: in its pocket", TEXT));
        ui.label(small("Outline: pocket empty", MUTED));
        ui.label(small("Green: in the spindle", GREEN));
        ui.label(small("Amber frame: not taught", AMBER));
        ui.label(small("No length: never measured", AMBER));
        ui.label(small("Blue dot: this program uses it", ACCENT));
    });
}

/// One line of text cut to `width` with an ellipsis, centred on `cx`.
fn text_line(p: &egui::Painter, cx: f32, y: f32, width: f32, text: &str, font: FontId, color: egui::Color32) {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width);
    let galley = p.layout_job(job);
    p.galley(pos2(cx - galley.size().x / 2.0, y), galley, color);
}

/// Draw a tool hanging from the bottom of its nut at (`cx`, `top`), `scale` px per mm, at most `max_r`
/// px in radius. `ghost`: only its outline in that colour (where it would be); else in steel.
fn draw_tool_icon(p: &egui::Painter, cx: f32, top: f32, scale: f32, max_r: f32, tool: &Tool, ghost: Option<egui::Color32>) {
    let Proportions { kind, d, shank, flutes, stickout } = Proportions::of(tool);
    let mm = |v: f64| v as f32 * scale;
    let r = mm(d / 2.0).clamp(1.5, max_r);
    let sr = mm(shank / 2.0).clamp(1.5, max_r);
    let flute_top = top + mm(stickout - flutes);
    let tip = top + mm(stickout);
    let neck = if shank > d { (flute_top + (sr - r)).min(tip) } else { flute_top };
    let mut body = vec![pos2(cx - sr, top), pos2(cx + sr, top), pos2(cx + sr, flute_top)];
    if neck > flute_top {
        body.push(pos2(cx + r, neck));
    }
    let end = cutter_outline(kind, cx, neck, tip, r);
    // the cutting end's outline runs top left, top right, then round the tip back to the left
    body.extend(end.iter().skip(1).copied());
    body.extend([pos2(cx - r, neck), pos2(cx - sr, flute_top)]);
    if let Some(outline) = ghost {
        p.add(Shape::dashed_line(&[body.clone(), vec![body[0]]].concat(), Stroke::new(1.0_f32, outline), 4.0, 3.0));
    } else {
        p.rect_filled(Rect::from_min_max(pos2(cx - sr, top), pos2(cx + sr, flute_top)), CornerRadius::ZERO, STEEL);
        if neck > flute_top {
            p.add(Shape::convex_polygon(vec![pos2(cx - sr, flute_top), pos2(cx + sr, flute_top), pos2(cx + r, neck), pos2(cx - r, neck)], STEEL, Stroke::NONE));
        }
        p.add(Shape::convex_polygon(end, STEEL, Stroke::NONE));
        // a few helix lines on the flutes
        if kind != ToolKind::Probe && r > 3.0 {
            let clip = p.with_clip_rect(Rect::from_min_max(pos2(cx - r, neck.max(flute_top)), pos2(cx + r, tip - mm(super::toolchange::tip_height(kind, d)))));
            let mut y = flute_top - r;
            while y < tip {
                clip.line_segment([pos2(cx - r, y + r * 0.9), pos2(cx + r, y)], Stroke::new(1.0_f32, STEEL_DARK));
                y += (2.0 * r).max(5.0) * 0.8;
            }
        }
        p.add(Shape::closed_line(body, Stroke::new(1.0_f32, STEEL_DARK)));
    }
}

/// The nut in a pocket (or on the spindle), `w` px wide, its top at `top`.
fn draw_nut(p: &egui::Painter, cx: f32, top: f32, w: f32, h: f32, solid: bool, outline: egui::Color32) {
    let nut = Rect::from_min_max(pos2(cx - w / 2.0, top), pos2(cx + w / 2.0, top + h));
    if solid {
        p.rect_filled(nut, CornerRadius::same(3), NUT);
        for f in [-0.25, 0.25] {
            let x = cx + w * f;
            p.line_segment([pos2(x, nut.top() + 3.0), pos2(x, nut.bottom() - 3.0)], Stroke::new(1.5_f32, NUT.linear_multiply(0.6)));
        }
    } else {
        p.rect_stroke(nut, CornerRadius::same(3), Stroke::new(1.0_f32, outline), StrokeKind::Inside);
    }
}

const HEADER_H: f32 = 22.0;
const NUT_H: f32 = 16.0;
const TOOL_H: f32 = 96.0;
const TEXT_H: f32 = 88.0;
const CARD_H: f32 = HEADER_H + 6.0 + NUT_H + TOOL_H + TEXT_H;
/// A nut's width on the drawing, mm (ER20 is 35; the drawing narrows it to fit).
const NUT_D: f64 = 28.0;

/// px per mm so the longest of `tools` fits the tool area and the nut fits `col_w`.
fn icon_scale<'a>(tools: impl Iterator<Item = &'a Tool>) -> f32 {
    let longest = tools.map(|t| Proportions::of(t).stickout).fold(30.0, f64::max);
    TOOL_H / longest as f32
}

/// The rack as seen from the front: one column per pocket, left to right by machine X. Returns the
/// pocket (index in the settings) that was clicked.
fn rack_picture(ui: &mut egui::Ui, s: &Snapshot, pockets: &[Pocket], needed: &[u32], selected: Option<usize>) -> Option<usize> {
    let order = left_to_right(pockets);
    let n = order.len() as f32;
    let gap = 4.0;
    let col_w = ((ui.available_width() - gap * (n - 1.0)) / n).max(58.0);
    let width = col_w * n + gap * (n - 1.0);
    let scale = icon_scale(pockets.iter().filter_map(|p| s.tools.get(&p.tool)));
    let mut clicked = None;
    egui::ScrollArea::horizontal().id_salt("rack-picture").show(ui, |ui| {
        let (all, _) = ui.allocate_exact_size(Vec2::new(width, CARD_H), Sense::hover());
        let p = ui.painter_at(all);
        // the rack's body, behind the nuts
        let bar_top = all.top() + HEADER_H + 2.0;
        p.rect_filled(Rect::from_min_max(pos2(all.left(), bar_top), pos2(all.right(), bar_top + NUT_H + 8.0)), CornerRadius::same(3), BORDER);
        for (k, &i) in order.iter().enumerate() {
            let pocket = &pockets[i];
            let left = all.left() + k as f32 * (col_w + gap);
            let col = Rect::from_min_size(pos2(left, all.top()), Vec2::new(col_w, CARD_H));
            let resp = ui.interact(col, ui.id().with(("rack-pocket", i)), Sense::click());
            let cx = col.center().x;
            let tool_n = pocket.tool;
            let tool = s.tools.get(&tool_n);
            let in_spindle = tool_n != 0 && s.loaded_tool == tool_n;
            let full = tool_n != 0 && !in_spindle && s.atc.in_pocket.contains(&tool_n);
            let taught = pocket.taught();

            // the column, its frame: picked (blue), not taught (amber)
            let fill = if resp.hovered() { RAISED } else { PANEL.linear_multiply(0.0) };
            p.rect_filled(Rect::from_min_max(col.min, pos2(col.right(), bar_top)), CornerRadius::same(4), fill);
            p.rect_filled(Rect::from_min_max(pos2(col.left(), bar_top + NUT_H + 8.0), col.max), CornerRadius::same(4), if resp.hovered() { RAISED } else { PANEL });
            let frame = if selected == Some(i) {
                Stroke::new(2.0_f32, ACCENT)
            } else if !taught {
                Stroke::new(1.5_f32, AMBER)
            } else {
                Stroke::new(1.0_f32, BORDER)
            };
            p.rect_stroke(col.shrink(1.0), CornerRadius::same(4), frame, StrokeKind::Inside);

            // header: the pocket's number, and a dot if the program uses its tool
            p.text(pos2(cx, all.top() + 4.0), Align2::CENTER_TOP, format!("{}", k + 1), FontId::proportional(14.0), if taught { TEXT } else { AMBER });
            if tool_n != 0 && needed.contains(&tool_n) {
                p.circle_filled(pos2(col.right() - 9.0, all.top() + 11.0), 4.5, ACCENT);
            }

            // the nut in its pocket, and the tool hanging from it
            let nut_w = (NUT_D as f32 * scale).min(col_w * 0.62);
            let nut_top = bar_top + 4.0;
            let ghost = if in_spindle { GREEN } else { MUTED };
            if tool_n != 0 {
                draw_nut(&p, cx, nut_top, nut_w, NUT_H, full, ghost);
                if let Some(t) = tool {
                    draw_tool_icon(&p, cx, nut_top + NUT_H, scale, nut_w * 0.45, t, (!full).then_some(ghost));
                } else {
                    p.text(pos2(cx, nut_top + NUT_H + TOOL_H / 2.0), Align2::CENTER_CENTER, "?", FontId::proportional(28.0), MUTED);
                }
                if in_spindle {
                    p.text(pos2(cx, nut_top + NUT_H + 4.0), Align2::CENTER_TOP, "⬆", FontId::proportional(18.0), GREEN);
                }
            } else {
                // an unused pocket: its empty mouth
                p.rect_filled(Rect::from_center_size(pos2(cx, nut_top + NUT_H / 2.0), Vec2::new(nut_w, NUT_H * 0.6)), CornerRadius::same(3), BG);
            }

            // the words under it
            let text_w = col_w - 8.0;
            let mut y = bar_top + 8.0 + NUT_H + TOOL_H + 4.0;
            if tool_n == 0 {
                text_line(&p, cx, y, text_w, "unused", FontId::proportional(15.0), MUTED);
            } else {
                let color = if in_spindle {
                    GREEN
                } else if full {
                    TEXT
                } else {
                    MUTED
                };
                text_line(&p, cx, y, text_w, &format!("T{tool_n}"), FontId::proportional(18.0), color);
                y += 21.0;
                let size = match tool {
                    Some(t) => format!("Ø{} {}", trim(t.diameter), short_kind(t.shape())),
                    None => "not in tool table".into(),
                };
                text_line(&p, cx, y, text_w, &size, FontId::proportional(12.0), if tool.is_some() { TEXT } else { AMBER });
                y += 15.0;
                if let Some(t) = tool.filter(|t| !t.description.trim().is_empty()) {
                    text_line(&p, cx, y, text_w, t.description.trim(), FontId::proportional(11.0), MUTED);
                }
                y += 14.0;
                let (state, state_color) = if in_spindle {
                    ("in spindle", GREEN)
                } else if full {
                    if length_known(s, tool_n) {
                        ("", TEXT)
                    } else {
                        ("no length", AMBER)
                    }
                } else {
                    ("empty", MUTED)
                };
                text_line(&p, cx, y, text_w, state, FontId::proportional(11.0), state_color);
            }
            if !taught {
                text_line(&p, cx, col.bottom() - 15.0, text_w, "not taught", FontId::proportional(11.0), AMBER);
            }

            let mut hover = format!("Pocket {} (from the left)  X{:.2} Y{:.2} seat Z{:.2}", k + 1, pocket.x, pocket.y, pocket.seat_z);
            if !taught {
                hover.push_str(if pocket.guessed { "\nNot taught: its position is a guess, one pitch along from its neighbour" } else { "\nNot taught: its position is the machine origin" });
            }
            if tool_n == 0 {
                hover.push_str("\nNo tool lives here");
            } else {
                hover.push_str(&format!(
                    "\n{}\n{}",
                    tool_name(&s.tools, tool_n),
                    if in_spindle {
                        "In the spindle now: this pocket waits for it"
                    } else if full {
                        "In its pocket"
                    } else {
                        "Its pocket is marked empty"
                    }
                ));
                if !length_known(s, tool_n) {
                    hover.push_str("\nIts length has never been measured");
                }
                if needed.contains(&tool_n) {
                    hover.push_str("\nThe loaded program uses it");
                }
            }
            hover.push_str("\nClick to change this pocket");
            if resp.on_hover_text(hover).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

/// The spindle and what is in it, drawn like a pocket.
fn spindle_card(ui: &mut egui::Ui, s: &Snapshot, needed: &[u32]) {
    let w = 96.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, HEADER_H + 6.0 + NUT_H + TOOL_H * 0.8 + 40.0), Sense::hover());
    let p = ui.painter_at(rect);
    let cx = rect.center().x;
    let known = s.loaded_tool != 0;
    let color = if known || s.atc.spindle_empty { GREEN } else { AMBER };
    p.rect_filled(rect, CornerRadius::same(4), PANEL);
    p.rect_stroke(rect.shrink(1.0), CornerRadius::same(4), Stroke::new(1.5_f32, color), StrokeKind::Inside);
    p.text(pos2(cx, rect.top() + 4.0), Align2::CENTER_TOP, "Spindle", FontId::proportional(13.0), MUTED);
    // the spindle's nose
    let nose_top = rect.top() + HEADER_H;
    p.rect_filled(Rect::from_min_max(pos2(cx - 18.0, nose_top), pos2(cx + 18.0, nose_top + 6.0)), CornerRadius::ZERO, NUT.linear_multiply(0.6));
    let nut_top = nose_top + 6.0;
    let tool = s.tools.get(&s.loaded_tool);
    let text_y = rect.bottom() - 38.0;
    if known {
        let scale = icon_scale(tool.into_iter()) * 0.8;
        draw_nut(&p, cx, nut_top, (NUT_D as f32 * scale).min(w * 0.62), NUT_H, true, GREEN);
        match tool {
            Some(t) => draw_tool_icon(&p, cx, nut_top + NUT_H, scale, w * 0.28, t, None),
            None => {
                p.text(pos2(cx, nut_top + NUT_H + 30.0), Align2::CENTER_CENTER, "?", FontId::proportional(24.0), MUTED);
            }
        }
        text_line(&p, cx, text_y, w - 8.0, &format!("T{}", s.loaded_tool), FontId::proportional(18.0), GREEN);
        let sub = if s.config.atc.pocket(s.loaded_tool).is_none() { ("no pocket", AMBER) } else { ("", MUTED) };
        let sub = match tool {
            Some(t) if sub.0.is_empty() => (format!("Ø{} {}", trim(t.diameter), short_kind(t.shape())), TEXT),
            _ => (sub.0.to_string(), sub.1),
        };
        text_line(&p, cx, text_y + 21.0, w - 8.0, &sub.0, FontId::proportional(12.0), sub.1);
        if needed.contains(&s.loaded_tool) {
            p.circle_filled(pos2(rect.right() - 9.0, rect.top() + 11.0), 4.5, ACCENT);
        }
    } else {
        text_line(&p, cx, text_y, w - 8.0, if s.atc.spindle_empty { "empty" } else { "not known" }, FontId::proportional(16.0), color);
    }
    resp.on_hover_text(if known {
        format!("{} is in the spindle", tool_name(&s.tools, s.loaded_tool))
    } else if s.atc.spindle_empty {
        "Nothing on the spindle".to_string()
    } else {
        "rcnc doesn't know what is in the spindle: say it with Set, Empty or Not known".to_string()
    });
}
