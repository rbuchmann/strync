//! Reading `.gp` (Guitar Pro 7/8) files: a zip whose `Content/score.gpif` holds the score as XML.

use anyhow::{anyhow, bail, Context, Result};
use roxmltree::{Document, Node};
use std::collections::HashMap;
use std::io::{Cursor, Read};

pub const GPIF_PATH: &str = "Content/score.gpif";

/// Guitar Pro counts sync frames at this rate no matter what the audio file uses.
pub const SYNC_RATE: f64 = 44100.0;

/// A `.gp` file held in memory. `zip` is the untouched original.
#[derive(Clone)]
pub struct GpFile {
    pub zip: Vec<u8>,
    pub gpif: String,
}

#[derive(Clone, Debug, Default)]
pub struct MasterBar {
    pub num: u32,
    pub den: u32,
    pub repeat_start: bool,
    /// Total number of passes when this bar closes a repeat.
    pub repeat_end: Option<u32>,
    /// Passes (1-based) this ending belongs to; empty when there is none.
    pub endings: Vec<u32>,
    pub targets: Vec<String>,
    pub jumps: Vec<String>,
    pub swing8: bool,
    /// Length in quarter notes.
    pub quarters: f64,
}

#[derive(Clone, Debug)]
pub struct Tempo {
    pub bar: usize,
    /// Fraction of the bar.
    pub pos: f64,
    /// Quarter notes per minute.
    pub bpm: f64,
}

#[derive(Clone, Debug)]
pub struct Note {
    pub bar: usize,
    /// Quarter notes from the start of the bar.
    pub start: f64,
    pub dur: f64,
    pub midi: u8,
    /// Continuation of a tied note: sounds, but has no attack.
    pub tied: bool,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub name: String,
    pub drums: bool,
    pub notes: Vec<Note>,
}

/// One sync point: a position in the *played* (repeats expanded) score pinned to the audio.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncPoint {
    pub played_bar: usize,
    pub pos: f64,
    /// Seconds from the start of the audio file.
    pub time: f64,
}

#[derive(Clone, Debug)]
pub struct Score {
    pub title: String,
    pub artist: String,
    pub bars: Vec<MasterBar>,
    pub tempos: Vec<Tempo>,
    pub tracks: Vec<Track>,
    pub sync: Vec<SyncPoint>,
    /// `(BarIndex, BarOccurrence, played bar)` as stored, used to check repeat expansion.
    pub sync_bars: Vec<(usize, usize, usize)>,
    /// Zip path of the embedded audio, if any.
    pub audio_path: Option<String>,
}

pub(crate) fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.has_tag_name(name))
}
pub(crate) fn text<'a>(n: Node<'a, '_>, name: &str) -> &'a str {
    child(n, name).and_then(|c| c.text()).unwrap_or("").trim()
}
fn num<T: std::str::FromStr>(n: Node, name: &str) -> Option<T> {
    text(n, name).parse().ok()
}
fn ids(s: &str) -> impl Iterator<Item = i64> + '_ {
    s.split_whitespace().filter_map(|x| x.parse().ok())
}
fn by_id<'a, 'i>(root: Node<'a, 'i>, group: &str) -> HashMap<i64, Node<'a, 'i>> {
    child(root, group)
        .into_iter()
        .flat_map(|g| g.children())
        .filter_map(|n| Some((n.attribute("id")?.parse().ok()?, n)))
        .collect()
}

impl GpFile {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        Self::from_bytes(bytes)
    }

    pub fn from_bytes(zip: Vec<u8>) -> Result<Self> {
        if !zip.starts_with(b"PK") {
            bail!(
                "This is not a Guitar Pro 7/8 (.gp) file. Older formats (.gp3, .gp4, .gp5, .gpx) \
                 can't store audio sync: open the file in Guitar Pro and use Save As to make a .gp file first."
            );
        }
        let mut gpif = String::new();
        zip::ZipArchive::new(Cursor::new(&zip[..]))?
            .by_name(GPIF_PATH)
            .map_err(|_| anyhow!("No score found inside this file; is it really a Guitar Pro file?"))?
            .read_to_string(&mut gpif)?;
        Ok(Self { zip, gpif })
    }

    pub fn entry(&self, name: &str) -> Result<Vec<u8>> {
        let mut a = zip::ZipArchive::new(Cursor::new(&self.zip[..]))?;
        let mut out = Vec::new();
        a.by_name(name)?.read_to_end(&mut out)?;
        Ok(out)
    }

    pub fn score(&self) -> Result<Score> {
        let mut s = parse(&self.gpif)?;
        // Some files name an audio asset that was never embedded.
        let names = zip::ZipArchive::new(Cursor::new(&self.zip[..]))?;
        s.audio_path = s.audio_path.filter(|p| names.index_for_name(p).is_some());
        Ok(s)
    }
}

