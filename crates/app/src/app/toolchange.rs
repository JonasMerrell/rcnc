//! The guided tool change window, shown while an M6 runs. It fills most of
//! the screen so it reads from across the machine: a big picture of the tool
//! to load (its photo, or a drawing from the tool table), its number and
//! size, where the change is up to, and one big Continue button.

use std::path::PathBuf;

use eframe::egui::{
    self, pos2, Align2, Button, Color32, CornerRadius, FontId, Margin, Pos2, Rect, RichText, Sense, Shape, Stroke, Vec2,
};
use gcode::{Tool, ToolKind};
use machine::{Command, ToolChangeStage, ToolChangeView};

use super::palette::*;
use super::App;

impl App {
    pub(super) fn tool_change_window(&mut self, ctx: &egui::Context) {
        let Some(tc) = self.snap.tool_change.clone() else {
            self.tc_measure = None;
            self.tc_photo = None;
            return;
        };
        let measure = *self.tc_measure.get_or_insert(tc.measure);
        let screen = ctx.content_rect();
        let size = Vec2::new((screen.width() * 0.92).min(1500.0), (screen.height() * 0.88).min(1000.0));
        egui::Window::new("Tool change")
            .title_bar(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .fixed_size(size - Vec2::splat(48.0))
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(PANEL)
                    .stroke(Stroke::new(2.0_f32, if matches!(tc.stage, ToolChangeStage::Mismatch | ToolChangeStage::Slipped) { RED } else { ACCENT }))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::same(24)),
            )
            .show(ctx, |ui| self.tool_change_body(ui, &tc, measure));
    }

    fn tool_change_body(&mut self, ui: &mut egui::Ui, tc: &ToolChangeView, measure: bool) {
        let tool = self.snap.tools.get(&tc.to).cloned();
        let photo = self.tool_photo(tc.to, tool.as_ref());
        let full = ui.available_size();
        ui.horizontal_top(|ui| {
            // The picture: as big as the window allows.
            let pic = Vec2::new((full.x * 0.48).max(200.0), full.y);
            let (rect, _) = ui.allocate_exact_size(pic, Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::same(10), RAISED);
            let inner = rect.shrink(16.0);
            match &photo {
                Some(path) => {
                    let uri = format!("file://{}", path.display());
                    ui.put(inner, egui::Image::new(uri).fit_to_exact_size(inner.size()).maintain_aspect_ratio(true));
                }
                None => draw_tool(ui.painter(), inner, tool.as_ref()),
            }
            ui.add_space(24.0);
            ui.vertical(|ui| {
                ui.set_width(ui.available_width());
                self.tool_change_panel(ui, tc, tool.as_ref(), measure)
            });
        });
    }

    fn tool_change_panel(&mut self, ui: &mut egui::Ui, tc: &ToolChangeView, tool: Option<&Tool>, measure: bool) {
        let loading = tc.stage == ToolChangeStage::Loading;
        let from = if tc.from == 0 { "T?".to_string() } else { format!("T{}", tc.from) };
        let how = match &tc.auto {
            Some(a) if a.at_end => "   ·   PUT AWAY BY THE RACK AT THE END OF THE PROGRAM",
            Some(a) if a.hand_out.is_some() || a.hand_in.is_some() => "   ·   PART BY HAND, PART BY THE RACK",
            Some(_) => "   ·   BY THE RACK",
            None => "",
        };
        ui.label(RichText::new(format!("TOOL CHANGE   ·   out: {from}{how}")).size(16.0).color(MUTED).strong());
        ui.label(RichText::new(format!("T{}", tc.to)).font(FontId::monospace(110.0)).color(ACCENT).strong());
        let description = tool.map(|t| t.description.trim()).filter(|d| !d.is_empty()).unwrap_or("Not in the tool table");
        ui.label(RichText::new(description).size(30.0).color(TEXT).strong());
        if let Some(t) = tool.filter(|t| t.diameter > 0.0) {
            let mut size = format!("Ø {} mm", trim(t.diameter));
            if t.flute_length > 0.0 {
                size += &format!("   ·   flutes {} mm", trim(t.flute_length));
            }
            ui.label(RichText::new(size).size(24.0).color(TEXT));
        }
        // the stick-out the program (and its simulation) assumed: set it when loading the tool
        let stick = tool.map(|t| t.stickout).filter(|s| *s > 0.0);
        let (text, color) = match stick {
            Some(s) => (format!("Stick-out {} mm", trim(s)), AMBER),
            None => ("Stick-out not given".to_string(), MUTED),
        };
        ui.label(RichText::new(text).size(30.0).color(color).strong());
        if let Some(m) = tc.measured_stickout {
            let ok = stick.is_none_or(|s| (m - s).abs() <= self.snap.config.tool_change.stickout_tolerance);
            ui.label(RichText::new(format!("measured {:.1} mm", m)).size(20.0).color(if ok { GREEN } else { RED }));
        } else if stick.is_some() {
            ui.label(RichText::new("from the collet nut's face to the tip").size(15.0).color(MUTED));
        }
        ui.add_space(16.0);

        let order = |s: ToolChangeStage| match s {
            ToolChangeStage::Moving => 0,
            ToolChangeStage::Loading | ToolChangeStage::DroppingOff | ToolChangeStage::Checking | ToolChangeStage::PickingUp => 1,
            ToolChangeStage::Measuring | ToolChangeStage::Mismatch | ToolChangeStage::Slipped => 2,
            ToolChangeStage::Returning => 3,
        };
        let now = order(tc.stage);
        let measure_now = if loading { measure } else { tc.measure };
        // each row: where it stands against the step being done now, its text, whether it happens, and
        // who does it (the operator or the rack), when the change is part by hand
        let mut rows: Vec<(std::cmp::Ordering, String, bool, Option<bool>)> = Vec::new();
        match &tc.auto {
            // the tool rack does it, maybe with a part by hand: its own steps, in the order they happen
            Some(auto) => {
                let mixed = auto.hand_out.is_some() || auto.hand_in.is_some();
                let at = match tc.stage {
                    // after the rack's drop-off, going to the change position to load by hand
                    ToolChangeStage::Moving if auto.hand_in.is_some() && auto.attempt > 0 => 4,
                    ToolChangeStage::Moving => 0,
                    ToolChangeStage::Loading if auto.hand_out.is_some() => 1,
                    ToolChangeStage::DroppingOff => 2,
                    ToolChangeStage::Checking => 3,
                    ToolChangeStage::PickingUp => 4,
                    ToolChangeStage::Loading => 5,
                    ToolChangeStage::Measuring | ToolChangeStage::Mismatch | ToolChangeStage::Slipped => 6,
                    ToolChangeStage::Returning => 7,
                };
                let who = |hand: bool| mixed.then_some(hand);
                let mut row = |i: i32, text: String, on: bool, hand: Option<bool>| rows.push((i.cmp(&at), text, on, hand));
                let checked = self.snap.config.atc.verify_dropoff;
                match auto.hand_out {
                    Some(_) => row(0, "Stop the spindle, raise Z, move the bed back".to_string(), true, who(false)),
                    None => row(0, "Stop the spindle, raise Z, go to the rack".to_string(), true, who(false)),
                }
                if let Some(t) = auto.hand_out {
                    row(1, format!("Take T{t} out with its collet and nut: leave the spindle empty"), true, who(true));
                    row(3, "Check on the tool setter that the spindle is empty".to_string(), checked, who(false));
                }
                if let Some(t) = auto.drop {
                    let again = if auto.attempt > 1 { format!(" (try {})", auto.attempt) } else { String::new() };
                    row(2, format!("Put T{t} into its pocket: reverse spin{again}"), true, who(false));
                    row(3, "Check on the tool setter that the spindle is empty".to_string(), checked, who(false));
                }
                if let Some(t) = auto.pick {
                    row(4, format!("Thread T{t}'s nut on and tap it tight"), true, who(false));
                    row(6, "Measure it twice on the tool setter".to_string(), measure_now, who(false));
                }
                if let Some(t) = auto.hand_in {
                    row(4, "Raise Z, move the bed back".to_string(), true, who(false));
                    row(5, format!("Load T{t}"), true, who(true));
                    row(6, "Measure it twice on the tool setter".to_string(), measure_now, who(false));
                }
                if tc.return_to_start {
                    let text = if auto.at_end { "Go back over where the program ended, Z up" } else { "Go back and carry on with the program" };
                    row(7, text.to_string(), true, who(false));
                }
            }
            None => {
                let mut row = |i: i32, text: String, on: bool| rows.push((i.cmp(&now), text, on, None));
                row(0, "Stop the spindle, raise Z, move the bed back".to_string(), true);
                match tc.to {
                    0 if tc.from != 0 => row(1, format!("Take T{} out: leave the spindle empty", tc.from), true),
                    0 => row(1, "Take the tool out: leave the spindle empty".to_string(), true),
                    t => row(1, format!("Load T{t}"), true),
                }
                row(2, "Measure it twice on the tool setter".to_string(), measure_now);
                if tc.return_to_start {
                    row(3, "Go back and carry on with the program".to_string(), true);
                }
            }
        }
        for (when, text, on, hand) in rows {
            step_row(ui, &text, when, on, hand);
        }
        ui.add_space(16.0);

        let wide = Vec2::new(ui.available_width(), 120.0);
        match tc.stage {
            ToolChangeStage::Loading => {
                // part by hand, part by the rack: the operator takes the old tool out, the rack fetches the new one
                let hand_out = tc.auto.as_ref().and_then(|a| a.hand_out.map(|out| (out, a.pick)));
                let title = match (&tc.checks, hand_out) {
                    (_, Some((out, _))) => format!("BY HAND: take T{out} out with its collet and nut, leave the spindle EMPTY, then press Continue."),
                    (Some(_), _) => format!("Put the touch probe (T{}) in the spindle, make the checks below, then press Continue.", tc.to),
                    (None, _) if tc.to == 0 => "Take the tool out with its collet and nut, leave the spindle empty, then press Continue.".to_string(),
                    (None, _) => format!("Put T{} in the spindle and tighten it, then press Continue.", tc.to),
                };
                let detail = match hand_out {
                    Some((_, Some(pick))) => format!(
                        "Then the rack takes over: rcnc checks on the tool setter that nothing is left on the spindle and picks up T{pick} by itself. The machine moves as soon as you press Continue: keep your hands and the wrenches clear."
                    ),
                    _ => "The machine moves to the tool setter as soon as you do: keep your hands and the wrenches clear.".to_string(),
                };
                notice(ui, AMBER, &title, &detail);
                ui.add_space(10.0);
                if let Some(k) = &tc.checks {
                    probe_checks(ui, k, &self.machine);
                    ui.add_space(6.0);
                }
                // T0: nothing to measure (rcnc never touches the bare spindle off). Taking a tool out for the
                // rack: the rack's pickup is measured as its settings say.
                let ask = tc.to != 0 && hand_out.is_none();
                let mut m = measure && ask;
                if ask && ui.checkbox(&mut m, RichText::new("Measure the tool on the setter").size(18.0)).changed() {
                    self.tc_measure = Some(m);
                }
                self.ears.tap_ui(ui, tc.to, &self.machine);
                ui.add_space(10.0);
                let missing = tc.checks.as_ref().and_then(|k| k.missing());
                if ui.add_enabled(missing.is_none(), huge_button("Continue", GREEN).min_size(wide)).clicked() {
                    self.machine.send(Command::ToolChangeContinue { measure: ask.then_some(m) });
                }
                match missing {
                    Some(why) => ui.label(RichText::new(why).size(15.0).color(AMBER)),
                    None => ui.label(RichText::new("Cycle Start does the same.").size(14.0).color(MUTED)),
                };
                ui.add_space(8.0);
                if ui.add(cancel_button().min_size(Vec2::new(180.0, 44.0))).clicked() {
                    self.machine.send(Command::Stop);
                }
            }
            ToolChangeStage::Mismatch => {
                let problem = tc.problem.as_deref().unwrap_or("The two tool length readings disagree.");
                notice(ui, RED, problem, "The new length hasn't been used. Fix what's wrong, then measure again.");
                ui.add_space(14.0);
                if ui.add(huge_button("Measure again", AMBER).min_size(wide)).clicked() {
                    self.machine.send(Command::ToolChangeContinue { measure: None });
                }
                ui.label(RichText::new("Cycle Start does the same.").size(14.0).color(MUTED));
                ui.add_space(8.0);
                if ui.add(cancel_button().min_size(Vec2::new(180.0, 44.0))).clicked() {
                    self.machine.send(Command::Stop);
                }
            }
            ToolChangeStage::Slipped => {
                let problem = tc.problem.as_deref().unwrap_or("The tool has moved in its collet.");
                notice(ui, RED, problem, "The tool is in the spindle and measured. Nothing moves until you choose.");
                ui.add_space(14.0);
                if ui.add(huge_button("Accept the new length", AMBER).min_size(wide)).clicked() {
                    self.machine.send(Command::ToolChangeContinue { measure: None });
                }
                ui.label(RichText::new("Cycle Start does the same.").size(14.0).color(MUTED));
                ui.add_space(8.0);
                if ui.add(cancel_button().min_size(Vec2::new(180.0, 44.0))).clicked() {
                    self.machine.send(Command::Stop);
                }
            }
            _ => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(28.0));
                    let text = match tc.stage {
                        ToolChangeStage::Moving if tc.auto.as_ref().is_some_and(|a| a.hand_out.is_some() || (a.hand_in.is_some() && a.attempt > 0)) => {
                            "Moving the bed back for the part by hand…"
                        }
                        ToolChangeStage::Moving if tc.auto.is_some() => "Raising Z and going to the tool rack…",
                        ToolChangeStage::Moving => "Raising Z and moving the bed back…",
                        ToolChangeStage::Measuring => "Measuring the tool…",
                        ToolChangeStage::DroppingOff => "Putting the old tool into its pocket…",
                        ToolChangeStage::Checking => "Checking the spindle is empty…",
                        ToolChangeStage::PickingUp => "Picking up the new tool…",
                        _ => "Going back…",
                    };
                    ui.label(RichText::new(text).size(24.0));
                });
                ui.add_space(12.0);
                if ui.add(cancel_button().min_size(Vec2::new(180.0, 52.0))).clicked() {
                    self.machine.send(Command::Stop);
                }
            }
        }
    }

    /// The photo to show for tool `n`: its own, or `tools/T<n>.png` (or .jpg)
    /// in the settings folder. Looked up once per tool change.
    fn tool_photo(&mut self, n: u32, tool: Option<&Tool>) -> Option<PathBuf> {
        let wanted = tool.map(|t| t.image.clone()).unwrap_or_default();
        if let Some((for_tool, for_image, path)) = &self.tc_photo {
            if *for_tool == n && *for_image == wanted {
                return path.clone();
            }
        }
        let dir = machine::store::data_dir();
        let path = if !wanted.trim().is_empty() {
            Some(dir.join(wanted.trim())).filter(|p| p.is_file())
        } else {
            ["png", "jpg", "jpeg"].iter().map(|e| dir.join("tools").join(format!("T{n}.{e}"))).find(|p| p.is_file())
        };
        self.tc_photo = Some((n, wanted, path.clone()));
        path
    }
}

