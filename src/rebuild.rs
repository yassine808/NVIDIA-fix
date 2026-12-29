//! Complete-length rebuild: the copied opening, then the clean tail, then the
//! original audio over both. Stream copies only - nothing is re-encoded.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::duplication::DuplicationVerdict;
use crate::errors::{NvidiaFixError, Result};
use crate::tools::{ffmpeg, ffprobe_json, run, RunOptions};
use crate::types::{
    clean_numbers, round6, to_float, ProgressCallback, FULL_LENGTH_CAVEAT, FULL_LENGTH_SUFFIX,
    MIN_FULL_LENGTH_SECONDS,
};
use crate::verify::decode_check;

pub use crate::types::DUPLICATION_MAP_NAME;

#[derive(Debug, Clone, PartialEq)]
pub struct FullLengthPlan {
    pub start_in_tail: f64,
    pub duration: f64,
    pub needed: f64,
    pub available: f64,
    pub timeline_start: f64,
    pub timeline_end: f64,
}

pub fn plan_full_length(
    clean_start: f64,
    tail_duration: f64,
    verdict: Option<&DuplicationVerdict>,
) -> Option<FullLengthPlan> {
    let verdict = verdict?;
    let first = verdict.first_match?;
    let last = verdict.last_match?;
    let needed = clean_start;
    if needed < MIN_FULL_LENGTH_SECONDS || tail_duration < MIN_FULL_LENGTH_SECONDS {
        return None;
    }

    let content_start = first[1];
    let content_end = last[1];
    let available = (content_end - content_start).max(0.0);
    let duration = needed.min(available).min(tail_duration);
    if duration < MIN_FULL_LENGTH_SECONDS {
        return None;
    }

    // Tail second 0 is source second `clean_start`, so the copy begins that much
    // earlier than the content time the map reports.
    let mut start = content_start - needed;
    start = start.max(0.0).min((tail_duration - duration).max(0.0));
    Some(FullLengthPlan {
        start_in_tail: start,
        duration,
        needed,
        available,
        timeline_start: clean_start + start,
        timeline_end: clean_start + start + duration,
    })
}

pub fn plan_to_dict(plan: &FullLengthPlan) -> Value {
    clean_numbers(json!({
        "filled_seconds": round6(plan.duration),
        "start_in_tail_seconds": round6(plan.start_in_tail),
        "timeline_start_seconds": round6(plan.timeline_start),
        "timeline_end_seconds": round6(plan.timeline_end),
        "needed_seconds": round6(plan.needed),
        "available_seconds": round6(plan.available),
        "shortfall_seconds": round6((plan.needed - plan.duration).max(0.0)),
    }))
}

/// A concat-demuxer line that survives spaces, quotes and Windows paths.
pub fn concat_entry(target: &str) -> String {
    let text = target.replace('\\', "/").replace('\'', "'\\''");
    format!("file '{text}'")
}

fn notify(progress: Option<&ProgressCallback>, message: &str) {
    if let Some(callback) = progress {
        // A UI callback must never break recovery.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(message)));
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = parent.join(format!(
            "{prefix}{}-{}-{nanos}-{counter}",
            std::process::id(),
            std::thread::current().name().unwrap_or("worker")
        ));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(NvidiaFixError::new(format!(
                    "Could not create a temporary folder in {}: {error}",
                    parent.display()
                )))
            }
        }
    }
    Err(NvidiaFixError::new(format!(
        "Could not create a temporary folder in {}",
        parent.display()
    )))
}

fn low_priority(check: bool) -> RunOptions {
    RunOptions {
        check,
        low_priority: true,
        timeout_ms: 1_800_000,
    }
}

fn trunc_number(value: &Value, fallback: f64) -> i64 {
    let parsed = to_float(Some(value), fallback);
    parsed.trunc() as i64
}

