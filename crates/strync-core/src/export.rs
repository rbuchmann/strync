//! Writing sync points and audio back into a `.gp` file.
//!
//! The XML is patched as text at the few places that change, so everything else in the score
//! stays byte-for-byte what Guitar Pro wrote.

use crate::gpif::{child, text, GpFile, SyncPoint, GPIF_PATH, SYNC_RATE};
use crate::timeline::Timeline;
use anyhow::{anyhow, bail, Result};
use sha1::{Digest, Sha1};
use std::fmt::Write as _;
use std::io::{Cursor, Write as _};
use std::ops::Range;
use zip::write::SimpleFileOptions;

pub struct NewAudio<'a> {
    pub file_name: &'a str,
    pub bytes: &'a [u8],
}

/// Build a new `.gp`. With `audio: None` the audio already embedded is kept.
pub fn write(gp: &GpFile, tl: &Timeline, points: &[SyncPoint], audio: Option<NewAudio>) -> Result<Vec<u8>> {
    let old_audio = gp.score()?.audio_path;
    let asset = match &audio {
        Some(a) => {
            let ext = a.file_name.rsplit_once('.').map_or("mp3", |x| x.1).to_lowercase();
            let id = content_id(a.bytes);
            Some((format!("Content/Assets/{id}.{ext}"), id, a.file_name.to_string()))
        }
        None if old_audio.is_none() => bail!("no audio file selected"),
        None => None,
    };
    let gpif = patch(&gp.gpif, tl, points, asset.as_ref().map(|(p, i, n)| (p.as_str(), i.as_str(), n.as_str())))?;

    let mut src = zip::ZipArchive::new(Cursor::new(&gp.zip[..]))?;
    let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut has_dir = false;
    let mut has_meta = false;
    const META: &[u8] = b"{\n    \"hasAudio\": true,\n    \"version\": \"1.0.0\"\n}\n";
    for i in 0..src.len() {
        let f = src.by_index_raw(i)?;
        let name = f.name()?.to_string();
        has_dir |= name == "Content/Assets/";
        if name == GPIF_PATH {
            drop(f);
            out.start_file(&name, opts)?;
            out.write_all(gpif.as_bytes())?;
        } else if name == "meta.json" {
            has_meta = true;
            drop(f);
            out.start_file(&name, opts)?;
            out.write_all(META)?;
        } else if asset.is_some() && (Some(&name) == old_audio.as_ref() || asset.as_ref().is_some_and(|a| a.0 == name)) {
            continue;
        } else {
            out.raw_copy_file(f)?;
        }
    }
    if !has_meta {
        out.start_file("meta.json", opts)?;
        out.write_all(META)?;
    }
    if let (Some((path, ..)), Some(a)) = (&asset, &audio) {
        if !has_dir {
            out.add_directory("Content/Assets/", opts.compression_method(zip::CompressionMethod::Stored))?;
        }
        out.start_file(path, opts)?;
        out.write_all(a.bytes)?;
    }
    Ok(out.finish()?.into_inner())
}

/// Guitar Pro names assets by the version 5 UUID of their content in the X.500 namespace.
fn content_id(bytes: &[u8]) -> String {
    const X500: [u8; 16] =
        [0x6b, 0xa7, 0xb8, 0x14, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8];
    let mut h: Vec<u8> = Sha1::new().chain_update(X500).chain_update(bytes).finalize()[..16].to_vec();
    h[6] = (h[6] & 0x0f) | 0x50;
    h[8] = (h[8] & 0x3f) | 0x80;
    let hex: String = h.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

fn patch(xml: &str, tl: &Timeline, points: &[SyncPoint], asset: Option<(&str, &str, &str)>) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let master = child(root, "MasterTrack").ok_or_else(|| anyhow!("missing MasterTrack"))?;
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let line = |r: Range<usize>| r.start..r.end + usize::from(xml[r.end..].starts_with('\n'));
    let before_close = |n: roxmltree::Node| n.range().start + xml[n.range()].rfind("</").unwrap_or(0);

    let (sync, padding) = sync_xml(tl, points)?;
    match child(master, "Automations").filter(|a| xml[a.range()].ends_with("</Automations>")) {
        Some(autos) => {
            for a in autos.children().filter(|a| a.is_element() && text(*a, "Type") == "SyncPoint") {
                edits.push((line(a.range()), String::new()));
            }
            let at = before_close(autos);
            edits.push((at..at, sync));
        }
        None => {
            if let Some(a) = child(master, "Automations") {
                edits.push((line(a.range()), String::new()));
            }
            let at = before_close(master);
            edits.push((at..at, format!("<Automations>\n{sync}</Automations>\n")));
        }
    }

    let assets = child(root, "Assets");
    let backing = child(root, "BackingTrack");
    let old_id = backing.map(|b| text(b, "AssetId").to_string());
    let old_asset = assets.and_then(|g| g.children().find(|a| a.is_element() && a.attribute("id") == old_id.as_deref()));
    let id = match (&old_id, old_asset) {
        (Some(id), Some(_)) => id.clone(),
        _ => assets
            .into_iter()
            .flat_map(|g| g.children())
            .filter_map(|a| a.attribute("id")?.parse::<i64>().ok())
            .max()
            .map_or(0, |m| m + 1)
            .to_string(),
    };

    if let Some((path, sha, name)) = asset {
        let name = name.replace("]]>", "");
        let a = format!(
            "<Asset id=\"{id}\">\n<OriginalFilePath><![CDATA[{name}]]></OriginalFilePath>\n\
             <OriginalFileSha1><![CDATA[{sha}]]></OriginalFileSha1>\n\
             <EmbeddedFilePath><![CDATA[{path}]]></EmbeddedFilePath>\n</Asset>\n"
        );
        match (old_asset, assets) {
            (Some(o), _) => edits.push((line(o.range()), a)),
            (None, Some(g)) if xml[g.range()].ends_with("</Assets>") => {
                let at = before_close(g);
                edits.push((at..at, a));
            }
            (None, g) => {
                if let Some(g) = g {
                    edits.push((line(g.range()), String::new()));
                }
                let at = child(root, "ScoreViews").map_or(before_close(root), |n| n.range().start);
                edits.push((at..at, format!("<Assets>\n{a}</Assets>\n")));
            }
        }
    }

    match backing {
        Some(b) => {
            let mut missing = String::new();
            for (tag, value) in
                [("Enabled", "true"), ("Source", "Local"), ("AssetId", &id), ("FramePadding", &padding.to_string())]
            {
                let new = format!("<{tag}>{value}</{tag}>");
                match child(b, tag) {
                    Some(n) => edits.push((n.range(), new)),
                    None => missing += &(new + "\n"),
                }
            }
            if !missing.is_empty() {
                let at = before_close(b);
                edits.push((at..at, missing));
            }
        }
        None => {
            let at = line(master.range()).end;
            edits.push((at..at, backing_xml(&id, padding)));
        }
    }

    edits.sort_by_key(|e| (e.0.start, e.0.end));
    let mut out = String::with_capacity(xml.len() + 65536);
    let mut pos = 0;
    for (r, s) in edits {
        out += &xml[pos..r.start];
        out += &s;
        pos = r.end;
    }
    out += &xml[pos..];
    roxmltree::Document::parse(&out).map_err(|e| anyhow!("internal error: produced invalid XML ({e})"))?;
    Ok(out)
}