/// The touch probe's checks, all made at its tool change so its probing cycles run straight on:
/// a tap on the stylus (shown when rcnc sees it), and ticks for the bores and the vise location
/// when the program's probing needs them.
fn probe_checks(ui: &mut egui::Ui, k: &machine::ProbeChecksView, machine: &machine::ControllerHandle) {
    egui::Frame::new()
        .fill(RAISED)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("PROBE CHECKS").size(14.0).color(MUTED).strong());
            let (mark, color, text) = if k.tapped {
                ("✔", GREEN, "Probe input works (stylus tapped)")
            } else {
                ("○", AMBER, "Tap the probe's stylus with a finger")
            };
            ui.label(RichText::new(format!("{mark}  {text}")).size(20.0).color(color).strong());
            let (mut bores, mut vise) = (k.bores.unwrap_or(false), k.vise.unwrap_or(false));
            let mut changed = false;
            if k.bores.is_some() {
                changed |= ui
                    .checkbox(&mut bores, RichText::new("The bores to be probed are cleaned out (chips blown out, no burrs at their mouths)").size(18.0))
                    .changed();
            }
            if k.vise.is_some() {
                changed |= ui
                    .checkbox(&mut vise, RichText::new("The vise location is accurate (the vise hasn't moved since Find vise location)").size(18.0))
                    .changed();
            }
            if changed {
                machine.send(Command::ToolChangeChecks { bores, vise });
            }
            if k.jog_over_stock {
                ui.label(
                    RichText::new("Find stock doesn't use the saved vise location here: it still stops for you to jog the probe over the stock.")
                        .size(14.0)
                        .color(MUTED),
                );
            } else if k.bores.is_some() || k.vise.is_some() {
                ui.label(RichText::new("The probing cycles then run straight on, without stopping.").size(14.0).color(MUTED));
            }
        });
}

