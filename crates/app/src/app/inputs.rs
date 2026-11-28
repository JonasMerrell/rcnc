//! The Inputs window: every configured input's pin, polarity, raw level and
//! what rcnc makes of it, live, plus the raw level of every board input pin.
//! For finding a switch that never triggers (wrong pin, wrong polarity, open
//! wire). Read-only: nothing here sends a command to the machine.

use eframe::egui::{self, Button, Color32, RichText, Vec2};
use machine::{MachineConfig, Mode, BOARD_INPUT_PINS};

use super::palette::*;
use super::App;

/// Level changes seen on each board input pin since the counts were cleared.
#[derive(Default)]
pub(super) struct InputChanges {
    last: Option<u32>,
    pub counts: [u32; 32],
}

impl InputChanges {
    /// Count the pins that changed since the last snapshot. Only sees changes
    /// that last at least a frame (~33 ms), so a short bounce may be missed.
    pub fn watch(&mut self, mode: Mode, inputs: u32) {
        if mode == Mode::Disconnected {
            self.last = None;
            return;
        }
        if let Some(last) = self.last {
            let changed = last ^ inputs;
            for (pin, count) in self.counts.iter_mut().enumerate() {
                if changed & (1 << pin) != 0 {
                    *count += 1;
                }
            }
        }
        self.last = Some(inputs);
    }

    pub fn clear(&mut self) {
        self.counts = [0; 32];
    }
}

/// The machine is sitting still, so every input should read clear (a home
/// switch can be held only if an axis was left on it).
fn at_rest(mode: Mode) -> bool {
    matches!(mode, Mode::Idle | Mode::EStop | Mode::Alarm)
}

/// Some configured input is active while the machine is at rest.
fn active_at_rest(mode: Mode, inputs: u32, config: &MachineConfig) -> bool {
    at_rest(mode) && config.input_rows(inputs).iter().any(|r| r.active)
}

impl App {
    /// The button that opens the window: amber while an input is active at rest.
    pub(super) fn inputs_button(&mut self, ui: &mut egui::Ui) {
        let alert = active_at_rest(self.snap.mode, self.snap.inputs, &self.snap.config);
        let text = RichText::new(if alert { "Inputs: ACTIVE" } else { "Inputs" }).size(13.0);
        let b = if alert { Button::new(text.color(Color32::BLACK).strong()).fill(AMBER) } else { Button::new(text) };
        if ui
            .add(b)
            .on_hover_text("Live state of the home switches, probe/setter and E-stop inputs (read-only)")
            .clicked()
        {
            self.inputs_open = !self.inputs_open;
        }
    }

