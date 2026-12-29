//! Desktop app: native WebView2 window for the existing HTML UI and the Rust
//! recovery engine in-process. No Node, Electron or Python is involved.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod preview;

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Icon, WindowBuilder};
use wry::http::header::CONTENT_TYPE;
use wry::http::{Request, Response, StatusCode};
use wry::{DragDropEvent, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

use nvidia_fix::cancel::{self, CancelToken};
use nvidia_fix::process::{self, ProcessOptions};
use nvidia_fix::tools;
use nvidia_fix::types::{file_name, path_text, resolve_path, ProgressCallback, VERSION};
use preview::PreviewServer;

const INDEX_HTML: &str = include_str!("../../../ui/index.html");
const BRIDGE_JS: &str = include_str!("../../../ui/bridge.js");
const RENDERER_JS: &str = include_str!("../../../ui/renderer.js");
const STYLES_CSS: &str = include_str!("../../../ui/styles.css");
const ICON_PNG: &[u8] = include_bytes!("../../../ui/icon.png");
const ICON_RGBA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icon.rgba"));

const APP_USER_MODEL_ID: &str = "com.yassine808.nvidiafix";
const SAMPLE_RELATIVE: [&str; 2] = ["recovery", "Arc_Raiders corrupted.mp4"];

enum UserEvent {
    Ipc(String),
    Progress(String),
    /// `true` highlights the drop zone, `false` clears it.
    DragOver(bool),
    Drop(Option<PathBuf>),
    Finished {
        id: u64,
        outcome: Result<Value, String>,
    },
    PreviewStart {
        id: u64,
        outcome: Result<f64, String>,
    },
}

struct ActiveRun {
    id: u64,
    token: CancelToken,
    source: PathBuf,
    settled: bool,
}

fn main() {
    set_app_user_model_id();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let preview_server = match PreviewServer::start() {
        Ok(server) => Some(server),
        Err(error) => {
            eprintln!("could not start the preview server: {error}");
            None
        }
    };

    let window = WindowBuilder::new()
        .with_title("NVIDIA-Fix")
        .with_inner_size(LogicalSize::new(1184.0, 740.0))
        .with_resizable(false)
        .with_maximizable(false)
        .with_background_color((12, 14, 18, 255))
        .with_window_icon(window_icon())
        .build(&event_loop)
        .expect("failed to create the main window");

    let mut web_context = WebContext::new(Some(webview_data_dir()));
    let devtools = std::env::var("NVIDIA_FIX_DEVTOOLS")
        .map(|value| value == "1")
        .unwrap_or(false);

    let ipc_proxy = proxy.clone();
    let drag_proxy = proxy.clone();
    let mut builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_background_color((12, 14, 18, 255))
        .with_devtools(devtools)
        .with_custom_protocol("nvidiafix".to_string(), |_id, request| serve_asset(request))
        .with_ipc_handler(move |request: Request<String>| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(request.body().clone()));
        })
        .with_drag_drop_handler(move |event: DragDropEvent| {
            match event {
                DragDropEvent::Enter { .. } | DragDropEvent::Over { .. } => {
                    let _ = drag_proxy.send_event(UserEvent::DragOver(true));
                }
                DragDropEvent::Leave => {
                    let _ = drag_proxy.send_event(UserEvent::DragOver(false));
                }
                DragDropEvent::Drop { paths, .. } => {
                    let _ = drag_proxy.send_event(UserEvent::DragOver(false));
                    let _ = drag_proxy.send_event(UserEvent::Drop(paths.into_iter().next()));
                }
                _ => {}
            }
            true
        })
        .with_url("nvidiafix://localhost/index.html");

    // wry always sets WebView2's AdditionalBrowserArguments itself, which
    // overrides the WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS environment variable.
    // Re-apply any user/smoke-test arguments (for example a remote debugging
    // port) on top of the defaults.
    if let Ok(extra) = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS") {
        let extra = extra.trim();
        if !extra.is_empty() {
            let defaults = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required";
            builder = builder.with_additional_browser_args(format!("{defaults} {extra}"));
        }
    }

    let webview = builder
        .build(&window)
        .expect("failed to create the WebView2 view");

    let mut produced_files: HashMap<String, String> = HashMap::new();
    let mut active: Option<ActiveRun> = None;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if let Some(run) = active.as_ref() {
                    run.token.cancel();
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(event) => match event {
                UserEvent::Ipc(body) => {
                    handle_ipc(
                        &webview,
                        &window,
                        &proxy,
                        preview_server.as_ref(),
                        &body,
                        &mut active,
                        &mut produced_files,
                    );
                }
                UserEvent::Progress(message) => {
                    send_message(&webview, &json!({ "type": "progress", "message": message }));
                }
                UserEvent::DragOver(over) => {
                    let script =
                        format!("window.__nvidiaFixDrag && window.__nvidiaFixDrag({over});");
                    let _ = webview.evaluate_script(&script);
                }
                UserEvent::Drop(path) => {
                    let script = match path {
                        Some(path) => {
                            let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                            let text = path_text(&path);
                            match serde_json::to_string(&text) {
                                Ok(literal) => format!(
                                    "window.setVideoPath && window.setVideoPath({literal}, {size});"
                                ),
                                Err(_) => {
                                    "window.__nvidiaFixDrag && window.__nvidiaFixDrag(false);"
                                        .to_string()
                                }
                            }
                        }
                        None => {
                            "window.__nvidiaFixDrag && window.__nvidiaFixDrag(false);".to_string()
                        }
                    };
                    let _ = webview.evaluate_script(&script);
                }
                UserEvent::Finished { id, outcome } => {
                    let Some(run) = active.as_ref().filter(|run| run.id == id) else {
                        return;
                    };
                    if run.settled {
                        if active.as_ref().is_some_and(|run| run.id == id) {
                            active = None;
                        }
                        return;
                    }
                    let source = run.source.clone();
                    active = None;
                    let response = match outcome {
                        Ok(result) => {
                            let preview_url = preview_server.as_ref().and_then(|server| {
                                result
                                    .pointer("/paths/video")
                                    .and_then(Value::as_str)
                                    .map(|path| server.register(Path::new(path)))
                            });
                            enrich_result(result, &source, preview_url).inspect(|result| {
                                remember_outputs(result, &mut produced_files);
                            })
                        }
                        Err(message) => Err(message),
                    };
                    send_response(&webview, id, response);
                }
                UserEvent::PreviewStart { id, outcome } => {
                    send_response(&webview, id, outcome.map(|seconds| json!(seconds)));
                }
            },
            _ => {}
        }
    });
}

