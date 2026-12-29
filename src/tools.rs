//! Locating and running ffmpeg/ffprobe. The engine never decodes by itself; it
//! shells out to the tools ffmpeg exposes and inspects the bytes in between.
//!
//! Children are always created with `CREATE_NO_WINDOW`, and heavy runs add
//! `CREATE_BELOW_NORMAL_PRIORITY_CLASS` so a recovery never competes with a
//! game for CPU (Yassine games on this machine).

use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cancel;
use crate::errors::{ErrorKind, NvidiaFixError, Result};

const EXE_SUFFIX: &str = if cfg!(windows) { ".exe" } else { "" };

/// Tools extracted from the desktop exe (the bundled-ffmpeg build). Checked
/// after the explicit env vars and before anything searched on disk.
static BUNDLED_TOOLS: Mutex<Option<(PathBuf, PathBuf)>> = Mutex::new(None);

pub fn set_bundled_tools(ffmpeg: PathBuf, ffprobe: PathBuf) {
    if let Ok(mut slot) = BUNDLED_TOOLS.lock() {
        *slot = Some((ffmpeg, ffprobe));
    }
}

fn bundled_override(name: &str) -> Option<PathBuf> {
    let slot = BUNDLED_TOOLS.lock().ok()?;
    let (ffmpeg, ffprobe) = slot.as_ref()?;
    let path = if name == "ffmpeg" { ffmpeg } else { ffprobe };
    path.is_file().then(|| path.clone())
}

/// Roots that may hold a bundled ffmpeg build:
///   <root>/ffmpeg/ffmpeg.exe                       (release folder layout)
///   <root>/recovery/tools/ff/<build>/bin/ffmpeg.exe (working copy layout)
fn search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(root) = env::var_os("NVIDIA_FIX_ENGINE_ROOT") {
        if !root.is_empty() {
            roots.push(PathBuf::from(root));
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for ancestor in dir.ancestors().take(3) {
                roots.push(ancestor.to_path_buf());
            }
        }
    }
    if let Ok(cwd) = env::current_dir() {
        roots.push(cwd);
    }
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    roots
}

