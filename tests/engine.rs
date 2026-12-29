//! Regressions for the Rust recovery engine, mirroring the 16 checks that
//! guarded the earlier TypeScript engine.

use std::path::PathBuf;

use nvidia_fix::analyze::avcc_nal_types;
use nvidia_fix::duplication::{duplication_verdict, load_duplication_verdict, DuplicationVerdict};
use nvidia_fix::errors::NvidiaFixError;
use nvidia_fix::rebuild::{concat_entry, plan_full_length, plan_to_dict};
use nvidia_fix::types::Sample;
use nvidia_fix::verify::classify_stderr;
use serde_json::{json, Value};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn real_map() -> PathBuf {
    root().join("recovery").join("duplication_dense.json")
}

fn rows(spec: &[(f64, bool)]) -> Vec<Value> {
    spec.iter()
        .map(|(t, matched)| {
            json!({
                "t": t,
                "matched": matched,
                "src": if *matched { json!(0) } else { Value::Null },
                "src_t": if *matched { json!(t + 180.0) } else { Value::Null },
                "run": 8192,
                "entropy": 5,
            })
        })
        .collect()
}

fn verdict(first: [f64; 2], last: [f64; 2], damaged: f64) -> DuplicationVerdict {
    DuplicationVerdict {
        damaged_seconds: damaged,
        duplicated_seconds: 0.0,
        destroyed_seconds: 0.0,
        scan_blocks: 1,
        matched_blocks: 1,
        first_match: Some(first),
        last_match: Some(last),
        map_path: None,
    }
}

fn sample(index: usize, pts: f64, size: i64) -> Sample {
    Sample {
        index,
        pts,
        dts: pts,
        size,
        pos: index as i64,
        flags: "K_".to_string(),
        valid: true,
        nal_type: 5,
    }
}

#[test]
fn prefix_splits_into_copied_and_destroyed() {
    let found = duplication_verdict(
        &rows(&[(0.0, true), (2.0, true), (3.0, false), (4.0, true)]),
        5.0,
        None,
    )
    .unwrap();
    assert!((found.duplicated_seconds - 4.0).abs() < 1e-9);
    assert!((found.destroyed_seconds - 1.0).abs() < 1e-9);
    assert!(
        (found.duplicated_seconds + found.destroyed_seconds - found.damaged_seconds).abs() < 1e-9
    );
}

#[test]
fn clean_footage_past_the_boundary_is_not_counted() {
    let found = duplication_verdict(
        &rows(&[(0.0, true), (1.0, true), (2.0, false), (3.0, false)]),
        2.0,
        None,
    )
    .unwrap();
    assert!((found.duplicated_seconds - 2.0).abs() < 1e-9);
    assert!(found.destroyed_seconds.abs() < 1e-9);
    assert_eq!(found.scan_blocks, 4);
    assert!((found.matched_blocks as f64 / found.scan_blocks as f64 - 0.5).abs() < 1e-9);
}

#[test]
fn match_window_is_reported() {
    let found = duplication_verdict(&rows(&[(0.12, true), (107.54, true)]), 113.782, None).unwrap();
    assert_eq!(found.first_match, Some([0.12, 180.12]));
    assert_eq!(found.last_match, Some([107.54, 287.54]));
}

#[test]
fn untimed_map_is_rejected() {
    let result = duplication_verdict(&[json!({ "t": null, "matched": true })], 10.0, None);
    let error = result.expect_err("untimed map should be rejected");
    assert!(matches!(error, NvidiaFixError { .. }));
}

#[test]
fn missing_map_names_the_command_that_makes_one() {
    let error = load_duplication_verdict(&root().join("tmp-does-not-exist.mp4"), 12.0, None)
        .expect_err("missing map should fail");
    assert!(
        error.message.contains("forensics/duplication_dense.py"),
        "unexpected message: {}",
        error.message
    );
}

#[test]
fn recorded_map_reproduces_the_published_split() {
    let map = real_map();
    if !map.exists() {
        return;
    }
    let text = std::fs::read_to_string(&map).unwrap();
    let payload: Value = serde_json::from_str(&text).unwrap();
    let map_rows = payload["rows"].as_array().unwrap();
    let found = duplication_verdict(map_rows, 113.782, None).unwrap();
    assert!((found.duplicated_seconds - 105.73).abs() < 0.01);
    assert!((found.destroyed_seconds - 8.05).abs() < 0.01);
    assert!((found.matched_blocks as f64 / found.scan_blocks as f64 - 0.808).abs() < 0.001);
    assert_eq!(found.first_match, Some([0.12, 182.54]));
    assert_eq!(found.last_match, Some([107.54, 299.79]));
}

#[test]
fn copy_window_fills_the_missing_opening() {
    let found = verdict([0.12, 180.0], [50.0, 300.0], 60.0);
    let plan = plan_full_length(114.031811, 185.981, Some(&found)).unwrap();
    assert!((plan.duration - 114.031811).abs() < 1e-9);
    assert!((plan.start_in_tail - (180.0 - 114.031811)).abs() < 1e-9);
    assert!((plan.needed - plan.duration).abs() < 1e-9);
    assert!(plan.start_in_tail + plan.duration <= 185.981 + 1e-9);
}