/// The automations, and the frame padding that goes with them.
fn sync_xml(tl: &Timeline, points: &[SyncPoint]) -> Result<(String, i64)> {
    let mut pts: Vec<(f64, f64)> = points.iter().map(|p| (tl.q_of(p.played_bar, p.pos), p.time)).collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts.dedup_by(|b, a| b.0 - a.0 < 1e-6);
    if pts.is_empty() {
        bail!("there are no sync points to save");
    }
    if let Some(w) = pts.windows(2).find(|w| w[1].1 - w[0].1 < 0.001) {
        bail!("sync points are out of order near bar {}", tl.bar_pos(w[0].0).0 + 1);
    }
    // Guitar Pro expects the first point on the very first beat, at frame 0.
    if pts[0].0 > 1e-6 {
        let map = crate::timeline::SyncMap::new(pts.clone(), tl);
        pts.insert(0, (0.0, map.time(0.0)));
    }
    let origin = (pts[0].1 * SYNC_RATE).round() as i64;
    let frames: Vec<i64> = pts.iter().map(|p| (p.1 * SYNC_RATE).round() as i64 - origin).collect();
    let mut s = String::new();
    let mut bpm = tl.bpm_at(0.0);
    for (i, &(q, _)) in pts.iter().enumerate() {
        if let Some(n) = pts.get(i + 1) {
            bpm = (n.0 - q) * 60.0 * SYNC_RATE / (frames[i + 1] - frames[i]) as f64;
        }
        let (pi, pos) = tl.bar_pos(q);
        let bar = tl.bars[pi];
        let pos = (pos * 1e6).round() / 1e6;
        let modified = (bpm * 1e5).round() / 1e5;
        let _ = write!(
            s,
            "<Automation>\n<Type>SyncPoint</Type>\n<Linear>false</Linear>\n<Bar>{pi}</Bar>\n\
             <Position>{pos}</Position>\n<Visible>true</Visible>\n<Value>\n<BarIndex>{}</BarIndex>\n\
             <BarOccurrence>{}</BarOccurrence>\n<ModifiedTempo>{modified}</ModifiedTempo>\n\
             <OriginalTempo>{}</OriginalTempo>\n<FrameOffset>{}</FrameOffset>\n</Value>\n</Automation>\n",
            bar.bar,
            bar.occurrence,
            tl.bpm_at(q),
            frames[i],
        );
    }
    Ok((s, -origin))
}

fn backing_xml(id: &str, padding: i64) -> String {
    format!(
        "<BackingTrack>\n<IconId>21</IconId>\n<Color>0 0 0</Color>\n<Name><![CDATA[Audio Track]]></Name>\n\
         <ShortName><![CDATA[a.track]]></ShortName>\n<PlaybackState>Default</PlaybackState>\n<ChannelStrip>\n\
         <Parameters>0.500000 0.500000 0.500000 0.500000 0.500000 0.500000 0.500000 0.500000 0.500000 0.000000 \
         0.500000 0.500000 0.800000 0.500000 0.500000 0.500000</Parameters>\n</ChannelStrip>\n\
         <Enabled>true</Enabled>\n<Source>Local</Source>\n<AssetId>{id}</AssetId>\n\
         <YouTubeVideoUrl></YouTubeVideoUrl>\n<Filter>6</Filter>\n<FramesPerPixel>100</FramesPerPixel>\n\
         <FramePadding>{padding}</FramePadding>\n<Semitones>0</Semitones>\n<Cents>0</Cents>\n</BackingTrack>\n"
    )
}
