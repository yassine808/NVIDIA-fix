//! Corruption detection: every video packet is inspected as an AVCC H.264 sample.

use std::fs::{self, File};
use std::path::Path;

use serde_json::{json, Value};

use crate::errors::{NvidiaFixError, Result};
use crate::probe::{probe_media, probe_packets};
use crate::tools::ensure_tools;
use crate::types::{
    caveat_for, clean_numbers, file_name, resolve_path, round6, MediaInfo, Sample, CANDIDATE_RUN,
    CAVEAT, MIN_RUN, SUPPORTED_SUFFIXES, TOOL, VERSION,
};

/// Every NAL type if the buffer is well-formed AVCC, else None.
pub fn avcc_nal_types(data: &[u8]) -> Option<Vec<u8>> {
    let mut offset = 0usize;
    let total = data.len();
    let mut types = Vec::new();
    while offset < total {
        if offset + 4 > total {
            return None;
        }
        let length = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        if length == 0 {
            return None;
        }
        let end = offset.checked_add(4)?.checked_add(length)?;
        if end > total {
            return None;
        }
        let header = data[offset + 4];
        if header & 0x80 != 0 {
            return None; // forbidden_zero_bit
        }
        let nal_type = header & 0x1f;
        if !(1..=12).contains(&nal_type) {
            return None;
        }
        types.push(nal_type);
        offset = end;
    }
    if offset == total && !types.is_empty() {
        Some(types)
    } else {
        None
    }
}

/// Reads `buf.len()` bytes at `offset`, looping over short reads.
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> usize {
    let mut filled = 0usize;
    while filled < buf.len() {
        let read = read_once(file, &mut buf[filled..], offset + filled as u64);
        if read == 0 {
            break;
        }
        filled += read;
    }
    filled
}

#[cfg(windows)]
fn read_once(file: &File, buf: &mut [u8], offset: u64) -> usize {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset).unwrap_or(0)
}

#[cfg(not(windows))]
fn read_once(file: &File, buf: &mut [u8], offset: u64) -> usize {
    use std::io::{Read, Seek, SeekFrom};
    let mut clone = match file.try_clone() {
        Ok(clone) => clone,
        Err(_) => return 0,
    };
    if clone.seek(SeekFrom::Start(offset)).is_err() {
        return 0;
    }
    clone.read(buf).unwrap_or(0)
}

/// Sets sample.valid / sample.nal_type by inspecting the sample payload.
pub fn check_sample(file: &File, sample: &mut Sample) {
    if sample.size < 5 || sample.pos < 0 {
        sample.valid = false;
        sample.nal_type = -1;
        return;
    }

    let mut header = [0u8; 5];
    if read_at(file, &mut header, sample.pos as u64) < 5 {
        sample.valid = false;
        sample.nal_type = -1;
        return;
    }

    let outer = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as i64;
    let nal = header[4];
    let nal_type = i32::from(nal & 0x1f);
    sample.nal_type = nal_type;

    // Fast path: the overwhelming majority of samples hold exactly one NAL.
    if outer == sample.size - 4 && nal & 0x80 == 0 && (1..=12).contains(&nal_type) {
        sample.valid = true;
        return;
    }

    // Slow path: multi-NAL samples, or corruption. Validate every NAL unit.
    let mut data = vec![0u8; sample.size as usize];
    let filled = read_at(file, &mut data, sample.pos as u64);
    let types = if filled == data.len() {
        avcc_nal_types(&data)
    } else {
        None
    };
    sample.valid = types.is_some();
    if let Some(types) = types {
        sample.nal_type = if types.contains(&5) {
            5
        } else {
            i32::from(types[0])
        };
    }
}

#[derive(Debug, Clone)]
pub struct Analysis {
    pub path: std::path::PathBuf,
    pub media: MediaInfo,
    pub samples: Vec<Sample>,
    pub candidates: Vec<Sample>,
    pub bad_samples: usize,
    pub first_bad: Option<Sample>,
    pub last_bad: Option<Sample>,
    pub clean_run: usize,
    pub warning: String,
}