pub(super) fn trim(v: f64) -> String {
    let s = format!("{v:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn huge_button(text: &str, color: Color32) -> Button<'static> {
    Button::new(RichText::new(text.to_owned()).size(40.0).strong().color(Color32::WHITE))
        .fill(color.linear_multiply(0.85))
        .stroke(Stroke::new(2.0_f32, color))
        .corner_radius(CornerRadius::same(12))
}

fn cancel_button() -> Button<'static> {
    Button::new(RichText::new("Cancel").size(18.0).color(RED))
        .fill(RAISED)
        .stroke(Stroke::new(1.0_f32, RED))
        .corner_radius(CornerRadius::same(8))
}

fn notice(ui: &mut egui::Ui, color: Color32, title: &str, detail: &str) {
    egui::Frame::new()
        .fill(color.linear_multiply(0.15))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(22.0).color(color).strong());
            ui.label(RichText::new(detail).size(16.0));
        });
}

/// One step of the change: a dot (done, current or to come), who makes it when the change is part by
/// hand (`Some(true)`: the operator, `Some(false)`: rcnc and the rack by themselves), and its text.
fn step_row(ui: &mut egui::Ui, text: &str, when: std::cmp::Ordering, on: bool, hand: Option<bool>) {
    use std::cmp::Ordering::*;
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
        let c = rect.center();
        let p = ui.painter();
        let color = match (on, when) {
            (false, _) => MUTED.linear_multiply(0.5),
            (_, Less) => GREEN,
            (_, Equal) => ACCENT,
            (_, Greater) => MUTED,
        };
        match when {
            Less if on => {
                p.circle_filled(c, 10.0, color);
                p.line_segment([c + Vec2::new(-5.0, 0.0), c + Vec2::new(-1.5, 3.5)], Stroke::new(2.5_f32, Color32::BLACK));
                p.line_segment([c + Vec2::new(-1.5, 3.5), c + Vec2::new(5.0, -3.5)], Stroke::new(2.5_f32, Color32::BLACK));
            }
            Equal if on => {
                p.circle_filled(c, 10.0, color);
            }
            _ => {
                p.circle_stroke(c, 9.0, Stroke::new(2.0_f32, color));
            }
        }
        if let Some(hand) = hand {
            let (tag, c) = if hand { ("BY HAND", AMBER) } else { ("AUTO", ACCENT) };
            let (r, _) = ui.allocate_exact_size(Vec2::new(86.0, 24.0), Sense::hover());
            let p = ui.painter();
            p.rect_stroke(r.shrink(1.0), CornerRadius::same(5), Stroke::new(1.5_f32, if on { c } else { MUTED }), egui::StrokeKind::Inside);
            p.text(r.center(), Align2::CENTER_CENTER, tag, FontId::proportional(13.0), if on { c } else { MUTED });
        }
        let mut t = RichText::new(text).size(20.0).color(if when == Equal && on { TEXT } else { color });
        if !on {
            t = t.strikethrough();
        }
        ui.label(t);
    });
}

