//! The Home dialog for a Z that homes on the tool setter with the bare spindle nose (its sensor is dead):
//! the operator confirms the spindle is up clear and bare, then Y, X and Z home.

use eframe::egui::{self, Button, RichText, Vec2};
use machine::{Command, Mode, Snapshot};

use super::palette::*;
use super::App;

/// What's ticked in the Home Z dialog.
#[derive(Default)]
pub(super) struct ZHomeDialog {
    /// The operator says the spindle is jogged up clear of everything.
    clear: bool,
    /// The operator says the spindle is bare: no tool, no collet, no nut.
    bare: bool,
    /// The machine Z typed in for "Set Z here" (first capture only).
    set_z: String,
}

/// The tool in the spindle by rcnc's record (0: none or not known).
fn tool_in(s: &Snapshot) -> u32 {
    if s.loaded_tool != 0 { s.loaded_tool } else { s.atc.spindle_tool }
}

/// Why the Home button can't start yet, or None when it can.
pub(super) fn not_ready(s: &Snapshot, d: &ZHomeDialog) -> Option<String> {
    if s.mode != Mode::Idle {
        return Some("The machine must be idle and out of reset".into());
    }
    if s.config.setter_home.nose_z.is_none() {
        return Some("The bare nose's setter touch hasn't been captured yet (docs/z-home-on-setter.md)".into());
    }
    if tool_in(s) != 0 {
        return Some(format!("rcnc has T{} in the spindle", tool_in(s)));
    }
    if s.probe_active {
        return Some("The tool setter (probe input) is on: check it isn't pressed".into());
    }
    if s.spindle != gcode::Spindle::Off || s.flood || s.mist {
        return Some("Stop the spindle and the coolant".into());
    }
    if !(d.clear && d.bare) {
        return Some("Tick both checks first".into());
    }
    None
}

/// Under the jog pad while Z isn't homed and has no sensor.
pub(super) fn jog_warning(ui: &mut egui::Ui, s: &Snapshot) {
    if s.config.z_homes_on_setter() && !s.homed[2] {
        ui.label(
            RichText::new(format!(
                "Z isn't homed and has no home sensor: nothing stops it at the top. Z jogs at {:.0}% until homed.",
                s.config.setter_home.unhomed_jog * 100.0
            ))
            .size(12.0)
            .color(AMBER),
        );
    }
}

impl App {
    /// The Home button for Z, or Ref All Home: with Z homing on the setter, open the dialog; else home.
    pub(super) fn home_pressed(&mut self, axis: Option<usize>) {
        if self.snap.config.z_homes_on_setter() && matches!(axis, None | Some(2)) {
            self.z_home = Some(ZHomeDialog::default());
        } else {
            self.machine.send(Command::Home(axis));
        }
    }

