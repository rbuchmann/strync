//! Decoding audio files to floating-point samples.

use anyhow::{anyhow, bail, Result};
use rayon::prelude::*;
use std::io::Cursor;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

#[derive(Clone)]
pub struct Audio {
    pub rate: u32,
    /// Interleaved stereo.
    pub stereo: Vec<f32>,
}

impl Audio {
    pub fn decode(bytes: Vec<u8>, file_name: &str) -> Result<Self> {
        let mut hint = Hint::new();
        if let Some((_, ext)) = file_name.rsplit_once('.') {
            hint.with_extension(ext);
        }
        let stream = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
        let mut format = symphonia::default::get_probe()
            .probe(&hint, stream, FormatOptions::default(), MetadataOptions::default())
            .map_err(|_| anyhow!("This audio format isn't supported. Please use MP3, OGG, WAV or FLAC."))?;
        let track = format
            .first_track_known_codec(TrackType::Audio)
            .ok_or_else(|| anyhow!("This file has no audio that can be read."))?;
        let id = track.id;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| anyhow!("This file has no audio that can be read."))?;
        let mut decoder =
            symphonia::default::get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default())?;

        let (mut rate, mut stereo, mut buf) = (0, Vec::new(), Vec::<f32>::new());
        loop {
            let packet = match format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                // A truncated last packet is common and harmless.
                Err(Error::IoError(_)) if rate > 0 => break,
                Err(e) => return Err(e.into()),
            };
            if packet.track_id != id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(d) => {
                    rate = d.spec().rate();
                    let ch = d.spec().channels().count().max(1);
                    d.copy_to_vec_interleaved(&mut buf);
                    stereo.extend(buf.chunks_exact(ch).flat_map(|f| [f[0], f[ch.min(2) - 1]]));
                }
                Err(Error::DecodeError(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        if rate == 0 || stereo.is_empty() {
            bail!("This file has no audio that can be read.");
        }
        Ok(Self { rate, stereo })
    }

    pub fn seconds(&self) -> f64 {
        self.stereo.len() as f64 / 2.0 / self.rate as f64
    }

    pub fn mono(&self) -> Vec<f32> {
        self.stereo.chunks_exact(2).map(|f| 0.5 * (f[0] + f[1])).collect()
    }
}

/// Band-limited resampling of a mono signal (windowed sinc, no added delay).
pub fn resample(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to {
        return x.to_vec();
    }
    let ratio = from as f64 / to as f64;
    let cutoff = 0.95 * (1.0 / ratio).min(1.0);
    let half = (24.0 / cutoff).ceil();
    // Kernel table, read with linear interpolation.
    const RES: f64 = 512.0;
    let table: Vec<f32> = (0..=(half * RES) as usize + 1)
        .map(|i| {
            let t = i as f64 / RES;
            let a = std::f64::consts::PI * t * cutoff;
            let sinc = if t == 0.0 { 1.0 } else { a.sin() / a };
            let w = (std::f64::consts::FRAC_PI_2 * (t / half).min(1.0)).cos().powi(2);
            (cutoff * sinc * w) as f32
        })
        .collect();
    (0..(x.len() as f64 / ratio) as usize)
        .into_par_iter()
        .with_min_len(4096)
        .map(|i| {
            let c = i as f64 * ratio;
            let lo = (c - half).ceil().max(0.0) as usize;
            let hi = ((c + half).floor() as usize).min(x.len().saturating_sub(1));
            let mut s = 0.0;
            for (j, v) in x.iter().enumerate().take(hi + 1).skip(lo) {
                let t = (j as f64 - c).abs() * RES;
                let k = t as usize;
                let f = (t - k as f64) as f32;
                s += v * (table[k] + f * (table[k + 1] - table[k]));
            }
            s
        })
        .collect()
}

/// Seconds to add to a time in our decoded audio to get Guitar Pro's time for the same sound.
///
/// Only MP3s differ. We trim the encoder delay that an Info/Xing tag declares. Measured on 60
/// hand-synced files, Guitar Pro behaves as if it plays the tag frame as silence, keeps the
/// encoder delay, and drops a constant 20 ms at the start whether or not there is a tag.
pub fn guitar_pro_offset(bytes: &[u8]) -> f64 {
    const DROPPED: f64 = 0.020;
    let mut at = 0;
    while bytes.len() > at + 10 && &bytes[at..at + 3] == b"ID3" {
        let size = bytes[at + 6..at + 10].iter().fold(0usize, |a, b| (a << 7) | (*b & 0x7f) as usize);
        at += 10 + size;
    }
    // Some files have padding between the ID3 tag and the first frame.
    let Some(head) = (at..bytes.len().saturating_sub(200).min(at + 8192))
        .find(|&i| bytes[i] == 0xff && bytes[i + 1] & 0xe6 == 0xe2 && bytes[i + 2] >> 4 != 15 && bytes[i + 2] >> 4 != 0)
    else {
        return 0.0;
    };
    if at == 0 && (bytes.starts_with(b"OggS") || bytes.starts_with(b"RIFF") || bytes.starts_with(b"fLaC")) {
        return 0.0;
    }
    let frame = &bytes[head..head + 200];
    let mpeg1 = frame[1] & 0x08 != 0;
    let rate = match (frame[2] >> 2) & 3 {
        0 => 44100.0,
        1 => 48000.0,
        _ => 32000.0,
    } / if mpeg1 { 1.0 } else if frame[1] & 0x10 != 0 { 2.0 } else { 4.0 };
    let Some(tag) = frame.windows(4).take(60).position(|w| w == b"Info" || w == b"Xing") else {
        return -DROPPED;
    };
    let lame = &frame[tag + 120..];
    let delay = if lame[0] == 0 { 0.0 } else { (((lame[21] as u32) << 4) | (lame[22] as u32 >> 4)) as f64 + 529.0 };
    (delay + if mpeg1 { 1152.0 } else { 576.0 }) / rate - DROPPED
}
