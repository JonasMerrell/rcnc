//! "Change to" buttons on the tool table. Each runs the same tool change an M6 does (MDI `T<n> M6`, so
//! touch-off, tool-length offsets and coolant handling are the controller's own), and only after the
//! operator confirms it in a window: the guided change moves the machine.

use eframe::egui::{self, RichText, Vec2};
use machine::{Command, Mode, Snapshot};

use super::palette::*;
use super::App;

/// What a tool's change button shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChangeButton {
    /// The tool is already in the spindle: no button, just that.
    InSpindle,
    /// A change can start now (after confirming).
    Ready,
    /// Greyed out, for this reason (the hover text).
    Blocked(&'static str),
}

/// Whether a change to `tool` may start in this state. The controller refuses the same things (MDI only
/// runs from Idle, the guided change needs Y, Z and maybe X homed); this keeps the button from offering it.
pub(super) fn change_button(s: &Snapshot, tool: u32) -> ChangeButton {
    if tool != 0 && tool == s.loaded_tool {
        return ChangeButton::InSpindle;
    }
    if s.estop_input {
        return ChangeButton::Blocked("E-stop is pressed");
    }
    let why = match s.mode {
        Mode::Idle => {
            if s.config.guided_tool_change() && !s.config.tool_change_homed(&s.homed) {
                return ChangeButton::Blocked("Home the machine first: the tool change position is in machine coordinates");
            }
            return ChangeButton::Ready;
        }
        Mode::Disconnected => "The board is not connected",
        Mode::EStop => "E-stop: reset first",
        Mode::Alarm => "Clear the alarm first",
        Mode::Running if s.paused.is_some() => "A program is paused: stop it before changing tools",
        Mode::Running => "A program is running",
        Mode::Probing if s.tool_change.is_some() => "A tool change is already under way",
        Mode::Jog | Mode::Homing | Mode::Probing => "Wait for the machine to stop",
    };
    ChangeButton::Blocked(why)
}

/// The question asked before a change starts.
pub(super) fn confirm_text(s: &Snapshot, tool: u32) -> (String, &'static str) {
    let what = s.tools.get(&tool).map(|t| t.description.trim()).filter(|d| !d.is_empty());
    let title = match what {
        Some(d) => format!("Change to T{tool} ({d})?"),
        None => format!("Change to T{tool}?"),
    };
    let motion = if s.config.guided_tool_change() {
        "The machine will move to the tool-change position: Z up, then the bed back."
    } else if s.config.tool_change_touch_off {
        "The spindle stops and rcnc waits for you to load it; Cycle Start then touches it off on the setter."
    } else {
        "The spindle stops and rcnc waits for you to load it, then Cycle Start."
    };
    (title, motion)
}

impl App {
    /// Asks to change to this tool (a confirmation window opens; nothing moves yet).
    pub(super) fn ask_tool_change(&mut self, tool: u32) {
        if change_button(&self.snap, tool) == ChangeButton::Ready {
            self.confirm_tool_change = Some(tool);
        }
    }

    /// The "Change to T<n>?" window. The change starts only from its button, and the question goes away
    /// if the state changes so that the change would no longer be allowed.
    pub(super) fn tool_change_confirm(&mut self, ctx: &egui::Context) {
        let Some(tool) = self.confirm_tool_change else { return };
        if change_button(&self.snap, tool) != ChangeButton::Ready {
            self.confirm_tool_change = None;
            return;
        }
        let (title, motion) = confirm_text(&self.snap, tool);
        egui::Window::new("Change tool?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(RichText::new(title).strong().size(16.0));
                ui.label(motion);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new(format!("Change to T{tool}")).color(GREEN).strong()).clicked() {
                        self.confirm_tool_change = None;
                        self.machine.send(Command::Mdi(format!("T{tool} M6")));
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        self.confirm_tool_change = None;
                    }
                });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gcode::Tool;
    use machine::sim::{ManualClock, Simulator};
    use machine::{Controller, MachineConfig};
    use std::sync::Arc;

    /// A real snapshot: connected, reset, idle, homed, guided change with a setter input, T3 in the table.
    fn idle() -> Snapshot {
        let clock = Arc::new(ManualClock::default());
        let mut config = MachineConfig::dmc2();
        config.tool_change.guided = true;
        assert!(config.probe.is_some(), "dmc2 has the setter on a probe input");
        let mut c = Controller::new(config, Box::new(Simulator::new(clock.clone())), clock);
        c.handle(Command::Connect);
        c.handle(Command::Reset);
        c.handle(Command::SetTool(3, Some(Tool { description: "6 mm endmill".into(), ..Tool::default() })));
        let mut s = c.snapshot();
        assert_eq!(s.mode, Mode::Idle);
        s.homed = [true; 6];
        s
    }

    #[test]
    fn idle_and_homed_can_change() {
        assert_eq!(change_button(&idle(), 3), ChangeButton::Ready);
    }

    #[test]
    fn the_tool_in_the_spindle_shows_that_instead() {
        let mut s = idle();
        s.loaded_tool = 3;
        assert_eq!(change_button(&s, 3), ChangeButton::InSpindle);
        assert_eq!(change_button(&s, 4), ChangeButton::Ready);
        // 0 means "not known": no tool counts as loaded
        s.loaded_tool = 0;
        assert_eq!(change_button(&s, 0), ChangeButton::Ready);
    }

    #[test]
    fn a_running_or_paused_program_blocks_it() {
        let mut s = idle();
        s.mode = Mode::Running;
        assert!(matches!(change_button(&s, 3), ChangeButton::Blocked(w) if w.contains("running")));
        s.paused = Some("Program paused (M0)".into());
        assert!(matches!(change_button(&s, 3), ChangeButton::Blocked(w) if w.contains("paused")));
    }

    #[test]
    fn disconnected_estop_alarm_and_motion_block_it() {
        for mode in [Mode::Disconnected, Mode::EStop, Mode::Alarm, Mode::Jog, Mode::Homing, Mode::Probing] {
            let mut s = idle();
            s.mode = mode;
            assert!(matches!(change_button(&s, 3), ChangeButton::Blocked(_)), "{mode:?}");
        }
        let mut s = idle();
        s.estop_input = true;
        assert!(matches!(change_button(&s, 3), ChangeButton::Blocked(w) if w.contains("E-stop")));
    }

    #[test]
    fn the_guided_change_needs_homing_the_plain_one_does_not() {
        let mut s = idle();
        s.homed = [false; 6];
        assert!(matches!(change_button(&s, 3), ChangeButton::Blocked(w) if w.contains("Home")));
        // Y and Z are enough when the change leaves X where it is
        s.config.tool_change.centre_x = false;
        s.config.tool_change.move_x = false;
        s.homed[1] = true;
        s.homed[2] = true;
        assert_eq!(change_button(&s, 3), ChangeButton::Ready);
        // without guiding, M6 only pauses for the operator: no machine positions, no homing needed
        let mut s = idle();
        s.homed = [false; 6];
        s.config.tool_change.guided = false;
        assert_eq!(change_button(&s, 3), ChangeButton::Ready);
    }

    #[test]
    fn the_question_names_the_tool_and_the_motion() {
        let s = idle();
        let (title, motion) = confirm_text(&s, 3);
        assert_eq!(title, "Change to T3 (6 mm endmill)?");
        assert!(motion.contains("tool-change position"), "{motion}");
        assert_eq!(confirm_text(&s, 7).0, "Change to T7?");
    }
}
