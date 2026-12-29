//! Cutting, packet-level verification and decode classification.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::errors::{NvidiaFixError, Result};
use crate::probe::probe_packets;
use crate::tools::{ffmpeg, run, RunOptions};
use crate::types::{clean_numbers, round6, Sample, SEEK_OFFSET};

const MUXER_WARNING_MARKERS: &[&str] = &["non monotonically increasing dts", "non-monotonous dts"];

const DECODER_ERROR_MARKERS: &[&str] = &[
    "error while decoding",
    "corrupt decoded frame",
    "invalid nal unit",
    "no frame!",
    "non-existing pps",
    "non-existing sps",
    "illegal short term buffer state",
    "illegal reordering_of_pic_nums_idc",
    "decode_slice_header error",
    "error splitting the input",
    "invalid data found when processing input",
    "packet corrupt",
    "header missing",
    "concealing",
    "frame num change",
];

#[derive(Debug, Clone, Default)]
pub struct DecodeCheck {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub unclassified: Vec<String>,
    pub returncode: i32,
    pub ok: bool,
}

impl DecodeCheck {
    /// The "nothing to check" result used when full decode is disabled.
    pub fn empty_ok() -> Self {
        Self {
            errors: Vec::new(),
            warnings: Vec::new(),
            unclassified: Vec::new(),
            returncode: 0,
            ok: true,
        }
    }
}

pub fn classify_stderr(lines: &[String]) -> DecodeCheck {
    let mut check = DecodeCheck::default();
    for line in lines {
        let low = line.to_lowercase();
        if MUXER_WARNING_MARKERS
            .iter()
            .any(|marker| low.contains(marker))
        {
            check.warnings.push(line.clone());
        } else if DECODER_ERROR_MARKERS
            .iter()
            .any(|marker| low.contains(marker))
        {
            check.errors.push(line.clone());
        } else {
            check.unclassified.push(line.clone());
        }
    }
    check.ok = check.errors.is_empty();
    check
}

pub fn decode_check(target: &Path, seconds: Option<f64>, timeout_ms: u64) -> Result<DecodeCheck> {
    let mut cmd = vec![
        ffmpeg().to_string_lossy().into_owned(),
        "-hide_banner".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-nostdin".to_string(),
        "-i".to_string(),
        target.to_string_lossy().into_owned(),
    ];
    if let Some(seconds) = seconds {
        cmd.push("-t".to_string());
        cmd.push(format!("{seconds:.3}"));
    }
    cmd.push("-map".to_string());
    cmd.push("0:v:0".to_string());
    cmd.push("-f".to_string());
    cmd.push("null".to_string());
    cmd.push("-".to_string());

    let result = run(
        &cmd,
        RunOptions {
            check: false,
            timeout_ms,
            low_priority: true,
        },
    )?;
    let lines: Vec<String> = result
        .stderr
        .split('\n')
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    let mut check = classify_stderr(&lines);
    check.returncode = result.code.unwrap_or(0);
    check.ok = check.returncode == 0 && check.errors.is_empty();
    if result.code != Some(0) && lines.is_empty() {
        let code_text = result
            .code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "null".to_string());
        check.errors.push(format!("ffmpeg exited with {code_text}"));
    }
    Ok(check)
}

pub fn cut_tail(source: &Path, candidate: &Sample, target: &Path, timeout_ms: u64) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            NvidiaFixError::new(format!("Could not create {}: {error}", parent.display()))
        })?;
    }
    let seek = candidate.pts + SEEK_OFFSET;
    let cmd = vec![
        ffmpeg().to_string_lossy().into_owned(),
        "-hide_banner".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-nostdin".to_string(),
        "-y".to_string(),
        "-ss".to_string(),
        format!("{seek:.6}"),
        "-i".to_string(),
        source.to_string_lossy().into_owned(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a:0?".to_string(),
        "-c".to_string(),
        "copy".to_string(),
        "-avoid_negative_ts".to_string(),
        "make_zero".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        target.to_string_lossy().into_owned(),
    ];
    run(
        &cmd,
        RunOptions {
            check: true,
            timeout_ms,
            low_priority: true,
        },
    )?;
    Ok(())
}

fn read_exact_at(file: &File, offset: i64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut handle = file.try_clone()?;
    handle.seek(SeekFrom::Start(offset.max(0) as u64))?;
    let mut buffer = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let read = handle.read(&mut buffer[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    buffer.truncate(filled);
    Ok(buffer)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn verify_first_packet(source: &Path, candidate: &Sample, output: &Path) -> Result<Value> {
    let packets = probe_packets(output, 300_000)?;
    let first = packets
        .first()
        .ok_or_else(|| NvidiaFixError::unsupported_media("No video packets found in this file."))?;
    if first.size != candidate.size {
        return Ok(json!({
            "ok": false,
            "reason": format!(
                "first output packet is {} bytes, expected {} (seek landed on a different sample)",
                first.size, candidate.size
            ),
        }));
    }

    let source_file = File::open(source).map_err(|error| {
        NvidiaFixError::new(format!(
            "Could not open {} for reading: {error}",
            source.display()
        ))
    })?;
    let source_payload = read_exact_at(&source_file, candidate.pos, candidate.size.max(0) as usize)
        .map_err(|error| NvidiaFixError::new(error.to_string()))?;

    let output_file = File::open(output).map_err(|error| {
        NvidiaFixError::new(format!(
            "Could not open {} for reading: {error}",
            output.display()
        ))
    })?;
    let output_payload = read_exact_at(&output_file, first.pos, first.size.max(0) as usize)
        .map_err(|error| NvidiaFixError::new(error.to_string()))?;

    if source_payload.len() != candidate.size.max(0) as usize
        || output_payload.len() != first.size.max(0) as usize
        || source_payload != output_payload
    {
        return Ok(json!({
            "ok": false,
            "reason": "first output packet payload differs from source sample",
        }));
    }

    let digest = sha256_hex(&source_payload);
    Ok(clean_numbers(json!({
        "ok": true,
        "first_packet_sha256": digest,
        "source_sample_sha256": digest,
        "output_packets": packets.len(),
        "first_packet_pts": round6(first.pts),
    })))
}

pub fn export_early_audio(
    source: &Path,
    boundary: f64,
    target: &Path,
    timeout_ms: u64,
) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            NvidiaFixError::new(format!("Could not create {}: {error}", parent.display()))
        })?;
    }
    let cmd = vec![
        ffmpeg().to_string_lossy().into_owned(),
        "-hide_banner".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-nostdin".to_string(),
        "-y".to_string(),
        "-i".to_string(),
        source.to_string_lossy().into_owned(),
        "-t".to_string(),
        format!("{boundary:.6}"),
        "-map".to_string(),
        "0:a:0".to_string(),
        "-vn".to_string(),
        "-c".to_string(),
        "copy".to_string(),
        target.to_string_lossy().into_owned(),
    ];
    run(
        &cmd,
        RunOptions {
            check: true,
            timeout_ms,
            low_priority: true,
        },
    )?;
    Ok(())
}
