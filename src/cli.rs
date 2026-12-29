//! Command line for the recovery engine. Same commands and JSON as before:
//!   analyze <input> [--json]
//!   fix <input> [--out DIR] [--no-full-decode] [--video-only] [--full-length] [--json]
//!   explain <input> [--map FILE] [--json]
//!   --version

use serde_json::Value;

use crate::analyze::{analysis_to_dict, analyze, Analysis};
use crate::duplication::explain;
use crate::errors::{NvidiaFixError, Result};
use crate::process::{process, ProcessOptions};
use crate::types::{is_truthy, to_float, TOOL, VERSION};

pub fn usage() -> String {
    [
        "usage: nvidia-fix <command> [options]",
        "",
        "commands:",
        "  analyze <input> [--json]        inspect a file without writing outputs",
        "  fix <input> [--out DIR] [--no-full-decode] [--video-only] [--full-length] [--json]",
        "  explain <input> [--map FILE] [--json]",
        "",
        "options:",
        "  --version                       print the version",
    ]
    .join("\n")
}

fn value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1).cloned())
}

fn print_analysis(analysis: &Analysis) {
    if analysis.is_healthy() {
        println!("No corruption detected. The file is intact.");
        return;
    }
    let video = &analysis.media.video;
    let boundary = analysis.candidates.first();
    println!("Input        : {}", analysis.path.display());
    println!(
        "Video        : {} {}x{}",
        video.codec_name, video.width, video.height
    );
    println!(
        "Samples      : {} ({} invalid)",
        analysis.samples.len(),
        analysis.bad_samples
    );
    if let Some(first_bad) = analysis.first_bad.as_ref() {
        println!("First bad    : {:.3}s", first_bad.pts);
    }
    if let Some(last_bad) = analysis.last_bad.as_ref() {
        println!("Last bad     : {:.3}s", last_bad.pts);
    }
    match boundary {
        Some(candidate) => println!(
            "Clean IDR    : {:.6}s (index {})",
            candidate.pts, candidate.index
        ),
        None => println!("Clean IDR    : none found"),
    }
    println!();
    println!("{}", analysis.warning);
}

/// Render any JSON value without ever printing "[object Object]".
fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Null) | None => "null".to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

fn text_or(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_string(),
        Some(other) => text(Some(other)),
    }
}

fn number(value: Option<&Value>, fallback: f64) -> f64 {
    to_float(value, fallback)
}

fn print_explain(result: &Value) {
    if result.get("status").and_then(Value::as_str) == Some("healthy") {
        println!("{}", text(result.get("verdict")));
        return;
    }
    let Some(verdict) = result.get("duplication") else {
        return;
    };
    let Some(timeline) = result.get("timeline") else {
        return;
    };
    let pair_at = |key: &str| -> Option<[f64; 2]> {
        let array = verdict.get(key)?.as_array()?;
        if array.len() < 2 {
            return None;
        }
        Some([
            array[0].as_f64().unwrap_or(0.0),
            array[1].as_f64().unwrap_or(0.0),
        ])
    };
    let first = pair_at("first_match");
    let last = pair_at("last_match");
    println!("Input          : {}", text(result.get("input")));
    println!(
        "Damaged prefix : {:.3} s",
        number(verdict.get("damaged_seconds"), 0.0)
    );
    println!(
        "  copied later : {:.3} s ({:.1}% of the prefix, {:.1}% of the scanned blocks)",
        number(verdict.get("duplicated_seconds"), 0.0),
        100.0 * number(verdict.get("duplicated_fraction"), 0.0),
        100.0 * number(verdict.get("matched_fraction"), 0.0),
    );
    println!(
        "  destroyed    : {:.3} s",
        number(verdict.get("destroyed_seconds"), 0.0)
    );
    if let (Some(first), Some(last)) = (first, last) {
        println!(
            "  copy window  : container {:.2} s -> content {:.2} s ... container {:.2} s -> content {:.2} s",
            first[0], first[1], last[0], last[1]
        );
    }
    println!(
        "Recoverable    : {:.3} s of {:.3} s ({:.1}%)",
        number(timeline.get("recoverable_seconds"), 0.0),
        number(timeline.get("duration_seconds"), 0.0),
        100.0 * number(timeline.get("recoverable_fraction"), 0.0),
    );
    println!("Verdict        : {}", text(result.get("verdict")));
}

