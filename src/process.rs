//! The recovery workflow: analyze, cut, verify, export audio, report.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::analyze::{analysis_to_dict, analyze, Analysis};
use crate::cancel;
use crate::duplication::{load_duplication_verdict, verdict_to_dict, DuplicationVerdict};
use crate::errors::{NvidiaFixError, Result};
use crate::probe::{probe_duration, probe_media};
use crate::rebuild::{full_length_block, FullLengthBlockOptions};
use crate::tools;
use crate::types::{
    caveat_for, clean_numbers, commas, file_name, path_text, resolve_path, round6,
    ProgressCallback, Sample, DECODE_VALIDATE_SECONDS, FULL_LENGTH_SUFFIX,
};
use crate::verify::{cut_tail, decode_check, export_early_audio, verify_first_packet, DecodeCheck};

pub struct ProcessOptions {
    pub out_dir: Option<String>,
    pub full_decode: bool,
    pub full_length: bool,
    /// Export the extra files too: the early audio and the JSON report. When
    /// false only the recovered clean video is written (plus the full-length
    /// rebuild if it was explicitly requested).
    pub export_extras: bool,
    pub progress: Option<ProgressCallback>,
}

impl Default for ProcessOptions {
    fn default() -> Self {
        Self {
            out_dir: None,
            full_decode: true,
            full_length: false,
            export_extras: true,
            progress: None,
        }
    }
}

struct CleanTail {
    accepted: Sample,
    verify: Value,
    attempts: Vec<Value>,
}

enum CandidateAttempt {
    Accepted { verify: Value },
    Failed { failure: Value },
}

fn notify(progress: Option<&ProgressCallback>, message: &str) {
    if let Some(callback) = progress {
        // A UI callback must never break recovery.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            callback(message);
        }));
    }
}

fn unique_base(out_dir: &Path, stem: &str, audio_ext: &str) -> String {
    let mut base = format!("{stem}.clean");
    let mut index = 1usize;
    let taken = |candidate: &str| -> bool {
        let audio_name = format!("{candidate}.audio{audio_ext}");
        [
            format!("{candidate}.mp4"),
            audio_name,
            format!("{candidate}.report.json"),
            format!("{candidate}{FULL_LENGTH_SUFFIX}"),
        ]
        .iter()
        .any(|name| out_dir.join(name).exists())
    };
    while taken(&base) {
        index += 1;
        base = format!("{stem}.clean-{index}");
    }
    base
}

fn blocking_output(check: &DecodeCheck) -> Vec<String> {
    if !check.errors.is_empty() {
        return check.errors.clone();
    }
    if !check.unclassified.is_empty() {
        return check.unclassified.clone();
    }
    vec![format!("ffmpeg exited with {}", check.returncode)]
}

fn try_candidate(
    source: &Path,
    candidate: &Sample,
    attempt: usize,
    total: usize,
    temp: &Path,
    video_out: &Path,
    progress: Option<&ProgressCallback>,
) -> Result<CandidateAttempt> {
    let outcome = (|| -> Result<CandidateAttempt> {
        notify(
            progress,
            &format!(
                "Cutting the clean tail from {:.3} s (candidate {attempt} of {total})…",
                candidate.pts
            ),
        );
        cut_tail(source, candidate, temp, 1_800_000)?;
        notify(
            progress,
            "Verifying that the cut starts on the exact source packet…",
        );
        let check = verify_first_packet(source, candidate, temp)?;
        if !check.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let reason = check
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("first packet verification failed")
                .to_string();
            return Ok(CandidateAttempt::Failed {
                failure: json!({
                    "seconds": round6(candidate.pts),
                    "error": reason,
                }),
            });
        }
        notify(
            progress,
            "Checking the first seconds of the recovered video…",
        );
        let start_check = decode_check(temp, Some(DECODE_VALIDATE_SECONDS), 1_800_000)?;
        if !start_check.ok {
            let details: Vec<String> = blocking_output(&start_check).into_iter().take(5).collect();
            return Ok(CandidateAttempt::Failed {
                failure: json!({
                    "seconds": round6(candidate.pts),
                    "error": "decode errors at start of cut",
                    "details": details,
                }),
            });
        }
        fs::rename(temp, video_out).map_err(|error| {
            NvidiaFixError::new(format!(
                "Could not move {} to {}: {error}",
                temp.display(),
                video_out.display()
            ))
        })?;
        Ok(CandidateAttempt::Accepted { verify: check })
    })();
    if temp.exists() {
        let _ = fs::remove_file(temp);
    }
    outcome
}

