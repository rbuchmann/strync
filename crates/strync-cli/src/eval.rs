//! Compares the aligner with hand-synced files.

use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use strync_core::{align, audio::{guitar_pro_offset, Audio}, features::Features, gpif::GpFile, timeline::{SyncMap, Timeline}};

pub struct Item {
    pub name: String,
    pub score: strync_core::gpif::Score,
    pub tl: Timeline,
    pub features: Features,
    pub offset: f64,
}

pub struct Outcome {
    /// Our time minus the reference, per played bar.
    pub errors: Vec<f64>,
    pub confidence: Vec<f32>,
    pub slips: usize,
    pub ratio: f64,
    /// `(played bar, error in beats, seconds)`.
    pub trace: Vec<(usize, f64, f64)>,
}

pub fn features_cached(gp: &GpFile, path: &str, cache: &Path, model: Option<&Path>) -> Result<Features> {
    let id = path.rsplit('/').next().unwrap();
    let suffix = if model.is_some() { "full" } else { "small" };
    let file = cache.join(format!("{id}.{suffix}"));
    if let Some(f) = std::fs::read(&file).ok().and_then(|b| Features::from_bytes(&b)) {
        return Ok(f);
    }
    let audio = Audio::decode(gp.entry(path)?, path)?;
    let f = Features::analyze(&audio, model.map(std::fs::read).transpose()?)?;
    std::fs::create_dir_all(cache)?;
    std::fs::write(&file, f.to_bytes())?;
    Ok(f)
}

/// Read a manifest: one path per line; `#` starts a comment.
pub fn load(manifest: &Path, cache: &Path, model: Option<&Path>) -> Result<Vec<Item>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in std::fs::read_to_string(manifest)?.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let path = PathBuf::from(line);
        let gp = GpFile::load(&path)?;
        let score = gp.score()?;
        let audio = score.audio_path.clone().ok_or_else(|| anyhow!("{line}: no audio"))?;
        if !seen.insert(audio.clone()) {
            continue;
        }
        let features = features_cached(&gp, &audio, cache, model)?;
        out.push(Item {
            name: path.file_stem().unwrap().to_string_lossy().into_owned(),
            tl: Timeline::new(&score),
            offset: guitar_pro_offset(&gp.entry(&audio)?),
            score,
            features,
        });
    }
    Ok(out)
}

pub fn run(item: &Item, p: &align::Params, baseline: bool) -> Result<Outcome> {
    let Item { score, tl, features, offset, .. } = item;
    let truth: Vec<(f64, f64)> = score.sync.iter().map(|s| (tl.q_of(s.played_bar, s.pos), s.time - offset)).collect();
    let (first, last) = (truth[0].0, truth[truth.len() - 1].0);
    let truth = SyncMap::new(truth, tl);
    let (ours, confidence) = if baseline {
        (align::baseline(score, tl, features), vec![1.0; tl.bars.len()])
    } else {
        let a = align::align(score, tl, features, &[], p)?;
        (a.beats, a.confidence)
    };
    let mut o = Outcome { errors: vec![], confidence: vec![], slips: 0, ratio: 0.0, trace: vec![] };
    for (i, (b, c)) in tl.bars.iter().zip(confidence).enumerate() {
        if b.start < first - 1e-6 || b.start > last + 1e-6 {
            continue;
        }
        let t = truth.time(b.start);
        let e = align::interpolate(&ours, b.start) - t;
        let beat = truth.time(b.start + 1.0) - t;
        o.trace.push((i + 1, e / beat, t));
        o.slips += usize::from(e.abs() > 0.45 * beat);
        o.errors.push(e);
        o.confidence.push(c);
    }
    o.ratio = (truth.time(last) - truth.time(first)) / (tl.nominal_seconds(last) - tl.nominal_seconds(first)).max(1e-6);
    Ok(o)
}

pub fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
}
pub fn within(v: &[f64], s: f64) -> f64 {
    100.0 * v.iter().filter(|e| e.abs() <= s).count() as f64 / v.len().max(1) as f64
}
