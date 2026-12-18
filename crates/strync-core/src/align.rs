//! Finds when each beat of the score is played.
//!
//! This is a hidden Markov model with explicit durations, solved by Viterbi. The hidden state is
//! (score beat, audio frame, length of the beat that just ended). Evidence comes from the beat
//! tracker, from pitch classes, and from attacks; transitions penalise sudden tempo changes
//! relative to the tempo written in the score. It runs twice: coarsely over the whole recording,
//! then at full resolution close to that first path.

use crate::features::{Features, BANDS, FPS};
use crate::gpif::{Score, SyncPoint};
use crate::timeline::Timeline;
use anyhow::{bail, Result};
use rayon::prelude::*;

#[derive(Clone, Debug)]
pub struct Params {
    pub beat: f32,
    pub downbeat: f32,
    pub chroma: f32,
    pub onset: f32,
    pub drums: f32,
    /// Cost of changing tempo from one beat to the next.
    pub tempo_change: f32,
    /// Cost of straying from the written tempo.
    pub tempo_prior: f32,
    /// Cost per second of audio left over before or after the score.
    pub unused: f32,
    /// Tempo prior of the very first pass, before the recording's speed is known.
    pub rough_prior: f32,
    /// Trust in detected beats while the score is silent, 0 to 1.
    pub rest: f32,
    pub smooth: f64,
    /// Systematic offset of the beat tracker in seconds.
    pub bias: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            beat: 1.0,
            downbeat: 1.2,
            chroma: 16.0,
            onset: 0.15,
            drums: 0.3,
            tempo_change: 60.0,
            tempo_prior: 3.0,
            unused: 0.02,
            rough_prior: 5.0,
            rest: 0.4,
            smooth: 1.0,
            bias: -0.007,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Alignment {
    /// `(quarter position, seconds)` for every score beat and the end of the score.
    pub beats: Vec<(f64, f64)>,
    /// Per played bar, 0 (guess) to 1 (certain).
    pub confidence: Vec<f32>,
}

/// A grid point of the score, and what happens between it and the next one.
#[derive(Clone)]
struct Node {
    q: f64,
    /// Beat strength: none (a user anchor between beats), beat, or downbeat.
    kind: Kind,
    /// Length of the following segment when played as written, in seconds.
    nominal: f64,
    chroma: [[f32; 12]; 2],
    /// `(fraction of the segment, band, weight)`.
    onsets: Vec<(f32, usize, f32)>,
    fixed: Option<f64>,
    /// How much to trust detected beats here: less in bars where the score is silent.
    weight: f32,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Off,
    Beat,
    Down,
}

/// Seconds of silence assumed around the recording, so the score may overhang it.
const PAD: f64 = 8.0;

/// `fixed` are sync points the user has pinned.
pub fn align(score: &Score, tl: &Timeline, f: &Features, fixed: &[SyncPoint], p: &Params) -> Result<Alignment> {
    if f.len() < 100 {
        bail!("The recording is too short to align.");
    }
    if !tl.events.iter().any(|e| !e.tied) {
        bail!("This score has no notes to align.");
    }
    let mut pins: Vec<(f64, f64)> = fixed.iter().map(|s| (tl.q_of(s.played_bar, s.pos), s.time)).collect();
    pins.sort_by(|a, b| a.0.total_cmp(&b.0));
    if pins.windows(2).any(|w| w[1].1 <= w[0].1) {
        bail!("Two locked sync points are in the wrong order.");
    }

    // Coarse pass: two beats per step, 80 ms frames, the whole recording.
    let coarse = nodes(score, tl, &pins, 2, p);
    let obs = Obs::new(f, 4, p);
    let rough = viterbi(&coarse, &obs, &Params { tempo_prior: p.rough_prior, ..p.clone() }, None, 1.0);
    // Recording speed relative to the score, from the beats with clear evidence.
    let speed = typical_speed(&coarse, &obs, &rough);
    let path = viterbi(&coarse, &obs, p, None, speed);
    let guide: Vec<(f64, f64)> = coarse.iter().zip(&path).map(|(n, &t)| (n.q, obs.seconds(t))).collect();

    let fine = nodes(score, tl, &pins, 1, p);
    let obs = Obs::new(f, 1, p);
    let centre: Vec<f64> = fine.iter().map(|n| interpolate(&guide, n.q)).collect();
    let path = viterbi(&fine, &obs, p, Some((&centre, 1.5)), speed);

    let times = refine(&fine, &obs, &path, p);
    let confidence = confidence(tl, &fine, &obs, &path);
    let beats = fine.iter().zip(times).map(|(n, t)| (n.q, t)).collect();
    Ok(Alignment { beats, confidence })
}

/// One sync point per played bar.
pub fn bar_points(tl: &Timeline, a: &Alignment) -> Vec<SyncPoint> {
    tl.bars
        .iter()
        .enumerate()
        .map(|(i, b)| SyncPoint { played_bar: i, pos: 0.0, time: interpolate(&a.beats, b.start) })
        .collect()
}

/// Drop points that the remaining ones already predict to within `tolerance` seconds.
pub fn thin(tl: &Timeline, points: &[SyncPoint], tolerance: f64) -> Vec<SyncPoint> {
    let p: Vec<(f64, f64)> = points.iter().map(|s| (tl.q_of(s.played_bar, s.pos), s.time)).collect();
    let mut keep = vec![];
    let mut a = 0;
    while a < p.len() {
        keep.push(points[a].clone());
        // Furthest point reachable in a straight line.
        let fits = |b: usize| (a + 1..b).all(|i| (interpolate(&[p[a], p[b]], p[i].0) - p[i].1).abs() <= tolerance);
        let mut b = a + 1;
        while b + 1 < p.len() && fits(b + 1) {
            b += 1;
        }
        a = b;
    }
    keep
}

pub fn interpolate(m: &[(f64, f64)], q: f64) -> f64 {
    let i = m.partition_point(|x| x.0 <= q).clamp(1, m.len() - 1);
    let (a, b) = (m[i - 1], m[i]);
    a.1 + (q - a.0) * (b.1 - a.1) / (b.0 - a.0)
}

fn nodes(score: &Score, tl: &Timeline, pins: &[(f64, f64)], stride: usize, p: &Params) -> Vec<Node> {
    let mut sounding = vec![false; tl.bars.len()];
    for e in &tl.events {
        sounding[tl.bar_pos(e.q).0] = true;
    }
    let mut grid: Vec<(f64, Kind)> = tl
        .beats
        .iter()
        .filter(|b| b.index % stride == 0)
        .map(|b| (b.q, if b.index == 0 { Kind::Down } else { Kind::Beat }))
        .collect();
    grid.push((tl.end_q, Kind::Off));
    for &(q, _) in pins {
        let i = grid.partition_point(|g| g.0 < q - 1e-6);
        if grid.get(i).is_none_or(|g| (g.0 - q).abs() > 1e-6) {
            // A nearly coincident beat would leave a segment shorter than a frame.
            grid.insert(i, (q, Kind::Off));
        }
    }

    let mut out: Vec<Node> = grid
        .iter()
        .enumerate()
        .map(|(i, &(q, kind))| {
            let next = grid.get(i + 1).map_or(q, |g| g.0);
            Node {
                q,
                kind,
                nominal: tl.nominal_seconds(next) - tl.nominal_seconds(q),
                chroma: [[0.0; 12]; 2],
                onsets: vec![],
                weight: if sounding[tl.bar_pos(q).0] { 1.0 } else { p.rest },
                fixed: pins.iter().find(|p| (p.0 - q).abs() < 1e-6).map(|p| p.1),
            }
        })
        .collect();

    for e in &tl.events {
        let drums = score.tracks[e.track].drums;
        let i = grid.partition_point(|g| g.0 <= e.q + 1e-9).saturating_sub(1);
        if i + 1 >= grid.len() {
            continue;
        }
        let seg = |i: usize| (grid[i].0, grid[i + 1].0 - grid[i].0);
        if !e.tied {
            let (start, len) = seg(i);
            let frac = ((e.q - start) / len) as f32;
            let (band, w) = match (drums, e.midi) {
                (false, _) => (0, 0.0),
                (true, 35 | 36) => (1, 1.0),
                (true, 37..=40) => (2, 1.0),
                (true, 42 | 44 | 46 | 49 | 51..=53 | 55 | 57 | 59) => (3, 0.3),
                _ => (0, 0.5),
            };
            if !out[i].onsets.iter().any(|o| (o.0 - frac).abs() < 1e-3 && o.1 == band) {
                out[i].onsets.push((frac, band, w));
            }
        }
        if !drums {
            let end = e.q + e.dur;
            let mut j = i;
            while j + 1 < grid.len() && grid[j].0 < end {
                let (start, len) = seg(j);
                for (h, c) in out[j].chroma.iter_mut().enumerate() {
                    let (a, b) = (start + len * h as f64 / 2.0, start + len * (h + 1) as f64 / 2.0);
                    let w = ((end.min(b) - e.q.max(a)) / (b - a)).max(0.0) as f32;
                    // The note itself and its strongest overtones (octave, fifth, third).
                    for (step, gain) in [(0, 1.0), (7, 0.3), (4, 0.1)] {
                        c[(e.midi as usize + step) % 12] += w * gain;
                    }
                }
                j += 1;
            }
        }
    }
    for n in &mut out {
        for c in &mut n.chroma {
            // Compress, so doubled parts don't drown the others.
            c.iter_mut().for_each(|v| *v = v.sqrt());
            let norm = c.iter().map(|v| v * v).sum::<f32>().sqrt();
            if norm > 0.0 {
                c.iter_mut().for_each(|v| *v /= norm);
            }
        }
    }
    out
}

/// Audio evidence at one time resolution, padded with neutral frames on both sides.
struct Obs {
    fps: f64,
    pad: usize,
    n: usize,
    beat: Vec<f32>,
    down: Vec<f32>,
    /// Running sum, so any segment's average is two lookups.
    chroma: Vec<[f32; 12]>,
    onset: Vec<[f32; BANDS]>,
}

impl Obs {
    fn new(f: &Features, step: usize, p: &Params) -> Self {
        let fps = FPS / step as f64;
        let pad = (PAD * fps) as usize;
        let len = f.len().div_ceil(step);
        let n = len + 2 * pad;
        let squash = |v: f32| v.clamp(-6.0, 6.0) / 6.0;
        // The best frame nearby counts, at a small discount, so a peak between frames isn't lost.
        let pool = |x: &[f32], i: usize| {
            let reach = if step == 1 { 1 } else { step as isize / 2 };
            let c = (i * step) as isize;
            (c - reach..=c + reach)
                .filter_map(|j| Some(squash(*x.get(usize::try_from(j).ok()?)?) - if step == 1 && j != c { 0.15 } else { 0.0 }))
                .fold(-1.0, f32::max)
        };
        let mut o = Obs {
            fps,
            pad,
            n,
            beat: vec![-1.0 * p.beat; n],
            down: vec![-1.0 * p.downbeat; n],
            chroma: vec![[0.0; 12]; n + 1],
            onset: vec![[0.0; BANDS]; n],
        };
        for i in 0..len {
            o.beat[pad + i] = p.beat * pool(&f.beat, i);
            o.down[pad + i] = p.downbeat * pool(&f.downbeat, i);
            for b in 0..BANDS {
                o.onset[pad + i][b] =
                    (i * step..(i + 1) * step).filter_map(|j| f.onset.get(j)).map(|v| v[b]).fold(-1.0, f32::max);
            }
        }
        for i in 0..n {
            let mut c = [0f32; 12];
            if i >= pad && i < pad + len {
                for j in (i - pad) * step..((i - pad + 1) * step).min(f.len()) {
                    for k in 0..12 {
                        c[k] += f.chroma[j][k] / step as f32;
                    }
                }
            }
            for k in 0..12 {
                o.chroma[i + 1][k] = o.chroma[i][k] + c[k];
            }
        }
        o
    }

