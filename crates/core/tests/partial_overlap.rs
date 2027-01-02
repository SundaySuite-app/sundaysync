//! D-103: clips that only partly overlap the reference.
//!
//! Every other fixture starts its cameras after the recorder and stops them before it, and a
//! real shoot does not. That gap hid a refusal of any camera that ran a few seconds outside
//! the longest recording.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use sundaysync_core::{CancelToken, NoProgress, Sidecar, SyncRequest, SyncResult, UnsyncedReason};
use sundaysync_fixturegen::{
    rng::Rng,
    signal::{generate_master, resample},
    wav::write_mono,
};

const RATE: u32 = 48_000;

fn have_ffmpeg() -> bool {
    let found = Sidecar::from_path().is_ok();
    assert!(
        found || std::env::var("SUNDAYSYNC_REQUIRE_FFMPEG").is_err(),
        "ffmpeg is required in this environment but was not found"
    );
    found
}

fn cut(master: &[f32], start: f64, len: f64) -> Vec<f32> {
    let at = |s: f64| (s * f64::from(RATE)) as usize;
    master[at(start)..at(start + len)].to_vec()
}

fn noisy(samples: &[f32], seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    samples
        .iter()
        .map(|s| 0.6 * s + 0.01 * rng.normal() as f32)
        .collect()
}

fn run(name: &str, recorder: &[f32], camera: &[f32]) -> SyncResult {
    let dir = std::env::temp_dir()
        .join("sundaysync-partial")
        .join(format!("pid-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (device, samples) in [("recorder", recorder), ("camera", camera)] {
        std::fs::create_dir_all(dir.join(device)).unwrap();
        write_mono(
            &dir.join(device).join(format!("{device}.wav")),
            samples,
            RATE,
        )
        .unwrap();
    }
    let request = SyncRequest {
        cache_dir: Some(dir.join("cache")),
        ..SyncRequest::new(vec![dir.clone()])
    };
    let result = sundaysync_core::sync(&request, &NoProgress, &CancelToken::new()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn camera_offset(r: &SyncResult) -> Option<f64> {
    let camera = PathBuf::from("camera.wav");
    r.placements
        .iter()
        .find(|p| p.file.file_name() == camera.file_name())
        .map(|p| p.offset_seconds)
}

#[test]
fn a_camera_running_outside_the_recorder_is_still_placed() {
    if !have_ffmpeg() {
        return;
    }
    let master = generate_master(&mut Rng::new(31), 420.0, RATE);
    // (name, recorder start, recorder length, camera start, camera length)
    for (name, rs, rl, cs, cl) in [
        ("starts-20s-early", 20.0, 320.0, 0.0, 300.0),
        ("starts-150s-early", 150.0, 270.0, 0.0, 260.0),
        ("ends-60s-late", 0.0, 300.0, 120.0, 240.0),
    ] {
        let r = run(
            name,
            &cut(&master, rs, rl),
            &noisy(&cut(&master, cs, cl), 5),
        );
        let got = camera_offset(&r).unwrap_or_else(|| panic!("{name}: refused {:?}", r.unsynced));
        let want = cs - rs;
        assert!(
            (got - want).abs() < 0.010,
            "{name}: wanted {want}, got {got}"
        );
    }
}

#[test]
fn a_drifting_partial_overlap_is_read_at_the_middle_of_the_clip() {
    if !have_ffmpeg() {
        return;
    }
    let master = generate_master(&mut Rng::new(32), 620.0, RATE);
    let recorder = cut(&master, 200.0, 420.0);
    // 100 ppm over 400 s: the offset at the middle of the overlap (300 s in) is 10 ms away
    // from the one at the middle of the clip (200 s in).
    let ratio = 1.0 + 100e-6;
    let camera = noisy(&resample(&cut(&master, 0.0, 400.0), ratio), 6);
    let r = run("drift", &recorder, &camera);
    let got = camera_offset(&r).unwrap_or_else(|| panic!("refused {:?}", r.unsynced));
    let stretch = (camera.len() as f64 / (400.0 * f64::from(RATE)) - 1.0).signum() * 100e-6;
    let want = -200.0 - stretch * 200.0;
    assert!(
        (got - want).abs() < 0.004,
        "wanted {want} at the clip's middle, got {got}"
    );
}

#[test]
fn an_unrelated_clip_gets_no_second_chance_out_of_an_overlap() {
    if !have_ffmpeg() {
        return;
    }
    let recorder = generate_master(&mut Rng::new(33), 320.0, RATE);
    for seed in 40..46 {
        let other = generate_master(&mut Rng::new(seed), 300.0, RATE);
        let r = run(&format!("unrelated-{seed}"), &recorder, &other);
        assert_eq!(
            camera_offset(&r),
            None,
            "seed {seed} placed unrelated audio"
        );
        assert_eq!(r.unsynced[0].reason, UnsyncedReason::LowConfidence);
    }
}
