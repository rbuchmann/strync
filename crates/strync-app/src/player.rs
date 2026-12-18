//! Plays the recording together with a click and a simple synth, so that sync errors are audible.

use crate::project::Project;
use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use strync_core::audio::{resample, Audio};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sound {
    Click { down: bool },
    Note { hz: f32 },
    Kick,
    Snare,
    Cymbal,
}

#[derive(Clone, Copy, Debug)]
struct Event {
    at: f64,
    dur: f64,
    sound: Sound,
}

/// Longest an event can ring, so the callback knows how far back to look.
const MAX_RING: f64 = 1.6;
const MAX_VOICES: usize = 32;

#[derive(Default)]
struct Content {
    /// Interleaved stereo at the device's rate.
    audio: Arc<Vec<f32>>,
    events: Arc<Vec<Event>>,
}

struct Shared {
    content: Mutex<Content>,
    playing: AtomicBool,
    /// Seconds, as f64 bits.
    position: AtomicU64,
    seek: AtomicU64,
    has_seek: AtomicBool,
    loop_from: AtomicU64,
    loop_to: AtomicU64,
    volumes: [AtomicU32; 3],
    failed: AtomicBool,
}

pub struct Player {
    shared: Arc<Shared>,
    _stream: cpal::Stream,
    rate: u32,
}

impl Player {
    pub fn new() -> Result<Self> {
        let device = cpal::default_host().default_output_device().ok_or_else(|| anyhow!("no audio output found"))?;
        let config = device.default_output_config()?;
        let (rate, channels) = (config.sample_rate(), config.channels() as usize);
        let vol = |v: f32| AtomicU32::new(v.to_bits());
        let shared = Arc::new(Shared {
            content: Mutex::default(),
            playing: AtomicBool::new(false),
            position: AtomicU64::new(0f64.to_bits()),
            seek: AtomicU64::new(0),
            has_seek: AtomicBool::new(false),
            loop_from: AtomicU64::new(0f64.to_bits()),
            loop_to: AtomicU64::new(0f64.to_bits()),
            volumes: [vol(0.8), vol(0.5), vol(0.0)],
            failed: AtomicBool::new(false),
        });
        let (a, b) = (shared.clone(), shared.clone());
        let mut mixer = Mixer { rate: rate as f64, frame: 0, buf: vec![] };
        macro_rules! stream {
            ($t:ty) => {
                device.build_output_stream::<$t, _, _>(
                    config.config(),
                    move |out: &mut [$t], _: &cpal::OutputCallbackInfo| {
                        let frames = out.len() / channels;
                        mixer.render(&a, frames);
                        for (o, s) in out.chunks_mut(channels).zip(mixer.buf.chunks_exact(2)) {
                            for (c, v) in o.iter_mut().enumerate() {
                                // Mono devices get the average; extra channels stay silent.
                                let x = if channels == 1 { 0.5 * (s[0] + s[1]) } else { s.get(c).copied().unwrap_or(0.0) };
                                *v = cpal::Sample::from_sample(x);
                            }
                        }
                    },
                    move |_| b.failed.store(true, Relaxed),
                    None,
                )?
            };
        }
        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => stream!(f32),
            cpal::SampleFormat::I16 => stream!(i16),
            cpal::SampleFormat::I32 => stream!(i32),
            cpal::SampleFormat::U16 => stream!(u16),
            f => return Err(anyhow!("unsupported audio format {f:?}")),
        };
        stream.play()?;
        Ok(Self { shared, _stream: stream, rate })
    }

    pub fn failed(&self) -> bool {
        self.shared.failed.load(Relaxed)
    }
    pub fn set_audio(&self, audio: &Audio) {
        let side = |c: usize| -> Vec<f32> { audio.stereo.iter().skip(c).step_by(2).copied().collect() };
        let sides: Vec<Vec<f32>> =
            [0, 1].par_iter().map(|&c| resample(&side(c), audio.rate, self.rate)).collect();
        let mix = sides[0].iter().zip(&sides[1]).flat_map(|(l, r)| [*l, *r]).collect();
        self.shared.content.lock().unwrap().audio = Arc::new(mix);
    }
    pub fn set_events(&self, p: &Project, track: Option<usize>) {
        let events = Arc::new(events(p, track));
        self.shared.content.lock().unwrap().events = events;
    }
    pub fn playing(&self) -> bool {
        self.shared.playing.load(Relaxed)
    }
    pub fn set_playing(&self, on: bool) {
        self.shared.playing.store(on, Relaxed);
    }
    pub fn position(&self) -> f64 {
        if self.shared.has_seek.load(Relaxed) {
            return f64::from_bits(self.shared.seek.load(Relaxed));
        }
        f64::from_bits(self.shared.position.load(Relaxed))
    }
    pub fn seek(&self, t: f64) {
        self.shared.seek.store(t.max(0.0).to_bits(), Relaxed);
        self.shared.has_seek.store(true, Relaxed);
    }
    pub fn set_loop(&self, range: Option<(f64, f64)>) {
        let (a, b) = range.unwrap_or((0.0, 0.0));
        self.shared.loop_from.store(a.to_bits(), Relaxed);
        self.shared.loop_to.store(b.to_bits(), Relaxed);
    }
    /// Recording, click, notes.
    pub fn set_volumes(&self, v: [f32; 3]) {
        for (a, v) in self.shared.volumes.iter().zip(v) {
            a.store((v * v).to_bits(), Relaxed);
        }
    }
}

