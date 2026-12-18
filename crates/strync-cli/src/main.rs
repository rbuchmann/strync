mod eval;
mod selftest;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use strync_core::{align, audio::{guitar_pro_offset, Audio}, export, features::Features, gpif::GpFile, timeline::Timeline};

const USAGE: &str = "usage:
  strync-cli align <score.gp> [audio] [-o out.gp]   sync a score (default: <score>_synced.gp)
  strync-cli inspect <score.gp>                     show what is inside
  strync-cli eval <manifest> [--cache DIR] [--model ONNX] [--baseline] [--set name=value]...
              [--quiet] [--trace] [--confidence]        compare with hand-synced files
  strync-cli selftest <score.gp>...                 check lossless round trips";

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        bail!(USAGE);
    }
    let cmd = args.remove(0);
    let mut take = |flag: &str| -> Option<String> {
        let i = args.iter().position(|a| a == flag)?;
        args.remove(i);
        (i < args.len()).then(|| args.remove(i))
    };
    match cmd.as_str() {
        "align" => {
            let out = take("-o").map(PathBuf::from);
            let path = PathBuf::from(args.first().context(USAGE)?);
            let gp = GpFile::load(&path)?;
            let score = gp.score()?;
            let tl = Timeline::new(&score);
            let (bytes, name) = match args.get(1) {
                Some(a) => (
                    std::fs::read(a).with_context(|| format!("cannot read {a}"))?,
                    Path::new(a).file_name().unwrap_or_default().to_string_lossy().into_owned(),
                ),
                None => {
                    let p = score.audio_path.clone().context("the score has no audio; give an audio file")?;
                    (gp.entry(&p)?, p)
                }
            };
            let f = Features::analyze(&Audio::decode(bytes.clone(), &name)?, None)?;
            let a = align::align(&score, &tl, &f, &[], &Default::default())?;
            let offset = guitar_pro_offset(&bytes);
            let mut points = align::bar_points(&tl, &a);
            points.iter_mut().for_each(|s| s.time += offset);
            let new = args.get(1).map(|_| export::NewAudio { file_name: &name, bytes: &bytes });
            let data = export::write(&gp, &tl, &points, new)?;
            let out = out.unwrap_or_else(|| {
                path.with_file_name(format!("{}_synced.gp", path.file_stem().unwrap_or_default().to_string_lossy()))
            });
            if out == path {
                bail!("refusing to overwrite the original file");
            }
            std::fs::write(&out, data)?;
            let low = a.confidence.iter().filter(|c| **c < 0.5).count();
            println!("{} bars synced ({low} uncertain) -> {}", points.len(), out.display());
        }
        "inspect" => {
            let gp = GpFile::load(Path::new(args.first().context(USAGE)?))?;
            let s = gp.score()?;
            let tl = Timeline::new(&s);
            println!("{} - {}: {} bars, {} played, {} sync points, audio {:?}", s.artist, s.title, s.bars.len(), tl.bars.len(), s.sync.len(), s.audio_path);
            println!("tempo {:?}", tl.tempo);
            for t in &s.tracks {
                println!("  {}{}: {} notes", t.name, if t.drums { " (drums)" } else { "" }, t.notes.len());
            }
        }
        "eval" => {
            let cache = take("--cache").map_or(PathBuf::from("private/cache"), PathBuf::from);
            let model = take("--model").map(PathBuf::from);
            let mut p = align::Params::default();
            while let Some(s) = take("--set") {
                let (k, v) = s.split_once('=').context("--set name=value")?;
                let v: f64 = v.parse()?;
                match k {
                    "beat" => p.beat = v as f32,
                    "downbeat" => p.downbeat = v as f32,
                    "chroma" => p.chroma = v as f32,
                    "onset" => p.onset = v as f32,
                    "drums" => p.drums = v as f32,
                    "tempo_change" => p.tempo_change = v as f32,
                    "tempo_prior" => p.tempo_prior = v as f32,
                    "unused" => p.unused = v as f32,
                    "rough_prior" => p.rough_prior = v as f32,
                    "rest" => p.rest = v as f32,
                    "smooth" => p.smooth = v,
                    "bias" => p.bias = v,
                    _ => bail!("unknown parameter {k}"),
                }
            }
            let baseline = args.iter().any(|a| a == "--baseline");
            let quiet = args.iter().any(|a| a == "--quiet");
            let items = eval::load(Path::new(args.first().context(USAGE)?), &cache, model.as_deref())?;
            let res: Vec<_> = items.par_iter().map(|i| eval::run(i, &p, baseline)).collect::<Result<_>>()?;
            if !quiet {
                println!("{:<44}{:>5}{:>8}{:>8}{:>6}{:>6}{:>6}{:>7}{:>6}", "file", "bars", "med ms", "|med|", "<50", "<100", "slips", "ratio", "conf");
            }
            let mut rows: Vec<_> = items.iter().zip(&res).collect();
            rows.sort_by(|a, b| eval::within(&a.1.errors, 0.1).total_cmp(&eval::within(&b.1.errors, 0.1)));
            for (i, o) in rows.iter().filter(|_| !quiet) {
                let abs: Vec<f64> = o.errors.iter().map(|e| e.abs()).collect();
                println!(
                    "{:<44}{:>5}{:>8.0}{:>8.0}{:>6.0}{:>6.0}{:>6}{:>7.2}{:>6.2}",
                    i.name.chars().take(43).collect::<String>(),
                    o.errors.len(),
                    1e3 * eval::median(&o.errors),
                    1e3 * eval::median(&abs),
                    eval::within(&o.errors, 0.05),
                    eval::within(&o.errors, 0.1),
                    o.slips,
                    o.ratio,
                    o.confidence.iter().sum::<f32>() / o.confidence.len() as f32,
                );
            }
            if args.iter().any(|a| a == "--trace") {
                for (i, o) in rows.iter().filter(|r| r.1.slips > 0) {
                    println!("\n{}", i.name);
                    let mut k = 0;
                    while k < o.trace.len() {
                        let v = (o.trace[k].1 * 2.0).round() / 2.0;
                        let n = o.trace[k..].iter().take_while(|t| (t.1 - v).abs() < 0.4).count().max(1);
                        let conf = o.confidence[k..k + n].iter().sum::<f32>() / n as f32;
                        print!("  {}-{} @{:.0}s: {v:+} c{conf:.2} |", o.trace[k].0, o.trace[k + n - 1].0, o.trace[k].2);
                        k += n;
                    }
                    println!();
                }
            }
            if args.iter().any(|a| a == "--confidence") {
                let bars: Vec<(f32, bool)> =
                    res.iter().flat_map(|o| o.confidence.iter().zip(&o.trace).map(|(c, t)| (*c, t.1.abs() > 0.3))).collect();
                let wrong = bars.iter().filter(|b| b.1).count().max(1);
                for t in [0.3, 0.4, 0.5, 0.6, 0.65, 0.7, 0.75] {
                    let hit: Vec<_> = bars.iter().filter(|b| b.0 < t).collect();
                    let caught = hit.iter().filter(|b| b.1).count();
                    println!("below {t}: {:.1}% of bars, catches {:.0}% of wrong ones", 100.0 * hit.len() as f64 / bars.len() as f64, 100.0 * caught as f64 / wrong as f64);
                }
            }
            let all: Vec<f64> = res.iter().flat_map(|o| o.errors.clone()).collect();
            let per = |s: f64| res.iter().map(|o| eval::within(&o.errors, s)).sum::<f64>() / res.len() as f64;
            let near: Vec<f64> = all.iter().copied().filter(|e| e.abs() < 0.15).collect();
            println!(
                "{} files, {} bars | bias {:.1} ms | bars <50ms {:.1}% <100ms {:.1}% | file mean <50 {:.1}% <100 {:.1}% | slipped bars {} in {} files",
                res.len(), all.len(), 1e3 * eval::median(&near), eval::within(&all, 0.05), eval::within(&all, 0.1),
                per(0.05), per(0.1), res.iter().map(|o| o.slips).sum::<usize>(), res.iter().filter(|o| o.slips > 0).count()
            );
        }
        "selftest" => selftest::run(&args)?,
        _ => bail!(USAGE),
    }
    Ok(())
}
