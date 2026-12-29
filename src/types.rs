//! Shared shapes and constants for the recovery engine. The JSON field names
//! match the reports earlier versions produced, so existing reports, CLI
//! consumers and the renderer keep working.

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

pub const TOOL: &str = "nvidia-fix";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const SEEK_OFFSET: f64 = 0.005;
pub const CANDIDATE_RUN: usize = 120;
pub const MIN_RUN: usize = 30;
pub const DECODE_VALIDATE_SECONDS: f64 = 2.0;
pub const SUPPORTED_VIDEO_CODECS: &[&str] = &["h264"];
pub const SUPPORTED_SUFFIXES: &[&str] = &[".mp4", ".mov", ".m4v"];
pub const FULL_LENGTH_SUFFIX: &str = ".full-length.mp4";
pub const MIN_FULL_LENGTH_SECONDS: f64 = 1.0;
pub const DUPLICATION_MAP_NAME: &str = "duplication_dense.json";

pub const CAVEAT: &str =
    "Only the footage from clean_start onward is recoverable. Earlier video was \
     overwritten in place by the recorder and cannot be reconstructed from this \
     file. Audio before clean_start is exported separately.";

/// The caveat with the measured boundary filled in, for reports and the UI.
pub fn caveat_for(clean_start_seconds: f64) -> String {
    let at = format!("{clean_start_seconds:.2} s");
    format!(
        "Only the footage from {at} onward is recoverable. The first {at} was \
         overwritten in place by the recorder and cannot be reconstructed from this \
         file. Its audio up to {at} is exported separately."
    )
}

pub const FULL_LENGTH_CAVEAT: &str =
    "This is a rebuild, not the original recording. The opening shows footage the \
     recorder wrote over the head - real frames from later in the same session - \
     so it repeats material you also see near the end. The audio is the original \
     track for the whole length.";

#[derive(Debug, Clone)]
pub struct Sample {
    pub index: usize,
    pub pts: f64,
    pub dts: f64,
    pub size: i64,
    pub pos: i64,
    pub flags: String,
    pub valid: bool,
    pub nal_type: i32,
}

#[derive(Debug, Clone)]
pub struct VideoStreamInfo {
    pub codec_name: String,
    pub profile: Option<String>,
    pub width: u32,
    pub height: u32,
    pub avg_frame_rate: Option<String>,
    pub duration: f64,
}

#[derive(Debug, Clone)]
pub struct AudioStreamInfo {
    pub codec_name: String,
    pub channels: Option<u32>,
    pub sample_rate: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub container: Option<String>,
    pub duration: f64,
    pub video: VideoStreamInfo,
    pub audio: Option<AudioStreamInfo>,
}

pub type ProgressCallback = Box<dyn Fn(&str) + Send + Sync + 'static>;

pub fn round6(value: f64) -> f64 {
    (value * 1e6).round() / 1e6
}

pub fn round(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    (value * factor).round() / factor
}

/// JS `Number(value)` with a fallback for non-finite results.
pub fn to_float(value: Option<&Value>, fallback: f64) -> f64 {
    let parsed = match value {
        None | Some(Value::Null) => f64::NAN,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Some(Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Array(_)) | Some(Value::Object(_)) => f64::NAN,
    };
    if parsed.is_finite() {
        parsed
    } else {
        fallback
    }
}

/// JSON.stringify prints whole numbers without a trailing `.0`. serde_json
/// prints an f64 as `60.0`, so collapse finite integral floats before a JSON
/// document is written. Values compare equal either way; the report text then
/// matches the earlier engine byte-for-byte.
pub fn clean_numbers(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(clean_numbers).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, clean_numbers(item)))
                .collect(),
        ),
        Value::Number(number) => {
            if number.is_f64() {
                if let Some(as_float) = number.as_f64() {
                    if as_float.is_finite()
                        && as_float.fract() == 0.0
                        && as_float.abs() <= 9_007_199_254_740_992.0
                    {
                        return Value::from(as_float as i64);
                    }
                }
            }
            Value::Number(number)
        }
        other => other,
    }
}

/// JS truthiness for a JSON value.
pub fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// Formats an integer with thousands separators (`11000` -> `11,000`).
pub fn commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Absolute, lexically normalised path (like Node's `path.resolve`, no `\\?\`).
pub fn resolve_path(input: &str) -> PathBuf {
    let path = Path::new(input);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    normalize_path(&absolute)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
