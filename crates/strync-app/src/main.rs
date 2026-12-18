#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser;
mod editor;
mod player;
mod project;

use anyhow::Result;
use eframe::egui::{self, Align, Button, Color32, Key, Layout, RichText, Slider, Ui, Vec2};
use browser::{Browser, Choice, Purpose};
use editor::{Editor, Peaks};
use player::Player;
use project::{LoadedAudio, LoadedScore, Project, Realigned};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

const GOOD: Color32 = Color32::from_rgb(120, 200, 150);
const BAD: Color32 = Color32::from_rgb(240, 130, 110);

/// Shipped inside the program, as it is usually passed on without the files around it.
const LICENCES: [&str; 2] = [include_str!("../../../LICENSE"), include_str!("../../../THIRD_PARTY.md")];

enum Message {
    Score(Result<LoadedScore>, Option<Result<LoadedAudio>>),
    Audio(Result<LoadedAudio>),
    Progress(&'static str),
    Analyzed(Box<Result<Project>>),
    Realigned(Result<Realigned>),
    Chosen(Purpose, Option<PathBuf>),
    /// No native dialog could be opened; use our own.
    NoDialog(Purpose, PathBuf, String),
}

struct Session {
    project: Project,
    editor: Editor,
    peaks: Peaks,
    /// Project revision and track the player has last been told about.
    heard: Option<(u64, Option<usize>)>,
}

struct App {
    score: Option<LoadedScore>,
    audio: Option<LoadedAudio>,
    session: Option<Session>,
    player: Option<Player>,
    tx: Sender<Message>,
    rx: Receiver<Message>,
    browser: Option<Browser>,
    show_licences: bool,
    /// A native dialog is open; a second click must not open another.
    choosing: bool,
    last_dir: PathBuf,
    busy: Option<&'static str>,
    /// Text and whether it is an error.
    notice: Option<(String, bool)>,
    volumes: [f32; 3],
    fewer_points: bool,
    confirm_leave: Option<Leave>,
    allow_close: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Leave {
    Quit,
    Home,
}

impl App {
    fn new(player: Option<Player>) -> Self {
        let (tx, rx) = channel();
        App {
            score: None,
            audio: None,
            session: None,
            player,
            tx,
            rx,
            browser: None,
            show_licences: false,
            choosing: false,
            last_dir: PathBuf::new(),
            busy: None,
            notice: None,
            volumes: [0.8, 0.6, 0.0],
            fewer_points: false,
            confirm_leave: None,
            allow_close: false,
        }
    }

    fn spawn(&mut self, ctx: &egui::Context, busy: &'static str, job: impl FnOnce(&Sender<Message>) -> Message + Send + 'static) {
        self.busy = Some(busy);
        self.notice = None;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            // A panic in a worker must not leave the window waiting forever.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&tx)));
            let message = result.unwrap_or_else(|_| {
                Message::Audio(Err(anyhow::anyhow!("Something went wrong while processing these files.")))
            });
            let _ = tx.send(message);
            ctx.request_repaint();
        });
    }

    fn open(&mut self, ctx: &egui::Context, files: Vec<PathBuf>) {
        let is_score = |p: &Path| {
            p.extension().is_some_and(|e| ["gp", "gpx", "gp3", "gp4", "gp5"].contains(&e.to_string_lossy().to_lowercase().as_str()))
        };
        let (scores, audio): (Vec<_>, Vec<_>) = files.into_iter().partition(|p| is_score(p));
        let (score, audio) = (scores.into_iter().next(), audio.into_iter().next());
        if score.is_none() && audio.is_none() {
            return;
        }
        self.spawn(ctx, "Opening\u{2026}", move |_| match (score, audio) {
            (Some(s), a) => {
                let score = LoadedScore::open(&s);
                let audio = match (&score, a) {
                    (_, Some(a)) => Some(LoadedAudio::open(&a)),
                    (Ok(s), None) if s.score.audio_path.is_some() => Some(LoadedAudio::embedded(s)),
                    _ => None,
                };
                Message::Score(score, audio)
            }
            (None, Some(a)) => Message::Audio(LoadedAudio::open(&a)),
            (None, None) => Message::Audio(Err(anyhow::anyhow!("No file was given."))),
        });
    }