    fn seconds(&self, frame: usize) -> f64 {
        (frame as f64 - self.pad as f64) / self.fps
    }
    fn frame(&self, s: f64) -> usize {
        (s * self.fps + self.pad as f64).round().clamp(0.0, (self.n - 1) as f64) as usize
    }

    fn point(&self, n: &Node, t: usize) -> f32 {
        match n.kind {
            Kind::Off => 0.0,
            Kind::Beat => n.weight * (self.beat[t] - 0.3 * self.down[t]),
            Kind::Down => n.weight * (self.beat[t] + self.down[t]),
        }
    }

    /// How well the audio from `a` to `b` sounds like the segment after `n`.
    fn segment(&self, n: &Node, a: usize, b: usize, p: &Params) -> f32 {
        let mid = (a + b) / 2;
        let mut s = 0.0;
        for (c, (x, y)) in n.chroma.iter().zip([(a, mid), (mid, b)]) {
            if y > x {
                let (u, v) = (&self.chroma[x], &self.chroma[y]);
                let dot: f32 = (0..12).map(|k| c[k] * (v[k] - u[k])).sum();
                s += 0.5 * p.chroma * dot / (y - x) as f32;
            }
        }
        for &(frac, band, w) in &n.onsets {
            let t = a + (frac * (b - a) as f32).round() as usize;
            let w = if w == 0.0 { p.onset } else { p.drums * w };
            s += w * self.onset[t.min(self.n - 1)][band];
        }
        s
    }
}

/// Median of actual over written beat length.
fn typical_speed(nodes: &[Node], obs: &Obs, path: &[usize]) -> f64 {
    let mut r: Vec<f64> = (0..nodes.len() - 1)
        .filter(|&k| nodes[k].weight == 1.0 && nodes[k].nominal > 1e-6)
        .map(|k| (path[k + 1] - path[k]) as f64 / obs.fps / nodes[k].nominal)
        .collect();
    r.sort_by(f64::total_cmp);
    r.get(r.len() / 2).copied().unwrap_or(1.0).clamp(0.5, 2.0)
}

/// Best frame for every node. `near` limits the search to within some seconds of given times.
fn viterbi(nodes: &[Node], obs: &Obs, p: &Params, near: Option<(&[f64], f64)>, speed: f64) -> Vec<usize> {
    // Per node: first allowed frame and number of frames.
    let windows: Vec<(usize, usize)> = nodes
        .iter()
        .enumerate()
        .map(|(k, n)| match (n.fixed, near) {
            (Some(t), _) => (obs.frame(t), 1),
            (None, Some((c, r))) => {
                let (lo, hi) = (obs.frame(c[k] - r), obs.frame(c[k] + r));
                (lo, hi - lo + 1)
            }
            _ => (0, obs.n),
        })
        .collect();
    // Allowed lengths of the segment leading to node k.
    let spans: Vec<(usize, usize)> = (0..nodes.len())
        .map(|k| {
            let (x, shrink, stretch) = match near {
                _ if k == 0 => (1.0, 0.5, 2.0),
                // The coarse path already tells roughly how long this beat is.
                Some((c, _)) => ((c[k] - c[k - 1]) * obs.fps, 0.6, 1.6),
                None => (nodes[k - 1].nominal * speed * obs.fps, 0.5, 2.0),
            };
            let lo = (x * shrink).floor().max(1.0) as usize;
            (lo, ((x * stretch).ceil() as usize).max(lo + 1) - lo + 1)
        })
        .collect();

    // Anchors further apart than the tempo limits allow must not make the problem unsolvable.
    const BAD: f32 = -1e6;
    let frames_s = 1.0 / obs.fps as f32;
    let (w0, n0) = windows[0];
    let mut prev: Vec<f32> = (0..n0)
        .flat_map(|i| {
            let t = w0 + i;
            let lead = t.saturating_sub(obs.pad) as f32 * frames_s;
            let v = obs.point(&nodes[0], t) - p.unused * lead;
            std::iter::repeat_n(v, spans[0].1)
        })
        .collect();
    let mut back: Vec<Vec<u16>> = vec![vec![]];

    for k in 1..nodes.len() {
        let (pw, pn) = windows[k - 1];
        let (w, n) = windows[k];
        let (dlo, dn) = spans[k];
        let (plo, pdn) = spans[k - 1];
        let x = nodes[k - 1].nominal * obs.fps;
        let px = if k >= 2 { nodes[k - 2].nominal * obs.fps } else { 0.0 };
        // Transition costs depend only on the two lengths.
        let trans: Vec<Vec<(u16, f32)>> = (0..dn)
            .map(|i| {
                let d = (dlo + i) as f64;
                (0..pdn)
                    .filter_map(|j| {
                        if k < 2 {
                            return (j == 0).then_some((0, 0.0));
                        }
                        let pd = (plo + j) as f64;
                        let change = ((d / x).ln() - (pd / px).ln()).abs();
                        // Lengths are whole frames; that rounding is not a tempo change.
                        let change = (change - 0.5 / d - 0.5 / pd).max(0.0) as f32;
                        (change < 0.35).then_some((j as u16, p.tempo_change * change * change))
                    })
                    .collect()
            })
            .collect();
        let prior: Vec<f32> =
            (0..dn).map(|i| p.tempo_prior * (((dlo + i) as f64 / (x * speed)).ln() as f32).powi(2)).collect();

        let mut cur = vec![BAD * 2.0; n * dn];
        let mut bp = vec![0u16; n * dn];
        cur.par_chunks_mut(dn).zip(bp.par_chunks_mut(dn)).enumerate().with_min_len(32).for_each(|(i, (c, b))| {
            let t = w + i;
            let here = obs.point(&nodes[k], t);
            for di in 0..dn {
                let Some(from) = t.checked_sub(dlo + di).filter(|f| (pw..pw + pn).contains(f)) else { continue };
                let row = &prev[(from - pw) * pdn..(from - pw + 1) * pdn];
                let (mut best, mut arg) = (f32::NEG_INFINITY, 0);
                for &(j, cost) in &trans[di] {
                    let v = row[j as usize] - cost;
                    if v > best {
                        (best, arg) = (v, j);
                    }
                }
                c[di] = best + here + obs.segment(&nodes[k - 1], from, t, p) - prior[di];
                b[di] = arg;
            }
        });
        // Only reachable with odd anchors: jump straight from the best earlier state.
        if cur.iter().all(|v| *v <= BAD) {
            cur.fill(BAD);
            bp.fill(u16::MAX);
        }
        prev = cur;
        back.push(bp);
    }

    let last = nodes.len() - 1;
    let dn = spans[last].1;
    let audio_end = obs.n - obs.pad;
    let (mut i, mut d) = (0, 0);
    let mut best = f32::NEG_INFINITY;
    for (idx, v) in prev.iter().enumerate() {
        let t = windows[last].0 + idx / dn;
        let v = v - p.unused * audio_end.saturating_sub(t) as f32 * frames_s;
        if v > best {
            (best, i, d) = (v, idx / dn, idx % dn);
        }
    }
    let mut path = vec![0; nodes.len()];
    path[last] = windows[last].0 + i;
    for k in (1..nodes.len()).rev() {
        let (w, n) = windows[k];
        let i = (path[k] - w).min(n - 1);
        let arg = back[k][i * spans[k].1 + d];
        let (pw, pn) = windows[k - 1];
        if arg == u16::MAX {
            path[k - 1] = path[k].saturating_sub(spans[k].0 + spans[k].1 / 2).clamp(pw, pw + pn - 1);
            d = spans[k - 1].1 / 2;
        } else {
            path[k - 1] = (path[k] - (spans[k].0 + d)).clamp(pw, pw + pn - 1);
            d = arg as usize;
        }
    }
    path
}

/// Turn frames into seconds: take sub-frame beat positions where the beat is clear, and let the
/// tempo curve carry the beats that aren't.
fn refine(nodes: &[Node], obs: &Obs, path: &[usize], p: &Params) -> Vec<f64> {
    let n = nodes.len();
    let mut target = vec![0.0; n];
    let mut weight = vec![0.0; n];
    for (k, node) in nodes.iter().enumerate() {
        let t = path[k];
        (target[k], weight[k]) = (obs.seconds(t), 0.05);
        if let Some(x) = node.fixed {
            (target[k], weight[k]) = (x, 1e6);
        } else if node.kind != Kind::Off {
            let at = |i: usize| obs.beat.get(i).copied().unwrap_or(-p.beat) as f64;
            let peak = (t.saturating_sub(1)..=t + 1).max_by(|a, b| at(*a).total_cmp(&at(*b))).unwrap();
            let strength = (at(peak) / p.beat.max(1e-6) as f64 + 1.0) / 2.0;
            if strength > 0.4 && peak > 0 {
                let (a, b, c) = (at(peak - 1), at(peak), at(peak + 1));
                let curve = a - 2.0 * b + c;
                let sub = if curve < -1e-6 { (0.5 * (a - c) / curve).clamp(-0.5, 0.5) } else { 0.0 };
                target[k] = (peak as f64 + sub - obs.pad as f64) / obs.fps + p.bias;
                weight[k] = strength;
            }
        }
    }
    smooth(nodes, &target, &weight, p.smooth)
}

/// Least squares: stay near `target`, with as little change of tempo ratio as possible.
fn smooth(nodes: &[Node], target: &[f64], weight: &[f64], lambda: f64) -> Vec<f64> {
    let n = target.len();
    // Symmetric band matrix with two off-diagonals.
    let mut a = vec![[0f64; 3]; n];
    let mut b: Vec<f64> = (0..n).map(|i| target[i] * weight[i]).collect();
    for i in 0..n {
        a[i][0] += weight[i];
    }
    for k in 1..n.saturating_sub(1) {
        let (x, y) = (nodes[k - 1].nominal, nodes[k].nominal);
        if x < 1e-6 || y < 1e-6 {
            continue;
        }
        let s = 0.5 * (x + y);
        let c = [s / x, -(s / x + s / y), s / y];
        for i in 0..3 {
            for j in i..3 {
                a[k - 1 + i][j - i] += lambda * c[i] * c[j];
            }
        }
    }
    for i in 0..n {
        for j in 1..3.min(n - i) {
            let f = a[i][j] / a[i][0];
            for m in j..3 {
                a[i + j][m - j] -= f * a[i][m];
            }
            b[i + j] -= f * b[i];
        }
    }
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let mut v = b[i];
        for j in 1..3.min(n - i) {
            v -= a[i][j] * x[i + j];
        }
        x[i] = v / a[i][0];
    }
    x
}