    pub(super) fn inputs_window(&mut self, ctx: &egui::Context) {
        self.input_changes.watch(self.snap.mode, self.snap.inputs);
        if !self.inputs_open {
            return;
        }
        let s = self.snap.clone();
        let mut open = true;
        let mut clear = false;
        egui::Window::new("Inputs")
            .open(&mut open)
            .default_width(520.0)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                if s.mode == Mode::Disconnected {
                    ui.label(RichText::new("Not connected: these levels are not live.").color(AMBER).strong());
                } else {
                    ui.label(
                        RichText::new("Live from the board's status poll. Read-only: nothing here moves the machine.")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
                ui.add_space(4.0);
                let rows = s.config.input_rows(s.inputs);
                let rest = at_rest(s.mode);
                egui::Grid::new("inputs_configured").num_columns(5).spacing(Vec2::new(14.0, 6.0)).striped(true).show(ui, |ui| {
                    for h in ["Input", "Pin", "Polarity", "Raw", "State"] {
                        ui.label(RichText::new(h).size(12.0).color(MUTED).strong());
                    }
                    ui.end_row();
                    for r in &rows {
                        ui.label(RichText::new(&r.name).color(TEXT));
                        ui.label(RichText::new(r.input.pin.to_string()).monospace().color(TEXT));
                        ui.label(
                            RichText::new(if r.input.active_low { "active low" } else { "active high" })
                                .size(13.0)
                                .color(TEXT),
                        );
                        ui.label(RichText::new(if r.high { "HIGH" } else { "low" }).monospace().color(TEXT));
                        if r.active {
                            let color = if rest { AMBER } else { ACCENT };
                            ui.label(RichText::new(" ACTIVE ").monospace().strong().color(Color32::BLACK).background_color(color));
                        } else {
                            ui.label(RichText::new("clear").monospace().color(GREEN));
                        }
                        ui.end_row();
                    }
                });
                if rows.is_empty() {
                    ui.label(RichText::new("No inputs configured.").color(MUTED));
                }
                let stuck: Vec<&str> = rows.iter().filter(|r| r.active).map(|r| r.name.as_str()).collect();
                if rest && !stuck.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "ACTIVE at rest: {}. Either the switch really is closed (axis parked on it, E-stop \
                             pressed, probe touching), or its polarity (active low) is set the wrong way round \
                             for that switch.",
                            stuck.join(", ")
                        ))
                        .size(13.0)
                        .color(AMBER),
                    );
                }

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!(
                        "All board inputs, pins {}-{}",
                        BOARD_INPUT_PINS.start(),
                        BOARD_INPUT_PINS.end()
                    ))
                    .size(13.0)
                    .color(MUTED)
                    .strong());
                    clear = ui
                        .small_button("Clear counts")
                        .on_hover_text("Reset the change counts (only this window's tally; the machine isn't touched)")
                        .clicked();
                });
                ui.label(
                    RichText::new(
                        "Work a switch by hand and watch which pin changes: a wire on the wrong terminal shows \
                         up as a different pin counting. Changes shorter than a frame can be missed.",
                    )
                    .size(12.0)
                    .color(MUTED),
                );
                ui.add_space(2.0);
                let pins: Vec<u8> = BOARD_INPUT_PINS.collect();
                egui::Grid::new("inputs_board").num_columns(8).spacing(Vec2::new(10.0, 4.0)).show(ui, |ui| {
                    for chunk in pins.chunks(4) {
                        for &pin in chunk {
                            let high = s.inputs & (1 << pin) != 0;
                            let users: Vec<&str> = rows.iter().filter(|r| r.input.pin == pin).map(|r| r.name.as_str()).collect();
                            let r = ui.label(
                                RichText::new(format!("{pin:>2} {}", if high { "HIGH" } else { "low " }))
                                    .monospace()
                                    .color(if users.is_empty() { MUTED } else { TEXT }),
                            );
                            if !users.is_empty() {
                                r.on_hover_text(users.join(", "));
                            }
                            let n = self.input_changes.counts[pin as usize];
                            ui.label(
                                RichText::new(if n == 0 { "-".to_string() } else { format!("{n}x") })
                                    .monospace()
                                    .color(if n == 0 { MUTED } else { AMBER }),
                            );
                        }
                        ui.end_row();
                    }
                });
            });
        if clear {
            self.input_changes.clear();
        }
        self.inputs_open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REST: u32 = (1 << 10) | (1 << 11) | (1 << 13) | (1 << 15);

    #[test]
    fn flags_an_input_active_at_rest() {
        let c = MachineConfig::dmc2();
        assert!(!active_at_rest(Mode::Idle, REST, &c));
        // X home (pin 12, active high) reads closed with the machine idle.
        assert!(active_at_rest(Mode::Idle, REST | (1 << 12), &c));
        // While homing a switch is meant to close.
        assert!(!active_at_rest(Mode::Homing, REST | (1 << 12), &c));
        // Disconnected: the levels aren't live.
        assert!(!active_at_rest(Mode::Disconnected, 0, &c));
    }

    #[test]
    fn counts_level_changes_per_pin() {
        let mut c = InputChanges::default();
        for inputs in [REST, REST | (1 << 12), REST, REST | (1 << 20)] {
            c.watch(Mode::Idle, inputs);
        }
        assert_eq!((c.counts[12], c.counts[20], c.counts[13]), (2, 1, 0));
        assert_eq!(c.counts.iter().sum::<u32>(), 3);
        // A reconnect doesn't count as every pin changing.
        c.watch(Mode::Disconnected, 0);
        c.watch(Mode::Idle, REST);
        assert_eq!(c.counts.iter().sum::<u32>(), 3);
        c.clear();
        assert_eq!(c.counts, [0; 32]);
    }
}