fn handle_ipc(
    webview: &WebView,
    window: &tao::window::Window,
    proxy: &EventLoopProxy<UserEvent>,
    preview_server: Option<&PreviewServer>,
    body: &str,
    active: &mut Option<ActiveRun>,
    produced_files: &mut HashMap<String, String>,
) {
    let Ok(message) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let Some(id) = message.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        send_response(webview, id, Err("Malformed desktop request.".to_string()));
        return;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "info" => {
            send_response(webview, id, Ok(app_info()));
        }
        "preview" => {
            let raw_path = params.as_str().unwrap_or("");
            let response = match resolve_video(raw_path) {
                Ok(path) => match preview_server {
                    Some(server) => Ok(json!(server.register(&path))),
                    None => Err("Preview is unavailable.".to_string()),
                },
                Err(message) => Err(message),
            };
            send_response(webview, id, response);
        }
        "previewStart" => {
            let raw_path = params.as_str().unwrap_or("");
            match resolve_video(raw_path) {
                Ok(source) => {
                    let worker_proxy = proxy.clone();
                    let spawned = std::thread::Builder::new()
                        .name("preview-start".to_string())
                        .spawn(move || {
                            prepare_bundled_tools_once();
                            let outcome = nvidia_fix::analyze::preview_start(&path_text(&source))
                                .map_err(|error| error.message);
                            let _ =
                                worker_proxy.send_event(UserEvent::PreviewStart { id, outcome });
                        });
                    if let Err(error) = spawned {
                        send_response(
                            webview,
                            id,
                            Err(format!("Could not start the preview scan.\n{error}")),
                        );
                    }
                }
                Err(message) => send_response(webview, id, Err(message)),
            }
        }
        "pickVideo" => {
            let dialog = rfd::FileDialog::new()
                .set_title("Choose a corrupted recording")
                .add_filter("Video", &["mp4", "mov", "m4v"])
                .add_filter("All files", &["*"])
                .set_parent(window);
            let picked = dialog.pick_file();
            let result = match picked {
                Some(path) => Value::String(path_text(&path)),
                None => Value::Null,
            };
            send_response(webview, id, Ok(result));
        }
        "recover" => {
            if active.is_some() {
                send_response(
                    webview,
                    id,
                    Err("A recovery is already running.".to_string()),
                );
                return;
            }
            let raw_path = params.get("path").and_then(Value::as_str).unwrap_or("");
            let source = match resolve_video(raw_path) {
                Ok(source) => source,
                Err(message) => {
                    send_response(webview, id, Err(message));
                    return;
                }
            };
            let full_decode = params
                .get("fullDecode")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let full_length = params
                .get("fullLength")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let export_extras = params
                .get("includeExtras")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            let token = CancelToken::new();
            let worker_token = token.clone();
            let worker_proxy = proxy.clone();
            let worker_source = source.clone();
            send_message(
                webview,
                &json!({
                    "type": "progress",
                    "message": "Starting the engine and scanning every video sample…",
                }),
            );
            let spawned = std::thread::Builder::new()
                .name("recovery".to_string())
                .spawn(move || {
                    let _guard = cancel::enter(Some(worker_token));
                    let progress_proxy = worker_proxy.clone();
                    let progress: ProgressCallback = Box::new(move |message: &str| {
                        let _ = progress_proxy.send_event(UserEvent::Progress(message.to_string()));
                    });
                    let outcome = (|| -> Result<Value, String> {
                        prepare_bundled_tools_once();
                        tools::ensure_tools().map_err(|error| error.message)?;
                        process::process(
                            &path_text(&worker_source),
                            ProcessOptions {
                                out_dir: None,
                                full_decode,
                                full_length,
                                export_extras,
                                progress: Some(progress),
                            },
                        )
                        .map_err(|error| error.message)
                    })();
                    let _ = worker_proxy.send_event(UserEvent::Finished { id, outcome });
                });
            match spawned {
                Ok(_) => {
                    *active = Some(ActiveRun {
                        id,
                        token,
                        source,
                        settled: false,
                    });
                }
                Err(error) => {
                    send_response(
                        webview,
                        id,
                        Err(format!("Could not start the recovery engine.\n{error}")),
                    );
                }
            }
        }
        "cancel" => {
            let cancelled = if let Some(run) = active.as_mut() {
                if !run.settled {
                    run.token.cancel();
                    run.settled = true;
                    send_response(webview, run.id, Err("Recovery cancelled.".to_string()));
                }
                true
            } else {
                false
            };
            send_response(webview, id, Ok(json!(cancelled)));
        }
        "openPath" => {
            let target = params;
            let response = match produced_file(&target, produced_files) {
                Ok(known) => Ok(json!(open_path(&known))),
                Err(message) => Err(message),
            };
            send_response(webview, id, response);
        }
        "showInFolder" => {
            let response = if is_empty_target(&params) {
                Ok(Value::Null)
            } else {
                match produced_file(&params, produced_files) {
                    Ok(known) => match show_in_folder(&known) {
                        Ok(()) => Ok(Value::Null),
                        Err(message) => Err(message),
                    },
                    Err(message) => Err(message),
                }
            };
            send_response(webview, id, response);
        }
        "copyText" => {
            let text = params.as_str().unwrap_or("");
            let response = match copy_text(text) {
                Ok(()) => Ok(Value::Null),
                Err(message) => Err(message),
            };
            send_response(webview, id, response);
        }
        _ => {
            send_response(
                webview,
                id,
                Err(format!("Unknown desktop request: {method}")),
            );
        }
    }
}