pub fn rebuild_full_length(
    source: &Path,
    tail_video: &Path,
    plan: &FullLengthPlan,
    target: &Path,
    full_decode: bool,
    progress: Option<&ProgressCallback>,
) -> Result<Value> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            NvidiaFixError::new(format!("Could not create {}: {error}", parent.display()))
        })?;
    }
    let parent = target.parent().map(Path::to_path_buf).unwrap_or_default();
    let work = make_temp_dir(&parent, "nvidia-fix-rebuild-")?;

    let work_result = (|| -> Result<()> {
        let head = work.join("head.mp4");
        notify(
            progress,
            &format!(
                "Re-cutting the first {:.3} s from the copied footage…",
                plan.duration
            ),
        );
        run(
            &[
                ffmpeg().to_string_lossy().into_owned(),
                "-hide_banner".into(),
                "-v".into(),
                "error".into(),
                "-nostdin".into(),
                "-y".into(),
                "-ss".into(),
                format!("{:.6}", plan.start_in_tail),
                "-i".into(),
                tail_video.to_string_lossy().into_owned(),
                "-t".into(),
                format!("{:.6}", plan.duration),
                "-map".into(),
                "0:v:0".into(),
                "-c".into(),
                "copy".into(),
                "-avoid_negative_ts".into(),
                "make_zero".into(),
                head.to_string_lossy().into_owned(),
            ],
            low_priority(true),
        )?;

        let joined = work.join("joined.mp4");
        let listing = work.join("concat.txt");
        let listing_text = format!(
            "{}\n{}\n",
            concat_entry(&head.to_string_lossy()),
            concat_entry(&tail_video.to_string_lossy())
        );
        fs::write(&listing, listing_text).map_err(|error| {
            NvidiaFixError::new(format!("Could not write {}: {error}", listing.display()))
        })?;

        notify(progress, "Joining the rebuilt opening to the clean tail…");
        run(
            &[
                ffmpeg().to_string_lossy().into_owned(),
                "-hide_banner".into(),
                "-v".into(),
                "error".into(),
                "-nostdin".into(),
                "-y".into(),
                "-f".into(),
                "concat".into(),
                "-safe".into(),
                "0".into(),
                "-i".into(),
                listing.to_string_lossy().into_owned(),
                "-c".into(),
                "copy".into(),
                "-avoid_negative_ts".into(),
                "make_zero".into(),
                joined.to_string_lossy().into_owned(),
            ],
            low_priority(true),
        )?;

        notify(
            progress,
            "Muxing the original audio track over the whole rebuild…",
        );
        run(
            &[
                ffmpeg().to_string_lossy().into_owned(),
                "-hide_banner".into(),
                "-v".into(),
                "error".into(),
                "-nostdin".into(),
                "-y".into(),
                "-i".into(),
                joined.to_string_lossy().into_owned(),
                "-i".into(),
                source.to_string_lossy().into_owned(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "1:a:0?".into(),
                "-c".into(),
                "copy".into(),
                "-shortest".into(),
                "-movflags".into(),
                "+faststart".into(),
                target.to_string_lossy().into_owned(),
            ],
            low_priority(true),
        )?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&work);
    work_result?;

    let streams: Vec<Value> = match ffprobe_json(
        &[
            "-show_entries".to_string(),
            "stream=codec_type,duration,nb_frames".to_string(),
            "-of".to_string(),
            "json".to_string(),
            target.to_string_lossy().into_owned(),
        ],
        300_000,
    ) {
        Ok(data) => data
            .get("streams")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let find_stream = |kind: &str| -> Option<Value> {
        streams
            .iter()
            .find(|stream| stream.get("codec_type").and_then(Value::as_str) == Some(kind))
            .cloned()
    };
    let video = find_stream("video").unwrap_or_else(|| json!({}));
    let audio = find_stream("audio");
    let has_audio = audio
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|map| !map.is_empty());

    let video_duration = round6(to_float(video.get("duration"), 0.0));
    let video_frames = trunc_number(video.get("nb_frames").unwrap_or(&Value::Null), 0.0);
    let audio_duration = if has_audio {
        json!(round6(to_float(
            audio.as_ref().and_then(|stream| stream.get("duration")),
            0.0
        )))
    } else {
        Value::Null
    };
    let audio_frames = if has_audio {
        json!(trunc_number(
            audio
                .as_ref()
                .and_then(|stream| stream.get("nb_frames"))
                .unwrap_or(&Value::Null),
            0.0
        ))
    } else {
        Value::Null
    };
    let size_bytes = fs::metadata(target).map(|meta| meta.len()).unwrap_or(0);

    let mut info = Map::new();
    info.insert(
        "name".into(),
        json!(target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()),
    );
    info.insert("size_bytes".into(), json!(size_bytes));
    info.insert("video_duration_seconds".into(), json!(video_duration));
    info.insert("video_frames".into(), json!(video_frames));
    info.insert("audio_duration_seconds".into(), audio_duration);
    info.insert("audio_frames".into(), audio_frames);
    if let Some(plan_map) = plan_to_dict(plan).as_object() {
        for (key, value) in plan_map {
            info.insert(key.clone(), value.clone());
        }
    }
    info.insert("caveat".into(), json!(FULL_LENGTH_CAVEAT));
    if full_decode {
        notify(progress, "Decoding the full-length rebuild to verify it…");
        let check = decode_check(target, None, 1_800_000)?;
        info.insert("decode_errors".into(), json!(check.errors.len()));
        info.insert(
            "decode_error_sample".into(),
            json!(check.errors.iter().take(20).cloned().collect::<Vec<_>>()),
        );
        info.insert("muxer_warnings".into(), json!(check.warnings.len()));
        info.insert(
            "unclassified_output".into(),
            json!(check
                .unclassified
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()),
        );
    }
    info.insert("decode_checked".into(), json!(full_decode));
    Ok(clean_numbers(Value::Object(info)))
}

pub struct FullLengthBlockOptions<'a> {
    pub source: &'a Path,
    pub tail_video: &'a Path,
    pub tail_duration: f64,
    pub clean_start: f64,
    pub verdict: Option<&'a DuplicationVerdict>,
    pub destination: &'a Path,
    pub base: &'a str,
    pub full_decode: bool,
    pub progress: Option<&'a ProgressCallback>,
}

pub fn full_length_block(options: FullLengthBlockOptions<'_>) -> Result<(Value, Option<String>)> {
    let Some(verdict) = options.verdict else {
        return Ok((
            json!({
                "skipped": "no duplication map beside the input, so the copy window that would fill the opening is unknown",
            }),
            None,
        ));
    };
    let Some(plan) = plan_full_length(options.clean_start, options.tail_duration, Some(verdict))
    else {
        return Ok((
            json!({ "skipped": "the damaged prefix has no matched copy in this file" }),
            None,
        ));
    };

    let target = options
        .destination
        .join(format!("{}{}", options.base, FULL_LENGTH_SUFFIX));
    notify(
        options.progress,
        &format!(
            "Building the full-length rebuild: {:.1} s of copied footage, then the clean tail, then the original audio…",
            plan.duration
        ),
    );
    match rebuild_full_length(
        options.source,
        options.tail_video,
        &plan,
        &target,
        options.full_decode,
        options.progress,
    ) {
        Ok(info) => Ok((info, Some(target.to_string_lossy().into_owned()))),
        Err(error) if error.is_cancelled() => {
            let _ = fs::remove_file(&target);
            Err(error)
        }
        Err(error) => {
            let _ = fs::remove_file(&target);
            Ok((json!({ "error": error.message }), None))
        }
    }
}