/// Walk the clean keyframe candidates until one cut verifies end to end.
fn accept_clean_tail(
    source: &Path,
    analysis: &Analysis,
    destination: &Path,
    base: &str,
    video_out: &Path,
    progress: Option<&ProgressCallback>,
) -> Result<CleanTail> {
    let mut attempts: Vec<Value> = Vec::new();
    for (index, candidate) in analysis.candidates.iter().enumerate() {
        let attempt = index + 1;
        let temp = destination.join(format!("{base}.try{attempt}.part.mp4"));
        let result = try_candidate(
            source,
            candidate,
            attempt,
            analysis.candidates.len(),
            &temp,
            video_out,
            progress,
        )?;
        match result {
            CandidateAttempt::Accepted { verify } => {
                return Ok(CleanTail {
                    accepted: candidate.clone(),
                    verify,
                    attempts,
                });
            }
            CandidateAttempt::Failed { failure } => attempts.push(failure),
        }
    }

    let sample = &attempts[..attempts.len().min(3)];
    let text = serde_json::to_string(sample).unwrap_or_else(|_| "[]".to_string());
    Err(NvidiaFixError::processing(format!(
        "Could not produce a clean tail. Every clean keyframe candidate failed verification: {text}"
    )))
}

fn export_audio(
    source: &Path,
    cut_point: f64,
    audio_out: &Path,
    progress: Option<&ProgressCallback>,
) -> Result<Option<Value>> {
    notify(progress, "Exporting the audio from before the cut…");
    let outcome = (|| -> Result<Value> {
        export_early_audio(source, cut_point, audio_out, 1_800_000)?;
        let size_bytes = fs::metadata(audio_out)
            .map_err(|error| NvidiaFixError::new(error.to_string()))?
            .len();
        let duration = probe_duration(audio_out)?;
        Ok(clean_numbers(json!({
            "name": file_name(audio_out),
            "size_bytes": size_bytes,
            "duration_seconds": round6(duration),
        })))
    })();
    match outcome {
        Ok(info) => Ok(Some(info)),
        Err(error) => {
            if audio_out.exists() {
                let _ = fs::remove_file(audio_out);
            }
            if error.is_cancelled() {
                Err(error)
            } else {
                Ok(None)
            }
        }
    }
}

fn verify_video(
    video_out: &Path,
    full_decode: bool,
    progress: Option<&ProgressCallback>,
) -> Result<DecodeCheck> {
    if !full_decode {
        return Ok(DecodeCheck::empty_ok());
    }
    notify(progress, "Decoding the recovered video to verify it…");
    decode_check(video_out, None, 1_800_000)
}

fn measure_duration(video_out: &Path) -> Result<f64> {
    let mut duration = probe_duration(video_out)?;
    if let Ok(output_media) = probe_media(video_out) {
        if output_media.video.duration.is_finite() {
            duration = output_media.video.duration;
        }
    }
    Ok(duration)
}

fn load_duplication(
    source: &Path,
    last_bad: Option<&Sample>,
) -> (Option<Value>, Option<DuplicationVerdict>) {
    let Some(last_bad) = last_bad else {
        return (None, None);
    };
    match load_duplication_verdict(source, last_bad.pts, None) {
        Ok(verdict) => (Some(verdict_to_dict(&verdict)), Some(verdict)),
        Err(error) => (Some(json!({ "unavailable": error.message })), None),
    }
}