fn send_message(webview: &WebView, payload: &Value) {
    let Ok(text) = serde_json::to_string(payload) else {
        return;
    };
    let Ok(literal) = serde_json::to_string(&text) else {
        return;
    };
    let script = format!("window.__nvidiaFixReceive && window.__nvidiaFixReceive({literal});");
    let _ = webview.evaluate_script(&script);
}

fn send_response(webview: &WebView, id: u64, result: Result<Value, String>) {
    let payload = match result {
        Ok(value) => json!({
            "type": "response",
            "id": id,
            "ok": true,
            "result": value,
        }),
        Err(message) => json!({
            "type": "response",
            "id": id,
            "ok": false,
            "error": message,
        }),
    };
    send_message(webview, &payload);
}

fn serve_asset(request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let path = request.uri().path();
    let (mime, body): (&str, &'static [u8]) = match path {
        "/" | "/index.html" => ("text/html; charset=utf-8", INDEX_HTML.as_bytes()),
        "/bridge.js" => (
            "application/javascript; charset=utf-8",
            BRIDGE_JS.as_bytes(),
        ),
        "/renderer.js" => (
            "application/javascript; charset=utf-8",
            RENDERER_JS.as_bytes(),
        ),
        "/styles.css" => ("text/css; charset=utf-8", STYLES_CSS.as_bytes()),
        "/icon.png" => ("image/png", ICON_PNG),
        _ => ("text/plain; charset=utf-8", b"Not found"),
    };
    let status = if matches!(
        path,
        "/" | "/index.html" | "/bridge.js" | "/renderer.js" | "/styles.css" | "/icon.png"
    ) {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, mime)
        .header("Cache-Control", "no-store")
        .body(Cow::Borrowed(body))
        .expect("static response")
}