    /// Ask for a file: with the system's dialog where there is one, with our own otherwise.
    fn choose(&mut self, ctx: &egui::Context, purpose: Purpose) {
        if self.choosing || self.browser.is_some() {
            return;
        }
        self.choosing = true;
        let source = self.session.as_ref().map(|s| &s.project.source);
        let dir = match source.and_then(|s| s.path.parent()) {
            Some(d) if purpose == Purpose::Save => d.to_path_buf(),
            _ => self.last_dir.clone(),
        };
        let name = match (&self.session, purpose) {
            (Some(s), Purpose::Save) => s.project.suggested_name(),
            _ => String::new(),
        };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        // Dialogs block, so they get their own thread.
        std::thread::spawn(move || {
            let mut d = rfd::FileDialog::new().set_title(purpose.title()).add_filter("Files", purpose.extensions());
            if dir.is_dir() {
                d = d.set_directory(&dir);
            }
            let started = std::time::Instant::now();
            let path = if purpose == Purpose::Save { d.set_file_name(&name).save_file() } else { d.pick_file() };
            // The dialog library reports "no dialog service" just like "cancelled", only faster
            // than anyone could cancel.
            let failed = cfg!(target_os = "linux") && path.is_none() && started.elapsed().as_millis() < 250;
            let _ = tx.send(if failed { Message::NoDialog(purpose, dir, name) } else { Message::Chosen(purpose, path) });
            ctx.request_repaint();
        });
    }

    fn chosen(&mut self, ctx: &egui::Context, purpose: Purpose, path: Option<PathBuf>) {
        let Some(path) = path else { return };
        if let Some(d) = path.parent() {
            self.last_dir = d.to_path_buf();
        }
        if purpose == Purpose::Save {
            self.save(&path);
        } else {
            self.open(ctx, vec![path]);
        }
    }

    fn start(&mut self, ctx: &egui::Context, keep_existing: bool) {
        let (Some(score), Some(audio)) = (self.score.clone(), self.audio.clone()) else { return };
        let ctx2 = ctx.clone();
        self.spawn(ctx, "Starting\u{2026}", move |tx| {
            let progress = |s| {
                let _ = tx.send(Message::Progress(s));
                ctx2.request_repaint();
            };
            Message::Analyzed(Box::new(project::analyze(score, audio, keep_existing, progress)))
        });
    }

