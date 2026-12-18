//! Small synthetic scores and recordings for tests.

use crate::audio::Audio;
use crate::gpif::{GpFile, GPIF_PATH};
use crate::timeline::Timeline;
use std::fmt::Write as _;
use std::io::{Cursor, Write as _};

/// Pack a score into a `.gp`.
pub fn pack(gpif: &str) -> GpFile {
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default();
    for (name, data) in [("VERSION", "7.0"), (GPIF_PATH, gpif), ("meta.json", "null")] {
        z.start_file(name, o).unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    GpFile::from_bytes(z.finish().unwrap().into_inner()).unwrap()
}

/// A one-track score. `bars` holds the inner XML of each MasterBar (time signature, repeats...),
/// `notes[bar]` the MIDI pitches of its quarter notes.
pub fn score(master: &str, bars: &[&str], notes: &[Vec<u8>]) -> GpFile {
    let mut x = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<GPIF>\n<Score>\n<Title><![CDATA[Test]]></Title>\n</Score>\n\
         <MasterTrack>\n<Tracks>0</Tracks>\n{master}</MasterTrack>\n<Tracks>\n<Track id=\"0\">\n\
         <Name><![CDATA[Guitar]]></Name>\n<Staves><Staff/></Staves>\n</Track>\n</Tracks>\n<MasterBars>\n"
    );
    for (i, b) in bars.iter().enumerate() {
        let _ = write!(x, "<MasterBar>\n{b}<Bars>{i}</Bars>\n</MasterBar>\n");
    }
    let (mut b, mut v, mut t, mut n) = (String::new(), String::new(), String::new(), String::new());
    let mut id = 0;
    for (i, bar) in notes.iter().enumerate() {
        let ids: Vec<String> = (id..id + bar.len()).map(|x| x.to_string()).collect();
        let _ = write!(b, "<Bar id=\"{i}\"><Voices>{i} -1 -1 -1</Voices></Bar>\n");
        let _ = write!(v, "<Voice id=\"{i}\"><Beats>{}</Beats></Voice>\n", ids.join(" "));
        for m in bar {
            let _ = write!(t, "<Beat id=\"{id}\"><Rhythm ref=\"0\"/><Notes>{id}</Notes></Beat>\n");
            let _ = write!(
                n,
                "<Note id=\"{id}\"><Properties><Property name=\"Midi\"><Number>{m}</Number></Property></Properties></Note>\n"
            );
            id += 1;
        }
    }
    let _ = write!(
        x,
        "</MasterBars>\n<Bars>\n{b}</Bars>\n<Voices>\n{v}</Voices>\n<Beats>\n{t}</Beats>\n<Notes>\n{n}</Notes>\n\
         <Rhythms>\n<Rhythm id=\"0\"><NoteValue>Quarter</NoteValue></Rhythm>\n</Rhythms>\n</GPIF>\n"
    );
    pack(&x)
}

pub fn tempo(bar: usize, bpm: f64) -> String {
    format!(
        "<Automation>\n<Type>Tempo</Type>\n<Linear>false</Linear>\n<Bar>{bar}</Bar>\n<Position>0</Position>\n\
         <Visible>true</Visible>\n<Value>{bpm} 2</Value>\n</Automation>\n"
    )
}

/// 4/4 bars with a melody that doesn't repeat itself.
pub fn simple_score(bars: usize, bpm: f64) -> GpFile {
    let mut r = 7u32;
    let notes: Vec<Vec<u8>> = (0..bars)
        .map(|_| {
            (0..4)
                .map(|_| {
                    r = r.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    48 + ((r >> 16) % 24) as u8
                })
                .collect()
        })
        .collect();
    let master = format!("<Automations>\n{}</Automations>\n", tempo(0, bpm));
    score(&master, &vec!["<Time>4/4</Time>\n"; bars], &notes)
}

/// Play a score as plucked notes plus a drum hit per beat, at the times `clock` gives.
pub fn perform(tl: &Timeline, seconds: f64, clock: impl Fn(f64) -> f64) -> Audio {
    const RATE: u32 = 22050;
    let mut x = vec![0f32; (seconds * RATE as f64) as usize];
    let mut add = |at: f64, len: f64, f: &dyn Fn(f32) -> f32| {
        let start = (at * RATE as f64).round() as usize;
        for i in 0..(len * RATE as f64) as usize {
            if let Some(v) = x.get_mut(start + i) {
                *v += f(i as f32 / RATE as f32);
            }
        }
    };
    for e in &tl.events {
        let hz = 440.0 * 2f32.powf((e.midi as f32 - 69.0) / 12.0);
        let at = clock(e.q);
        add(at, clock(e.q + e.dur) - at, &|t| {
            let s = |h: f32| (std::f32::consts::TAU * hz * h * t).sin() / h;
            0.2 * (s(1.0) + s(2.0) + s(3.0)) * (-3.0 * t).exp()
        });
    }
    for b in &tl.beats {
        let hz = if b.index % 2 == 0 { 60.0 } else { 200.0 };
        add(clock(b.q), 0.15, &|t| {
            let noise = ((t * 9_871.3).sin() * 43_758.5).fract();
            ((std::f32::consts::TAU * hz * t).sin() * 0.5 + noise * 0.25) * (-30.0 * t).exp()
        });
    }
    Audio { rate: RATE, stereo: x.iter().flat_map(|v| [*v, *v]).collect() }
}
