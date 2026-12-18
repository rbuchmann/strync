//! The open score, its audio and the sync points being edited. No UI in here.

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use strync_core::align::{self, Params};
use strync_core::audio::{guitar_pro_offset, Audio};
use strync_core::export::{self, NewAudio};
use strync_core::features::Features;
use strync_core::gpif::{GpFile, Score, SyncPoint};
use strync_core::timeline::{SyncMap, Timeline};

/// Bars below this deserve a look; about two thirds of the wrong bars are.
pub const UNCERTAIN: f32 = 0.65;

#[derive(Clone)]
pub struct LoadedScore {
    pub path: PathBuf,
    pub gp: GpFile,
    pub score: Arc<Score>,
    pub tl: Arc<Timeline>,
}

impl LoadedScore {
    pub fn open(path: &Path) -> Result<Self> {
        let gp = GpFile::load(path)?;
        let score = gp.score()?;
        let tl = Timeline::new(&score);
        Ok(Self { path: path.into(), gp, score: Arc::new(score), tl: Arc::new(tl) })
    }
}

#[derive(Clone)]
pub struct LoadedAudio {
    pub name: String,
    pub bytes: Arc<Vec<u8>>,
    pub audio: Arc<Audio>,
    /// Came out of the score file, so it needn't be added again.
    pub embedded: bool,
}

impl LoadedAudio {
    pub fn open(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("Can't read {}", path.display()))?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let ext = name.rsplit_once('.').map(|x| x.1.to_lowercase()).unwrap_or_default();
        if !["mp3", "ogg", "wav", "flac"].contains(&ext.as_str()) {
            bail!("Guitar Pro needs an MP3, OGG, WAV or FLAC file. Please convert \u{201c}{name}\u{201d} first.");
        }
        Self::new(name, bytes, false)
    }

    pub fn embedded(s: &LoadedScore) -> Result<Self> {
        let path = s.score.audio_path.as_ref().ok_or_else(|| anyhow!("This score has no audio in it."))?;
        Self::new(path.clone(), s.gp.entry(path)?, true)
    }

    fn new(name: String, bytes: Vec<u8>, embedded: bool) -> Result<Self> {
        let audio = Arc::new(Audio::decode(bytes.clone(), &name)?);
        Ok(Self { name, bytes: Arc::new(bytes), audio, embedded })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    /// Quarter notes from the start of the played score.
    pub q: f64,
    /// Seconds in our decoded audio.
    pub time: f64,
    /// Placed or approved by the user; re-aligning keeps it.
    pub locked: bool,
}

#[derive(Clone, PartialEq)]
struct State {
    points: Vec<Point>,
    confidence: Vec<f32>,
}

pub struct Project {
    pub source: LoadedScore,
    pub audio: LoadedAudio,
    pub features: Arc<Features>,
    state: State,
    undo: Vec<State>,
    redo: Vec<State>,
    pub dirty: bool,
    /// Goes up with every change, so views know when to refresh.
    pub revision: u64,
}