/// A tool's sizes for a drawing, mm: the table's where known, typical ones for its kind where not.
pub(super) struct Proportions {
    pub kind: ToolKind,
    /// Cutting diameter.
    pub d: f64,
    pub shank: f64,
    /// Cutting length.
    pub flutes: f64,
    /// From the nut's face to the tip.
    pub stickout: f64,
}

impl Proportions {
    pub(super) fn of(tool: &Tool) -> Self {
        let kind = tool.shape();
        let d = if tool.diameter > 0.0 { tool.diameter } else { 6.0 };
        let shank = if kind == ToolKind::Probe { 6.0 } else if d < 3.0 { 3.175 } else { d };
        let flutes = if tool.flute_length > 0.0 {
            tool.flute_length
        } else {
            match kind {
                ToolKind::Drill => 6.0 * d,
                ToolKind::Chamfer => d / 2.0,
                ToolKind::Probe => 20.0,
                _ => 3.0 * d,
            }
        };
        let stickout = if tool.stickout > flutes { tool.stickout } else { flutes + (1.5 * shank).max(8.0) };
        Proportions { kind, d, shank, flutes, stickout }
    }
}

pub(super) const STEEL: Color32 = Color32::from_rgb(0xb4, 0xba, 0xc4);
pub(super) const STEEL_DARK: Color32 = Color32::from_rgb(0x7c, 0x83, 0x8f);
pub(super) const NUT: Color32 = Color32::from_rgb(0x5a, 0x60, 0x6b);