fn events(p: &Project, track: Option<usize>) -> Vec<Event> {
    let (tl, map) = (p.tl(), p.map());
    let mut v: Vec<Event> = tl
        .beats
        .iter()
        .map(|b| Event { at: map.time(b.q), dur: 0.03, sound: Sound::Click { down: b.index == 0 } })
        .collect();
    for e in tl.events.iter().filter(|e| !e.tied && track.is_none_or(|t| t == e.track)) {
        let at = map.time(e.q);
        let drums = p.source.score.tracks[e.track].drums;
        let (sound, dur) = match (drums, e.midi) {
            (false, m) => (Sound::Note { hz: 440.0 * 2f32.powf((m as f32 - 69.0) / 12.0) }, map.time(e.q + e.dur) - at),
            (true, 35 | 36) => (Sound::Kick, 0.15),
            (true, 37..=41 | 43 | 45 | 47 | 48 | 50) => (Sound::Snare, 0.12),
            _ => (Sound::Cymbal, 0.06),
        };
        v.push(Event { at, dur: dur.min(MAX_RING - 0.1), sound });
    }
    v.sort_by(|a, b| a.at.total_cmp(&b.at));
    v
}

struct Mixer {
    rate: f64,
    frame: u64,
    buf: Vec<f32>,
}

impl Mixer {
    fn render(&mut self, s: &Shared, frames: usize) {
        self.buf.clear();
        self.buf.resize(frames * 2, 0.0);
        if s.has_seek.swap(false, Relaxed) {
            self.frame = (f64::from_bits(s.seek.load(Relaxed)) * self.rate) as u64;
            s.position.store((self.frame as f64 / self.rate).to_bits(), Relaxed);
        }
        if !s.playing.load(Relaxed) {
            return;
        }
        // Never wait for the UI thread: one silent block is better than a stall.
        let Ok(content) = s.content.try_lock() else { return };
        let (audio, events) = (content.audio.clone(), content.events.clone());
        drop(content);

        let [va, vc, vn] = [0, 1, 2].map(|i| f32::from_bits(s.volumes[i].load(Relaxed)));
        let lo = (f64::from_bits(s.loop_from.load(Relaxed)) * self.rate) as u64;
        let hi = (f64::from_bits(s.loop_to.load(Relaxed)) * self.rate) as u64;
        let mut done = 0;
        while done < frames {
            let mut n = frames - done;
            if hi > lo {
                if self.frame >= hi {
                    self.frame = lo;
                }
                n = n.min((hi - self.frame) as usize);
            }
            let start = self.frame as usize * 2;
            let out = &mut self.buf[done * 2..(done + n) * 2];
            if let Some(src) = audio.get(start..) {
                for (o, x) in out.iter_mut().zip(src) {
                    *o += x * va;
                }
            }
            let t0 = self.frame as f64 / self.rate;
            let t1 = t0 + n as f64 / self.rate;
            let from = events.partition_point(|e| e.at < t0 - MAX_RING);
            let to = events.partition_point(|e| e.at < t1);
            let mut voices = 0;
            // Newest first, so a dense passage loses its oldest tails.
            for e in events[from..to].iter().rev() {
                let v = if matches!(e.sound, Sound::Click { .. }) { vc } else { vn };
                if v <= 0.0 || e.at + e.dur + 0.1 < t0 || voices == MAX_VOICES {
                    continue;
                }
                voices += 1;
                for (i, o) in out.chunks_exact_mut(2).enumerate() {
                    let t = (t0 - e.at + i as f64 / self.rate) as f32;
                    if t >= 0.0 {
                        let x = v * voice(e, t);
                        o[0] += x;
                        o[1] += x;
                    }
                }
            }
            self.frame += n as u64;
            done += n;
        }
        for x in &mut self.buf {
            // Gentle limiting instead of hard clipping.
            *x = if x.abs() > 0.8 { x.signum() * (0.8 + 0.2 * ((x.abs() - 0.8) * 5.0).tanh()) } else { *x };
        }
        if self.frame as usize * 2 >= audio.len() && hi <= lo {
            s.playing.store(false, Relaxed);
        }
        s.position.store((self.frame as f64 / self.rate).to_bits(), Relaxed);
    }
}

