//! The score as it is actually played: repeats expanded, positions in quarter notes.

use crate::gpif::Score;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayedBar {
    /// Index of the written bar.
    pub bar: usize,
    /// How often this written bar was played before.
    pub occurrence: usize,
    /// Quarter notes from the start of the piece.
    pub start: f64,
    pub quarters: f64,
}

/// A beat the listener would tap: quarter notes, or dotted quarters in compound meters.
#[derive(Clone, Copy, Debug)]
pub struct Beat {
    pub played_bar: usize,
    pub index: usize,
    pub q: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub q: f64,
    pub dur: f64,
    pub midi: u8,
    pub track: usize,
    pub tied: bool,
}

#[derive(Clone, Debug)]
pub struct Timeline {
    pub bars: Vec<PlayedBar>,
    pub beats: Vec<Beat>,
    pub events: Vec<Event>,
    /// `(quarter position, bpm)`, always starting at 0.
    pub tempo: Vec<(f64, f64)>,
    pub end_q: f64,
}

/// Order in which written bars are played.
pub fn unroll(score: &Score) -> Vec<usize> {
    let bars = &score.bars;
    // An ending covers its bar and everything after it up to the repeat sign or the next ending.
    let mut endings: Vec<&[u32]> = Vec::with_capacity(bars.len());
    let mut current: &[u32] = &[];
    for (i, b) in bars.iter().enumerate() {
        let previous_closed = i > 0 && bars[i - 1].repeat_end.is_some();
        if !b.endings.is_empty() {
            current = &b.endings;
        } else if previous_closed || b.repeat_start {
            current = &[];
        }
        endings.push(current);
    }

    let limit = bars.len() * 64 + 1024;
    let mut out = Vec::new();
    let (mut i, mut start, mut pass) = (0usize, 0usize, 1u32);
    // Passes already used up at each closing repeat sign.
    let mut used = vec![0u32; bars.len()];
    let mut jumped = false;
    let mut until: Option<&str> = None;
    let find = |name: &str| bars.iter().position(|b| b.targets.iter().any(|t| t == name));

    while i < bars.len() && out.len() < limit {
        let b = &bars[i];
        if b.repeat_start && start != i {
            (start, pass) = (i, 1);
        }
        let skip = !endings[i].is_empty() && !endings[i].contains(&pass);
        if skip {
            i += 1;
            continue;
        }
        out.push(i);

        if jumped && until == Some("Fine") && b.targets.iter().any(|t| t == "Fine") {
            break;
        }
        if jumped {
            let to_coda = |d: &str| b.jumps.iter().any(|j| j == d);
            let dest = match until {
                Some("Coda") if to_coda("DaCoda") => find("Coda"),
                Some("DoubleCoda") if to_coda("DaDoubleCoda") => find("DoubleCoda"),
                _ => None,
            };
            if let Some(d) = dest {
                until = None;
                i = d;
                continue;
            }
        }
        if let Some(count) = b.repeat_end {
            used[i] += 1;
            if used[i] < count {
                pass += 1;
                i = start;
                continue;
            }
            // With several endings the signs before this one are finished for good.
            let more = bars.get(i + 1).is_some_and(|n| !n.endings.is_empty());
            if !more {
                used[start..=i].iter_mut().for_each(|u| *u = 0);
                (start, pass) = (i + 1, 1);
            }
        }
        if !jumped {
            if let Some(j) = b.jumps.iter().find(|j| j.starts_with("DaCapo") || j.starts_with("DaSegno")) {
                let dest = if j.starts_with("DaCapo") {
                    Some(0)
                } else if j.starts_with("DaSegnoSegno") {
                    find("SegnoSegno")
                } else {
                    find("Segno")
                };
                if let Some(d) = dest {
                    jumped = true;
                    until = if j.ends_with("AlDoubleCoda") {
                        Some("DoubleCoda")
                    } else if j.ends_with("AlCoda") {
                        Some("Coda")
                    } else if j.ends_with("AlFine") {
                        Some("Fine")
                    } else {
                        None
                    };
                    used.iter_mut().for_each(|u| *u = 0);
                    (start, pass) = (d, 1);
                    i = d;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

impl Timeline {
    pub fn new(score: &Score) -> Self {
        let mut seen = vec![0usize; score.bars.len()];
        let mut bars = Vec::new();
        let mut q = 0.0;
        for bar in unroll(score) {
            let quarters = score.bars[bar].quarters;
            bars.push(PlayedBar { bar, occurrence: seen[bar], start: q, quarters });
            seen[bar] += 1;
            q += quarters;
        }

        let mut by_bar: Vec<Vec<(usize, &crate::gpif::Note)>> = vec![vec![]; score.bars.len()];
        for (t, track) in score.tracks.iter().enumerate() {
            for n in &track.notes {
                by_bar[n.bar].push((t, n));
            }
        }
        let mut beats = Vec::new();
        let mut events = Vec::new();
        let mut tempo: Vec<(f64, f64)> = Vec::new();
        let mut bpm = score.tempos.first().map_or(120.0, |t| t.bpm);
        for (pi, p) in bars.iter().enumerate() {
            let b = &score.bars[p.bar];
            let step = if b.den == 8 && b.num % 3 == 0 { 1.5 } else if b.den >= 8 { 4.0 / b.den as f64 } else { 1.0 };
            // 5/8, 7/8...: tap eighths only where quarters don't fit.
            let step = if b.den >= 8 && step < 1.0 && b.quarters >= 1.0 && b.quarters.fract() == 0.0 { 1.0 } else { step };
            let count = ((p.quarters / step) - 1e-6).ceil().max(1.0) as usize;
            for k in 0..count {
                beats.push(Beat { played_bar: pi, index: k, q: p.start + k as f64 * step });
            }
            for &(track, n) in &by_bar[p.bar] {
                let start = if b.swing8 { swing(n.start) } else { n.start };
                if start < p.quarters {
                    events.push(Event { q: p.start + start, dur: n.dur, midi: n.midi, track, tied: n.tied });
                }
            }
            // Tempo in force at this written bar, so that repeats fall back to earlier tempos.
            if let Some(t) = score.tempos.iter().rev().find(|t| t.bar < p.bar || (t.bar == p.bar && t.pos <= 0.0)) {
                bpm = t.bpm;
            }
            push_tempo(&mut tempo, p.start, bpm);
            for t in score.tempos.iter().filter(|t| t.bar == p.bar && t.pos > 0.0) {
                bpm = t.bpm;
                push_tempo(&mut tempo, p.start + t.pos * p.quarters, bpm);
            }
        }
        events.sort_by(|a, b| a.q.total_cmp(&b.q));
        Timeline { bars, beats, events, tempo, end_q: q }
    }

    pub fn bpm_at(&self, q: f64) -> f64 {
        let i = self.tempo.partition_point(|t| t.0 <= q + 1e-9);
        self.tempo[i.saturating_sub(1)].1
    }

    /// Seconds from the start of the piece if it were played exactly as written.
    pub fn nominal_seconds(&self, q: f64) -> f64 {
        let mut s = 0.0;
        for (i, &(at, bpm)) in self.tempo.iter().enumerate() {
            let end = self.tempo.get(i + 1).map_or(f64::INFINITY, |t| t.0).min(q);
            if end > at {
                s += (end - at) * 60.0 / bpm;
            }
        }
        s
    }

    pub fn q_of(&self, played_bar: usize, pos: f64) -> f64 {
        match self.bars.get(played_bar) {
            Some(b) => b.start + pos * b.quarters,
            None => self.end_q,
        }
    }

    /// Played bar and fraction within it.
    pub fn bar_pos(&self, q: f64) -> (usize, f64) {
        let i = self.bars.partition_point(|b| b.start <= q + 1e-9).saturating_sub(1);
        let b = &self.bars[i];
        (i, ((q - b.start) / b.quarters).max(0.0))
    }
}

fn push_tempo(v: &mut Vec<(f64, f64)>, q: f64, bpm: f64) {
    if v.last().is_none_or(|l| l.1 != bpm) {
        v.push((q, bpm));
    }
}

fn swing(q: f64) -> f64 {
    let f = q.fract();
    q.floor() + if f < 0.5 { f * 4.0 / 3.0 } else { 2.0 / 3.0 + (f - 0.5) * 2.0 / 3.0 }
}

/// Piecewise-linear map between quarter notes and audio seconds, built from sync points.
#[derive(Clone, Debug)]
pub struct SyncMap {
    /// `(quarter, seconds)`, strictly increasing in both.
    pub points: Vec<(f64, f64)>,
    /// Seconds per quarter after the last point / before the first one.
    tail: f64,
    head: f64,
}

impl SyncMap {
    pub fn new(mut points: Vec<(f64, f64)>, tl: &Timeline) -> Self {
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        points.dedup_by(|b, a| b.0 - a.0 < 1e-6 || b.1 - a.1 < 1e-4);
        if points.is_empty() {
            points.push((0.0, 0.0));
        }
        let nominal = |q| 60.0 / tl.bpm_at(q);
        let slope = |a: (f64, f64), b: (f64, f64)| (b.1 - a.1) / (b.0 - a.0);
        let n = points.len();
        let (head, tail) = if n > 1 {
            (slope(points[0], points[1]), slope(points[n - 2], points[n - 1]))
        } else {
            (nominal(points[0].0), nominal(points[0].0))
        };
        SyncMap { points, head, tail }
    }

    pub fn time(&self, q: f64) -> f64 {
        let p = &self.points;
        let i = p.partition_point(|x| x.0 <= q);
        if i == 0 {
            p[0].1 - (p[0].0 - q) * self.head
        } else if i == p.len() {
            p[i - 1].1 + (q - p[i - 1].0) * self.tail
        } else {
            let (a, b) = (p[i - 1], p[i]);
            a.1 + (q - a.0) * (b.1 - a.1) / (b.0 - a.0)
        }
    }

    pub fn quarter(&self, t: f64) -> f64 {
        let p = &self.points;
        let i = p.partition_point(|x| x.1 <= t);
        if i == 0 {
            p[0].0 - (p[0].1 - t) / self.head
        } else if i == p.len() {
            p[i - 1].0 + (t - p[i - 1].1) / self.tail
        } else {
            let (a, b) = (p[i - 1], p[i]);
            a.0 + (t - a.1) * (b.0 - a.0) / (b.1 - a.1)
        }
    }
}
