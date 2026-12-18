use strync_core::testing::{perform, score, simple_score, tempo};
use strync_core::timeline::{unroll, SyncMap, Timeline};
use strync_core::{align, audio, export, features::Features, gpif::SyncPoint};

const T: &str = "<Time>4/4</Time>\n";

fn order(bars: &[&str]) -> Vec<usize> {
    unroll(&score("", bars, &[]).score().unwrap())
}
fn rep(start: bool, end: bool, count: u32) -> String {
    format!("{T}<Repeat start=\"{start}\" end=\"{end}\" count=\"{count}\" />\n")
}

#[test]
fn repeats() {
    let (s, e, both) = (rep(true, false, 0), rep(false, true, 3), rep(true, true, 2));
    assert_eq!(order(&[T, &s, &e, T]), [0, 1, 2, 1, 2, 1, 2, 3]);
    assert_eq!(order(&[T, &both, T]), [0, 1, 1, 2]);
    // No opening sign: repeat from the beginning, or from after the previous repeat.
    let e2 = rep(false, true, 2);
    assert_eq!(order(&[T, &e2, T, &e2]), [0, 1, 0, 1, 2, 3, 2, 3]);
}

#[test]
fn endings_spanning_several_bars() {
    // The layout of a real file: two closing signs with later endings after each.
    let (s, e) = (rep(true, false, 0), rep(false, true, 2));
    let a1 = format!("{T}<AlternateEndings>1</AlternateEndings>\n");
    let a2 = format!("{T}<AlternateEndings>2</AlternateEndings>\n");
    let a3 = format!("{T}<AlternateEndings>3</AlternateEndings>\n");
    assert_eq!(order(&[T, &s, T, &a1, &e, &a2, &e, &a3, T]), [0, 1, 2, 3, 4, 1, 2, 5, 6, 1, 2, 7, 8]);
}

#[test]
fn da_capo_al_fine_and_coda() {
    let fine = format!("{T}<Directions><Target>Fine</Target></Directions>\n");
    let dc = format!("{T}<Directions><Jump>DaCapoAlFine</Jump></Directions>\n");
    assert_eq!(order(&[T, &fine, T, &dc, T]), [0, 1, 2, 3, 0, 1]);
    let to = format!("{T}<Directions><Jump>DaCoda</Jump></Directions>\n");
    let ds = format!("{T}<Directions><Jump>DaSegnoAlCoda</Jump></Directions>\n");
    let segno = format!("{T}<Directions><Target>Segno</Target></Directions>\n");
    let coda = format!("{T}<Directions><Target>Coda</Target></Directions>\n");
    assert_eq!(order(&[T, &segno, &to, T, &ds, &coda]), [0, 1, 2, 3, 4, 1, 2, 5]);
}

#[test]
fn meters_and_tempo_changes() {
    let master = format!("<Automations>\n{}{}</Automations>\n", tempo(0, 60.0), tempo(2, 120.0));
    let gp = score(&master, &["<Time>4/4</Time>\n", "<Time>6/8</Time>\n", "<Time>7/8</Time>\n"], &[]);
    let tl = Timeline::new(&gp.score().unwrap());
    assert_eq!(tl.end_q, 4.0 + 3.0 + 3.5);
    assert!((tl.nominal_seconds(tl.end_q) - (7.0 + 3.5 / 2.0)).abs() < 1e-9);
    assert_eq!(tl.beats.iter().filter(|b| b.played_bar == 1).map(|b| b.q).collect::<Vec<_>>(), [4.0, 5.5]);
}