fn app_info() -> Value {
    json!({
        "version": VERSION,
        "engineVersion": VERSION,
        "runtime": "Rust engine",
        "samplePath": sample_path().map(Value::String).unwrap_or(Value::Null),
    })
}

fn sample_path() -> Option<String> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(root) = std::env::var_os("NVIDIA_FIX_ENGINE_ROOT") {
        if !root.is_empty() {
            roots.push(PathBuf::from(root));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for ancestor in dir.ancestors().take(4) {
                roots.push(ancestor.to_path_buf());
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    for root in roots {
        let mut candidate = root;
        for part in SAMPLE_RELATIVE {
            candidate = candidate.join(part);
        }
        if candidate.is_file() {
            return Some(path_text(&candidate));
        }
    }
    None
}

fn clean_path(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    let bytes = text.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'"' || bytes[0] == b'\'')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        text = text[1..text.len() - 1].trim().to_string();
    }
    let lower = text.to_lowercase();
    if lower.starts_with("file:///") {
        text = text[8..].to_string();
    } else if lower.starts_with("file://") {
        text = text[7..].to_string();
    }
    text
}

fn resolve_video(raw: &str) -> Result<PathBuf, String> {
    let text = clean_path(raw);
    if text.is_empty() {
        return Err("Choose a video file first.".to_string());
    }
    let resolved = resolve_path(&text);
    let metadata = fs::metadata(&resolved)
        .map_err(|_| format!("No file exists at:\n{}", resolved.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "That is a folder, not a video file:\n{}",
            resolved.display()
        ));
    }
    let extension = resolved
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !matches!(extension.as_str(), "mp4" | "mov" | "m4v") {
        return Err("Unsupported file type. Choose an MP4, MOV or M4V file.".to_string());
    }
    Ok(resolved)
}

