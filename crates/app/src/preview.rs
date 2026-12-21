//! Toolpath preview: runs the program through the interpreter and draws the
//! path with an orbiting orthographic camera.

use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use gcode::{Axes, Op};
use machine::planner::op_to_moves;

#[derive(Debug, Clone, Copy)]
pub struct PathSeg {
    pub a: [f64; 3],
    pub b: [f64; 3],
    pub rapid: bool,
    pub line: usize,
}

#[derive(Default)]
pub struct Toolpath {
    pub segs: Vec<PathSeg>,
    pub min: [f64; 3],
    pub max: [f64; 3],
    pub error: Option<String>,
    pub feed_length: f64,
    pub rapid_length: f64,
    /// The program's operations, with each one's tool, work offset and estimated time.
    pub ops: Vec<machine::runfrom::ProgramOp>,
    /// Tool changes the rack makes by itself, the ones made part by hand and part by the rack (line,
    /// tool, what is done how), and the ones left to do by hand (line, tool, why).
    pub rack_changes: usize,
    pub mixed_changes: Vec<(usize, u32, String)>,
    pub hand_changes: Vec<(usize, u32, String)>,
    /// The tool the rack puts away at the program's M2/M30 (line, tool).
    pub put_away: Option<(usize, u32)>,
    /// The tools the program's tool changes ask for, in first-use order (no T0).
    pub tools: Vec<u32>,
}

/// The rack's moves of a change (`drop` put away, `pick` fetched) from `pos` (machine), drawn in work
/// coordinates, ending back over where it started, still up.
fn rack_moves(r: &machine::runfrom::RackSetup, drop: Option<u32>, pick: Option<u32>, pos: Axes, work: &dyn Fn(&Axes) -> [f64; 3], line: usize, out: &mut Vec<PathSeg>) {
    if drop.is_none() && pick.is_none() {
        return;
    }
    let start = [pos[0], pos[1], pos[2]];
    let mut from = start;
    for m in machine::atc::plan(&r.settings, drop, pick, start, r.travel_feed) {
        let (mut a, mut b) = (pos, pos);
        a[..3].copy_from_slice(&from);
        b[..3].copy_from_slice(&m.to);
        out.push(PathSeg { a: work(&a), b: work(&b), rapid: false, line });
        from = m.to;
    }
    let mut a = pos;
    a[..3].copy_from_slice(&from);
    let mut b = pos;
    b[2] = from[2];
    out.push(PathSeg { a: work(&a), b: work(&b), rapid: false, line });
}

/// What the controller knows that changes how a program runs: tools,
/// offsets, macros and where the machine is. Without it G43 H and G41 D stop
/// the preview, and G53 moves are drawn in the wrong place.
pub use machine::runfrom::Setup;

/// Lines the preview reads at most, so a program that loops forever (a big
/// M98 L count) can't keep its thread busy for good.
const MAX_STEPS: usize = 5_000_000;

