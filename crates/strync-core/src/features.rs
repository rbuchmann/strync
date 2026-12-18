//! What the aligner knows about the audio, sampled 50 times per second.

use crate::audio::{resample, Audio};
use anyhow::{anyhow, Result};
use beat_this::{BeatThis, Model, Tensor};
use rayon::prelude::*;
use realfft::RealFftPlanner;
use rten::{Model as Graph, NodeId, ValueView};
use rten_tensor::Layout;
use std::collections::HashMap;

pub const FPS: f64 = 50.0;
const RATE: usize = 22050;
const HOP: usize = RATE / 50;

static MEL_MODEL: &[u8] = include_bytes!("../models/mel_spectrogram.onnx");
static BEAT_MODEL: &[u8] = include_bytes!("../models/beat_this_small.onnx");

/// Onset bands: everything, kick, snare, cymbals.
pub const BANDS: usize = 4;

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Features {
    pub beat: Vec<f32>,
    pub downbeat: Vec<f32>,
    /// Unit-length (or zero, when silent) pitch-class vectors.
    pub chroma: Vec<[f32; 12]>,
    /// Attack strength relative to the surroundings.
    pub onset: Vec<[f32; BANDS]>,
    /// Detected beats in seconds, for display and snapping.
    pub beats: Vec<f32>,
}

impl Features {
    pub fn len(&self) -> usize {
        self.beat.len()
    }
    pub fn is_empty(&self) -> bool {
        self.beat.is_empty()
    }

    /// Analyse audio with the built-in beat model, or another one given as ONNX bytes.
    pub fn analyze(audio: &Audio, beat_model: Option<Vec<u8>>) -> Result<Self> {
        let mono = resample(&audio.mono(), audio.rate, RATE as u32);
        let (spectral, beats) = rayon::join(
            || (chroma(&mono), onsets(&mono)),
            || -> Result<_> {
                let beat = match beat_model {
                    Some(m) => Graph::load(m)?,
                    None => Graph::load_static_slice(BEAT_MODEL)?,
                };
                let mut bt = BeatThis::from_models(Rten(Graph::load_static_slice(MEL_MODEL)?), Rten(beat));
                bt.analyze_audio(&mono, RATE as u32)
            },
        );
        let b = beats?;
        let n = b.beat_logits.len();
        let (mut chroma, mut onset) = spectral;
        chroma.resize(n, [0.0; 12]);
        onset.resize(n, [0.0; BANDS]);
        Ok(Features { beat: b.beat_logits, downbeat: b.downbeat_logits, chroma, onset, beats: b.beats })
    }

    /// Flat little-endian dump, used to cache analyses while evaluating.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = vec![self.len() as f32, self.beats.len() as f32];
        v.extend(&self.beat);
        v.extend(&self.downbeat);
        v.extend(self.chroma.iter().flatten());
        v.extend(self.onset.iter().flatten());
        v.extend(&self.beats);
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let v: Vec<f32> = b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
        let (n, m) = (*v.first()? as usize, *v.get(1)? as usize);
        if v.len() != 2 + n * (14 + BANDS) + m {
            return None;
        }
        let v = &v[2..];
        Some(Features {
            beat: v[..n].to_vec(),
            downbeat: v[n..2 * n].to_vec(),
            chroma: v[2 * n..14 * n].chunks_exact(12).map(|c| c.try_into().unwrap()).collect(),
            onset: v[14 * n..(14 + BANDS) * n].chunks_exact(BANDS).map(|c| c.try_into().unwrap()).collect(),
            beats: v[(14 + BANDS) * n..].to_vec(),
        })
    }
}

/// Magnitude spectra of centred, Hann-windowed frames.
fn spectra<T: Send>(x: &[f32], size: usize, f: impl Fn(&[f32]) -> T + Sync) -> Vec<T> {
    let fft = RealFftPlanner::<f32>::new().plan_fft_forward(size);
    let window: Vec<f32> =
        (0..size).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / size as f32).cos()).collect();
    (0..x.len() / HOP + 1)
        .into_par_iter()
        .map_init(
            || (fft.make_input_vec(), fft.make_output_vec(), vec![0f32; size / 2 + 1]),
            |(inp, out, mag), i| {
                let start = (i * HOP) as isize - size as isize / 2;
                for (j, v) in inp.iter_mut().enumerate() {
                    let s = start + j as isize;
                    *v = if s >= 0 { x.get(s as usize).copied().unwrap_or(0.0) * window[j] } else { 0.0 };
                }
                let _ = fft.process(inp, out);
                for (m, c) in mag.iter_mut().zip(out.iter()) {
                    *m = c.norm() * 2.0 / size as f32;
                }
                f(mag)
            },
        )
        .collect()
}