fn print_fix_result(result: &Value, full_length_requested: bool) {
    if result.get("status").and_then(Value::as_str) == Some("healthy") {
        println!("{}", text(result.get("message")));
        return;
    }
    let empty = Value::Object(Default::default());
    let paths = result.get("paths").unwrap_or(&empty);
    println!("Clean tail   : {}", text(paths.get("video")));
    if is_truthy(paths.get("audio")) {
        println!("Early audio  : {}", text(paths.get("audio")));
    }
    if is_truthy(paths.get("full_length")) {
        let full = result.get("full_length").unwrap_or(&empty);
        println!("Full-length  : {}", text(paths.get("full_length")));
        println!(
            "               {:.3} s, {} frames; first {:.3} s repeats footage from {:.3}–{:.3} s (not the original opening)",
            number(full.get("video_duration_seconds"), 0.0),
            text_or(full.get("video_frames"), "0"),
            number(full.get("filled_seconds"), 0.0),
            number(full.get("timeline_start_seconds"), 0.0),
            number(full.get("timeline_end_seconds"), 0.0),
        );
    } else if full_length_requested {
        let block = result.get("full_length").unwrap_or(&empty);
        let reason = ["skipped", "error"]
            .iter()
            .find_map(|key| match block.get(*key) {
                None | Some(Value::Null) => None,
                Some(value) => Some(text(Some(value))),
            })
            .unwrap_or_else(|| "not built".to_string());
        println!("Full-length  : not built ({reason})");
    }
    println!("Report       : {}", text(paths.get("report")));
    println!("Status       : {}", text(result.get("status")));
    let empty_recovery = Value::Object(Default::default());
    let recovery = result.get("recovery").unwrap_or(&empty_recovery);
    let video = recovery.get("video").unwrap_or(&empty);
    println!("Decode errors: {}", text(video.get("decode_errors")));
    let warnings = number(recovery.get("muxer_warnings"), 0.0);
    if warnings > 0.0 {
        let shown = if warnings.fract() == 0.0 {
            format!("{}", warnings as i64)
        } else {
            format!("{warnings}")
        };
        println!("Muxer warning: {shown} timestamp warning(s) (not file damage)");
    }
}

fn find_input(args: &[String]) -> Option<String> {
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--out" || arg == "--map" {
            index += 2;
            continue;
        }
        if arg.starts_with("--") {
            index += 1;
            continue;
        }
        return Some(arg.clone());
    }
    None
}

fn run_analyze(input: Option<String>, rest: &[String]) -> Result<()> {
    let input = input.ok_or_else(|| NvidiaFixError::new("analyze needs an input file."))?;
    let analysis = analyze(&input)?;
    if rest.iter().any(|arg| arg == "--json") {
        let doc = analysis_to_dict(&analysis);
        let text = serde_json::to_string_pretty(&doc)
            .map_err(|error| NvidiaFixError::new(error.to_string()))?;
        println!("{text}");
    } else {
        print_analysis(&analysis);
    }
    Ok(())
}

fn run_fix(input: Option<String>, rest: &[String]) -> Result<()> {
    let input = input.ok_or_else(|| NvidiaFixError::new("fix needs an input file."))?;
    let result = process(
        &input,
        ProcessOptions {
            out_dir: value(rest, "--out"),
            full_decode: !rest.iter().any(|arg| arg == "--no-full-decode"),
            full_length: rest.iter().any(|arg| arg == "--full-length"),
            export_extras: !rest.iter().any(|arg| arg == "--video-only"),
            progress: None,
        },
    )?;
    if rest.iter().any(|arg| arg == "--json") {
        let text = serde_json::to_string_pretty(&result)
            .map_err(|error| NvidiaFixError::new(error.to_string()))?;
        println!("{text}");
    } else {
        print_fix_result(&result, rest.iter().any(|arg| arg == "--full-length"));
    }
    Ok(())
}

fn run_explain(input: Option<String>, rest: &[String]) -> Result<()> {
    let input = input.ok_or_else(|| NvidiaFixError::new("explain needs an input file."))?;
    let map = value(rest, "--map");
    let result = explain(&input, map.as_deref())?;
    if rest.iter().any(|arg| arg == "--json") {
        let text = serde_json::to_string_pretty(&result)
            .map_err(|error| NvidiaFixError::new(error.to_string()))?;
        println!("{text}");
    } else {
        print_explain(&result);
    }
    Ok(())
}

pub fn run_cli(args: &[String]) -> i32 {
    if args.iter().any(|arg| arg == "--version") {
        println!("{TOOL} {VERSION}");
        return 0;
    }
    let Some(command) = args.first() else {
        println!("{}", usage());
        return 1;
    };
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    let input = find_input(&rest);

    if command == "help" || command == "-h" || command == "--help" {
        println!("{}", usage());
        return 0;
    }

    let outcome = match command.as_str() {
        "analyze" => run_analyze(input, &rest),
        "fix" => run_fix(input, &rest),
        "explain" => run_explain(input, &rest),
        _ => {
            println!("{}", usage());
            return 1;
        }
    };
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {}", error.message);
            2
        }
    }
}