impl Toolpath {
    /// Build on a thread of its own; the result comes on the receiver.
    pub fn build_in_background(
        text: std::sync::Arc<String>,
        setup: Setup,
        config: machine::MachineConfig,
        ctx: egui::Context,
    ) -> std::sync::mpsc::Receiver<Toolpath> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("preview".into())
            .spawn(move || {
                let mut path = Toolpath::build(&text, &setup);
                path.ops = machine::runfrom::index(&text, &setup, &config).0;
                let _ = tx.send(path);
                ctx.request_repaint();
            })
            .expect("spawn preview thread");
        rx
    }

    /// The path in work coordinates (the active offsets at each move), as
    /// the controller would run it from `setup`.
    pub fn build(text: &str, setup: &Setup) -> Self {
        let mut interp = setup.interpreter(text);
        let mut path = Toolpath {
            min: [f64::MAX; 3],
            max: [f64::MIN; 3],
            ..Default::default()
        };
        let mut pos: Axes = interp.position;
        let mut steps = 0usize;
        // the rack's moves, drawn but kept out of the path's extent (the rack is far from the part)
        let mut rack = setup.rack.clone();
        let mut rack_segs: Vec<PathSeg> = Vec::new();
        loop {
            let step = match interp.next_step() {
                Ok(Some(s)) => s,
                Ok(None) => break,
                Err(e) => {
                    path.error = Some(e.to_string());
                    break;
                }
            };
            steps += 1;
            if steps > MAX_STEPS {
                path.error = Some("program too long to preview, or it loops forever".into());
                break;
            }
            // Work coordinates of the offsets in force after this line.
            let (off, rot) = (interp.program_offset(), interp.rotation());
            let work = |p: &Axes| {
                let w = gcode::interp::work_of(&off, rot, p);
                [w[0], w[1], w[2]]
            };
            for op in &step.ops {
                if let Op::Probe { to, .. } = op {
                    interp.probe_result(*to);
                }
                // at the program's own M2/M30 the rack puts the tool away (with that setting on)
                if let (Op::ProgramEnd, Some(r), true) = (op, rack.as_mut(), interp.ended_by_m2_m30()) {
                    if let Some(t) = machine::atc::put_away_at_end(&r.settings, &r.state, r.loaded) {
                        rack_moves(r, Some(t), None, pos, &work, step.line, &mut rack_segs);
                        path.put_away = Some((step.line, t));
                        machine::atc::Decision::Auto { drop: Some(t), pick: None }.follow(&mut r.state, &mut r.loaded, 0);
                    }
                }
                if let Op::ToolChange { tool } = op {
                    if *tool != 0 && !path.tools.contains(tool) {
                        path.tools.push(*tool);
                    }
                }
                if let (Op::ToolChange { tool }, Some(r)) = (op, rack.as_mut()) {
                    // follow the change as the controller would decide it, from what it knows now
                    use machine::atc::{decide, Decision};
                    if *tool != 0 && *tool == r.loaded {
                        continue;
                    }
                    let d = decide(&r.settings, &r.state, r.loaded, *tool);
                    if let Decision::Refuse(why) = &d {
                        path.error = Some(format!("line {}: tool change to T{tool}: {why}", step.line + 1));
                        break;
                    }
                    // the rack's part of the change (a hand part is at the change position, not drawn)
                    let (drop, pick) = d.rack_part();
                    rack_moves(r, drop, pick, pos, &work, step.line, &mut rack_segs);
                    match &d {
                        Decision::Auto { .. } => path.rack_changes += 1,
                        Decision::HandOut { .. } | Decision::HandIn { .. } => path.mixed_changes.push((step.line, *tool, d.mixed_text().unwrap_or_default())),
                        Decision::Manual(why) => path.hand_changes.push((step.line, *tool, why.clone().unwrap_or_default())),
                        Decision::Refuse(_) => {}
                    }
                    d.follow(&mut r.state, &mut r.loaded, *tool);
                }
                let rapid = matches!(op, Op::Rapid { .. });
                let moves = match op {
                    Op::Probe { to, .. } => vec![machine::planner::Move {
                        to: *to,
                        speed: 1.0,
                        rapid: false,
                        line: step.line,
                        continues: false,
                    }],
                    _ => op_to_moves(op, &pos, step.line, 0.01),
                };
                for m in moves {
                    let a = work(&pos);
                    let b = work(&m.to);
                    let len =
                        ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2) + (b[2] - a[2]).powi(2))
                            .sqrt();
                    if rapid {
                        path.rapid_length += len;
                    } else {
                        path.feed_length += len;
                    }
                    path.segs.push(PathSeg {
                        a,
                        b,
                        rapid,
                        line: step.line,
                    });
                    pos = m.to;
                }
            }
            if path.segs.len() > 2_000_000 {
                path.error = Some("program too large to preview".into());
                break;
            }
        }
        for s in &path.segs {
            for p in [s.a, s.b] {
                for i in 0..3 {
                    path.min[i] = path.min[i].min(p[i]);
                    path.max[i] = path.max[i].max(p[i]);
                }
            }
        }
        if path.segs.is_empty() {
            path.min = [0.0; 3];
            path.max = [0.0; 3];
        }
        path.segs.extend(rack_segs);
        path
    }
}

pub struct Camera {
    yaw: f32,
    pitch: f32,
    zoom: f32,
    pan: Vec2,
    center: [f32; 3],
    fit_pending: bool,
    /// The path as last drawn into a texture, and what for.
    raster: Option<(MeshKey, egui::TextureHandle)>,
}

impl Default for Camera {
    fn default() -> Self {
        Camera {
            yaw: -0.6,
            pitch: 0.9,
            zoom: 4.0,
            pan: Vec2::ZERO,
            center: [0.0; 3],
            fit_pending: true,
            raster: None,
        }
    }
}

