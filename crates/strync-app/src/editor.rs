//! The waveform with draggable bar markers and the note lane underneath.

use crate::project::{Project, UNCERTAIN};
use eframe::egui::{self, Align2, Color32, CursorIcon, FontId, Key, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use strync_core::audio::Audio;
use strync_core::timeline::SyncMap;

const BACK: Color32 = Color32::from_rgb(24, 26, 31);
const LANE: Color32 = Color32::from_rgb(30, 33, 39);
const WAVE: Color32 = Color32::from_rgb(86, 128, 160);
const TEXT: Color32 = Color32::from_rgb(205, 210, 218);
const DIM: Color32 = Color32::from_rgb(130, 136, 148);
const BEAT: Color32 = Color32::from_rgb(96, 104, 118);
const AUTO: Color32 = Color32::from_rgb(120, 200, 150);
const LOCKED: Color32 = Color32::from_rgb(245, 190, 90);
const WARN: Color32 = Color32::from_rgb(215, 95, 80);
const PLAYHEAD: Color32 = Color32::WHITE;

/// Loudness outline of the recording at several resolutions.
pub struct Peaks {
    rate: f64,
    levels: Vec<Vec<(f32, f32)>>,
}

const BLOCK: usize = 64;

impl Peaks {
    pub fn new(a: &Audio) -> Self {
        let first: Vec<(f32, f32)> = a
            .stereo
            .chunks(BLOCK * 2)
            .map(|c| c.iter().fold((0.0, 0.0), |m: (f32, f32), x| (m.0.min(*x), m.1.max(*x))))
            .collect();
        let mut levels = vec![first];
        while levels.last().unwrap().len() > 1024 {
            let next = levels.last().unwrap().chunks(4).map(|c| c.iter().fold((0.0, 0.0), |m: (f32, f32), x| (m.0.min(x.0), m.1.max(x.1)))).collect();
            levels.push(next);
        }
        Peaks { rate: a.rate as f64, levels }
    }

    fn range(&self, t0: f64, t1: f64) -> (f32, f32) {
        let (a, b) = (t0 * self.rate / BLOCK as f64, t1 * self.rate / BLOCK as f64);
        let mut scale = 1.0;
        let mut level = 0;
        while level + 1 < self.levels.len() && (b - a) / scale > 8.0 {
            level += 1;
            scale *= 4.0;
        }
        let l = &self.levels[level];
        let lo = (a / scale).floor().max(0.0) as usize;
        let hi = ((b / scale).ceil().max(0.0) as usize).min(l.len());
        l.get(lo..hi).unwrap_or(&[]).iter().fold((0.0, 0.0), |m, x| (m.0.min(x.0), m.1.max(x.1)))
    }
}

pub struct Editor {
    /// Seconds at the left edge, and seconds per point of screen width.
    pub left: f64,
    pub scale: f64,
    pub selected: Option<usize>,
    pub follow: bool,
    /// Track shown in the note lane and heard as notes; `None` is all of them.
    pub track: Option<usize>,
    pub loop_range: Option<(f64, f64)>,
    dragging: Option<usize>,
    loop_start: Option<f64>,
    width: f64,
}

/// What the user did that the surrounding app has to act on.
#[derive(Default)]
pub struct Actions {
    pub seek: Option<f64>,
    pub loop_changed: bool,
}

impl Editor {
    pub fn new(p: &Project) -> Self {
        let first = p.points().first().map_or(0.0, |x| x.time);
        Editor {
            left: first - 1.0,
            scale: 12.0 / 1000.0,
            selected: None,
            follow: true,
            track: busiest_track(p),
            loop_range: None,
            dragging: None,
            loop_start: None,
            width: 1000.0,
        }
    }

    pub fn centre_on(&mut self, t: f64) {
        self.left = t - self.width * self.scale * 0.3;
    }

    pub fn show(&mut self, ui: &mut Ui, p: &mut Project, peaks: &Peaks, playhead: f64, playing: bool) -> Actions {
        let mut act = Actions::default();
        let full = ui.available_rect_before_wrap();
        let overview = Rect::from_min_max(Pos2::new(full.left(), full.bottom() - 34.0), full.max);
        let main = Rect::from_min_max(full.min, Pos2::new(full.right(), overview.top() - 6.0));
        let ruler = Rect::from_min_size(main.min, Vec2::new(main.width(), 30.0));
        let lanes = Rect::from_min_max(Pos2::new(main.left(), ruler.bottom()), main.max);
        let split = lanes.top() + lanes.height() * 0.55;
        let wave = Rect::from_min_max(lanes.min, Pos2::new(lanes.right(), split));
        let notes = Rect::from_min_max(Pos2::new(lanes.left(), split + 4.0), lanes.max);
        self.width = main.width() as f64;
        let end = p.audio.audio.seconds();

        let resp = ui.interact(main, ui.id().with("timeline"), Sense::click_and_drag());
        self.navigate(ui, &resp, main, end);
        if playing && self.follow && self.dragging.is_none() {
            let x = (playhead - self.left) / (self.width * self.scale);
            if !(0.0..0.85).contains(&x) {
                self.left = playhead - self.width * self.scale * 0.1;
            }
        }
        let (left, scale) = (self.left, self.scale);
        let x_of = |t: f64| main.left() + ((t - left) / scale) as f32;
        let t_of = |x: f32| left + (x - main.left()) as f64 * scale;

        self.edit(ui, &resp, p, ruler, &t_of, &x_of, &mut act);

        let map = p.map();
        let paint = ui.painter_at(main);
        paint.rect_filled(main, 4.0, BACK);
        paint.rect_filled(notes, 0.0, LANE);
        let visible = (t_of(main.left()), t_of(main.right()));
        self.draw_uncertain(&paint, p, &map, lanes, visible, &x_of);
        if let Some((a, b)) = self.loop_range {
            let r = Rect::from_x_y_ranges(x_of(a)..=x_of(b), main.y_range());
            paint.rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(110, 150, 255, 24));
        }
        draw_wave(&paint, peaks, wave, &t_of);
        draw_detected(&paint, p, wave, visible, &x_of);
        draw_grid(&paint, p, &map, lanes, ruler, visible, &x_of, scale);
        self.draw_notes(&paint, p, &map, notes, visible, &x_of);
        self.draw_points(&paint, p, lanes, visible, &x_of);
        paint.vline(x_of(playhead), main.y_range(), Stroke::new(1.5, PLAYHEAD));

        self.overview(ui, p, peaks, overview, &map, playhead, &mut act);
        ui.allocate_rect(full, Sense::hover());
        act
    }

    fn navigate(&mut self, ui: &Ui, resp: &egui::Response, main: Rect, end: f64) {
        if let Some(mouse) = resp.hover_pos() {
            let (scroll, zoom) = ui.input(|i| (i.smooth_scroll_delta(), i.zoom_delta()));
            if zoom != 1.0 {
                // Keep the spot under the mouse in place.
                let at = (mouse.x - main.left()) as f64;
                let t = self.left + at * self.scale;
                self.scale = (self.scale / zoom as f64).clamp(0.0005, (end + 10.0) / self.width);
                self.left = t - at * self.scale;
            }
            let pan = (scroll.x + scroll.y) as f64;
            if pan != 0.0 {
                self.left -= pan * self.scale;
                self.follow = false;
            }
        }
        if resp.dragged_by(egui::PointerButton::Middle) {
            self.left -= resp.drag_delta().x as f64 * self.scale;
            self.follow = false;
        }
        let span = self.width * self.scale;
        self.left = self.left.clamp(-span * 0.5 - 5.0, (end + 5.0 - span * 0.5).max(0.0));
    }

    #[allow(clippy::too_many_arguments)]
    fn edit(
        &mut self,
        ui: &Ui,
        resp: &egui::Response,
        p: &mut Project,
        ruler: Rect,
        t_of: &dyn Fn(f32) -> f64,
        x_of: &dyn Fn(f64) -> f32,
        act: &mut Actions,
    ) {
        if self.selected.is_some_and(|s| s >= p.points().len()) {
            self.selected = None;
        }
        let grab = |p: &Project, pos: Pos2| {
            (0..p.points().len())
                .map(|i| (i, (x_of(p.points()[i].time) - pos.x).abs()))
                .filter(|(_, d)| *d <= 6.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|x| x.0)
        };
        let over_ruler = |pos: Pos2| ruler.contains(pos);
        if let Some(pos) = resp.hover_pos() {
            if self.dragging.is_some() || (!over_ruler(pos) && grab(p, pos).is_some()) {
                ui.set_cursor_icon(CursorIcon::ResizeHorizontal);
            }
        }

        let primary = egui::PointerButton::Primary;
        if resp.drag_started_by(primary) {
            if let Some(origin) = ui.input(|i| i.pointer.press_origin()) {
                if over_ruler(origin) {
                    self.loop_start = Some(t_of(origin.x));
                } else if let Some(i) = grab(p, origin) {
                    p.checkpoint();
                    self.dragging = Some(i);
                    self.selected = Some(i);
                }
            }
        }
        if let (true, Some(pos)) = (resp.dragged_by(primary), resp.interact_pointer_pos()) {
            if let Some(i) = self.dragging {
                let t = t_of(pos.x);
                let free = ui.input(|i| i.modifiers.alt || i.modifiers.shift);
                let t = if free { t } else { p.snap(t, 9.0 * self.scale).unwrap_or(t) };
                if (t - p.points()[i].time).abs() > 1e-6 {
                    p.move_point(i, t);
                }
            } else if let Some(a) = self.loop_start {
                // Loops run over whole bars.
                let (a, b) = (a.min(t_of(pos.x)), a.max(t_of(pos.x)));
                let map = p.map();
                let tl = p.tl();
                let (i, j) = (tl.bar_pos(map.quarter(a)).0, tl.bar_pos(map.quarter(b)).0);
                let stop = tl.bars[j].start + tl.bars[j].quarters;
                let range = (map.time(tl.bars[i].start).max(0.0), map.time(stop));
                if self.loop_range != Some(range) {
                    self.loop_range = Some(range);
                    act.loop_changed = true;
                }
            }
        }
        if resp.drag_stopped() {
            self.dragging = None;
            if self.loop_start.take().is_some() {
                act.seek = self.loop_range.map(|r| r.0);
            }
        }

        if let (true, Some(pos)) = (resp.double_clicked(), resp.interact_pointer_pos()) {
            if !over_ruler(pos) && grab(p, pos).is_none() {
                self.selected = p.add_point(t_of(pos.x));
            }
        } else if let (true, Some(pos)) = (resp.clicked(), resp.interact_pointer_pos()) {
            if over_ruler(pos) && self.loop_range.take().is_some() {
                act.loop_changed = true;
            }
            self.selected = if over_ruler(pos) { None } else { grab(p, pos) };
            if self.selected.is_none() {
                act.seek = Some(t_of(pos.x).max(0.0));
                self.follow = true;
            }
        }
        if let (true, Some(pos)) = (resp.secondary_clicked(), resp.interact_pointer_pos()) {
            if let Some(i) = grab(p, pos) {
                self.selected = Some(i);
                p.set_locked(i, !p.points()[i].locked);
            }
        }

        if ui.ctx().egui_wants_keyboard_input() {
            return;
        }
        if let Some(i) = self.selected {
            let (del, nudge, lock) = ui.input_mut(|s| {
                let left = s.consume_key(egui::Modifiers::NONE, Key::ArrowLeft) as i32;
                let right = s.consume_key(egui::Modifiers::NONE, Key::ArrowRight) as i32;
                (s.key_pressed(Key::Delete) || s.key_pressed(Key::Backspace), right - left, s.key_pressed(Key::L))
            });
            if del {
                p.delete_point(i);
                self.selected = None;
            } else if lock {
                p.set_locked(i, !p.points()[i].locked);
            } else if nudge != 0 {
                p.checkpoint();
                p.move_point(i, p.points()[i].time + nudge as f64 * 0.005);
            }
        }
    }

    fn draw_uncertain(&self, paint: &egui::Painter, p: &Project, map: &SyncMap, lanes: Rect, vis: (f64, f64), x: &dyn Fn(f64) -> f32) {
        for (b, c) in p.tl().bars.iter().zip(p.confidence()) {
            let (a, e) = (map.time(b.start), map.time(b.start + b.quarters));
            if *c < UNCERTAIN && e > vis.0 && a < vis.1 {
                let r = Rect::from_x_y_ranges(x(a)..=x(e), lanes.y_range());
                let alpha = 25.0 + 45.0 * (1.0 - c / UNCERTAIN);
                paint.rect_filled(r, 0.0, WARN.gamma_multiply_u8(alpha as u8));
            }
        }
    }

    fn draw_notes(&self, paint: &egui::Painter, p: &Project, map: &SyncMap, lane: Rect, vis: (f64, f64), x: &dyn Fn(f64) -> f32) {
        let shown = |t: usize| self.track.is_none_or(|s| s == t);
        let events = &p.tl().events;
        let pitched = events.iter().filter(|e| shown(e.track) && !p.source.score.tracks[e.track].drums).map(|e| e.midi);
        let (lo, hi) = pitched.fold((127u8, 0u8), |(a, b), m| (a.min(m), b.max(m)));
        let (lo, hi) = if lo > hi { (35, 60) } else { (lo, hi.max(lo + 11)) };
        let row = lane.shrink2(Vec2::new(0.0, 8.0)).height() / (hi - lo + 1) as f32;
        let h = row.clamp(2.0, 9.0);
        let (q0, q1) = (map.quarter(vis.0), map.quarter(vis.1));
        // Notes are sorted by start; anything longer than 16 quarters off-screen may be cut.
        let from = events.partition_point(|e| e.q < q0 - 16.0);
        for e in events[from..].iter().take_while(|e| e.q <= q1).filter(|e| shown(e.track)) {
            let drums = p.source.score.tracks[e.track].drums;
            let (a, b) = (x(map.time(e.q)), x(map.time(e.q + if drums { 0.12 } else { e.dur })));
            let m = if drums { e.midi.clamp(lo, hi) } else { e.midi };
            let y = lane.bottom() - 8.0 - (m - lo) as f32 * row - row * 0.5;
            let hue = (e.track as f32 * 0.17 + 0.55) % 1.0;
            let c: Color32 = egui::ecolor::Hsva::new(hue, if drums { 0.1 } else { 0.5 }, 0.85, 1.0).into();
            let r = Rect::from_min_max(Pos2::new(a, y - h / 2.0), Pos2::new((b - 1.0).max(a + 2.0), y + h / 2.0));
            paint.rect_filled(r, 1.5, if e.tied { c.gamma_multiply(0.5) } else { c });
        }
    }

    fn draw_points(&self, paint: &egui::Painter, p: &Project, lanes: Rect, vis: (f64, f64), x: &dyn Fn(f64) -> f32) {
        let mut last = f32::NEG_INFINITY;
        for (i, pt) in p.points().iter().enumerate() {
            if pt.time < vis.0 - 1.0 || pt.time > vis.1 + 1.0 {
                continue;
            }
            let px = x(pt.time);
            let on = self.selected == Some(i);
            // Zoomed far out, the lines would merge into a solid block.
            if px - last < 4.0 && !on && !pt.locked {
                continue;
            }
            last = px;
            let c = if pt.locked { LOCKED } else { AUTO };
            paint.vline(px, lanes.y_range(), Stroke::new(if on { 3.0 } else { 1.5 }, c));
            let top = Pos2::new(px, lanes.top());
            let s = if on { 8.0 } else { 6.0 };
            let tri = vec![top + Vec2::new(-s, 0.0), top + Vec2::new(s, 0.0), top + Vec2::new(0.0, s * 1.4)];
            paint.add(egui::Shape::convex_polygon(tri, c, Stroke::NONE));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn overview(&mut self, ui: &Ui, p: &Project, peaks: &Peaks, r: Rect, map: &SyncMap, playhead: f64, act: &mut Actions) {
        let end = p.audio.audio.seconds();
        let x = |t: f64| r.left() + (t / end) as f32 * r.width();
        let t = |x: f32| ((x - r.left()) / r.width()) as f64 * end;
        let paint = ui.painter_at(r);
        paint.rect_filled(r, 4.0, BACK);
        for (b, c) in p.tl().bars.iter().zip(p.confidence()) {
            if *c < UNCERTAIN {
                let w = Rect::from_x_y_ranges(x(map.time(b.start))..=x(map.time(b.start + b.quarters)), r.y_range());
                paint.rect_filled(w, 0.0, WARN.gamma_multiply_u8(110));
            }
        }
        draw_wave(&paint, peaks, r, &t);
        let view = Rect::from_x_y_ranges(x(self.left)..=x(self.left + self.width * self.scale), r.y_range());
        paint.rect_filled(view, 2.0, Color32::from_white_alpha(22));
        paint.rect_stroke(view, 2.0, Stroke::new(1.0, DIM), egui::StrokeKind::Inside);
        paint.vline(x(playhead), r.y_range(), Stroke::new(1.5, PLAYHEAD));

        let resp = ui.interact(r, ui.id().with("overview"), Sense::click_and_drag());
        if let (true, Some(pos)) = (resp.clicked() || resp.dragged(), resp.interact_pointer_pos()) {
            self.left = t(pos.x) - self.width * self.scale * 0.5;
            self.follow = false;
            if resp.clicked() {
                act.seek = Some(t(pos.x).max(0.0));
                self.follow = true;
            }
        }
    }
}

fn busiest_track(p: &Project) -> Option<usize> {
    let tracks = &p.source.score.tracks;
    (0..tracks.len()).filter(|&t| !tracks[t].drums).max_by_key(|&t| tracks[t].notes.len())
}

fn draw_wave(paint: &egui::Painter, peaks: &Peaks, r: Rect, t_of: &dyn Fn(f32) -> f64) {
    let mid = r.center().y;
    let half = r.height() * 0.46;
    let mut x = r.left();
    while x < r.right() {
        let (lo, hi) = peaks.range(t_of(x), t_of(x + 1.0));
        if hi > lo {
            paint.vline(x + 0.5, mid - hi.min(1.0) * half..=mid - lo.max(-1.0) * half + 0.5, Stroke::new(1.0, WAVE));
        }
        x += 1.0;
    }
}

fn draw_detected(paint: &egui::Painter, p: &Project, wave: Rect, vis: (f64, f64), x: &dyn Fn(f64) -> f32) {
    let b = &p.features.beats;
    let from = b.partition_point(|t| (*t as f64) < vis.0);
    let to = b.partition_point(|t| (*t as f64) < vis.1);
    if (to - from) as f32 * 5.0 > wave.width() {
        return;
    }
    for t in &b[from..to] {
        paint.vline(x(*t as f64), wave.bottom() - 10.0..=wave.bottom(), Stroke::new(2.0, Color32::from_rgb(120, 170, 255)));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_grid(paint: &egui::Painter, p: &Project, map: &SyncMap, lanes: Rect, ruler: Rect, vis: (f64, f64), x: &dyn Fn(f64) -> f32, scale: f64) {
    let tl = p.tl();
    let (q0, q1) = (map.quarter(vis.0), map.quarter(vis.1));
    let from = tl.beats.partition_point(|b| b.q < q0);
    let to = tl.beats.partition_point(|b| b.q <= q1);
    if ((to - from) as f32) * 7.0 < lanes.width() {
        for b in tl.beats[from..to].iter().filter(|b| b.index > 0) {
            paint.vline(x(map.time(b.q)), lanes.y_range(), Stroke::new(1.0, BEAT.gamma_multiply(0.5)));
        }
    }
    let mut free = f32::NEG_INFINITY;
    for (i, b) in tl.bars.iter().enumerate() {
        let (t, e) = (map.time(b.start), map.time(b.start + b.quarters));
        if e < vis.0 || t > vis.1 {
            continue;
        }
        let px = x(t);
        paint.vline(px, ruler.bottom() - 6.0..=lanes.bottom(), Stroke::new(1.0, BEAT));
        if px > free {
            // The written number, as in Guitar Pro, plus which time round it is.
            let label = if b.occurrence > 0 { format!("{} \u{d7}{}", b.bar + 1, b.occurrence + 1) } else { format!("{}", b.bar + 1) };
            let r = paint.text(Pos2::new(px + 3.0, ruler.top() + 2.0), Align2::LEFT_TOP, label, FontId::proportional(13.0), TEXT);
            free = r.right() + 10.0;
            if (e - t) / scale > 70.0 && i + 1 < tl.bars.len() {
                let bpm = b.quarters * 60.0 / (e - t);
                paint.text(Pos2::new(px + 3.0, ruler.top() + 17.0), Align2::LEFT_TOP, format!("{bpm:.1}"), FontId::proportional(10.0), DIM);
            }
        }
    }
}
