//! ffprobe-based reading: media info and the exact video packet table.

use std::path::Path;

use serde_json::Value;

use crate::errors::{NvidiaFixError, Result};
use crate::tools::ffprobe_json;
use crate::types::{
    to_float, AudioStreamInfo, MediaInfo, Sample, VideoStreamInfo, SUPPORTED_VIDEO_CODECS,
};

fn arg_list(parts: &[&str], target: &Path) -> Vec<String> {
    let mut args: Vec<String> = parts.iter().map(|part| (*part).to_string()).collect();
    args.push(target.to_string_lossy().into_owned());
    args
}

pub fn probe_media(target: &Path) -> Result<MediaInfo> {
    let data = ffprobe_json(
        &arg_list(&["-show_format", "-show_streams", "-of", "json"], target),
        300_000,
    )?;
    let streams = data
        .get("streams")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let format = data.get("format").cloned().unwrap_or(Value::Null);

    let mut video: Option<&Value> = None;
    let mut audio: Option<&Value> = None;
    for stream in &streams {
        let kind = stream.get("codec_type").and_then(Value::as_str);
        if kind == Some("video") && video.is_none() {
            let attached = stream
                .get("disposition")
                .and_then(|disposition| disposition.get("attached_pic"));
            if crate::types::is_truthy(attached) {
                continue;
            }
            video = Some(stream);
        } else if kind == Some("audio") && audio.is_none() {
            audio = Some(stream);
        }
    }

    let Some(video) = video else {
        return Err(NvidiaFixError::unsupported_media(
            "No video stream found in this file.",
        ));
    };

    let codec = video
        .get("codec_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    if !SUPPORTED_VIDEO_CODECS.contains(&codec.as_str()) {
        let pretty = if codec.is_empty() {
            "unknown".to_string()
        } else {
            codec.to_uppercase()
        };
        return Err(NvidiaFixError::unsupported_media(format!(
            "Unsupported video codec: {pretty}. This tool currently supports H.264 (AVC) MP4/MOV recordings only. HEVC is not supported yet."
        )));
    }

    let format_duration = format.get("duration");
    let video_duration = video.get("duration");
    let duration = to_float(format_duration, to_float(video_duration, 0.0));

    let string_field = |value: Option<&Value>| -> Option<String> {
        match value {
            Some(Value::String(text)) => Some(text.clone()),
            _ => None,
        }
    };

    Ok(MediaInfo {
        container: string_field(format.get("format_name")),
        duration,
        video: VideoStreamInfo {
            codec_name: codec,
            profile: string_field(video.get("profile")),
            width: to_float(video.get("width"), 0.0).trunc() as u32,
            height: to_float(video.get("height"), 0.0).trunc() as u32,
            avg_frame_rate: string_field(video.get("avg_frame_rate")),
            duration: to_float(video_duration, duration),
        },
        audio: audio.map(|stream| AudioStreamInfo {
            codec_name: stream
                .get("codec_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase(),
            channels: stream
                .get("channels")
                .and_then(Value::as_f64)
                .map(|value| value as u32),
            sample_rate: match stream.get("sample_rate") {
                Some(Value::String(text)) => Some(text.clone()),
                Some(Value::Number(number)) => Some(number.to_string()),
                _ => None,
            },
        }),
    })
}

pub fn probe_packets(target: &Path, timeout_ms: u64) -> Result<Vec<Sample>> {
    let data = ffprobe_json(
        &arg_list(
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time,dts_time,size,pos,flags",
                "-of",
                "json",
            ],
            target,
        ),
        timeout_ms,
    )?;

    let packets = data
        .get("packets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut samples = Vec::with_capacity(packets.len());
    for (index, packet) in packets.iter().enumerate() {
        let pos = packet.get("pos").filter(|value| !value.is_null());
        let size = packet.get("size").filter(|value| !value.is_null());
        if pos.is_none() || size.is_none() {
            return Err(NvidiaFixError::unsupported_media(
                "This file does not expose video packet byte offsets, which are needed to inspect the H.264 data. Remux it with `ffmpeg -i input.mp4 -c copy remuxed.mp4` and try again.",
            ));
        }
        let pts = packet.get("pts_time").filter(|value| !value.is_null());
        let dts = packet.get("dts_time").filter(|value| !value.is_null());
        if pts.is_none() && dts.is_none() {
            return Err(NvidiaFixError::unsupported_media(
                "A video packet has no timestamp.",
            ));
        }
        samples.push(Sample {
            index,
            pts: to_float(pts.or(dts), 0.0),
            dts: to_float(dts.or(pts), 0.0),
            size: to_float(size, 0.0).trunc() as i64,
            pos: to_float(pos, 0.0).trunc() as i64,
            flags: packet
                .get("flags")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            valid: false,
            nal_type: -1,
        });
    }

    if samples.is_empty() {
        return Err(NvidiaFixError::unsupported_media(
            "No video packets found in this file.",
        ));
    }
    Ok(samples)
}

pub fn probe_duration(target: &Path) -> Result<f64> {
    let data = ffprobe_json(
        &arg_list(&["-show_entries", "format=duration", "-of", "json"], target),
        300_000,
    )?;
    let format = data.get("format").cloned().unwrap_or(Value::Null);
    Ok(to_float(format.get("duration"), 0.0))
}