impl Camera {
    pub fn top(&mut self) {
        self.yaw = 0.0;
        self.pitch = 0.0;
        self.fit_pending = true;
    }

    pub fn front(&mut self) {
        self.yaw = 0.0;
        self.pitch = std::f32::consts::FRAC_PI_2;
        self.fit_pending = true;
    }

    pub fn iso(&mut self) {
        self.yaw = -0.6;
        self.pitch = 0.9;
        self.fit_pending = true;
    }

    pub fn fit(&mut self) {
        self.fit_pending = true;
    }

    /// World (X right, Y away, Z up) to view space: x right, y down on screen, depth.
    fn view(&self, p: [f64; 3]) -> [f32; 3] {
        let x = p[0] as f32 - self.center[0];
        let y = p[1] as f32 - self.center[1];
        let z = p[2] as f32 - self.center[2];
        let (sy, cy) = self.yaw.sin_cos();
        let x1 = x * cy - y * sy;
        let y1 = x * sy + y * cy;
        let (sp, cp) = self.pitch.sin_cos();
        // Pitch 0 looks straight down (top view); pitch pi/2 looks from the front.
        let up = y1 * cp + z * sp;
        let depth = -y1 * sp + z * cp;
        [x1, -up, depth]
    }

    fn project(&self, rect: Rect, p: [f64; 3]) -> Pos2 {
        let v = self.view(p);
        rect.center() + self.pan + Vec2::new(v[0], v[1]) * self.zoom
    }

    /// `project` for many points: the sines and cosines worked out once.
    fn projector(&self, rect: Rect) -> impl Fn([f64; 3]) -> Pos2 {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        let (c, zoom, origin) = (self.center, self.zoom, rect.center() + self.pan);
        move |p| {
            let x = p[0] as f32 - c[0];
            let y = p[1] as f32 - c[1];
            let z = p[2] as f32 - c[2];
            let x1 = x * cy - y * sy;
            let y1 = x * sy + y * cy;
            let up = y1 * cp + z * sp;
            origin + Vec2::new(x1, -up) * zoom
        }
    }
}

pub struct Colors {
    pub feed: Color32,
    pub rapid: Color32,
    pub active: Color32,
    pub tool: Color32,
    pub envelope: Color32,
    pub background: Color32,
}

/// Points of a drawn path closer together than this are merged.
const MIN_PIXELS: f32 = 1.5;

/// What the cached path mesh was drawn for.
#[derive(Clone, Copy, PartialEq)]
struct MeshKey {
    path: (usize, usize),
    view: [f32; 8],
    rect: Rect,
    pixels_per_point: f32,
    colors: [Color32; 2],
}

/// The path drawn into an image of `rect` at `pixels_per_point`, cuts over rapids. Moves that join up become
/// one polyline, leaving out points within `MIN_PIXELS` of the last one kept.
///
/// An image rather than a mesh: the window repaints 30 times a second while a program runs, and egui sends
/// every mesh to the graphics driver again on every frame. A 47 000-line program (edc-1.nc, 100 000 moves)
/// made a 219 000-vertex mesh, 7.3 MB sent 30 times a second for the whole run; the Intel OpenGL driver on
/// the mill PC crashed twice in one day doing that. The image goes to the driver once, when the view or the
/// path changes, and each frame after that draws one textured rectangle.
fn path_image(cam: &Camera, rect: Rect, path: &Toolpath, colors: &Colors, pixels_per_point: f32) -> egui::ColorImage {
    let w = (rect.width() * pixels_per_point).round().max(1.0) as usize;
    let h = (rect.height() * pixels_per_point).round().max(1.0) as usize;
    let project = cam.projector(rect);
    let visible = rect.expand(50.0);
    // to the image's pixels
    let px = |p: Pos2| [(p.x - rect.min.x) * pixels_per_point, (p.y - rect.min.y) * pixels_per_point];
    let mut layers = [Coverage::new(w, h), Coverage::new(w, h)];
    for (layer, rapid) in layers.iter_mut().zip([true, false]) {
        let half = if rapid { 0.4 } else { 0.65 } * pixels_per_point;
        let dash = rapid.then_some(4.0 * pixels_per_point);
        // how far along the polyline, for the dashes
        let mut along = 0.0;
        let mut last: Option<Pos2> = None;
        for s in path.segs.iter().filter(|s| s.rapid == rapid) {
            let a = project(s.a);
            let b = project(s.b);
            if !visible.contains(a) && !visible.contains(b) {
                last = None;
                continue;
            }
            let from = match last {
                Some(l) if l.distance(a) <= MIN_PIXELS => l,
                _ => {
                    along = 0.0;
                    a
                }
            };
            last = Some(from);
            if from.distance(b) > MIN_PIXELS {
                along = layer.segment(px(from), px(b), half, dash, along);
                last = Some(b);
            }
        }
    }
    let [rapids, feeds] = layers;
    let (fc, rc) = (colors.feed, colors.rapid);
    let pixels = rapids
        .cov
        .iter()
        .zip(&feeds.cov)
        .map(|(&r, &f)| {
            if r == 0 && f == 0 {
                return Color32::TRANSPARENT;
            }
            // premultiplied: the cut over the rapid
            let (f, r) = (f as u32, r as u32 * (255 - f as u32) / 255);
            let mix = |a: u8, b: u8| ((a as u32 * f + b as u32 * r) / 255) as u8;
            Color32::from_rgba_premultiplied(mix(fc.r(), rc.r()), mix(fc.g(), rc.g()), mix(fc.b(), rc.b()), (f + r).min(255) as u8)
        })
        .collect();
    egui::ColorImage { size: [w, h], pixels, source_size: Vec2::new(w as f32, h as f32) }
}