/// Everything that takes a while; runs on a worker thread.
pub fn analyze(
    source: LoadedScore,
    audio: LoadedAudio,
    keep_existing: bool,
    progress: impl Fn(&'static str),
) -> Result<Project> {
    progress("Listening for beats and notes\u{2026}");
    let features = Arc::new(Features::analyze(&audio.audio, None)?);
    let offset = guitar_pro_offset(&audio.bytes);
    let state = if keep_existing && !source.score.sync.is_empty() {
        let mut points: Vec<Point> = source
            .score
            .sync
            .iter()
            .map(|s| Point { q: source.tl.q_of(s.played_bar, s.pos), time: s.time - offset, locked: true })
            .collect();
        points.dedup_by(|b, a| b.q - a.q < 1e-6);
        State { points, confidence: vec![1.0; source.tl.bars.len()] }
    } else {
        progress("Matching the score to the recording\u{2026}");
        solve(&source, &features, &[])?
    };
    let dirty = !keep_existing;
    Ok(Project { source, audio, features, state, undo: vec![], redo: vec![], dirty, revision: 0 })
}

fn solve(source: &LoadedScore, features: &Features, locked: &[Point]) -> Result<State> {
    let tl = &source.tl;
    let pins: Vec<SyncPoint> = locked.iter().map(|p| to_sync(tl, p, 0.0)).collect();
    let a = align::align(&source.score, tl, features, &pins, &Params::default())?;
    let mut points: Vec<Point> = align::bar_points(tl, &a)
        .iter()
        .map(|s| Point { q: tl.q_of(s.played_bar, s.pos), time: s.time, locked: false })
        .filter(|p| locked.iter().all(|l| (l.q - p.q).abs() > 1e-6))
        .collect();
    points.extend(locked.iter().cloned());
    points.sort_by(|a, b| a.q.total_cmp(&b.q));
    let mut confidence = a.confidence;
    for l in locked {
        confidence[tl.bar_pos(l.q).0] = 1.0;
    }
    Ok(State { points, confidence })
}

fn to_sync(tl: &Timeline, p: &Point, offset: f64) -> SyncPoint {
    let (played_bar, pos) = tl.bar_pos(p.q);
    SyncPoint { played_bar, pos, time: p.time + offset }
}

impl Project {
    pub fn points(&self) -> &[Point] {
        &self.state.points
    }
    pub fn confidence(&self) -> &[f32] {
        &self.state.confidence
    }
    pub fn tl(&self) -> &Timeline {
        &self.source.tl
    }

    pub fn map(&self) -> SyncMap {
        SyncMap::new(self.state.points.iter().map(|p| (p.q, p.time)).collect(), &self.source.tl)
    }

    /// Remember the current state before a change. Dragging calls this once, at the start.
    pub fn checkpoint(&mut self) {
        self.undo.push(self.state.clone());
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
    fn changed(&mut self) {
        self.dirty = true;
        self.revision += 1;
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn undo(&mut self) {
        if let Some(s) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.state, s));
            self.changed();
        }
    }
    pub fn redo(&mut self) {
        if let Some(s) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.state, s));
            self.changed();
        }
    }

    /// Move a point, keeping it between its neighbours. Moving a point locks it.
    pub fn move_point(&mut self, i: usize, time: f64) {
        const GAP: f64 = 0.02;
        let p = &self.state.points;
        let lo = if i > 0 { p[i - 1].time + GAP } else { f64::NEG_INFINITY };
        let hi = p.get(i + 1).map_or(f64::INFINITY, |n| n.time - GAP);
        let bar = self.source.tl.bar_pos(p[i].q).0;
        let p = &mut self.state.points[i];
        p.time = time.min(hi).max(lo.min(hi));
        p.locked = true;
        self.state.confidence[bar] = 1.0;
        self.changed();
    }

    pub fn set_locked(&mut self, i: usize, locked: bool) {
        self.checkpoint();
        self.state.points[i].locked = locked;
        self.changed();
    }

    pub fn delete_point(&mut self, i: usize) -> bool {
        if self.state.points.len() <= 2 {
            return false;
        }
        self.checkpoint();
        self.state.points.remove(i);
        self.changed();
        true
    }

    /// Add a point on the score beat nearest to this time. Returns its index.
    pub fn add_point(&mut self, time: f64) -> Option<usize> {
        let map = self.map();
        let q = map.quarter(time);
        let beat = self.source.tl.beats.iter().min_by(|a, b| (a.q - q).abs().total_cmp(&(b.q - q).abs()))?.q;
        let i = self.state.points.partition_point(|p| p.q < beat - 1e-6);
        if self.state.points.get(i).is_some_and(|p| (p.q - beat).abs() < 1e-6) {
            return Some(i);
        }
        self.checkpoint();
        self.state.points.insert(i, Point { q: beat, time: map.time(beat), locked: true });
        self.changed();
        Some(i)
    }

    /// Slide the score along the recording by some quarter notes, following its tempo.
    pub fn shift(&mut self, quarters: f64) {
        self.checkpoint();
        let map = self.map();
        for p in &mut self.state.points {
            p.time = map.time(p.q + quarters);
        }
        self.changed();
    }

    /// Nearest detected beat within `reach` seconds.
    pub fn snap(&self, time: f64, reach: f64) -> Option<f64> {
        let b = &self.features.beats;
        let i = b.partition_point(|x| (*x as f64) < time);
        [i.wrapping_sub(1), i]
            .iter()
            .filter_map(|&j| b.get(j))
            .map(|x| *x as f64 + Params::default().bias)
            .filter(|x| (x - time).abs() <= reach)
            .min_by(|a, b| (a - time).abs().total_cmp(&(b - time).abs()))
    }

    /// Input for re-aligning around the locked points on a worker thread.
    pub fn realign_job(&self) -> impl FnOnce() -> Result<Realigned> + Send + 'static {
        let (source, features) = (self.source.clone(), self.features.clone());
        let locked: Vec<Point> = self.state.points.iter().filter(|p| p.locked).cloned().collect();
        let revision = self.revision;
        move || Ok(Realigned { state: solve(&source, &features, &locked)?, revision })
    }
    /// Ignored if the project was edited in the meantime.
    pub fn apply(&mut self, r: Realigned) -> bool {
        if r.revision != self.revision {
            return false;
        }
        self.checkpoint();
        self.state = r.state;
        self.changed();
        true
    }

    /// Start of the next bar that needs checking after this position.
    pub fn next_uncertain(&self, q: f64) -> Option<f64> {
        let bars = &self.source.tl.bars;
        let low = |i: usize| self.state.confidence[i] < UNCERTAIN;
        // First bars of uncertain stretches; jumping through every bar would be tedious.
        let starts: Vec<f64> =
            (0..bars.len()).filter(|&i| low(i) && (i == 0 || !low(i - 1))).map(|i| bars[i].start).collect();
        starts.iter().find(|s| **s > q + 1e-3).or(starts.first()).copied()
    }

    pub fn export(&self, path: &Path, fewer_points: bool) -> Result<()> {
        let same = |a: &Path, b: &Path| a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
        if same(path, &self.source.path) {
            bail!("Please choose another name: the original file is never overwritten.");
        }
        let tl = &self.source.tl;
        let offset = guitar_pro_offset(&self.audio.bytes);
        let mut points: Vec<SyncPoint> = self.state.points.iter().map(|p| to_sync(tl, p, offset)).collect();
        if fewer_points {
            points = align::thin(tl, &points, 0.008);
        }
        let audio =
            (!self.audio.embedded).then(|| NewAudio { file_name: &self.audio.name, bytes: &self.audio.bytes });
        let data = export::write(&self.source.gp, tl, &points, audio)?;
        std::fs::write(path, data).with_context(|| format!("Can't write {}", path.display()))
    }

    pub fn suggested_name(&self) -> String {
        let stem = self.source.path.file_stem().unwrap_or_default().to_string_lossy();
        let stem = stem.strip_suffix("_synced").unwrap_or(&stem);
        format!("{stem}_synced.gp")
    }
}

