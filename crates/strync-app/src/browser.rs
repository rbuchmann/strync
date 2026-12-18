//! A small file browser, for systems where no native file dialog can be opened.

use eframe::egui::{self, Key, RichText, ScrollArea, TextEdit, Vec2};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Purpose {
    Score,
    Audio,
    Save,
}

impl Purpose {
    pub fn title(self) -> &'static str {
        match self {
            Purpose::Score => "Choose a Guitar Pro file",
            Purpose::Audio => "Choose the recording",
            Purpose::Save => "Save synced score",
        }
    }
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Purpose::Audio => &["mp3", "ogg", "wav", "flac"],
            _ => &["gp"],
        }
    }
}

pub struct Browser {
    pub purpose: Purpose,
    dir: PathBuf,
    dirs: Vec<String>,
    files: Vec<String>,
    filter: String,
    name: String,
    error: Option<String>,
    confirm_overwrite: bool,
    places: Vec<(String, PathBuf)>,
}

pub enum Choice {
    Cancelled,
    Picked(PathBuf),
}

impl Browser {
    pub fn new(purpose: Purpose, dir: PathBuf, name: String) -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut places: Vec<(String, PathBuf)> = home.iter().map(|h| ("Home".to_string(), h.clone())).collect();
        // Inside WSL, people's files usually live on the Windows side.
        for drive in ["c", "d", "e"] {
            let p = Path::new("/mnt").join(drive);
            if p.join("Users").is_dir() || (drive != "c" && std::fs::read_dir(&p).is_ok_and(|mut d| d.next().is_some())) {
                places.push((format!("{}:", drive.to_uppercase()), p.clone()));
            }
            for user in std::fs::read_dir(p.join("Users")).into_iter().flatten().flatten() {
                let shared = ["Public", "Default", "Default User", "All Users"];
                let n = user.file_name().to_string_lossy().into_owned();
                let downloads = user.path().join("Downloads");
                if !shared.contains(&n.as_str()) && downloads.is_dir() {
                    places.push((format!("Downloads ({n})"), downloads));
                }
            }
        }
        let dir = if dir.is_dir() { dir } else { home.unwrap_or_else(|| "/".into()) };
        let mut b = Browser {
            purpose,
            dir: PathBuf::new(),
            dirs: vec![],
            files: vec![],
            filter: String::new(),
            name,
            error: None,
            confirm_overwrite: false,
            places,
        };
        b.go(dir);
        b
    }

    fn go(&mut self, dir: PathBuf) {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                self.error = Some(format!("Can't open {}: {e}", dir.display()));
                return;
            }
        };
        (self.dirs, self.files) = (vec![], vec![]);
        for e in entries.flatten() {
            let Ok(name) = e.file_name().into_string() else { continue };
            if name.starts_with('.') || name.starts_with('$') {
                continue;
            }
            let path = e.path();
            let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            if path.is_dir() {
                self.dirs.push(name);
            } else if self.purpose.extensions().contains(&ext.as_str()) {
                self.files.push(name);
            }
        }
        self.dirs.sort_by_key(|n| n.to_lowercase());
        self.files.sort_by_key(|n| n.to_lowercase());
        self.dir = dir;
        self.filter.clear();
        self.error = None;
        self.confirm_overwrite = false;
    }

    fn save_path(&self) -> PathBuf {
        let name = self.name.trim();
        self.dir.join(if name.to_lowercase().ends_with(".gp") { name.to_string() } else { format!("{name}.gp") })
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<Choice> {
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::new("browser")).show(ctx, |ui| {
            ui.set_width(620.0);
            ui.heading(self.purpose.title());
            ui.add_space(6.0);
            let mut target = None;
            ui.horizontal_wrapped(|ui| {
                for (name, path) in &self.places {
                    if ui.button(name).clicked() {
                        target = Some(path.clone());
                    }
                }
            });
            ui.horizontal(|ui| {
                if ui.add_enabled(self.dir.parent().is_some(), egui::Button::new("Up")).clicked() {
                    target = self.dir.parent().map(Path::to_path_buf);
                }
                ui.add(egui::Label::new(RichText::new(self.dir.display().to_string()).weak()).truncate());
            });
            ui.add(TextEdit::singleline(&mut self.filter).hint_text("Search in this folder").desired_width(f32::INFINITY));
            ui.add_space(4.0);
            let wanted = self.filter.to_lowercase();
            let shown = |n: &&String| wanted.is_empty() || n.to_lowercase().contains(&wanted);
            let mut picked = None;
            let height = (ctx.content_rect().height() - 290.0).clamp(120.0, 360.0);
            ScrollArea::vertical().auto_shrink(false).max_height(height).show(ui, |ui| {
                let row = |ui: &mut egui::Ui, text: RichText| {
                    let b = egui::Button::new(text).frame(false).truncate().min_size(Vec2::new(0.0, 22.0));
                    ui.add(b).clicked()
                };
                for d in self.dirs.iter().filter(shown) {
                    if row(ui, RichText::new(format!("{d}/"))) {
                        target = Some(self.dir.join(d));
                    }
                }
                for f in self.files.iter().filter(shown) {
                    if row(ui, RichText::new(f).strong()) {
                        picked = Some(f.clone());
                    }
                }
                if self.files.is_empty() {
                    let kinds = self.purpose.extensions().join(", .");
                    ui.weak(format!("No .{kinds} files in this folder"));
                }
            });
            if let Some(e) = &self.error {
                ui.colored_label(crate::BAD, e);
            }
            ui.add_space(6.0);
            if self.purpose == Purpose::Save {
                if let Some(f) = picked {
                    self.name = f;
                    self.confirm_overwrite = false;
                }
                let edit = ui.add(TextEdit::singleline(&mut self.name).desired_width(f32::INFINITY));
                if edit.changed() {
                    self.confirm_overwrite = false;
                }
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if self.confirm_overwrite {
                    ui.colored_label(crate::BAD, "This file already exists.");
                }
                ui.horizontal(|ui| {
                    let label = if self.confirm_overwrite { "Replace it" } else { "Save" };
                    let ok = !self.name.trim().is_empty() && !self.name.contains('/');
                    if ui.add_enabled(ok, egui::Button::new(label)).clicked() || (enter && ok && !self.confirm_overwrite) {
                        let path = self.save_path();
                        if path.exists() && !self.confirm_overwrite {
                            self.confirm_overwrite = true;
                        } else {
                            choice = Some(Choice::Picked(path));
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        choice = Some(Choice::Cancelled);
                    }
                });
            } else {
                if let Some(f) = picked {
                    choice = Some(Choice::Picked(self.dir.join(f)));
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(Choice::Cancelled);
                }
            }
            if let Some(t) = target {
                self.go(t);
            }
        });
        if choice.is_none() && modal.should_close() {
            choice = Some(Choice::Cancelled);
        }
        choice
    }
}