/// Draw the tool to scale, tip down, hanging from a collet nut, with its
/// diameter marked. Unknown sizes get typical proportions.
fn draw_tool(p: &egui::Painter, rect: Rect, tool: Option<&Tool>) {
    let Some(tool) = tool else {
        p.text(rect.center(), Align2::CENTER_CENTER, "?", FontId::proportional(160.0), MUTED);
        return;
    };
    let Proportions { kind, d, shank, flutes, stickout } = Proportions::of(tool);
    // An ER16-sized nut above the tool, with a bit of spindle over it.
    let (nut_d, nut_h, spindle_h) = (28.0, 14.0, 10.0);
    let total = spindle_h + nut_h + stickout;
    let label_room = 70.0;
    let scale = ((rect.height() - label_room) / total as f32).min(rect.width() * 0.7 / nut_d as f32);
    let mm = |v: f64| v as f32 * scale;
    let cx = rect.center().x;
    let top = rect.top() + (rect.height() - label_room - mm(total)) / 2.0;

    // Spindle and nut.
    let spindle = Rect::from_min_max(pos2(cx - mm(nut_d * 0.42), top), pos2(cx + mm(nut_d * 0.42), top + mm(spindle_h)));
    p.rect_filled(spindle, CornerRadius::ZERO, NUT.linear_multiply(0.6));
    let nut_top = top + mm(spindle_h);
    let nut = Rect::from_min_max(pos2(cx - mm(nut_d / 2.0), nut_top), pos2(cx + mm(nut_d / 2.0), nut_top + mm(nut_h)));
    p.rect_filled(nut, CornerRadius::same(4), NUT);
    for f in [-0.25, 0.25] {
        let x = cx + mm(nut_d * f);
        p.line_segment([pos2(x, nut.top() + 3.0), pos2(x, nut.bottom() - 3.0)], Stroke::new(2.0_f32, NUT.linear_multiply(0.6)));
    }

    // Shank, from the nut to the flutes.
    let shank_top = nut.bottom();
    let flute_top = shank_top + mm(stickout - flutes);
    let tip = shank_top + mm(stickout);
    let r = mm(d / 2.0);
    p.rect_filled(Rect::from_min_max(pos2(cx - mm(shank / 2.0), shank_top), pos2(cx + mm(shank / 2.0), flute_top)), CornerRadius::ZERO, STEEL);
    if shank > d {
        // A neck down to the cutting diameter.
        p.add(Shape::convex_polygon(
            vec![pos2(cx - mm(shank / 2.0), flute_top), pos2(cx + mm(shank / 2.0), flute_top), pos2(cx + r, flute_top + mm(shank - d)), pos2(cx - r, flute_top + mm(shank - d))],
            STEEL,
            Stroke::NONE,
        ));
    }

    // Cutting end outline, tip at `tip`.
    let outline = cutter_outline(kind, cx, flute_top, tip, r);
    p.add(Shape::convex_polygon(outline.clone(), STEEL, Stroke::new(1.5_f32, STEEL_DARK)));
    // Helix lines across the straight part of the flutes.
    let straight_end = tip - mm(tip_height(kind, d));
    if straight_end > flute_top && kind != ToolKind::Probe {
        let clip = p.with_clip_rect(Rect::from_min_max(pos2(cx - r, flute_top), pos2(cx + r, straight_end)).intersect(rect));
        let pitch = (2.0 * r).max(6.0) * 0.7;
        let mut y = flute_top - 2.0 * r;
        while y < straight_end {
            clip.line_segment([pos2(cx - r, y + r * 0.9), pos2(cx + r, y)], Stroke::new(2.0_f32, STEEL_DARK));
            y += pitch;
        }
    }
    p.add(Shape::closed_line(outline, Stroke::new(1.5_f32, STEEL_DARK)));

    // Diameter, marked under the tip.
    let y = tip + 22.0;
    let (l, rr) = (pos2(cx - r.max(4.0), y), pos2(cx + r.max(4.0), y));
    let s = Stroke::new(2.0_f32, ACCENT);
    p.line_segment([pos2(l.x, tip + 6.0), pos2(l.x, y + 6.0)], Stroke::new(1.0_f32, ACCENT));
    p.line_segment([pos2(rr.x, tip + 6.0), pos2(rr.x, y + 6.0)], Stroke::new(1.0_f32, ACCENT));
    p.line_segment([l, rr], s);
    p.text(pos2(cx, y + 10.0), Align2::CENTER_TOP, format!("Ø {}", trim(d)), FontId::proportional(30.0), ACCENT);
    // The stick-out, from the nut's face to the tip, when the program gives it.
    if tool.stickout > 0.0 {
        let x = cx + mm(nut_d / 2.0) + 14.0;
        let st = Stroke::new(2.0_f32, AMBER);
        p.line_segment([pos2(x, shank_top), pos2(x, tip)], st);
        for yy in [shank_top, tip] {
            p.line_segment([pos2(x - 7.0, yy), pos2(x + 7.0, yy)], st);
        }
        p.line_segment([pos2(cx + r + 3.0, tip), pos2(x - 7.0, tip)], Stroke::new(1.0_f32, AMBER));
        p.text(pos2(x + 10.0, (shank_top + tip) / 2.0), Align2::LEFT_CENTER, format!("{} mm", trim(tool.stickout)), FontId::proportional(26.0), AMBER);
    }
    p.text(rect.left_top(), Align2::LEFT_TOP, kind.name(), FontId::proportional(16.0), MUTED);
}