fn parse(xml: &str) -> Result<Score> {
    let doc = Document::parse(xml).context("the score inside this file is damaged")?;
    let root = doc.root_element();
    let meta = child(root, "Score").ok_or_else(|| anyhow!("missing Score"))?;
    let master = child(root, "MasterTrack").ok_or_else(|| anyhow!("missing MasterTrack"))?;
    let anacrusis = child(master, "Anacrusis").is_some();

    let rhythms: HashMap<i64, f64> =
        by_id(root, "Rhythms").into_iter().map(|(k, n)| (k, rhythm_quarters(n))).collect();
    let (bars_x, voices_x, beats_x, notes_x) =
        (by_id(root, "Bars"), by_id(root, "Voices"), by_id(root, "Beats"), by_id(root, "Notes"));

    // A track has one bar id per staff in every MasterBar, in track order.
    let mut tracks = Vec::new();
    let mut staff_track = Vec::new();
    let mut articulations: Vec<Vec<u8>> = Vec::new();
    for t in child(root, "Tracks").into_iter().flat_map(|g| g.children()).filter(|n| n.has_tag_name("Track")) {
        let staves = child(t, "Staves").map_or(1, |s| s.children().filter(|c| c.is_element()).count().max(1));
        staff_track.extend(std::iter::repeat_n(tracks.len(), staves));
        let set = child(t, "InstrumentSet");
        let drums = set.is_some_and(|s| text(s, "Type").to_lowercase().contains("drum"));
        articulations.push(
            set.into_iter()
                .flat_map(|s| s.descendants())
                .filter(|n| n.has_tag_name("Articulation"))
                .map(|n| num(n, "OutputMidiNumber").unwrap_or(0))
                .collect(),
        );
        tracks.push(Track { name: text(t, "Name").to_string(), drums, notes: vec![] });
    }

    let mut bars = Vec::new();
    let master_bars = child(root, "MasterBars").ok_or_else(|| anyhow!("missing MasterBars"))?;
    for m in master_bars.children().filter(|n| n.has_tag_name("MasterBar")) {
        let index = bars.len();
        let (n, d) = text(m, "Time").split_once('/').unwrap_or(("4", "4"));
        let (n, d): (u32, u32) = (n.parse().unwrap_or(4), d.parse().unwrap_or(4));
        let mut bar = MasterBar {
            num: n.max(1),
            den: d.max(1),
            swing8: text(m, "TripletFeel") == "Triplet8th",
            endings: ids(text(m, "AlternateEndings")).map(|x| x as u32).collect(),
            ..Default::default()
        };
        bar.quarters = bar.num as f64 * 4.0 / bar.den as f64;
        if let Some(r) = child(m, "Repeat") {
            bar.repeat_start = r.attribute("start") == Some("true");
            if r.attribute("end") == Some("true") {
                bar.repeat_end = Some(r.attribute("count").and_then(|c| c.parse().ok()).unwrap_or(2).max(1));
            }
        }
        for x in child(m, "Directions").into_iter().flat_map(|d| d.children()) {
            let v = x.text().unwrap_or("").trim().to_string();
            match x.tag_name().name() {
                "Target" => bar.targets.push(v),
                "Jump" => bar.jumps.push(v),
                _ => {}
            }
        }

        let mut content_len = 0f64;
        for (staff, bar_id) in ids(text(m, "Bars")).enumerate() {
            let (Some(&ti), Some(&bx)) = (staff_track.get(staff), bars_x.get(&bar_id)) else { continue };
            for voice in ids(text(bx, "Voices")).filter_map(|v| voices_x.get(&v)) {
                let mut at = 0.0;
                for beat in ids(text(*voice, "Beats")).filter_map(|b| beats_x.get(&b)) {
                    let dur = child(*beat, "Rhythm")
                        .and_then(|r| r.attribute("ref")?.parse::<i64>().ok())
                        .and_then(|r| rhythms.get(&r).copied())
                        .unwrap_or(1.0);
                    // Grace notes take no time of their own and would only blur the onsets.
                    if child(*beat, "GraceNotes").is_some() {
                        continue;
                    }
                    for note in ids(text(*beat, "Notes")).filter_map(|n| notes_x.get(&n)) {
                        let midi = if tracks[ti].drums {
                            num::<usize>(*note, "InstrumentArticulation")
                                .and_then(|i| articulations[ti].get(i).copied())
                                .filter(|&m| m > 0)
                                .or_else(|| note_midi(*note))
                        } else {
                            note_midi(*note)
                        };
                        let Some(midi) = midi else { continue };
                        tracks[ti].notes.push(Note {
                            bar: index,
                            start: at,
                            dur,
                            midi,
                            tied: child(*note, "Tie").is_some_and(|t| t.attribute("destination") == Some("true")),
                        });
                    }
                    at += dur;
                }
                content_len = content_len.max(at);
            }
        }
        if index == 0 && anacrusis && content_len > 0.0 {
            bar.quarters = bar.quarters.min(content_len);
        }
        bars.push(bar);
    }
    if bars.is_empty() {
        bail!("the score has no bars");
    }

    let mut tempos = Vec::new();
    let mut raw = Vec::new();
    let padding: f64 = child(root, "BackingTrack").and_then(|b| num(b, "FramePadding")).unwrap_or(0.0);
    for a in child(master, "Automations").into_iter().flat_map(|g| g.children()).filter(|n| n.is_element()) {
        let bar: usize = num(a, "Bar").unwrap_or(0);
        let pos: f64 = num(a, "Position").unwrap_or(0.0);
        match text(a, "Type") {
            "Tempo" => {
                let mut v = text(a, "Value").split_whitespace();
                let bpm: f64 = v.next().and_then(|x| x.parse().ok()).unwrap_or(120.0);
                let unit = match v.next() {
                    Some("1") => 0.5,
                    Some("3") => 1.5,
                    Some("4") => 2.0,
                    Some("5") => 3.0,
                    _ => 1.0,
                };
                if bpm > 0.0 {
                    tempos.push(Tempo { bar, pos, bpm: bpm * unit });
                }
            }
            "SyncPoint" => {
                if let Some(v) = child(a, "Value") {
                    let frame: f64 = num(v, "FrameOffset").unwrap_or(0.0);
                    raw.push((
                        (num(v, "BarIndex").unwrap_or(0), num(v, "BarOccurrence").unwrap_or(0), bar),
                        SyncPoint { played_bar: bar, pos, time: (frame - padding) / SYNC_RATE },
                    ));
                }
            }
            _ => {}
        }
    }
    tempos.sort_by(|a, b| (a.bar, a.pos).partial_cmp(&(b.bar, b.pos)).unwrap());
    raw.sort_by(|a, b| (a.1.played_bar, a.1.pos).partial_cmp(&(b.1.played_bar, b.1.pos)).unwrap());
    let (sync_bars, sync) = raw.into_iter().unzip();

    let audio_path = child(root, "BackingTrack").and_then(|b| {
        let id = text(b, "AssetId");
        child(root, "Assets")?
            .children()
            .find(|a| a.attribute("id") == Some(id))
            .map(|a| text(a, "EmbeddedFilePath").to_string())
            .filter(|p| !p.is_empty())
    });

    Ok(Score {
        title: text(meta, "Title").to_string(),
        artist: text(meta, "Artist").to_string(),
        bars,
        tempos,
        tracks,
        sync,
        sync_bars,
        audio_path,
    })
}

fn rhythm_quarters(n: Node) -> f64 {
    let base = match text(n, "NoteValue") {
        "Long" => 16.0,
        "DoubleWhole" => 8.0,
        "Whole" => 4.0,
        "Half" => 2.0,
        "Quarter" => 1.0,
        "Eighth" => 0.5,
        "16th" => 0.25,
        "32nd" => 0.125,
        "64th" => 0.0625,
        "128th" => 0.03125,
        "256th" => 0.015625,
        _ => 1.0,
    };
    let dots: i32 = child(n, "AugmentationDot")
        .and_then(|d| d.attribute("count")?.parse().ok())
        .unwrap_or(0);
    let mut q = base * (2.0 - 0.5f64.powi(dots));
    for t in ["PrimaryTuplet", "SecondaryTuplet"] {
        if let Some(t) = child(n, t) {
            let get = |a| t.attribute(a).and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0);
            if let (Some(a), Some(b)) = (get("num"), get("den")) {
                q *= b / a;
            }
        }
    }
    q
}

fn note_midi(n: Node) -> Option<u8> {
    let props = child(n, "Properties")?;
    let p = props.children().find(|p| p.attribute("name") == Some("Midi"))?;
    num(p, "Number")
}