pub fn process(input: &str, options: ProcessOptions) -> Result<Value> {
    let ProcessOptions {
        out_dir,
        full_decode,
        full_length,
        export_extras,
        progress,
    } = options;
    let progress_ref = progress.as_ref();
    cancel::check()?;

    let source = resolve_path(input);
    notify(
        progress_ref,
        "Reading the container and scanning every video sample…",
    );
    let analysis = analyze(&path_text(&source))?;
    let analysis_doc = analysis_to_dict(&analysis);

    if analysis.is_healthy() {
        notify(
            progress_ref,
            "No corruption detected. The file is already intact.",
        );
        let Value::Object(mut map) = analysis_doc else {
            return Err(NvidiaFixError::new(
                "Internal error: analysis is not an object.",
            ));
        };
        map.insert("status".into(), json!("healthy"));
        map.insert(
            "message".into(),
            json!("No corruption detected. This file is already intact."),
        );
        map.insert("recovery".into(), Value::Null);
        map.insert("paths".into(), Value::Null);
        return Ok(Value::Object(map));
    }

    if analysis.candidates.is_empty() {
        return Err(NvidiaFixError::no_clean_keyframe(
            "No clean keyframe was found after the last damaged sample. The corruption may extend to the end of the file, so no clean tail can be recovered.",
        ));
    }

    notify(
        progress_ref,
        &format!(
            "Found {} damaged samples. First clean keyframe: {:.3} s.",
            commas(analysis.bad_samples as u64),
            analysis.candidates[0].pts
        ),
    );

    let destination = match out_dir {
        Some(dir) => resolve_path(&dir),
        None => source
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    fs::create_dir_all(&destination).map_err(|error| {
        NvidiaFixError::new(format!(
            "Could not create {}: {error}",
            destination.display()
        ))
    })?;

    let audio_codec = analysis
        .media
        .audio
        .as_ref()
        .map(|audio| audio.codec_name.as_str())
        .unwrap_or("");
    let audio_ext = if audio_codec == "aac" { ".m4a" } else { ".mka" };
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name(&source));
    let base = unique_base(&destination, &stem, audio_ext);
    let video_out = destination.join(format!("{base}.mp4"));
    let audio_out = destination.join(format!("{base}.audio{audio_ext}"));
    let report_out = destination.join(format!("{base}.report.json"));

    let clean_tail = accept_clean_tail(
        &source,
        &analysis,
        &destination,
        &base,
        &video_out,
        progress_ref,
    )?;
    let CleanTail {
        accepted,
        verify,
        attempts,
    } = clean_tail;

    let audio_info = if export_extras && analysis.media.audio.is_some() {
        export_audio(&source, accepted.pts, &audio_out, progress_ref)?
    } else {
        None
    };

    let decode_result = verify_video(&video_out, full_decode, progress_ref)?;
    let decode_errors = decode_result.errors.clone();
    let duration = measure_duration(&video_out)?;
    let (duplication, verdict) = load_duplication(&source, analysis.last_bad.as_ref());
    let (full_length_info, full_length_output) = if full_length {
        let (info, output) = full_length_block(FullLengthBlockOptions {
            source: &source,
            tail_video: &video_out,
            tail_duration: duration,
            clean_start: accepted.pts,
            verdict: verdict.as_ref(),
            destination: &destination,
            base: &base,
            full_decode,
            progress: progress_ref,
        })?;
        (Some(info), output)
    } else {
        (None, None)
    };

    let packets = verify
        .get("output_packets")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .trunc() as i64;
    let first_packet_sha256 = verify
        .get("first_packet_sha256")
        .cloned()
        .unwrap_or(Value::Null);
    let source_sample_sha256 = verify
        .get("source_sample_sha256")
        .cloned()
        .unwrap_or(Value::Null);
    let video_size = fs::metadata(&video_out)
        .map_err(|error| NvidiaFixError::new(error.to_string()))?
        .len();

    let recovery = json!({
        "clean_start_seconds": round6(accepted.pts),
        "video": {
            "name": file_name(&video_out),
            "size_bytes": video_size,
            "duration_seconds": round6(duration),
            "packets": packets,
            "first_packet_sha256": first_packet_sha256,
            "source_sample_sha256": source_sample_sha256,
            "decode_errors": decode_errors.len(),
        },
        "audio": audio_info.clone().unwrap_or(Value::Null),
        "decode_error_sample": decode_errors.iter().take(20).cloned().collect::<Vec<_>>(),
        "muxer_warnings": decode_result.warnings.len(),
        "muxer_warning_sample": decode_result.warnings.iter().take(3).cloned().collect::<Vec<_>>(),
        "unclassified_output": decode_result.unclassified.iter().take(5).cloned().collect::<Vec<_>>(),
        "full_decode_returncode": decode_result.returncode,
        "attempts": attempts,
    });

    let Value::Object(mut report) = analysis_doc else {
        return Err(NvidiaFixError::new(
            "Internal error: analysis is not an object.",
        ));
    };
    let status = if decode_result.ok && decode_result.unclassified.is_empty() {
        "success"
    } else {
        "success_with_warnings"
    };
    report.insert("status".into(), json!(status));
    report.insert("recovery".into(), recovery);
    report.insert("duplication".into(), duplication.unwrap_or(Value::Null));
    report.insert(
        "full_length".into(),
        full_length_info.clone().unwrap_or(Value::Null),
    );
    report.insert("caveat".into(), json!(caveat_for(accepted.pts)));

    let mut warning: Option<&str> = None;
    if !decode_result.errors.is_empty() {
        warning = Some(
            "The tail was recovered and its first packets verify, but a full decode reported errors. Inspect the decode_error_sample list.",
        );
    } else if !decode_result.unclassified.is_empty() {
        warning = Some(
            "The full decode produced output this tool could not classify. Inspect recovery.unclassified_output.",
        );
    }
    if let Some(info) = full_length_info.as_ref() {
        let rebuild_errors = info
            .get("decode_errors")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if rebuild_errors != 0.0 {
            warning = Some(
                "The clean tail verifies, but the full-length rebuild reported decoder errors. Inspect full_length.decode_error_sample.",
            );
        }
    }
    if let Some(text) = warning {
        report.insert("warning".into(), json!(text));
    }

    cancel::check()?;
    let report_value = clean_numbers(Value::Object(report));
    let report_path: Option<PathBuf> = if export_extras {
        let report_text = serde_json::to_string_pretty(&report_value)
            .map_err(|error| NvidiaFixError::new(error.to_string()))?;
        notify(progress_ref, "Writing the recovery report…");
        fs::write(&report_out, report_text).map_err(|error| {
            NvidiaFixError::new(format!("Could not write {}: {error}", report_out.display()))
        })?;
        Some(report_out)
    } else {
        None
    };

    let Value::Object(mut result) = report_value else {
        return Err(NvidiaFixError::new(
            "Internal error: report is not an object.",
        ));
    };
    result.insert(
        "paths".into(),
        json!({
            "video": path_text(&video_out),
            "audio": if audio_info.is_some() { json!(path_text(&audio_out)) } else { Value::Null },
            "full_length": full_length_output,
            "report": report_path.as_ref().map(|path| json!(path_text(path))).unwrap_or(Value::Null),
        }),
    );
    Ok(Value::Object(result))
}

/// Convenience for callers that already hold a path.
pub fn process_path(input: &Path, options: ProcessOptions) -> Result<Value> {
    tools::ensure_tools()?;
    process(&path_text(input), options)
}