pub struct Realigned {
    state: State,
    revision: u64,
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use strync_core::testing;

    pub fn project() -> Project {
        let gp = testing::simple_score(16, 120.0);
        let score = gp.score().unwrap();
        let tl = Timeline::new(&score);
        let points = tl.bars.iter().map(|b| Point { q: b.start, time: 1.0 + b.start * 0.5, locked: false }).collect();
        let audio = Audio { rate: 8000, stereo: (0..8000 * 2 * 36).map(|i| (i as f32 * 0.2).sin() * 0.3).collect() };
        let n = 36 * 50;
        let features = Features {
            beat: vec![0.0; n],
            downbeat: vec![0.0; n],
            chroma: vec![[0.0; 12]; n],
            onset: vec![[0.0; 4]; n],
            beats: (0..70).map(|i| i as f32 * 0.5).collect(),
        };
        let mut confidence = vec![1.0; tl.bars.len()];
        confidence[4..6].fill(0.3);
        confidence[9] = 0.2;
        Project {
            source: LoadedScore { path: "/nowhere/song.gp".into(), gp, score: Arc::new(score), tl: Arc::new(tl) },
            audio: LoadedAudio { name: "song.ogg".into(), bytes: Arc::new(b"OggS-test".to_vec()), audio: Arc::new(audio), embedded: false },
            features: Arc::new(features),
            state: State { points, confidence },
            undo: vec![],
            redo: vec![],
            dirty: false,
            revision: 0,
        }
    }

    #[test]
    fn moving_is_bounded_and_undoable() {
        let mut p = project();
        p.checkpoint();
        p.move_point(3, 100.0);
        assert!(p.points()[3].time < p.points()[4].time && p.points()[3].locked);
        p.undo();
        assert_eq!(p.points()[3].time, 7.0);
        assert!(!p.points()[3].locked);
        p.redo();
        assert!(p.points()[3].time > 8.0);
    }

    #[test]
    fn adding_snaps_to_score_beats() {
        let mut p = project();
        let i = p.add_point(2.1).unwrap();
        assert_eq!((i, p.points()[i].q), (1, 2.0));
        assert_eq!(p.points().len(), 17);
        assert_eq!(p.add_point(2.1), Some(1));
        assert_eq!(p.points().len(), 17);
    }

    #[test]
    fn shifting_moves_by_beats() {
        let mut p = project();
        p.shift(-1.0);
        assert!((p.points()[0].time - 0.5).abs() < 1e-9);
        assert!((p.points()[5].time - 10.5).abs() < 1e-9);
    }

    #[test]
    fn uncertain_stretches_wrap_around() {
        let p = project();
        assert_eq!(p.next_uncertain(0.0), Some(16.0));
        assert_eq!(p.next_uncertain(16.0), Some(36.0));
        assert_eq!(p.next_uncertain(36.0), Some(16.0));
    }

    #[test]
    fn export_reloads_identically_and_protects_the_source() {
        let p = project();
        let dir = std::env::temp_dir().join(format!("strync-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(p.suggested_name());
        p.export(&file, false).unwrap();
        let s = LoadedScore::open(&file).unwrap();
        assert_eq!(s.score.sync.len(), 16);
        assert!(s.score.sync.iter().zip(p.points()).all(|(a, b)| (a.time - b.time).abs() < 1e-4));
        assert_eq!(s.gp.entry(s.score.audio_path.as_ref().unwrap()).unwrap(), b"OggS-test");
        p.export(&file, true).unwrap();
        assert_eq!(LoadedScore::open(&file).unwrap().score.sync.len(), 2);
        let mut q = project();
        q.source.path = file.clone();
        assert!(q.export(&file, false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