    pub(super) fn z_home_window(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.z_home.take() else { return };
        let s = self.snap.clone();
        let mut open = true;
        let mut close = false;
        let mut send = Vec::new();
        egui::Window::new("Home Z on the tool setter")
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                let [ox, oy] = s.config.setter_home.offset;
                ui.label(format!(
                    "Z's home sensor isn't used. Y and X home on their sensors, then the bare spindle nose comes down \
                     slowly onto the tool setter, {ox:+.1} / {oy:+.1} mm off its centre so the cap meets the nose's face, \
                     and Z is set so that touch reads where it was captured."
                ));
                match s.config.setter_home.nose_z {
                    Some(z) => ui.label(RichText::new(format!("The bare nose touches the setter at machine Z{z:.3}")).color(MUTED)),
                    None => ui.label(RichText::new("The bare nose's touch hasn't been captured yet: see docs/z-home-on-setter.md").color(AMBER)),
                };
                let t = tool_in(&s);
                if t != 0 {
                    ui.label(RichText::new(format!("rcnc has T{t} in the spindle. Put it away first (T0 M6 with the machine homed), or take it out by hand and set the spindle Empty:")).color(AMBER));
                    if ui.button("The spindle is empty: I took it out").clicked() {
                        send.push(Command::AtcSetSpindle { tool: 0, empty: true });
                    }
                }
                ui.add_space(6.0);
                ui.checkbox(&mut d.clear, "The spindle is jogged up, clear of the vise, the part and the rack");
                ui.checkbox(&mut d.bare, "The spindle is bare: no tool, no collet, no nut");
                ui.add_space(6.0);
                let why = not_ready(&s, &d);
                ui.horizontal(|ui| {
                    if ui.add_enabled(why.is_none(), Button::new(RichText::new("Home Y, X, then Z on the setter").color(GREEN).strong())).clicked() {
                        send.push(Command::HomeZOnSetter);
                        close = true;
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        close = true;
                    }
                });
                if let Some(why) = why {
                    ui.label(RichText::new(why).size(12.0).color(MUTED));
                }
                ui.add_space(6.0);
                egui::CollapsingHeader::new("Capture the bare nose's touch").show(ui, |ui| {
                    ui.label(
                        RichText::new("With the machine homed and the spindle bare: touches the nose off and keeps where it touched. Repeat it a few times and compare the log: it should agree to about 0.05 mm.")
                            .size(12.0)
                            .color(MUTED),
                    );
                    let homed = s.homed[..3].iter().all(|h| *h);
                    if ui.add_enabled(homed && s.mode == Mode::Idle && d.bare && tool_in(&s) == 0, Button::new("Capture now")).clicked() {
                        send.push(Command::CaptureNoseZ);
                        close = true;
                    }
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("First time only: home X and Y, jog Z by hand to a height you know (a rack pocket's seat_z with a nut on, or the top of Z at Z+8), type it in and Set Z here. Then Capture now.")
                            .size(12.0)
                            .color(MUTED),
                    );
                    ui.horizontal(|ui| {
                        ui.label("The spindle is at machine Z");
                        ui.add(egui::TextEdit::singleline(&mut d.set_z).desired_width(80.0));
                        let z = d.set_z.trim().parse::<f64>().ok().filter(|z| z.is_finite());
                        if ui.add_enabled(z.is_some() && s.mode == Mode::Idle, Button::new("Set Z here")).clicked() {
                            send.push(Command::SetZHere(z.unwrap_or_default()));
                        }
                    });
                });
            });
        for c in send {
            self.machine.send(c);
        }
        if open && !close {
            self.z_home = Some(d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use machine::sim::{ManualClock, Simulator};
    use machine::{Controller, HomeMethod, MachineConfig};
    use std::sync::Arc;

    fn snapshot() -> Snapshot {
        let clock = Arc::new(ManualClock::default());
        let mut config = MachineConfig::dmc2();
        config.axes[2].home_method = HomeMethod::ToolSetter;
        let mut c = Controller::new(config, Box::new(Simulator::new(clock.clone())), clock);
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.snapshot()
    }

    #[test]
    fn home_needs_the_capture_a_bare_spindle_and_both_checks() {
        let ticked = || ZHomeDialog { clear: true, bare: true, ..Default::default() };
        let mut s = snapshot();
        assert!(not_ready(&s, &ticked()).unwrap().contains("hasn't been captured"));
        s.config.setter_home.nose_z = Some(-118.0);
        assert_eq!(not_ready(&s, &ticked()), None);
        assert!(not_ready(&s, &ZHomeDialog { clear: false, bare: true, ..Default::default() }).is_some());
        assert!(not_ready(&s, &ZHomeDialog { clear: true, bare: false, ..Default::default() }).is_some());
        s.atc.spindle_tool = 2;
        assert!(not_ready(&s, &ticked()).unwrap().contains("T2"));
        s.atc.spindle_tool = 0;
        s.flood = true;
        assert!(not_ready(&s, &ticked()).is_some());
    }
}