fn chroma(x: &[f32]) -> Vec<[f32; 12]> {
    const SIZE: usize = 4096;
    let bin_hz = RATE as f32 / SIZE as f32;
    // Each bin's pitch class and how close it is to that semitone's centre.
    let map: Vec<Option<(usize, f32)>> = (0..=SIZE / 2)
        .map(|b| {
            let hz = b as f32 * bin_hz;
            if !(60.0..2500.0).contains(&hz) {
                return None;
            }
            let p = 69.0 + 12.0 * (hz / 440.0).log2();
            let off = p - p.round();
            Some((p.round() as usize % 12, (-0.5 * (off / 0.25).powi(2)).exp()))
        })
        .collect();
    spectra(x, SIZE, |mag| {
        let mut c = [0f32; 12];
        for b in 1..mag.len() - 1 {
            // Only spectral peaks: drops most of the drums' broadband noise.
            if let (Some((pc, w)), true) = (map[b], mag[b] >= mag[b - 1] && mag[b] >= mag[b + 1]) {
                c[pc] += w * (1.0 + 1000.0 * mag[b]).ln();
            }
        }
        let norm = c.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 0.5 { c.map(|v| v / norm) } else { [0.0; 12] }
    })
}

fn onsets(x: &[f32]) -> Vec<[f32; BANDS]> {
    const SIZE: usize = 1024;
    let bin = |hz: f32| (hz * SIZE as f32 / RATE as f32) as usize;
    let ranges = [(1, SIZE / 2), (bin(30.0).max(1), bin(130.0)), (bin(180.0), bin(2500.0)), (bin(6000.0), SIZE / 2)];
    let logs = spectra(x, SIZE, |m| m.iter().map(|v| (1.0 + 1000.0 * v).ln()).collect::<Vec<f32>>());
    let mut flux = vec![[0f32; BANDS]; logs.len()];
    for i in 1..logs.len() {
        for (b, &(lo, hi)) in ranges.iter().enumerate() {
            flux[i][b] = (lo..=hi).map(|k| (logs[i][k] - logs[i - 1][k]).max(0.0)).sum::<f32>() / (hi - lo + 1) as f32;
        }
    }
    // Normalise against about two seconds of context, so quiet passages count too.
    let mut out = flux.clone();
    for b in 0..BANDS {
        let mut sum = vec![0f64; flux.len() + 1];
        let mut sq = sum.clone();
        for i in 0..flux.len() {
            let v = flux[i][b] as f64;
            sum[i + 1] = sum[i] + v;
            sq[i + 1] = sq[i] + v * v;
        }
        for i in 0..flux.len() {
            let (lo, hi) = (i.saturating_sub(50), (i + 51).min(flux.len()));
            let n = (hi - lo) as f64;
            let mean = (sum[hi] - sum[lo]) / n;
            let sd = ((sq[hi] - sq[lo]) / n - mean * mean).max(0.0).sqrt();
            out[i][b] = ((flux[i][b] as f64 - mean) / (sd + 0.02)).clamp(-1.0, 3.0) as f32;
        }
    }
    out
}

/// Lets the beat tracker run models from memory; its own loader only reads files.
struct Rten(Graph);

impl Model for Rten {
    fn run(&mut self, inputs: &[(&str, &Tensor)]) -> Result<HashMap<String, Tensor>> {
        let name = |id: NodeId| self.0.node_info(id).and_then(|i| i.name().map(str::to_string)).unwrap_or_default();
        let mut args = Vec::new();
        for (n, t) in inputs {
            let id = self.0.input_ids().iter().copied().find(|&i| name(i) == *n);
            let view = ValueView::from_shape(t.shape.as_slice(), t.data.as_slice()).map_err(|e| anyhow!("{e}"))?;
            args.push((id.ok_or_else(|| anyhow!("unknown model input {n}"))?, view.into()));
        }
        let outs = self.0.output_ids().to_vec();
        let values = self.0.run(args, &outs, None)?;
        outs.iter()
            .zip(values)
            .map(|(&id, v)| {
                let t = v.into_tensor::<f32>().ok_or_else(|| anyhow!("unexpected model output"))?;
                Ok((name(id), Tensor { shape: t.shape().to_vec(), data: t.into_data() }))
            })
            .collect()
    }
}