    fn fail(&mut self, e: anyhow::Error) {
        self.notice = Some((format!("{e:#}"), true));
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            if !matches!(m, Message::Progress(_) | Message::Chosen(..) | Message::NoDialog(..)) {
                self.busy = None;
            }
            match m {
                Message::Progress(s) => self.busy = Some(s),
                Message::Chosen(purpose, path) => {
                    self.choosing = false;
                    self.chosen(ctx, purpose, path);
                }
                Message::NoDialog(purpose, dir, name) => {
                    self.choosing = false;
                    self.browser = Some(Browser::new(purpose, dir, name));
                }
                Message::Score(score, audio) => {
                    match score {
                        Ok(s) => {
                            // Audio from a previous score's file doesn't belong to this one.
                            if self.audio.as_ref().is_some_and(|a| a.embedded) {
                                self.audio = None;
                            }
                            self.score = Some(s);
                        }
                        Err(e) => self.fail(e),
                    }
                    if let Some(a) = audio {
                        let _ = self.tx.send(Message::Audio(a));
                    }
                }
                Message::Audio(Ok(a)) => self.audio = Some(a),
                Message::Audio(Err(e)) => self.fail(e),
                Message::Analyzed(p) => match *p {
                    Ok(p) => self.begin(p),
                    Err(e) => self.fail(e),
                },
                Message::Realigned(Ok(r)) => {
                    if let Some(s) = &mut self.session {
                        self.notice = Some(if s.project.apply(r) {
                            ("Re-aligned around your locked points.".into(), false)
                        } else {
                            ("The sync changed while re-aligning, so the result was dropped. Please try again.".into(), true)
                        });
                    }
                }
                Message::Realigned(Err(e)) => self.fail(e),
            }
        }
    }

    fn begin(&mut self, project: Project) {
        let editor = Editor::new(&project);
        if let Some(p) = &self.player {
            p.set_playing(false);
            p.set_audio(&project.audio.audio);
            p.set_loop(None);
            p.seek(0.0);
        }
        self.session = Some(Session { peaks: Peaks::new(&project.audio.audio), editor, project, heard: None });
    }

    fn save(&mut self, path: &Path) {
        let Some(s) = &mut self.session else { return };
        let path = if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gp")) {
            path.to_path_buf()
        } else {
            PathBuf::from(format!("{}.gp", path.display()))
        };
        match s.project.export(&path, self.fewer_points) {
            Ok(()) => {
                s.project.dirty = false;
                self.notice = Some((format!("Saved {}. Open it in Guitar Pro 8.", path.display()), false));
            }
            Err(e) => self.fail(e),
        }
    }

    fn go_home(&mut self) {
        if let Some(p) = &self.player {
            p.set_playing(false);
        }
        self.session = None;
        self.score = None;
        self.audio = None;
        self.notice = None;
    }

    fn home(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.12).min(90.0));
            ui.label(RichText::new("strync").size(34.0).strong());
            ui.label(RichText::new("Sync a Guitar Pro score with a recording, automatically").size(15.0).weak());
            ui.add_space(26.0);
            let idle = self.busy.is_none();
            let score = self.score.as_ref().map(|s| {
                let t = &s.score;
                let title = if t.title.is_empty() { s.path.file_stem().unwrap_or_default().to_string_lossy().into_owned() } else { t.title.clone() };
                (title, format!("{} \u{2022} {} bars \u{2022} {} tracks", t.artist, s.tl.bars.len(), t.tracks.len()))
            });
            let audio = self.audio.as_ref().map(|a| {
                let secs = a.audio.seconds() as u32;
                let name = if a.embedded { "Audio from the score file".to_string() } else { a.name.clone() };
                (name, format!("{}:{:02}", secs / 60, secs % 60))
            });
            ui.add_enabled_ui(idle, |ui| {
                if slot(ui, "1", "Guitar Pro file (.gp)", score, hovering) {
                    self.choose(&ctx, Purpose::Score);
                }
                ui.add_space(10.0);
                if slot(ui, "2", "Recording (MP3, OGG, WAV, FLAC)", audio, hovering) {
                    self.choose(&ctx, Purpose::Audio);
                }
            });
            ui.add_space(8.0);
            ui.label(RichText::new("Click to choose, or drop both files anywhere in this window").weak());
            ui.add_space(22.0);

            if let Some(b) = self.busy {
                ui.horizontal(|ui| {
                    ui.add_space(ui.available_width() / 2.0 - 120.0);
                    ui.spinner();
                    ui.label(b);
                });
                return;
            }
            let ready = self.score.is_some() && self.audio.is_some();
            let embedded = self.audio.as_ref().is_some_and(|a| a.embedded);
            let synced = ready && embedded && self.score.as_ref().is_some_and(|s| s.score.sync.len() > 1);
            let align = Button::new(RichText::new("Align").size(18.0).strong()).min_size(Vec2::new(200.0, 42.0));
            if ui.add_enabled(ready, align).clicked() {
                self.start(&ctx, false);
            }
            if synced {
                ui.add_space(6.0);
                if ui.button("Edit the sync already in this file").clicked() {
                    self.start(&ctx, true);
                }
            }
        });
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let idle = self.busy.is_none();
        let Some(s) = &mut self.session else { return };
        let mut save = false;
        let mut home = false;
        let mut realign = false;
        ui.horizontal_wrapped(|ui| {
            home = ui.add_enabled(idle, Button::new("New\u{2026}")).clicked();
            save = ui
                .add_enabled(idle, Button::new(RichText::new("Save as\u{2026}").strong()))
                .on_hover_text("Write a new Guitar Pro file with the recording inside (Ctrl+S)")
                .clicked();
            ui.checkbox(&mut self.fewer_points, "Fewer points")
                .on_hover_text("When saving, leave out sync points where the tempo is steady");
            ui.separator();
            if ui.add_enabled(idle && s.project.can_undo(), Button::new("Undo")).on_hover_text("Ctrl+Z").clicked() {
                s.project.undo();
            }
            if ui.add_enabled(idle && s.project.can_redo(), Button::new("Redo")).on_hover_text("Ctrl+Y").clicked() {
                s.project.redo();
            }
            ui.separator();
            ui.label("Move score");
            let bar = s.project.tl().bars[0].quarters;
            let beat = s.project.tl().beats.get(1).map_or(1.0, |b| b.q).min(bar);
            for (label, tip, q) in [
                ("-1 bar", "The score starts one bar too late: move it earlier", -bar),
                ("-1 beat", "The score starts one beat too late: move it earlier", -beat),
                ("+1 beat", "The score starts one beat too early: move it later", beat),
                ("+1 bar", "The score starts one bar too early: move it later", bar),
            ] {
                if ui.button(label).on_hover_text(tip).clicked() {
                    s.project.shift(q);
                }
            }
            ui.separator();
            realign = ui
                .add_enabled(idle, Button::new("Re-align"))
                .on_hover_text("Compute everything again, keeping the locked (yellow) points where they are")
                .clicked();
            let at = self.player.as_ref().map_or(s.editor.left, |p| p.position());
            let next = s.project.next_uncertain(s.project.map().quarter(at));
            if ui
                .add_enabled(next.is_some(), Button::new("Next uncertain bar"))
                .on_hover_text("Jump to the next place (red) that is worth checking by ear (N)")
                .clicked()
            {
                jump(s, self.player.as_ref(), next);
            }
        });
        if realign {
            let job = s.project.realign_job();
            self.spawn(&ctx, "Re-aligning\u{2026}", move |_| Message::Realigned(job()));
        }
        if save {
            self.choose(&ctx, Purpose::Save);
        }
        if home {
            self.leave(&ctx, Leave::Home);
        }
    }

    fn transport(&mut self, ui: &mut Ui) {
        let Some(s) = &mut self.session else { return };
        ui.horizontal(|ui| {
            if let Some(p) = &self.player {
                let label = if p.playing() { "Pause" } else { "Play" };
                if ui.add(Button::new(RichText::new(label).strong()).min_size(Vec2::new(70.0, 26.0))).on_hover_text("Space").clicked() {
                    p.set_playing(!p.playing());
                }
                let t = p.position();
                ui.monospace(format!("{}:{:04.1}", t as u32 / 60, t % 60.0));
                ui.separator();
                for (v, name) in self.volumes.iter_mut().zip(["Recording", "Click", "Notes"]) {
                    ui.label(name);
                    ui.spacing_mut().slider_width = 70.0;
                    ui.add(Slider::new(v, 0.0..=1.0).show_value(false));
                }
                ui.separator();
            } else {
                ui.colored_label(BAD, "No sound output found: playback is off");
                ui.separator();
            }
            ui.label("Track");
            let tracks = &s.project.source.score.tracks;
            let name = |t: Option<usize>| t.map_or("All".to_string(), |t| tracks[t].name.clone());
            egui::ComboBox::from_id_salt("track").selected_text(name(s.editor.track)).show_ui(ui, |ui| {
                for t in std::iter::once(None).chain((0..tracks.len()).map(Some)) {
                    ui.selectable_value(&mut s.editor.track, t, name(t));
                }
            });
            ui.checkbox(&mut s.editor.follow, "Follow");
        });
    }

    fn status(&mut self, ui: &mut Ui) {
        let Some(s) = &mut self.session else { return };
        ui.horizontal(|ui| {
            if let Some(b) = self.busy {
                ui.spinner();
                ui.label(b);
            } else if let Some((text, bad)) = &self.notice {
                ui.colored_label(if *bad { BAD } else { GOOD }, text);
            } else if let Some(i) = s.editor.selected.filter(|i| *i < s.project.points().len()) {
                let pt = s.project.points()[i].clone();
                let tl = s.project.tl();
                let (b, pos) = tl.bar_pos(pt.q);
                let bar = tl.bars[b];
                let mut at = format!("Bar {}", bar.bar + 1);
                if bar.occurrence > 0 {
                    at += &format!(" (time {})", bar.occurrence + 1);
                }
                if pos > 1e-6 {
                    at += &format!(", quarter {:.2}", pos * bar.quarters + 1.0);
                }
                ui.label(format!("{at} at {:.3} s", pt.time));
                let mut locked = pt.locked;
                if ui.checkbox(&mut locked, "Locked").on_hover_text("Re-align keeps locked points (L)").changed() {
                    s.project.set_locked(i, locked);
                }
                if ui.button("Delete").clicked() {
                    s.project.delete_point(i);
                    s.editor.selected = None;
                }
                ui.weak("Arrow keys nudge by 5 ms");
            } else {
                ui.weak(
                    "Drag a marker to move it (hold Shift to ignore detected beats)  \u{2022}  double-click adds one  \u{2022}  \
                     drag along the bar numbers to loop  \u{2022}  Ctrl+wheel zooms",
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let low = s.project.confidence().iter().filter(|c| **c < project::UNCERTAIN).count();
                ui.weak(format!("{low} of {} bars uncertain", s.project.confidence().len()));
            });
        });
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() || self.confirm_leave.is_some() || self.browser.is_some() {
            return;
        }
        let cmd = egui::Modifiers::COMMAND;
        let (space, undo, redo, save, next) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, Key::Space),
                i.consume_key(cmd, Key::Z),
                i.consume_key(cmd, Key::Y) || i.consume_key(cmd | egui::Modifiers::SHIFT, Key::Z),
                i.consume_key(cmd, Key::S),
                i.consume_key(egui::Modifiers::NONE, Key::N),
            )
        });
        let idle = self.busy.is_none();
        if save && idle {
            self.choose(ctx, Purpose::Save);
        }
        let Some(s) = &mut self.session else { return };
        if let (true, Some(p)) = (space, &self.player) {
            p.set_playing(!p.playing());
        }
        if undo && idle {
            s.project.undo();
        }
        if redo && idle {
            s.project.redo();
        }
        if next {
            let at = self.player.as_ref().map_or(s.editor.left, |p| p.position());
            let q = s.project.next_uncertain(s.project.map().quarter(at));
            jump(s, self.player.as_ref(), q);
        }
    }

    fn leave(&mut self, ctx: &egui::Context, how: Leave) {
        if self.session.as_ref().is_some_and(|s| s.project.dirty) {
            self.confirm_leave = Some(how);
        } else {
            self.really_leave(ctx, how);
        }
    }
    fn really_leave(&mut self, ctx: &egui::Context, how: Leave) {
        match how {
            Leave::Home => self.go_home(),
            Leave::Quit => {
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn licences(&mut self, ctx: &egui::Context) {
        if !self.show_licences {
            return;
        }
        let r = egui::Modal::new(egui::Id::new("licences")).show(ctx, |ui| {
            ui.set_width(700.0);
            ui.heading("Licences");
            let lines: Vec<&str> = LICENCES.iter().flat_map(|t| t.lines()).collect();
            let height = ui.text_style_height(&egui::TextStyle::Small);
            let max = (ctx.content_rect().height() - 140.0).max(150.0);
            egui::ScrollArea::both().auto_shrink(false).max_height(max).show_rows(ui, height, lines.len(), |ui, rows| {
                for l in &lines[rows] {
                    ui.add(egui::Label::new(RichText::new(*l).small()).extend());
                }
            });
            if ui.button("Close").clicked() {
                self.show_licences = false;
            }
        });
        if r.should_close() {
            self.show_licences = false;
        }
    }

    fn leave_dialog(&mut self, ctx: &egui::Context) {
        let Some(how) = self.confirm_leave else { return };
        let r = egui::Modal::new(egui::Id::new("leave")).show(ctx, |ui| {
            ui.set_width(300.0);
            ui.heading("Discard this sync?");
            ui.label("It hasn't been saved yet.");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Keep editing").clicked() {
                    self.confirm_leave = None;
                }
                if ui.button("Discard").clicked() {
                    self.confirm_leave = None;
                    self.really_leave(ctx, how);
                }
            });
        });
        if r.should_close() {
            self.confirm_leave = None;
        }
    }
}