fn voice(e: &Event, t: f32) -> f32 {
    use std::f32::consts::TAU;
    let sin = |hz: f32| (TAU * hz * t).sin();
    let noise = || ((t * 12_345.678).sin() * 43_758.547).fract();
    match e.sound {
        Sound::Click { down } => sin(if down { 1760.0 } else { 1175.0 }) * (-t * 90.0).exp() * 0.8,
        Sound::Note { hz } => {
            let dur = e.dur as f32;
            let release = if t > dur { (-(t - dur) * 60.0).exp() } else { 1.0 };
            let body = sin(hz) + 0.4 * sin(2.0 * hz) * (-t * 2.0).exp() + 0.2 * sin(3.0 * hz) * (-t * 4.0).exp();
            0.22 * body * (t * 400.0).min(1.0) * (-t * 1.5).exp() * release
        }
        Sound::Kick => (TAU * (50.0 * t + 6.0 * (1.0 - (-t * 30.0).exp()))).sin() * (-t * 20.0).exp() * 0.8,
        Sound::Snare => (0.5 * noise() + 0.4 * sin(190.0)) * (-t * 30.0).exp() * 0.6,
        Sound::Cymbal => noise() * (-t * 60.0).exp() * 0.25,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(events: Vec<Event>, seconds: usize) -> Shared {
        Shared {
            content: Mutex::new(Content { audio: Arc::new(vec![0.0; 2000 * seconds]), events: Arc::new(events) }),
            playing: AtomicBool::new(true),
            position: AtomicU64::new(0),
            seek: AtomicU64::new(0),
            has_seek: AtomicBool::new(false),
            loop_from: AtomicU64::new(0f64.to_bits()),
            loop_to: AtomicU64::new(0f64.to_bits()),
            volumes: [1f32, 1.0, 1.0].map(|v| AtomicU32::new(v.to_bits())),
            failed: AtomicBool::new(false),
        }
    }

    #[test]
    fn click_starts_on_time_whatever_the_block_size() {
        for block in [64, 333, 1024] {
            let s = shared(vec![Event { at: 1.5, dur: 0.03, sound: Sound::Click { down: true } }], 4);
            let mut m = Mixer { rate: 1000.0, frame: 0, buf: vec![] };
            let mut out = vec![];
            while out.len() < 2 * 2000 {
                m.render(&s, block);
                out.extend_from_slice(&m.buf);
            }
            let first = out.chunks(2).position(|f| f[0].abs() > 1e-4).unwrap();
            assert!((1500..=1502).contains(&first), "{first}");
        }
    }

    #[test]
    fn loops_and_stops_at_the_end() {
        let s = shared(vec![], 2);
        s.loop_from.store(0.5f64.to_bits(), Relaxed);
        s.loop_to.store(1.0f64.to_bits(), Relaxed);
        let mut m = Mixer { rate: 1000.0, frame: 0, buf: vec![] };
        for _ in 0..50 {
            m.render(&s, 100);
            assert!(m.frame <= 1000);
        }
        assert!(s.playing.load(Relaxed));
        s.loop_to.store(0f64.to_bits(), Relaxed);
        s.loop_from.store(0f64.to_bits(), Relaxed);
        for _ in 0..30 {
            m.render(&s, 100);
        }
        assert!(!s.playing.load(Relaxed));
    }

    #[test]
    #[ignore = "needs a sound output"]
    fn real_output_keeps_time() {
        let p = Player::new().unwrap();
        p.set_audio(&Audio { rate: 44100, stereo: vec![0.0; 44100 * 2 * 6] });
        p.seek(1.0);
        p.set_playing(true);
        std::thread::sleep(std::time::Duration::from_millis(1000));
        let a = p.position();
        std::thread::sleep(std::time::Duration::from_millis(2000));
        let d = p.position() - a;
        assert!(!p.failed() && a >= 1.0 && (d - 2.0).abs() < 0.15, "from {a}, advanced {d}");
    }
}