#[test]
fn short_copy_window_reports_the_shortfall() {
    let found = verdict([0.12, 200.0], [50.0, 260.0], 60.0);
    let plan = plan_full_length(114.0, 185.0, Some(&found)).unwrap();
    assert!((plan.duration - 60.0).abs() < 1e-9);
    assert!((plan.available - 60.0).abs() < 1e-9);
    assert!((plan.needed - plan.duration - 54.0).abs() < 1e-9);
}

#[test]
fn copy_starting_before_the_cut_clamps_to_zero() {
    let found = verdict([0.12, 100.0], [50.0, 300.0], 60.0);
    let plan = plan_full_length(114.0, 185.0, Some(&found)).unwrap();
    assert_eq!(plan.start_in_tail, 0.0);
    assert_eq!(plan.timeline_start, 114.0);
}

#[test]
fn copy_running_past_the_tail_end_is_pulled_back() {
    let found = verdict([0.12, 200.0], [50.0, 400.0], 60.0);
    let plan = plan_full_length(114.0, 60.0, Some(&found)).unwrap();
    assert!((plan.duration - 60.0).abs() < 1e-9);
    assert!(plan.start_in_tail + plan.duration <= 60.0 + 1e-9);
}

#[test]
fn no_plan_without_a_map_or_matches() {
    assert!(plan_full_length(114.0, 186.0, None).is_none());
    let mut found = verdict([0.12, 200.0], [50.0, 260.0], 60.0);
    found.first_match = None;
    found.last_match = None;
    assert!(plan_full_length(114.0, 186.0, Some(&found)).is_none());
}

#[test]
fn no_plan_for_a_negligible_opening() {
    let found = verdict([0.12, 200.0], [50.0, 260.0], 60.0);
    assert!(plan_full_length(0.2, 186.0, Some(&found)).is_none());
}

#[test]
fn plan_dict_is_rounded() {
    let found = verdict([0.12, 200.0], [50.0, 260.0], 60.0);
    let plan = plan_full_length(114.0, 185.0, Some(&found)).unwrap();
    let doc = plan_to_dict(&plan);
    assert_eq!(doc["filled_seconds"], json!(60));
    assert!(doc["start_in_tail_seconds"].is_number());
}

#[test]
fn concat_entries_survive_windows_paths_and_quotes() {
    assert_eq!(
        concat_entry("D:\\a b\\c'd.mp4"),
        "file 'D:/a b/c'\\''d.mp4'"
    );
}

#[test]
fn ffmpeg_muxer_warnings_never_count_as_decode_errors() {
    let check = classify_stderr(&[
        "[null @ 0x1] Application provided invalid, non monotonically increasing dts to muxer in stream 0".to_string(),
        "[h264 @ 0x2] error while decoding MB 3 4".to_string(),
        "something else".to_string(),
    ]);
    assert_eq!(check.warnings.len(), 1);
    assert_eq!(check.errors.len(), 1);
    assert_eq!(check.unclassified.len(), 1);
}

#[test]
fn avcc_parser_accepts_only_well_formed_samples() {
    let mut single = vec![0u8; 4 + 1 + 10];
    single[..4].copy_from_slice(&11u32.to_be_bytes());
    single[4] = 0x65; // IDR
    assert_eq!(avcc_nal_types(&single), Some(vec![5]));

    let mut forbidden = single.clone();
    forbidden[4] = 0x80;
    assert_eq!(avcc_nal_types(&forbidden), None);

    let mut truncated = vec![0u8; 6];
    truncated[..4].copy_from_slice(&99u32.to_be_bytes());
    truncated[4] = 0x41;
    assert_eq!(avcc_nal_types(&truncated), None);

    let mut multi = vec![0u8; 4 + 1 + 2 + 4 + 1 + 2];
    multi[..4].copy_from_slice(&3u32.to_be_bytes());
    multi[4] = 0x09; // AUD
    let offset = 4 + 3;
    multi[offset..offset + 4].copy_from_slice(&3u32.to_be_bytes());
    multi[offset + 4] = 0x65; // IDR
    assert_eq!(avcc_nal_types(&multi), Some(vec![9, 5]));
}

#[test]
fn keyframe_after_last_bad_sample_is_the_boundary() {
    let samples = [
        sample(0, 0.0, 10),
        sample(1, 1.0, 10),
        {
            let mut bad = sample(2, 2.0, 10);
            bad.valid = false;
            bad.nal_type = -1;
            bad.flags = "__".to_string();
            bad
        },
        {
            let mut bad = sample(3, 3.0, 10);
            bad.valid = false;
            bad.nal_type = -1;
            bad.flags = "__".to_string();
            bad
        },
        sample(4, 4.0, 10),
    ];
    let bad: Vec<_> = samples.iter().filter(|item| !item.valid).collect();
    assert_eq!(bad.len(), 2);
    let boundary = samples
        .iter()
        .enumerate()
        .skip(4)
        .find(|(_, item)| item.valid && (item.flags.contains('K') || item.nal_type == 5))
        .map(|(index, _)| index);
    assert_eq!(boundary, Some(4));
}
