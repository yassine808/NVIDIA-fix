//! How much of the unreadable prefix is a copy of later bytes, and how much is
//! gone for good. The recorder overwrote the head with a later stretch of the
//! same stream, so most of those bytes exist again further on.

use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use crate::analyze::{analysis_to_dict, analyze, Analysis};
use crate::errors::{NvidiaFixError, Result};
use crate::probe::probe_duration;
use crate::types::{
    clean_numbers, is_truthy, path_text, resolve_path, round, round6, to_float,
    DUPLICATION_MAP_NAME, TOOL, VERSION,
};

#[derive(Debug, Clone)]
pub struct DuplicationVerdict {
    pub damaged_seconds: f64,
    pub duplicated_seconds: f64,
    pub destroyed_seconds: f64,
    pub scan_blocks: usize,
    pub matched_blocks: usize,
    pub first_match: Option<[f64; 2]>,
    pub last_match: Option<[f64; 2]>,
    pub map_path: Option<String>,
}

pub fn verdict_to_dict(verdict: &DuplicationVerdict) -> Value {
    let matched_fraction = if verdict.scan_blocks > 0 {
        verdict.matched_blocks as f64 / verdict.scan_blocks as f64
    } else {
        0.0
    };
    let duplicated_fraction = if verdict.damaged_seconds > 0.0 {
        verdict.duplicated_seconds / verdict.damaged_seconds
    } else {
        0.0
    };
    clean_numbers(json!({
        "damaged_seconds": round6(verdict.damaged_seconds),
        "duplicated_seconds": round6(verdict.duplicated_seconds),
        "destroyed_seconds": round6(verdict.destroyed_seconds),
        "duplicated_fraction": round(duplicated_fraction, 4),
        "scan_blocks": verdict.scan_blocks,
        "matched_blocks": verdict.matched_blocks,
        "matched_fraction": round(matched_fraction, 4),
        "first_match": verdict.first_match.map(|pair| vec![pair[0], pair[1]]),
        "last_match": verdict.last_match.map(|pair| vec![pair[0], pair[1]]),
        "map": verdict.map_path,
    }))
}

pub fn duplication_verdict(
    rows: &[Value],
    damaged_seconds: f64,
    map_path: Option<String>,
) -> Result<DuplicationVerdict> {
    let timed: Vec<&Value> = rows
        .iter()
        .filter(|row| matches!(row.get("t"), Some(value) if !value.is_null()))
        .collect();
    if timed.is_empty() {
        return Err(NvidiaFixError::new(
            "The duplication map has no timed blocks; regenerate it with `python forensics/duplication_dense.py`.",
        ));
    }

    let starts: Vec<f64> = timed
        .iter()
        .map(|row| to_float(row.get("t"), 0.0))
        .collect();
    let mut gaps: Vec<f64> = starts
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .filter(|gap| *gap > 0.0)
        .collect();
    gaps.sort_by(|a, b| a.total_cmp(b));
    let tail_span = if gaps.is_empty() {
        0.0
    } else {
        gaps[gaps.len() / 2]
    };

    let mut duplicated = 0.0;
    let mut destroyed = 0.0;
    for (index, row) in timed.iter().enumerate() {
        let start = starts[index];
        let end = if index + 1 < starts.len() {
            starts[index + 1]
        } else {
            start + tail_span
        };
        let lo = start;
        let hi = end.min(damaged_seconds);
        if hi <= lo {
            continue;
        }
        if is_truthy(row.get("matched")) {
            duplicated += hi - lo;
        } else {
            destroyed += hi - lo;
        }
    }

    let matched: Vec<&Value> = timed
        .iter()
        .copied()
        .filter(|row| is_truthy(row.get("matched")))
        .collect();
    let pair = |row: &Value| -> [f64; 2] {
        [to_float(row.get("t"), 0.0), to_float(row.get("src_t"), 0.0)]
    };
    let first = matched.first().map(|row| pair(row));
    let last = matched.last().map(|row| pair(row));

    Ok(DuplicationVerdict {
        damaged_seconds,
        duplicated_seconds: duplicated,
        destroyed_seconds: destroyed,
        scan_blocks: timed.len(),
        matched_blocks: matched.len(),
        first_match: first,
        last_match: last,
        map_path,
    })
}

pub fn load_duplication_verdict(
    source: &Path,
    damaged_seconds: f64,
    map_path: Option<&str>,
) -> Result<DuplicationVerdict> {
    let target = match map_path {
        Some(path) => resolve_path(path),
        None => source
            .parent()
            .map(|parent| parent.join(DUPLICATION_MAP_NAME))
            .unwrap_or_else(|| Path::new(DUPLICATION_MAP_NAME).to_path_buf()),
    };
    if !target.exists() {
        return Err(NvidiaFixError::new(format!(
            "No duplication map at {}. Generate it with:\n  PYTHONPATH=forensics python forensics/duplication_dense.py",
            target.display()
        )));
    }
    let text = fs::read_to_string(&target).map_err(|error| {
        NvidiaFixError::new(format!(
            "Could not read duplication map {}: {error}",
            target.display()
        ))
    })?;
    let payload: Value = serde_json::from_str(&text).map_err(|error| {
        NvidiaFixError::new(format!(
            "Invalid duplication map at {}: {error}",
            target.display()
        ))
    })?;
    let rows: &[Value] = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    duplication_verdict(rows, damaged_seconds, Some(path_text(&target)))
}

pub fn explain(input: &str, map_path: Option<&str>) -> Result<Value> {
    let analysis = analyze(input)?;
    let mut result = json!({
        "tool": TOOL,
        "version": VERSION,
        "input": path_text(&analysis.path),
    });
    let Some(last_bad) = analysis
        .last_bad
        .as_ref()
        .filter(|_| !analysis.is_healthy())
    else {
        result["status"] = json!("healthy");
        result["verdict"] = json!("No corruption: the file is intact.");
        return Ok(result);
    };

    let duration = probe_duration(&analysis.path)?;
    let damaged = last_bad.pts;
    let verdict = load_duplication_verdict(&analysis.path, damaged, map_path)?;
    let recoverable = (duration - damaged).max(0.0);

    result["status"] = json!(analysis.status());
    result["duplication"] = verdict_to_dict(&verdict);
    result["timeline"] = clean_numbers(json!({
        "duration_seconds": round6(duration),
        "damaged_seconds": round6(damaged),
        "recoverable_seconds": round6(recoverable),
        "recoverable_fraction": if duration > 0.0 { round(recoverable / duration, 4) } else { 0.0 },
        "unique_seconds": round6((duration - verdict.duplicated_seconds).max(0.0)),
    }));
    result["verdict"] = json!(format!(
        "{:.3} s of the damaged prefix is a byte-shifted copy of later footage and {:.3} s exists nowhere in the file. Only {:.3} s of the {:.3} s timeline is playable; 100% needs a second source.",
        verdict.duplicated_seconds, verdict.destroyed_seconds, recoverable, duration
    ));
    Ok(result)
}

/// Explain helper kept public for tests that want the analysis document alone.
pub fn explain_analysis(input: &str) -> Result<(Analysis, Value)> {
    let analysis = analyze(input)?;
    let doc = analysis_to_dict(&analysis);
    Ok((analysis, doc))
}