fn jump(s: &mut Session, player: Option<&Player>, q: Option<f64>) {
    if let Some(q) = q {
        let t = s.project.map().time(q);
        s.editor.centre_on(t);
        s.editor.follow = true;
        if let Some(p) = player {
            p.seek(t);
        }
    }
}

/// A big file button. Returns whether it was clicked.
fn slot(ui: &mut Ui, number: &str, hint: &str, content: Option<(String, String)>, hovering: bool) -> bool {
    let size = Vec2::new(ui.available_width().min(520.0), 64.0);
    let filled = content.is_some();
    let (title, detail) = content.unwrap_or((hint.to_string(), "Choose a file\u{2026}".into()));
    let (r, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, hint));
    let v = ui.style().interact(&resp);
    let outline = if filled || hovering { GOOD } else { v.bg_stroke.color.lerp_to_gamma(Color32::from_gray(90), 0.7) };
    let paint = ui.painter_at(r.expand(2.0));
    let stroke = egui::Stroke::new(if hovering || resp.hovered() { 2.0 } else { 1.0 }, outline);
    paint.rect(r, 8.0, v.weak_bg_fill, stroke, egui::StrokeKind::Inside);
    let weak = ui.visuals().weak_text_color();
    let strong = ui.visuals().strong_text_color();
    let font = egui::FontId::proportional;
    let mark = if filled { GOOD } else { weak };
    paint.text(r.left_center() + Vec2::new(28.0, 0.0), egui::Align2::CENTER_CENTER, number, font(24.0), mark);
    let line = |y: f32, text: String, size: f32, color| {
        let mut job = egui::text::LayoutJob::simple_singleline(text, font(size), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(r.width() - 76.0);
        paint.galley(r.left_top() + Vec2::new(60.0, y), ui.painter().layout_job(job), color);
    };
    line(13.0, title, 16.0, strong);
    line(36.0, detail, 12.5, weak);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.receive(&ctx);
        if let Some(c) = self.browser.as_mut().and_then(|b| b.show(&ctx)) {
            if let (Some(b), Choice::Picked(path)) = (self.browser.take(), c) {
                self.chosen(&ctx, b.purpose, Some(path));
            }
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() && self.busy.is_none() {
            if self.session.is_some() {
                self.notice = Some(("Choose \u{201c}New\u{2026}\u{201d} first to open other files.".into(), true));
            } else {
                self.open(&ctx, dropped);
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            if self.session.as_ref().is_some_and(|s| s.project.dirty) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_leave = Some(Leave::Quit);
            }
        }
        self.shortcuts(&ctx);
        // A message disappears with the next deliberate action.
        if ctx.input(|i| i.pointer.any_pressed()) && self.session.is_some() {
            self.notice = None;
        }

        if self.session.is_none() {
            egui::CentralPanel::default().show(ui, |ui| {
                self.home(ui);
                if let Some((text, bad)) = &self.notice {
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| ui.colored_label(if *bad { BAD } else { GOOD }, text));
                }
                ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                    if ui.small_button("Licences").clicked() {
                        self.show_licences = true;
                    }
                    ui.small(concat!("strync ", env!("CARGO_PKG_VERSION"), " \u{2022} not affiliated with Arobas Music, the makers of Guitar Pro"));
                });
            });
            self.licences(&ctx);
            return;
        }

        egui::Panel::top("tools").show(ui, |ui| {
            ui.add_space(4.0);
            self.toolbar(ui);
            ui.add_space(2.0);
            self.transport(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(3.0);
            self.status(ui);
            ui.add_space(3.0);
        });
        let (pos, playing) = self.player.as_ref().map_or((0.0, false), |p| (p.position(), p.playing()));
        let idle = self.busy.is_none();
        if let Some(s) = &mut self.session {
            let act = egui::CentralPanel::default()
                .show(ui, |ui| {
                    // Edits during a re-align would throw its result away.
                    if !idle {
                        ui.disable();
                    }
                    s.editor.show(ui, &mut s.project, &s.peaks, pos, playing)
                })
                .inner;
            if let Some(p) = &self.player {
                if act.loop_changed {
                    p.set_loop(s.editor.loop_range);
                }
                if let Some(t) = act.seek {
                    p.seek(t);
                }
                p.set_volumes(self.volumes);
                let now = (s.project.revision, s.editor.track);
                if s.heard != Some(now) {
                    p.set_events(&s.project, s.editor.track);
                    s.heard = Some(now);
                }
            }
        }
        if self.player.as_ref().is_some_and(|p| p.failed()) {
            // The output device went away; try whichever is the default now.
            self.player = Player::new().ok();
            if let (Some(p), Some(s)) = (&self.player, &mut self.session) {
                p.set_audio(&s.project.audio.audio);
                p.set_loop(s.editor.loop_range);
                p.seek(pos);
                s.heard = None;
            }
        }
        if playing {
            ctx.request_repaint();
        }
        self.leave_dialog(&ctx);
    }
}