/// Height of the tip's own shape below the straight flutes, mm.
pub(super) fn tip_height(kind: ToolKind, d: f64) -> f64 {
    match kind {
        ToolKind::Ball | ToolKind::Probe => d / 2.0,
        ToolKind::Bull => d / 6.0,
        ToolKind::Chamfer => d / 2.0,
        // 118° point.
        ToolKind::Drill => d / 2.0 / (59.0_f64).to_radians().tan(),
        ToolKind::Flat | ToolKind::Auto => 0.0,
    }
}

/// Convex outline of the cutting end from `top` down to the tip at `tip`,
/// clockwise from the top left. A chamfer's cone starts at the full diameter.
pub(super) fn cutter_outline(kind: ToolKind, cx: f32, top: f32, tip: f32, r: f32) -> Vec<Pos2> {
    let arc = |centre: Pos2, radius: f32, from: f32, to: f32| -> Vec<Pos2> {
        (0..=12)
            .map(|i| {
                let a = from + (to - from) * i as f32 / 12.0;
                centre + Vec2::new(a.cos(), a.sin()) * radius
            })
            .collect()
    };
    use std::f32::consts::PI;
    let mut pts = vec![pos2(cx - r, top), pos2(cx + r, top)];
    match kind {
        ToolKind::Ball | ToolKind::Probe => pts.extend(arc(pos2(cx, tip - r), r, 0.0, PI)),
        ToolKind::Bull => {
            let cr = r / 3.0;
            pts.extend(arc(pos2(cx + r - cr, tip - cr), cr, 0.0, PI / 2.0));
            pts.extend(arc(pos2(cx - r + cr, tip - cr), cr, PI / 2.0, PI));
        }
        ToolKind::Chamfer => pts.push(pos2(cx, tip)),
        ToolKind::Drill => {
            let h = r / (59.0_f32).to_radians().tan();
            pts.extend([pos2(cx + r, tip - h), pos2(cx, tip), pos2(cx - r, tip - h)]);
        }
        ToolKind::Flat | ToolKind::Auto => pts.extend([pos2(cx + r, tip), pos2(cx - r, tip)]),
    }
    pts
}