fn bundled(name: &str) -> Option<PathBuf> {
    let exe_name = format!("{name}{EXE_SUFFIX}");
    for root in search_roots() {
        let direct = root.join("ffmpeg").join(&exe_name);
        if direct.is_file() {
            return Some(direct);
        }
        let ff_root = root.join("recovery").join("tools").join("ff");
        let Ok(entries) = std::fs::read_dir(&ff_root) else {
            continue;
        };
        let mut builds: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        builds.sort();
        for build in builds {
            let exe = build.join("bin").join(&exe_name);
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

// Look in known absolute roots before falling back to PATH. SystemRoot and
// ProgramFiles are set by Windows itself, so a tool found there is the one the
// machine actually ships; PATH is last because it is user-writable.
fn search_directories() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(system_root) = env::var_os("SystemRoot") {
        dirs.push(PathBuf::from(system_root).join("System32"));
    }
    if let Some(program_files) = env::var_os("ProgramFiles") {
        dirs.push(PathBuf::from(program_files).join("ffmpeg").join("bin"));
    }
    if let Some(program_files_x86) = env::var_os("ProgramFiles(x86)") {
        dirs.push(PathBuf::from(program_files_x86).join("ffmpeg").join("bin"));
    }
    dirs.extend(
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|dir| !dir.as_os_str().is_empty()),
    );
    dirs
}

fn which(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    for dir in search_directories() {
        for ext in exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_tool(name: &str, env_var: &str) -> PathBuf {
    if let Some(explicit) = env::var_os(env_var) {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    // The copy shipped beside the app wins over PATH: it is the build this
    // version was tested with, and it exists on machines with no ffmpeg at all.
    bundled_override(name)
        .or_else(|| bundled(name))
        .or_else(|| which(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

pub fn ffmpeg() -> PathBuf {
    resolve_tool("ffmpeg", "FFMPEG_BINARY")
}

pub fn ffprobe() -> PathBuf {
    resolve_tool("ffprobe", "FFPROBE_BINARY")
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub check: bool,
    /// Run the child at below-normal priority: Yassine games on this machine.
    pub low_priority: bool,
    pub timeout_ms: u64,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            check: true,
            low_priority: false,
            timeout_ms: 600_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

fn read_all<R: Read>(stream: Option<R>) -> Vec<u8> {
    let mut data = Vec::new();
    if let Some(mut stream) = stream {
        let _ = stream.read_to_end(&mut data);
    }
    data
}

fn last_chars(text: &str, count: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let start = chars.len().saturating_sub(count);
    chars[start..].iter().collect()
}

fn first_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn code_text(code: Option<i32>) -> String {
    code.map(|value| value.to_string())
        .unwrap_or_else(|| "null".to_string())
}

/// Runs a command to completion, collecting stdout/stderr. Cancellation and
/// timeouts kill the child.
pub fn run(cmd: &[String], options: RunOptions) -> Result<RunResult> {
    if cancel::check().is_err() {
        return Err(NvidiaFixError::cancelled());
    }
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let mut flags = CREATE_NO_WINDOW;
        if options.low_priority {
            flags |= BELOW_NORMAL_PRIORITY_CLASS;
        }
        command.creation_flags(flags);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(NvidiaFixError::new(format!(
                "Required executable not found: {}. Install ffmpeg/ffprobe and make sure they are on PATH.",
                cmd[0]
            )));
        }
        Err(error) => return Err(NvidiaFixError::new(error.to_string())),
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = thread::spawn(move || read_all(stdout_pipe));
    let stderr_reader = thread::spawn(move || read_all(stderr_pipe));

    let token = cancel::current();
    let started = Instant::now();
    let timeout = Duration::from_millis(options.timeout_ms);
    let mut killed: Option<NvidiaFixError> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if token
                    .as_ref()
                    .is_some_and(cancel::CancelToken::is_cancelled)
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    killed = Some(NvidiaFixError::cancelled());
                    break None;
                }
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    killed = Some(NvidiaFixError::new(format!(
                        "Command timed out after {}s: {}",
                        (options.timeout_ms + 500) / 1000,
                        cmd[0]
                    )));
                    break None;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                killed = Some(NvidiaFixError::new(error.to_string()));
                break None;
            }
        }
    };

    let stdout = String::from_utf8_lossy(&stdout_reader.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_reader.join().unwrap_or_default()).into_owned();
    if let Some(error) = killed {
        return Err(error);
    }
    let code = status.and_then(|status| status.code());

    if options.check && code != Some(0) {
        let detail = if stderr.trim().is_empty() {
            &stdout
        } else {
            &stderr
        };
        let detail = detail.trim();
        let name = Path::new(&cmd[0])
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| cmd[0].clone());
        return Err(NvidiaFixError::processing(format!(
            "{name} exited with {}: {}",
            code_text(code),
            last_chars(detail, 2000)
        )));
    }

    Ok(RunResult {
        stdout,
        stderr,
        code,
    })
}

pub fn ffprobe_json(args: &[String], timeout_ms: u64) -> Result<Value> {
    let mut cmd = vec![
        ffprobe().to_string_lossy().into_owned(),
        "-v".to_string(),
        "error".to_string(),
    ];
    cmd.extend(args.iter().cloned());
    let result = run(
        &cmd,
        RunOptions {
            timeout_ms,
            ..RunOptions::default()
        },
    )?;
    serde_json::from_str(&result.stdout).map_err(|_| {
        NvidiaFixError::new(format!(
            "ffprobe returned invalid JSON: {}",
            first_chars(&result.stdout, 500)
        ))
    })
}

/// Probe once up front so a missing tool is an immediate, readable error.
pub fn ensure_tools() -> Result<()> {
    let tools = [("ffmpeg", ffmpeg()), ("ffprobe", ffprobe())];
    let mut missing = Vec::new();
    for (name, binary) in tools {
        let cmd = vec![
            binary.to_string_lossy().into_owned(),
            "-version".to_string(),
        ];
        let outcome = run(
            &cmd,
            RunOptions {
                check: false,
                low_priority: false,
                timeout_ms: 20_000,
            },
        );
        match outcome {
            Ok(_) => {}
            Err(error) if error.kind == ErrorKind::Cancelled => return Err(error),
            Err(_) => missing.push(name),
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(NvidiaFixError::new(format!(
            "Missing required tool(s): {}. Install ffmpeg (which includes ffprobe) and put both on PATH, or set FFMPEG_BINARY and FFPROBE_BINARY.",
            missing.join(", ")
        )))
    }
}

/// Convenience for building a command line from string pieces.
pub fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_chars_keeps_the_tail() {
        assert_eq!(last_chars("abcdef", 3), "def");
        assert_eq!(last_chars("ab", 5), "ab");
    }
}