#[test]
fn sync_survives_writing_and_leaves_the_rest_alone() {
    let gp = simple_score(8, 120.0);
    let tl = Timeline::new(&gp.score().unwrap());
    for lead in [2.25, -1.5] {
        let pts: Vec<SyncPoint> = (0..8)
            .map(|i| SyncPoint { played_bar: i, pos: if i == 3 { 0.5 } else { 0.0 }, time: lead + i as f64 * 1.97 })
            .collect();
        let audio = export::NewAudio { file_name: "a ]]> b.MP3", bytes: b"sound" };
        let bytes = export::write(&gp, &tl, &pts, Some(audio)).unwrap();
        let out = strync_core::gpif::GpFile::from_bytes(bytes).unwrap();
        let s = out.score().unwrap();
        assert_eq!(s.sync.len(), 8);
        for (a, b) in s.sync.iter().zip(&pts) {
            assert_eq!((a.played_bar, a.pos), (b.played_bar, b.pos));
            assert!((a.time - b.time).abs() < 2e-5);
        }
        assert_eq!(out.entry(s.audio_path.as_ref().unwrap()).unwrap(), b"sound");
        // Writing again replaces everything instead of piling up.
        let again = export::write(&out, &tl, &pts, None).unwrap();
        assert_eq!(strync_core::gpif::GpFile::from_bytes(again).unwrap().gpif, out.gpif);
        assert!(out.gpif.contains(&gp.gpif[gp.gpif.find("<Tracks>\n<Track").unwrap()..gp.gpif.find("</GPIF>").unwrap()]));
    }
}

#[test]
fn rejects_unordered_points_and_old_formats() {
    let gp = simple_score(4, 120.0);
    let tl = Timeline::new(&gp.score().unwrap());
    let p = |b, time| SyncPoint { played_bar: b, pos: 0.0, time };
    let audio = || Some(export::NewAudio { file_name: "a.mp3", bytes: b"x" });
    assert!(export::write(&gp, &tl, &[p(0, 1.0), p(1, 0.5)], audio()).is_err());
    let e = strync_core::gpif::GpFile::from_bytes(b"\x18FICHIER GUITAR PRO v5.10".to_vec()).err().unwrap();
    assert!(e.to_string().contains("Save As"));
}

#[test]
fn resampling_keeps_time_and_level() {
    let x: Vec<f32> = (0..44100).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 44100.0).sin()).collect();
    let y = audio::resample(&x, 44100, 22050);
    for i in 2000..20000 {
        let want = (i as f32 * 440.0 * std::f32::consts::TAU / 22050.0).sin();
        assert!((y[i] - want).abs() < 0.01, "{i}: {} vs {want}", y[i]);
    }
}

#[test]
fn finds_a_drifting_performance() {
    let gp = simple_score(32, 120.0);
    let score = gp.score().unwrap();
    let tl = Timeline::new(&score);
    // 3 s of silence, 8% slower than written, with a slow tempo wobble on top.
    let clock = |q: f64| 3.0 + q * 0.54 + 0.35 * (q * 0.08).sin();
    let audio = perform(&tl, clock(tl.end_q) + 4.0, clock);
    let f = Features::analyze(&audio, None).unwrap();
    let a = align::align(&score, &tl, &f, &[], &Default::default()).unwrap();
    let mut worst = 0f64;
    let mut sum = 0.0;
    for &(q, t) in &a.beats[..a.beats.len() - 1] {
        worst = worst.max((t - clock(q)).abs());
        sum += (t - clock(q)).abs();
    }
    let mean = sum / (a.beats.len() - 1) as f64;
    assert!(mean < 0.02 && worst < 0.06, "mean {mean}, worst {worst}");

    // A pinned point is honoured exactly, even a wrong one.
    let pin = SyncPoint { played_bar: 10, pos: 0.0, time: clock(40.0) + 0.1 };
    let b = align::align(&score, &tl, &f, &[pin.clone()], &Default::default()).unwrap();
    assert!((align::interpolate(&b.beats, 40.0) - pin.time).abs() < 1e-3);
    assert!((align::interpolate(&b.beats, 100.0) - clock(100.0)).abs() < 0.05);
}

#[test]
fn sync_map_inverts() {
    let gp = simple_score(4, 120.0);
    let tl = Timeline::new(&gp.score().unwrap());
    let m = SyncMap::new(vec![(0.0, 1.0), (4.0, 3.5), (8.0, 5.0)], &tl);
    for q in [-2.0, 0.0, 3.0, 7.9, 12.0] {
        assert!((m.quarter(m.time(q)) - q).abs() < 1e-9);
    }
}