fn main() -> eframe::Result {
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("strync")
            .with_inner_size([1280.0, 720.0])
            .with_min_inner_size([760.0, 440.0]),
        ..Default::default()
    };
    // Files can only be dropped onto X11 windows so far, so prefer those where available.
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some() {
        use winit::platform::x11::EventLoopBuilderExtX11;
        options.event_loop_builder = Some(Box::new(|b| {
            b.with_x11();
        }));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = &mut options;
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    eframe::run_native(
        "strync",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let mut app = App::new(Player::new().ok());
            app.open(&cc.egui_ctx, files);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2};
    use egui_kittest::{kittest::Queryable, Harness};

    fn harness(with_session: bool) -> Harness<'static, App> {
        let mut h = Harness::builder().with_size([1280.0, 720.0]).with_max_steps(20).with_step_dt(0.02).build_eframe(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let mut app = App::new(None);
            if with_session {
                app.begin(project::tests::project());
            }
            app
        });
        h.run_steps(3);
        h
    }
    fn points(h: &Harness<App>) -> Vec<project::Point> {
        h.state().session.as_ref().unwrap().project.points().to_vec()
    }
    /// Screen position of a time, in the lower half of the waveform.
    fn at(h: &Harness<App>, t: f64) -> Pos2 {
        let e = &h.state().session.as_ref().unwrap().editor;
        Pos2::new(8.0 + ((t - e.left) / e.scale) as f32, 300.0)
    }
    fn button(h: &Harness<App>, pos: Pos2, pressed: bool, modifiers: Modifiers) {
        h.event(Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers });
    }
    fn drag(h: &mut Harness<App>, from: Pos2, to: Pos2) {
        h.event(Event::PointerMoved(from));
        h.run_steps(1);
        button(h, from, true, Modifiers::NONE);
        h.run_steps(1);
        for i in 1..=5 {
            h.event(Event::PointerMoved(from + (to - from) * (i as f32 / 5.0)));
            h.run_steps(1);
        }
        button(h, to, false, Modifiers::NONE);
        h.run_steps(2);
    }

    #[test]
    fn dragging_a_marker_snaps_locks_and_undoes() {
        let mut h = harness(true);
        let before = points(&h);
        // Bar 3 sits at 5.0 s; drop it close to the detected beat at 5.5 s.
        let (a, b) = (at(&h, 5.0), at(&h, 5.46));
        drag(&mut h, a, b);
        let after = points(&h);
        assert!((after[2].time - 5.493).abs() < 1e-3, "{}", after[2].time);
        assert!(after[2].locked);
        assert_eq!((&after[..2], &after[3..]), (&before[..2], &before[3..]));
        h.get_by_label("Undo").click();
        h.run_steps(2);
        assert_eq!(points(&h), before);
    }

    #[test]
    fn double_click_adds_and_delete_removes() {
        let mut h = harness(true);
        let p = at(&h, 4.1);
        h.event(Event::PointerMoved(p));
        for _ in 0..2 {
            button(&h, p, true, Modifiers::NONE);
            button(&h, p, false, Modifiers::NONE);
        }
        h.run_steps(3);
        assert_eq!(points(&h).len(), 17);
        assert_eq!(h.state().session.as_ref().unwrap().editor.selected, Some(2));
        h.key_press(Key::Delete);
        h.run_steps(2);
        assert_eq!(points(&h).len(), 16);
    }

    #[test]
    fn dragging_the_ruler_loops_whole_bars() {
        let mut h = harness(true);
        // The bar numbers are right below the toolbar.
        let top = h.get_by_label("Follow").rect().bottom() + 22.0;
        let (a, b) = (Pos2::new(at(&h, 3.5).x, top), Pos2::new(at(&h, 5.5).x, top));
        drag(&mut h, a, b);
        let (x, y) = h.state().session.as_ref().unwrap().editor.loop_range.expect("a loop");
        assert!((x - 3.0).abs() < 1e-6 && (y - 7.0).abs() < 1e-6, "{x} {y}");
    }

    #[test]
    fn licences_are_inside_the_program() {
        assert!(LICENCES[1].contains("Mozilla Public License Version 2.0") && LICENCES[1].contains("SIL OPEN FONT"));
        let mut h = harness(false);
        h.get_by_label("Licences").click();
        h.run_steps(15);
        assert!(h.query_by_label("MIT License").is_some());
        h.get_by_label("Close").click();
        h.run_steps(5);
        assert!(h.query_by_label("MIT License").is_none());
    }

    #[test]
    fn next_uncertain_jumps() {
        let mut h = harness(true);
        h.get_by_label("Next uncertain bar").click();
        h.run_steps(2);
        let e = &h.state().session.as_ref().unwrap().editor;
        let x = (9.0 - e.left) / e.scale;
        assert!(x > 0.0 && x < 1264.0);
    }

    #[test]
    fn leaving_with_unsaved_changes_asks_first() {
        let mut h = harness(true);
        h.get_by_label("+1 beat").click();
        h.run_steps(2);
        h.get_by_label("New\u{2026}").click();
        h.run_steps(3);
        assert!(h.state().session.is_some());
        h.get_by_label("Keep editing").click();
        h.run_steps(3);
        assert!(h.state().session.is_some() && h.query_by_label("Discard").is_none());
        h.get_by_label("New\u{2026}").click();
        h.run_steps(3);
        h.get_by_label("Discard").click();
        h.run_steps(3);
        assert!(h.state().session.is_none());
    }

    /// What a user without a native file dialog does: open both files, align, save.
    #[test]
    fn built_in_browser_opens_and_saves() {
        use strync_core::{testing, timeline::Timeline};
        let dir = std::env::temp_dir().join(format!("strync-browse-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("music")).unwrap();
        let gp = testing::simple_score(12, 120.0);
        std::fs::write(dir.join("music/song.gp"), &gp.zip).unwrap();
        let audio = testing::perform(&Timeline::new(&gp.score().unwrap()), 28.0, |q| 1.0 + q * 0.5);
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
        let data: Vec<u8> = audio.stereo.iter().flat_map(|x| ((x * 20000.0) as i16).to_le_bytes()).collect();
        wav.extend(audio.rate.to_le_bytes());
        wav.extend((audio.rate * 4).to_le_bytes());
        wav.extend(b"\x04\0\x10\0data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        let size = (wav.len() as u32 - 8).to_le_bytes();
        wav[4..8].copy_from_slice(&size);
        std::fs::write(dir.join("music/song.wav"), wav).unwrap();

        fn wait(h: &mut Harness<App>, done: impl Fn(&App) -> bool) {
            for _ in 0..6000 {
                h.run_steps(1);
                if done(h.state()) {
                    // Windows take a few frames to fade in and settle.
                    h.run_steps(15);
                    return;
                }
                assert!(h.state().notice.as_ref().is_none_or(|n| !n.1), "{:?}", h.state().notice);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("timed out");
        }
        let mut h = harness(false);
        h.state().tx.send(Message::NoDialog(Purpose::Score, dir.clone(), String::new())).unwrap();
        wait(&mut h, |a| a.browser.is_some());
        h.get_by_label("music/").click();
        h.run_steps(6);
        assert!(h.query_by_label("song.wav").is_none());
        h.get_by_label("song.gp").click();
        wait(&mut h, |a| a.score.is_some());
        h.state().tx.send(Message::NoDialog(Purpose::Audio, dir.join("music"), String::new())).unwrap();
        wait(&mut h, |a| a.browser.is_some());
        h.get_by_label("song.wav").click();
        wait(&mut h, |a| a.audio.is_some());
        h.get_by_label("Align").click();
        wait(&mut h, |a| a.session.is_some());
        h.state().tx.send(Message::NoDialog(Purpose::Save, dir.clone(), "out".into())).unwrap();
        wait(&mut h, |a| a.browser.is_some());
        h.get_by_label("Save").click();
        wait(&mut h, |a| a.notice.is_some());
        let out = LoadedScore::open(&dir.join("out.gp")).unwrap();
        assert_eq!(out.score.sync.len(), 12);
        assert!((out.score.sync[4].time - 9.0).abs() < 0.05, "{:?}", out.score.sync[4]);
        // Saving over it again needs a second confirmation.
        h.state().tx.send(Message::NoDialog(Purpose::Save, dir.clone(), "out".into())).unwrap();
        wait(&mut h, |a| a.browser.is_some());
        h.get_by_label("Save").click();
        h.run_steps(6);
        assert!(h.state().browser.is_some());
        h.get_by_label("Replace it").click();
        wait(&mut h, |a| a.browser.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Clicking must lead to a visible file chooser of some kind, or at least not to nothing.
    #[test]
    #[ignore = "opens a native dialog where there is one"]
    fn clicking_a_slot_without_dialogs_opens_the_browser() {
        let mut h = harness(false);
        h.get_by_label("Guitar Pro file (.gp)").click();
        for _ in 0..100 {
            h.run_steps(1);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(h.state().browser.is_some());
        if let Ok(dir) = std::env::var("STRYNC_SHOTS") {
            h.render().unwrap().save(Path::new(&dir).join("browser.png")).unwrap();
        }
    }

    #[test]
    fn old_formats_get_a_helpful_message() {
        let file = std::env::temp_dir().join(format!("strync-old-{}.gp5", std::process::id()));
        std::fs::write(&file, b"\x18FICHIER GUITAR PRO v5.10").unwrap();
        let mut h = harness(false);
        let ctx = h.ctx.clone();
        h.state_mut().open(&ctx, vec![file.clone()]);
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            h.run_steps(1);
            if h.state().notice.is_some() {
                break;
            }
        }
        let (text, bad) = h.state().notice.clone().unwrap();
        assert!(bad && text.contains("Save As"), "{text}");
        std::fs::remove_file(file).unwrap();
    }

    /// `STRYNC_SHOTS=dir [STRYNC_FILES=score.gp] cargo test -p strync -- --ignored`
    #[test]
    #[ignore = "writes screenshots for a human to look at"]
    fn screenshots() {
        let dir = PathBuf::from(std::env::var("STRYNC_SHOTS").unwrap());
        let mut h = harness(false);
        h.render().unwrap().save(dir.join("home.png")).unwrap();
        h.get_by_label("Licences").click();
        h.run_steps(15);
        h.render().unwrap().save(dir.join("licences.png")).unwrap();
        let mut h = harness(true);
        let (a, b) = (at(&h, 5.0), at(&h, 5.46));
        drag(&mut h, a, b);
        h.render().unwrap().save(dir.join("editor.png")).unwrap();
        if let Ok(f) = std::env::var("STRYNC_FILES") {
            let score = LoadedScore::open(Path::new(&f)).unwrap();
            let audio = LoadedAudio::embedded(&score).unwrap();
            let mut h = harness(false);
            h.state_mut().score = Some(score.clone());
            h.state_mut().audio = Some(audio.clone());
            h.run_steps(2);
            h.render().unwrap().save(dir.join("ready.png")).unwrap();
            let p = project::analyze(score, audio, false, |_| {}).unwrap();
            h.state_mut().begin(p);
            h.run_steps(3);
            h.render().unwrap().save(dir.join("song.png")).unwrap();
        }
    }
}