fn confidence(tl: &Timeline, nodes: &[Node], obs: &Obs, path: &[usize]) -> Vec<f32> {
    let mut acc = vec![(0f32, 0f32); tl.bars.len()];
    for k in 0..nodes.len() - 1 {
        let (a, b) = (path[k], path[k + 1]);
        let bar = tl.bar_pos(nodes[k].q).0;
        let beat = if nodes[k].kind == Kind::Off { continue } else { (obs.beat[a] + 1.0) / 2.0 };
        let mut sim = 0.0;
        for c in &nodes[k].chroma {
            sim += 0.5 * (0..12).map(|i| c[i] * (obs.chroma[b][i] - obs.chroma[a][i])).sum::<f32>() / (b - a).max(1) as f32;
        }
        acc[bar].0 += 0.6 * beat + 0.4 * sim;
        acc[bar].1 += 1.0;
    }
    acc.iter().map(|(s, n)| (s / n.max(1.0)).clamp(0.0, 1.0)).collect()
}

/// The plain method the model has to beat: dynamic time warping on pitch classes, then moving
/// each beat to the nearest detected one.
pub fn baseline(score: &Score, tl: &Timeline, f: &Features) -> Vec<(f64, f64)> {
    let ns = nodes(score, tl, &[], 1, &Params::default());
    let total = tl.nominal_seconds(tl.end_q);
    let cols = f.len() / 5;
    let rows = (total * 10.0) as usize + 1;
    let audio: Vec<[f32; 12]> =
        (0..cols).map(|i| std::array::from_fn(|k| (0..5).map(|j| f.chroma[i * 5 + j][k]).sum::<f32>() / 5.0)).collect();
    let starts: Vec<f64> = ns.iter().map(|n| tl.nominal_seconds(n.q)).collect();
    let mut cost = vec![f32::INFINITY; rows * cols];
    let mut step = vec![0u8; rows * cols];
    for r in 0..rows {
        let s = r as f64 / 10.0;
        let k = starts.partition_point(|x| *x <= s).saturating_sub(1).min(ns.len() - 2);
        let half = usize::from(s - starts[k] > ns[k].nominal / 2.0);
        for c in 0..cols {
            let local = 1.0 - (0..12).map(|i| ns[k].chroma[half][i] * audio[c][i]).sum::<f32>();
            let mut best = (if r == 0 { 0.0 } else { f32::INFINITY }, 0u8);
            if r > 0 {
                for (m, (dr, dc, w)) in [(1, 1, 1.0), (1, 2, 1.0), (2, 1, 2.0)].into_iter().enumerate() {
                    if r >= dr && c >= dc {
                        let v = cost[(r - dr) * cols + c - dc] + local * (w - 1.0);
                        if v < best.0 {
                            best = (v, m as u8 + 1);
                        }
                    }
                }
            }
            cost[r * cols + c] = best.0 + local;
            step[r * cols + c] = best.1;
        }
    }
    let last = (rows - 1) * cols;
    let mut c = (0..cols).min_by(|a, b| cost[last + a].total_cmp(&cost[last + b])).unwrap_or(0);
    let mut r = rows - 1;
    let mut warp = vec![(r as f64 / 10.0, c as f64 / 10.0)];
    while r > 0 {
        let (dr, dc) = match step[r * cols + c] {
            1 => (1, 1),
            2 => (1, 2),
            3 => (2, 1),
            _ => break,
        };
        (r, c) = (r - dr, c - dc);
        warp.push((r as f64 / 10.0, c as f64 / 10.0));
    }
    warp.reverse();
    ns.iter()
        .zip(starts)
        .map(|(n, s)| {
            let t = if warp.len() > 1 { interpolate(&warp, s) } else { s };
            let i = f.beats.partition_point(|b| (*b as f64) < t);
            let near = [i.wrapping_sub(1), i]
                .iter()
                .filter_map(|&j| f.beats.get(j))
                .map(|b| *b as f64)
                .min_by(|a, b| (a - t).abs().total_cmp(&(b - t).abs()));
            (n.q, near.unwrap_or(t))
        })
        .collect()
}