/// One colour's anti-aliased lines: how much of each pixel they cover (0-255). Where lines cross or join,
/// the most any of them covers, so joins don't come out darker.
struct Coverage {
    w: usize,
    h: usize,
    cov: Vec<u8>,
}

impl Coverage {
    fn new(w: usize, h: usize) -> Self {
        Coverage { w, h, cov: vec![0; w * h] }
    }

    /// A line `half` pixels either side of a to b (pixel coordinates, pixel centres at .5), dashed `dash` on
    /// and `dash` off if given, starting `along` into the dash pattern. Returns where the pattern is at b.
    fn segment(&mut self, a: [f32; 2], b: [f32; 2], half: f32, dash: Option<f32>, along: f32) -> f32 {
        let d = [b[0] - a[0], b[1] - a[1]];
        let len = (d[0] * d[0] + d[1] * d[1]).sqrt();
        if len < 1e-6 {
            return along;
        }
        // Step along the longer axis, a column (or row) of pixels at a time; down each, the distance from
        // the line changes by the same amount from one pixel to the next.
        let (major, minor) = if d[0].abs() >= d[1].abs() { (0, 1) } else { (1, 0) };
        let slope = d[minor] / d[major];
        let reach = (half + 0.5) * (1.0 + slope * slope).sqrt();
        // distance from the line per pixel across it, and the cross product's scale
        let across = (d[major] / len).abs();
        let limit = [self.w as i64, self.h as i64];
        let (lo, hi) = (a[major].min(b[major]), a[major].max(b[major]));
        let (lo, hi) = (((lo - 0.5).ceil() as i64).max(0), ((hi - 0.5).floor() as i64).min(limit[major] - 1));
        for i in lo..=hi {
            let c = i as f32 + 0.5;
            let t = (c - a[major]) / d[major];
            if let Some(dash) = dash {
                if (along + t * len).rem_euclid(2.0 * dash) >= dash {
                    continue;
                }
            }
            // the line's centre in this column
            let m = a[minor] + t * d[minor];
            let (jlo, jhi) = (((m - reach).ceil() as i64).max(0), ((m + reach).floor() as i64).min(limit[minor] - 1));
            for j in jlo..=jhi {
                let cover = half + 0.5 - (j as f32 + 0.5 - m).abs() * across;
                if cover <= 0.0 {
                    continue;
                }
                let (x, y) = if major == 0 { (i as usize, j as usize) } else { (j as usize, i as usize) };
                let v = &mut self.cov[y * self.w + x];
                *v = (*v).max((cover.min(1.0) * 255.0) as u8);
            }
        }
        along + len
    }
}

