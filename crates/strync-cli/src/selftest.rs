//! Repeat expansion and lossless round trips, checked on real files.

use anyhow::Result;
use strync_core::{export, gpif::GpFile, timeline::Timeline};

fn without_sync(xml: &str) -> String {
    let mut o = xml.to_string();
    while let Some(i) = o.find("<Automation>\n<Type>SyncPoint") {
        let Some(len) = o[i..].find("</Automation>\n") else { break };
        o.replace_range(i..i + len + 14, "");
    }
    o
}

pub fn run(files: &[String]) -> Result<()> {
    let mut bad = 0;
    for f in files {
        let gp = GpFile::load(f.as_ref())?;
        let s = gp.score()?;
        let tl = Timeline::new(&s);
        let wrong = s
            .sync_bars
            .iter()
            .filter(|(b, o, p)| tl.bars.get(*p).is_none_or(|x| (x.bar, x.occurrence) != (*b, *o)))
            .count();
        if wrong > 0 {
            bad += 1;
            println!("repeats differ: {f} ({wrong} points)");
        }
        let Some(path) = s.audio_path.clone().filter(|_| !s.sync.is_empty()) else { continue };
        let audio = gp.entry(&path)?;
        for new in [None, Some(export::NewAudio { file_name: &path, bytes: &audio })] {
            let keep = new.is_none();
            let g = GpFile::from_bytes(export::write(&gp, &tl, &s.sync, new)?)?;
            let t = g.score()?;
            let moved = s.sync.iter().zip(&t.sync).any(|(a, b)| (a.time - b.time).abs() > 1e-4);
            if moved
                || s.sync.len() != t.sync.len()
                || (keep && without_sync(&gp.gpif) != without_sync(&g.gpif))
                || g.entry(&t.audio_path.unwrap_or_default())? != audio
            {
                bad += 1;
                println!("round trip differs: {f} (new audio: {})", !keep);
            }
        }
    }
    println!("{} files, {bad} problems", files.len());
    Ok(())
}