fn build_outputs(result: &Value) -> Vec<Value> {
    let paths = result.get("paths");
    let path_at = |key: &str| {
        paths
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
    };
    let recovery = result.get("recovery");
    let video_size = recovery
        .and_then(|value| value.pointer("/video/size_bytes"))
        .cloned()
        .unwrap_or(Value::Null);
    let audio_size = recovery
        .and_then(|value| value.pointer("/audio/size_bytes"))
        .cloned()
        .unwrap_or(Value::Null);

    let mut entries = Vec::new();
    if let Some(path) = path_at("video") {
        entries.push(json!({
            "label": "Clean video",
            "detail": "Stream-copied from the first intact keyframe. No re-encode.",
            "path": path,
            "name": file_name(Path::new(path)),
            "size_bytes": video_size,
            "kind": "video",
        }));
    }
    if let Some(path) = path_at("audio") {
        entries.push(json!({
            "label": "Early audio",
            "detail": "Audio that survives before the cut, exported separately.",
            "path": path,
            "name": file_name(Path::new(path)),
            "size_bytes": audio_size,
            "kind": "audio",
        }));
    }
    if let Some(path) = path_at("full_length") {
        entries.push(json!({
            "label": "Full-length rebuild",
            "detail": "Duplicate footage joined to the clean tail. Not the original opening.",
            "path": path,
            "name": file_name(Path::new(path)),
            "size_bytes": Value::Null,
            "kind": "full",
        }));
    }
    if let Some(path) = path_at("report") {
        entries.push(json!({
            "label": "Recovery report",
            "detail": "Boundary timestamps, hashes and decode verification in JSON.",
            "path": path,
            "name": file_name(Path::new(path)),
            "size_bytes": Value::Null,
            "kind": "report",
        }));
    }
    entries
}

fn enrich_result(
    mut result: Value,
    source: &Path,
    preview_url: Option<String>,
) -> Result<Value, String> {
    let outputs = build_outputs(&result);
    let saved_note = result
        .pointer("/paths/video")
        .and_then(Value::as_str)
        .map(|video| {
            let parent = Path::new(video)
                .parent()
                .map(path_text)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| ".".to_string());
            format!("Saved next to the original in {parent}")
        });
    let output_dir = source
        .parent()
        .map(path_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| ".".to_string());
    let Some(map) = result.as_object_mut() else {
        return Err("Internal error: result is not an object.".to_string());
    };
    map.insert("original_name".to_string(), json!(file_name(source)));
    map.insert("original_path".to_string(), json!(path_text(source)));
    map.insert("output_dir".to_string(), json!(output_dir));
    map.insert("outputs".to_string(), Value::Array(outputs));
    if let Some(note) = saved_note {
        map.insert("saved_note".to_string(), json!(note));
    }
    if let Some(url) = preview_url {
        map.insert("preview_url".to_string(), json!(url));
    }
    Ok(result)
}

fn remember_outputs(result: &Value, produced_files: &mut HashMap<String, String>) {
    let Some(outputs) = result.get("outputs").and_then(Value::as_array) else {
        return;
    };
    for entry in outputs {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        produced_files.insert(path_text(&resolve_path(path)), path.to_string());
    }
}

fn produced_file(raw: &Value, produced_files: &HashMap<String, String>) -> Result<String, String> {
    let text = raw.as_str().unwrap_or("");
    let key = if text.is_empty() {
        String::new()
    } else {
        path_text(&resolve_path(text))
    };
    produced_files
        .get(&key)
        .cloned()
        .ok_or_else(|| "That file was not produced by this session.".to_string())
}