pub fn draw(
    ui: &mut egui::Ui,
    cam: &mut Camera,
    path: &Toolpath,
    tool: Axes,
    active_line: Option<usize>,
    envelope: Option<([f64; 3], [f64; 3])>,
    colors: &Colors,
) {
    let (response, painter) = ui.allocate_painter(ui.available_size(), Sense::click_and_drag());
    let rect = response.rect;
    painter.rect_filled(rect, 8.0, colors.background);

    if cam.fit_pending {
        let (min, max) = if path.segs.is_empty() {
            envelope.unwrap_or(([-50.0; 3], [50.0; 3]))
        } else {
            (path.min, path.max)
        };
        cam.center = std::array::from_fn(|i| ((min[i] + max[i]) / 2.0) as f32);
        cam.pan = Vec2::ZERO;
        // Fit the projected bounding box corners.
        let mut lo = Vec2::splat(f32::MAX);
        let mut hi = Vec2::splat(f32::MIN);
        for k in 0..8 {
            let p = [
                if k & 1 == 0 { min[0] } else { max[0] },
                if k & 2 == 0 { min[1] } else { max[1] },
                if k & 4 == 0 { min[2] } else { max[2] },
            ];
            let v = cam.view(p);
            lo = lo.min(Vec2::new(v[0], v[1]));
            hi = hi.max(Vec2::new(v[0], v[1]));
        }
        let size = (hi - lo).max(Vec2::splat(1.0));
        cam.zoom = ((rect.width() - 60.0) / size.x)
            .min((rect.height() - 60.0) / size.y)
            .clamp(0.01, 500.0);
        cam.fit_pending = false;
    }

    if response.dragged_by(egui::PointerButton::Primary) {
        let d = response.drag_delta();
        cam.yaw -= d.x * 0.008;
        cam.pitch = (cam.pitch - d.y * 0.008).clamp(0.0, std::f32::consts::PI);
    }
    if response.dragged_by(egui::PointerButton::Secondary)
        || response.dragged_by(egui::PointerButton::Middle)
    {
        cam.pan += response.drag_delta();
    }
    if response.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll != 0.0 {
            let factor = (scroll * 0.002).exp();
            if let Some(mouse) = response.hover_pos() {
                let anchor = mouse - rect.center() - cam.pan;
                cam.pan -= anchor * (factor - 1.0);
            }
            cam.zoom = (cam.zoom * factor).clamp(0.01, 1000.0);
        }
    }
    if response.double_clicked() {
        cam.fit();
    }

    let painter = painter.with_clip_rect(rect);

    // Machine envelope.
    if let Some((min, max)) = envelope {
        let corners: Vec<[f64; 3]> = (0..8)
            .map(|k| {
                [
                    if k & 1 == 0 { min[0] } else { max[0] },
                    if k & 2 == 0 { min[1] } else { max[1] },
                    if k & 4 == 0 { min[2] } else { max[2] },
                ]
            })
            .collect();
        for (a, b) in [
            (0, 1),
            (1, 3),
            (3, 2),
            (2, 0),
            (4, 5),
            (5, 7),
            (7, 6),
            (6, 4),
            (0, 4),
            (1, 5),
            (2, 6),
            (3, 7),
        ] {
            painter.line_segment(
                [cam.project(rect, corners[a]), cam.project(rect, corners[b])],
                Stroke::new(1.0_f32, colors.envelope),
            );
        }
    }

    // Work origin axes.
    let o = cam.project(rect, [0.0; 3]);
    let axis_len = 20.0 / cam.zoom as f64;
    for (i, c) in [
        Color32::from_rgb(230, 80, 80),
        Color32::from_rgb(90, 200, 110),
        Color32::from_rgb(90, 140, 240),
    ]
    .into_iter()
    .enumerate()
    {
        let mut p = [0.0; 3];
        p[i] = axis_len.max(5.0);
        painter.line_segment([o, cam.project(rect, p)], Stroke::new(2.0_f32, c));
    }

    // The path, as an image drawn once and kept until the view or the path changes (see `path_image`):
    // only this one rectangle goes to the graphics driver each frame.
    let key = MeshKey {
        path: (path.segs.as_ptr() as usize, path.segs.len()),
        view: [cam.yaw, cam.pitch, cam.zoom, cam.pan.x, cam.pan.y, cam.center[0], cam.center[1], cam.center[2]],
        rect,
        pixels_per_point: ui.ctx().pixels_per_point(),
        colors: [colors.feed, colors.rapid],
    };
    if cam.raster.as_ref().is_none_or(|(k, _)| *k != key) {
        let image = path_image(cam, rect, path, colors, key.pixels_per_point);
        match &mut cam.raster {
            Some((k, texture)) => {
                texture.set(image, egui::TextureOptions::LINEAR);
                *k = key;
            }
            None => cam.raster = Some((key, ui.ctx().load_texture("toolpath", image, egui::TextureOptions::LINEAR))),
        }
    }
    if let Some((_, texture)) = &cam.raster {
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        painter.image(texture.id(), rect, uv, Color32::WHITE);
    }
    // The line running now, on top.
    if let Some(active) = active_line {
        for s in path.segs.iter().filter(|s| s.line == active) {
            painter.line_segment([cam.project(rect, s.a), cam.project(rect, s.b)], Stroke::new(2.5_f32, colors.active));
        }
    }

    // Tool marker: a short vertical cone at the tool tip.
    let tip = cam.project(rect, [tool[0], tool[1], tool[2]]);
    let top = cam.project(
        rect,
        [tool[0], tool[1], tool[2] + 12.0 / cam.zoom.max(0.05) as f64],
    );
    painter.line_segment([tip, top], Stroke::new(3.0_f32, colors.tool));
    painter.circle_filled(tip, 4.5, colors.tool);

    if let Some(err) = &path.error {
        painter.text(
            rect.left_bottom() + Vec2::new(12.0, -12.0),
            egui::Align2::LEFT_BOTTOM,
            err,
            egui::FontId::proportional(14.0),
            Color32::from_rgb(240, 110, 90),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rack_setup() -> Setup {
        use machine::runfrom::RackSetup;
        use machine::{AtcSettings, AtcState, Pocket, PocketKind};
        let pocket = |tool, x: f64| Pocket { tool, x, y: 500.0, seat_z: -80.0, kind: PocketKind::Tool, guessed: false };
        Setup {
            rack: Some(RackSetup {
                settings: AtcSettings { enabled: true, pockets: vec![pocket(1, 100.0), pocket(2, 140.0)], approach_dy: -45.0, ..Default::default() },
                state: AtcState { in_pocket: [1, 2].into(), spindle_empty: true, ..Default::default() },
                loaded: 0,
                travel_feed: 3000.0,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_preview_follows_the_tool_rack_through_a_program() {
        let setup = rack_setup();
        let path = Toolpath::build("G53 G0 X10 Y300 Z-20\nT1 M6\nG53 G1 X20 F500\nT2 M6\nG53 G1 X30\nT7 M6\nG53 G1 X40\nT1 M6\nM30", &setup);
        assert_eq!(path.error, None);
        // T1 out, T1 away + T2 out; then T2 into the rack and T7 in by hand (no pocket), then T7 out by
        // hand and T1 from the rack
        assert_eq!(path.rack_changes, 2);
        assert_eq!(path.mixed_changes.iter().map(|h| (h.0, h.1)).collect::<Vec<_>>(), [(5, 7), (7, 1)]);
        assert_eq!(path.mixed_changes[0].2, "T2 into the rack, then T7 in by hand");
        assert!(path.hand_changes.is_empty());
        // the rack's moves are drawn: down to 3 mm below pocket 1's seat (-83) and pocket 2's
        let at = |x: f64, z: f64| path.segs.iter().any(|s| (s.b[0] - x).abs() < 1e-6 && (s.b[2] - z).abs() < 1e-6);
        assert!(at(100.0, -83.0) && at(140.0, -83.0));
        // ... but the extent stays the part's: X 10 to 40, not the rack at X 140, Y 500
        assert!(path.max[0] <= 40.0 + 1e-9 && path.max[1] <= 300.0 + 1e-9, "{:?}", path.max);
    }

    #[test]
    fn the_preview_puts_the_tool_away_at_the_end() {
        let mut setup = rack_setup();
        let text = "G53 G0 X10 Y300 Z-20\nT2 M6\nG53 G1 X20 F500\nM30";
        let path = Toolpath::build(text, &setup);
        assert_eq!(path.error, None);
        assert_eq!((path.rack_changes, path.put_away), (1, Some((3, 2))));
        // the release over pocket 2 is drawn: down to the release bottom, reverse
        let l = setup.rack.as_ref().unwrap().settings.levels(&setup.rack.as_ref().unwrap().settings.pockets[1]);
        assert!(path.segs.iter().any(|s| (s.b[0] - 140.0).abs() < 1e-6 && (s.b[2] - l.release_bottom).abs() < 1e-6 && s.line == 3));
        // with the setting off, or no M30: none
        setup.rack.as_mut().unwrap().settings.put_away_at_end = false;
        assert_eq!(Toolpath::build(text, &setup).put_away, None);
        setup.rack.as_mut().unwrap().settings.put_away_at_end = true;
        assert_eq!(Toolpath::build("T2 M6\nG53 G1 X20 F500", &setup).put_away, None);
    }

    #[test]
    fn the_preview_lists_the_programs_tools_in_first_use_order() {
        let text = "T2 M6\nG0 X1\nT7 M6\nT2 M6\nM6 T0\nM30";
        assert_eq!(Toolpath::build(text, &rack_setup()).tools, [2, 7]);
        assert_eq!(Toolpath::build(text, &Setup::default()).tools, [2, 7]);
    }

    #[test]
    fn the_preview_stops_at_a_change_the_rack_must_refuse() {
        let mut setup = rack_setup();
        let r = setup.rack.as_mut().unwrap();
        // T1 is said to be both in the spindle and in its pocket
        r.loaded = 1;
        r.state.spindle_empty = false;
        let path = Toolpath::build("T2 M6\nM30", &setup);
        assert!(path.error.unwrap().contains("line 1: tool change to T2: T1 is in the spindle but its pocket is marked full"));
    }

    /// A 3D-finishing-like path: a dense raster of tiny feed moves.
    fn dense_path(n: usize) -> Toolpath {
        let mut segs = Vec::with_capacity(n);
        let mut p = [0.0, 0.0, 0.0];
        for i in 0..n {
            let row = (i / 2000) as f64;
            let x = (i % 2000) as f64 * 0.05;
            let x = if (i / 2000) % 2 == 0 { x } else { 100.0 - x };
            let q = [x, row * 0.2, (x * 0.1).sin() - 2.0];
            segs.push(PathSeg { a: p, b: q, rapid: i % 2000 == 0, line: i });
            p = q;
        }
        Toolpath { segs, min: [0.0, 0.0, -3.0], max: [100.0, n as f64 / 2000.0 * 0.2, 0.0], ..Default::default() }
    }

    /// What one steady frame sends to the graphics driver.
    struct FrameCost {
        time: std::time::Duration,
        vertices: usize,
        indices: usize,
        /// Texture bytes uploaded on a steady frame (the view not changing).
        texture_bytes: usize,
    }

    fn texture_bytes(out: &egui::FullOutput) -> usize {
        out.textures_delta.set.iter().map(|(_, d)| d.image.width() * d.image.height() * 4).sum()
    }

    fn frame_cost(path: &Toolpath) -> FrameCost {
        let ctx = egui::Context::default();
        let mut cam = Camera::default();
        let colors = Colors {
            feed: Color32::WHITE,
            rapid: Color32::GRAY,
            active: Color32::YELLOW,
            tool: Color32::RED,
            envelope: Color32::DARK_GRAY,
            background: Color32::BLACK,
        };
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 800.0))),
            ..Default::default()
        };
        let frame = |cam: &mut Camera| {
            let out = ctx.run(input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| draw(ui, cam, path, [0.0; 6], Some(500), None, &colors));
            });
            let bytes = texture_bytes(&out);
            (ctx.tessellate(out.shapes, out.pixels_per_point), bytes)
        };
        let start = std::time::Instant::now();
        let (_, first) = frame(&mut cam);
        eprintln!("first frame (draws the path's image): {:?}, {first} texture bytes", start.elapsed());
        let mut cost = FrameCost { time: std::time::Duration::MAX, vertices: 0, indices: 0, texture_bytes: 0 };
        for _ in 0..5 {
            let start = std::time::Instant::now();
            let (meshes, bytes) = frame(&mut cam);
            cost.time = cost.time.min(start.elapsed());
            cost.texture_bytes = cost.texture_bytes.max(bytes);
            (cost.vertices, cost.indices) = meshes
                .iter()
                .map(|m| match &m.primitive {
                    egui::epaint::Primitive::Mesh(m) => (m.vertices.len(), m.indices.len()),
                    _ => (0, 0),
                })
                .fold((0, 0), |(v, i), (a, b)| (v + a, i + b));
        }
        cost
    }

    /// Drawing a big program must not stall the window, nor send the path to the graphics driver again on
    /// every frame (it repaints at 30 Hz while a program runs). Release build: 315 ms a frame and 8M
    /// vertices when every move was its own shape; then about 15 ms and up to 2M vertices (40 MB a frame)
    /// with a cached mesh; now a few hundred vertices and nothing uploaded on a frame where the view stays.
    #[test]
    fn big_programs_draw_quickly() {
        let path = dense_path(1_000_000);
        let cost = frame_cost(&path);
        eprintln!("1M moves: {:?}, {} vertices, {} texture bytes a frame", cost.time, cost.vertices, cost.texture_bytes);
        assert!(cost.vertices < 2_000, "{} vertices", cost.vertices);
        assert_eq!(cost.texture_bytes, 0, "the path's image is uploaded again on a frame where nothing changed");
    }

    /// The image has the path in it, in the feed colour, where the camera puts it.
    #[test]
    fn path_image_draws_the_path() {
        let path = dense_path(4_000);
        let mut cam = Camera::default();
        cam.top();
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(300.0, 200.0));
        let colors = Colors {
            feed: Color32::from_rgb(0, 200, 255),
            rapid: Color32::GRAY,
            active: Color32::YELLOW,
            tool: Color32::RED,
            envelope: Color32::DARK_GRAY,
            background: Color32::BLACK,
        };
        // fit the path to the rect, as the first draw would
        cam.center = [50.0, 0.2, -1.5];
        cam.zoom = 2.5;
        let image = path_image(&cam, rect, &path, &colors, 2.0);
        assert_eq!(image.size, [600, 400]);
        let lit = image.pixels.iter().filter(|p| p.a() > 128).count();
        let feed = image.pixels.iter().filter(|p| p.a() == 255 && p.b() == 255 && p.r() == 0).count();
        assert!(lit > 1_000, "{lit} pixels drawn");
        assert!(feed > 500, "{feed} pixels in the feed colour");
        // the middle of the path (x = 50 mm, the camera's centre) is drawn near the middle of the image
        let row = |y: usize| (0..600).filter(|&x| image.pixels[y * 600 + x].a() > 128).count();
        assert!((195..205).any(|y| row(y) > 100), "nothing drawn across the middle");
    }

    /// What a real program costs to draw: `RCNC_PREVIEW_NC=edc-1.nc cargo test --release -p cnc-app
    /// measure_program -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn measure_program() {
        let Ok(file) = std::env::var("RCNC_PREVIEW_NC") else { return };
        let text = std::fs::read_to_string(&file).unwrap();
        let mut setup = Setup::default();
        for (n, t) in machine::controller::header_tools(&text) {
            setup.tools.insert(n, t);
        }
        let start = std::time::Instant::now();
        let path = Toolpath::build(&text, &setup);
        eprintln!("{file}: {} lines, {} segments, built in {:?}, error {:?}", text.lines().count(), path.segs.len(), start.elapsed(), path.error);
        let cost = frame_cost(&path);
        eprintln!("steady frame {:?}: {} vertices, {} indices, {} texture bytes", cost.time, cost.vertices, cost.indices, cost.texture_bytes);
        // and a look at it: RCNC_PREVIEW_PNG=out.png
        if let Ok(png) = std::env::var("RCNC_PREVIEW_PNG") {
            let mut cam = Camera::default();
            let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 800.0));
            cam.center = std::array::from_fn(|i| ((path.min[i] + path.max[i]) / 2.0) as f32);
            cam.zoom = 2.5;
            let colors = Colors {
                feed: Color32::from_rgb(0x4f, 0x9c, 0xf9),
                rapid: Color32::from_rgb(0x6b, 0x72, 0x80),
                active: Color32::YELLOW,
                tool: Color32::RED,
                envelope: Color32::DARK_GRAY,
                background: Color32::BLACK,
            };
            let image = path_image(&cam, rect, &path, &colors, 1.25);
            let rgba: Vec<u8> = image.pixels.iter().flat_map(|p| {
                // over the preview's dark background
                let k = 255 - p.a() as u32;
                [p.r() as u32 + 0x1a * k / 255, p.g() as u32 + 0x1d * k / 255, p.b() as u32 + 0x23 * k / 255, 255].map(|v| v as u8)
            }).collect();
            image::RgbaImage::from_raw(image.size[0] as u32, image.size[1] as u32, rgba).unwrap().save(&png).unwrap();
        }
    }
}