impl Analysis {
    pub fn is_healthy(&self) -> bool {
        self.bad_samples == 0
    }

    pub fn status(&self) -> &'static str {
        if self.is_healthy() {
            "healthy"
        } else if !self.candidates.is_empty() {
            "recoverable"
        } else {
            "unrecoverable"
        }
    }
}

pub fn analysis_to_dict(analysis: &Analysis) -> Value {
    let video = &analysis.media.video;
    let audio = analysis.media.audio.as_ref();
    let boundary = analysis.candidates.first();
    let warning: Option<String> = if analysis.is_healthy() {
        None
    } else {
        Some(caveat_for(boundary.map(|sample| sample.pts).unwrap_or(0.0)))
    };
    let input_size = fs::metadata(&analysis.path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    clean_numbers(json!({
        "tool": TOOL,
        "version": VERSION,
        "status": analysis.status(),
        "input": {
            "name": file_name(&analysis.path),
            "size_bytes": input_size,
        },
        "media": {
            "container": analysis.media.container,
            "duration_seconds": analysis.media.duration,
            "video_codec": video.codec_name,
            "width": video.width,
            "height": video.height,
            "audio_codec": audio.map(|stream| stream.codec_name.clone()),
        },
        "corruption": {
            "total_video_samples": analysis.samples.len(),
            "bad_samples": analysis.bad_samples,
            "first_bad_seconds": analysis.first_bad.as_ref().map(|sample| round6(sample.pts)),
            "last_bad_seconds": analysis.last_bad.as_ref().map(|sample| round6(sample.pts)),
            "last_bad_index": analysis.last_bad.as_ref().map(|sample| sample.index),
            "clean_start_seconds": boundary.map(|sample| round6(sample.pts)),
            "clean_start_index": boundary.map(|sample| sample.index),
            "clean_run_samples": analysis.clean_run,
        },
        "candidates": analysis
            .candidates
            .iter()
            .take(10)
            .map(|candidate| json!({
                "seconds": round6(candidate.pts),
                "index": candidate.index,
                "size": candidate.size,
                "flags": candidate.flags,
                "nal_type": candidate.nal_type,
            }))
            .collect::<Vec<_>>(),
        "warning": warning,
    }))
}

fn file_extension(path: &Path) -> String {
    match path.extension() {
        Some(ext) => format!(".{}", ext.to_string_lossy().to_lowercase()),
        None => String::new(),
    }
}

pub fn analyze(input: &str) -> Result<Analysis> {
    ensure_tools()?;
    let source = resolve_path(input);
    let stat = match fs::metadata(&source) {
        Ok(stat) => stat,
        Err(_) => {
            return Err(NvidiaFixError::new(format!(
                "Input file not found: {}",
                source.display()
            )));
        }
    };
    if !stat.is_file() {
        return Err(NvidiaFixError::new(format!(
            "Input file not found: {}",
            source.display()
        )));
    }

    let suffix = file_extension(&source);
    if !SUPPORTED_SUFFIXES.contains(&suffix.as_str()) {
        let shown = if suffix.is_empty() {
            "(none)"
        } else {
            suffix.as_str()
        };
        let mut supported: Vec<&str> = SUPPORTED_SUFFIXES.to_vec();
        supported.sort_unstable();
        return Err(NvidiaFixError::unsupported_media(format!(
            "Unsupported file extension: {shown}. Supported: {}",
            supported.join(", ")
        )));
    }

    let media = probe_media(&source)?;
    let mut samples = probe_packets(&source, 300_000)?;
    open_samples(&source, &mut samples)?;

    let bad_indices: Vec<usize> = samples
        .iter()
        .enumerate()
        .filter(|(_, sample)| !sample.valid)
        .map(|(index, _)| index)
        .collect();
    if bad_indices.is_empty() {
        return Ok(Analysis {
            path: source,
            media,
            samples,
            candidates: Vec::new(),
            bad_samples: 0,
            first_bad: None,
            last_bad: None,
            clean_run: 0,
            warning: CAVEAT.to_string(),
        });
    }

    let last_bad_index = *bad_indices.last().ok_or_else(|| {
        NvidiaFixError::new("No damaged sample was found while scanning the file.")
    })?;
    let (candidates, clean_run) = find_boundary_candidates(&samples, last_bad_index + 1);

    Ok(Analysis {
        path: source,
        media,
        first_bad: Some(samples[bad_indices[0]].clone()),
        last_bad: Some(samples[last_bad_index].clone()),
        bad_samples: bad_indices.len(),
        samples,
        candidates,
        clean_run,
        warning: CAVEAT.to_string(),
    })
}

fn open_samples(source: &Path, samples: &mut [Sample]) -> Result<()> {
    let file = File::open(source).map_err(|error| {
        NvidiaFixError::new(format!(
            "Could not open {} for reading: {error}",
            source.display()
        ))
    })?;
    for sample in samples.iter_mut() {
        check_sample(&file, sample);
    }
    Ok(())
}

/// Fast clean-start lookup for the home-screen preview: walk samples backwards
/// until the last damaged one, then return the first clean keyframe after it.
/// Returns 0.0 for intact files (or when no usable keyframe follows the damage)
/// so the caller can start playback at the beginning.
pub fn preview_start(input: &str) -> Result<f64> {
    ensure_tools()?;
    let source = resolve_path(input);
    let mut samples = probe_packets(&source, 300_000)?;
    let file = File::open(&source).map_err(|error| {
        NvidiaFixError::new(format!(
            "Could not open {} for reading: {error}",
            source.display()
        ))
    })?;
    let mut last_bad = None;
    for index in (0..samples.len()).rev() {
        let sample = &mut samples[index];
        check_sample(&file, sample);
        if !sample.valid {
            last_bad = Some(index);
            break;
        }
    }
    let Some(last_bad) = last_bad else {
        return Ok(0.0);
    };
    for index in (last_bad + 1)..samples.len() {
        let sample = &samples[index];
        if is_candidate_start(sample) && has_clean_run(&samples, index) {
            return Ok(sample.pts);
        }
    }
    Ok(0.0)
}

fn is_candidate_start(sample: &Sample) -> bool {
    sample.valid && (sample.flags.contains('K') || sample.nal_type == 5)
}

/// True when the next MIN_RUN samples (up to CANDIDATE_RUN) are all valid.
fn has_clean_run(samples: &[Sample], start: usize) -> bool {
    if start >= samples.len() {
        return false;
    }
    let remaining = samples.len() - start;
    let need = MIN_RUN.min(remaining);
    if need < 5 {
        return false;
    }
    let end = (start + CANDIDATE_RUN).min(samples.len());
    let run = &samples[start..end];
    run.len() >= need && run[..need].iter().all(|sample| sample.valid)
}

fn count_clean_run(samples: &[Sample], start: usize) -> usize {
    let end = (start + CANDIDATE_RUN).min(samples.len());
    let mut clean_run = 0usize;
    for sample in &samples[start..end] {
        if !sample.valid {
            break;
        }
        clean_run += 1;
    }
    clean_run
}

fn find_boundary_candidates(samples: &[Sample], start: usize) -> (Vec<Sample>, usize) {
    let mut candidates = Vec::new();
    let mut clean_run = 0usize;
    for index in start..samples.len() {
        let sample = &samples[index];
        if !is_candidate_start(sample) || !has_clean_run(samples, index) {
            continue;
        }
        candidates.push(sample.clone());
        if clean_run == 0 {
            clean_run = count_clean_run(samples, index);
        }
        if candidates.len() >= 20 {
            break;
        }
    }
    (candidates, clean_run)
}