fn is_empty_target(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

fn open_path(known: &str) -> String {
    let file = wide(known);
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            std::ptr::null(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    let code = result as isize;
    if code > 32 {
        String::new()
    } else {
        format!("Could not open the file (error {code}).")
    }
}

fn show_in_folder(known: &str) -> Result<(), String> {
    let explorer = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| root.join("System32").join("explorer.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("explorer.exe"));
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(explorer);
    command.raw_arg(format!("/select,\"{}\"", known));
    command.creation_flags(CREATE_NO_WINDOW);
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open the folder: {error}"))
}

fn copy_text(text: &str) -> Result<(), String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    const CF_UNICODETEXT: u32 = 13;
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes = units.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("Could not open the clipboard.".to_string());
        }
        let outcome = (|| -> Result<(), String> {
            if EmptyClipboard() == 0 {
                return Err("Could not clear the clipboard.".to_string());
            }
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if handle.is_null() {
                return Err("Could not allocate clipboard memory.".to_string());
            }
            let pointer = GlobalLock(handle) as *mut u16;
            if pointer.is_null() {
                return Err("Could not lock clipboard memory.".to_string());
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
            GlobalUnlock(handle);
            if SetClipboardData(CF_UNICODETEXT, handle).is_null() {
                return Err("Could not set the clipboard text.".to_string());
            }
            Ok(())
        })();
        CloseClipboard();
        outcome
    }
}

fn wide(text: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn set_app_user_model_id() {
    let id = wide(APP_USER_MODEL_ID);
    unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
    }
}

fn webview_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("NVIDIA-Fix").join("WebView2");
    if let Err(error) = fs::create_dir_all(&dir) {
        eprintln!("could not create {}: {error}", dir.display());
        return std::env::temp_dir().join("NVIDIA-Fix-WebView2");
    }
    dir
}

fn window_icon() -> Option<Icon> {
    if ICON_RGBA.len() < 8 {
        return None;
    }
    let width = u32::from_le_bytes([ICON_RGBA[0], ICON_RGBA[1], ICON_RGBA[2], ICON_RGBA[3]]);
    let height = u32::from_le_bytes([ICON_RGBA[4], ICON_RGBA[5], ICON_RGBA[6], ICON_RGBA[7]]);
    let pixels = ICON_RGBA[8..].to_vec();
    Icon::from_rgba(pixels, width, height).ok()
}

fn prepare_bundled_tools_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(feature = "bundle-ffmpeg")]
        match bundled_ffmpeg::extract() {
            Ok((ffmpeg, ffprobe)) => tools::set_bundled_tools(ffmpeg, ffprobe),
            Err(error) => eprintln!("bundled ffmpeg extraction failed: {error}"),
        }
    });
}

#[cfg(feature = "bundle-ffmpeg")]
mod bundled_ffmpeg {
    use std::fs;
    use std::path::{Path, PathBuf};

    use nvidia_fix::types::VERSION;

    const FFMPEG: &[u8] = include_bytes!(env!("NVIDIA_FIX_EMBED_FFMPEG"));
    const FFPROBE: &[u8] = include_bytes!(env!("NVIDIA_FIX_EMBED_FFPROBE"));

    pub fn extract() -> Result<(PathBuf, PathBuf), String> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join("NVIDIA-Fix").join("ffmpeg").join(VERSION);
        fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let ffmpeg = dir.join("ffmpeg.exe");
        let ffprobe = dir.join("ffprobe.exe");
        write_if_needed(&ffmpeg, FFMPEG)?;
        write_if_needed(&ffprobe, FFPROBE)?;
        Ok((ffmpeg, ffprobe))
    }

    fn write_if_needed(path: &Path, bytes: &[u8]) -> Result<(), String> {
        if let Ok(metadata) = fs::metadata(path) {
            if metadata.len() == bytes.len() as u64 {
                return Ok(());
            }
        }
        let temp = path.with_extension("exe.tmp");
        fs::write(&temp, bytes).map_err(|error| format!("{}: {error}", temp.display()))?;
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        fs::rename(&temp, path).map_err(|error| format!("{}: {error}", path.display()))
    }
}
