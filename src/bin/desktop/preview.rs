//! Tiny read-only loopback HTTP server used for the in-app video preview.
//!
//! WebView2 can stream a local `<video>` natively when it is served over HTTP
//! with Range support, so the page never has to load a whole recording into
//! memory as a blob. Only files explicitly registered by the desktop host can
//! be requested, each under an unguessable token; the server binds to
//! 127.0.0.1 on an ephemeral port.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct PreviewServer {
    port: u16,
    files: Arc<Mutex<HashMap<String, PathBuf>>>,
    counter: Arc<AtomicU64>,
}

impl PreviewServer {
    pub fn start() -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let files: Arc<Mutex<HashMap<String, PathBuf>>> = Arc::new(Mutex::new(HashMap::new()));
        let thread_files = Arc::clone(&files);
        thread::Builder::new()
            .name("preview-http".to_string())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else {
                        continue;
                    };
                    let files = Arc::clone(&thread_files);
                    let _ = thread::Builder::new()
                        .name("preview-conn".to_string())
                        .spawn(move || {
                            let _ = handle_client(stream, &files);
                        });
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            port,
            files,
            counter: Arc::new(AtomicU64::new(1)),
        })
    }

    pub fn register(&self, path: &Path) -> String {
        let token = {
            let mut files = self.files.lock().unwrap_or_else(|error| error.into_inner());
            let count = self.counter.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let token = format!("{:x}{:x}{:x}", std::process::id(), nanos, count);
            files.insert(token.clone(), path.to_path_buf());
            token
        };
        format!("http://127.0.0.1:{}/media/{token}", self.port)
    }
}

fn handle_client(
    mut stream: TcpStream,
    files: &Arc<Mutex<HashMap<String, PathBuf>>>,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") || request.len() > 32 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&request);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method != "GET" && method != "HEAD" {
        return write_simple(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            b"Method not allowed",
        );
    }
    let token = target
        .split('?')
        .next()
        .unwrap_or("")
        .strip_prefix("/media/")
        .unwrap_or("");
    let path = {
        let files = files.lock().unwrap_or_else(|error| error.into_inner());
        files.get(token).cloned()
    };
    let Some(path) = path else {
        return write_simple(&mut stream, "404 Not Found", "text/plain", b"Not found");
    };
    let mut range_header = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("range") {
                range_header = Some(value.trim().to_string());
            }
        }
    }

    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(_) => return write_simple(&mut stream, "404 Not Found", "text/plain", b"Not found"),
    };
    let total = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let content_type = content_type(&path);

    if total == 0 {
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: 0\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(headers.as_bytes())?;
        return stream.flush();
    }

    let range = match range_header.as_deref() {
        Some(header) => parse_range(header, total),
        None => Some((0, total - 1)),
    };
    let Some((start, end)) = range else {
        let headers = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(headers.as_bytes())?;
        return stream.flush();
    };
    let count = end - start + 1;
    let status = if range_header.is_some() {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    let mut headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {count}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n"
    );
    if range_header.is_some() {
        headers.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    headers.push_str("\r\n");
    stream.write_all(headers.as_bytes())?;
    if method == "HEAD" {
        return stream.flush();
    }
    file.seek(SeekFrom::Start(start))?;
    let mut limited = file.take(count);
    let _ = std::io::copy(&mut limited, &mut stream);
    stream.flush()
}

fn write_simple(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("m4v") => "video/x-m4v",
        _ => "application/octet-stream",
    }
}

fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    let value = header.trim();
    let spec = value.strip_prefix("bytes=")?;
    let spec = spec.split(',').next()?.trim();
    let (start_text, end_text) = spec.split_once('-')?;
    let (start, end) = if start_text.is_empty() {
        let suffix: u64 = end_text.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        (total.saturating_sub(suffix), total - 1)
    } else {
        let start: u64 = start_text.trim().parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if end_text.trim().is_empty() {
            total - 1
        } else {
            end_text.trim().parse::<u64>().ok()?.min(total - 1)
        };
        (start, end)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{parse_range, PreviewServer};

    #[test]
    fn parses_range_forms() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=0-5000", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=9-2", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
    }

    #[test]
    fn serves_registered_files_with_range_support() {
        let server = PreviewServer::start().expect("start preview server");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let file =
            std::env::temp_dir().join(format!("preview-test-{}-{nanos}.mp4", std::process::id()));
        std::fs::write(&file, b"0123456789").expect("write fixture");
        let url = server.register(&file);
        let address = url
            .trim_start_matches("http://")
            .split('/')
            .next()
            .expect("host:port");
        let route = format!("/{}", url.split('/').skip(3).collect::<Vec<_>>().join("/"));

        let mut stream = TcpStream::connect(address).expect("connect preview server");
        write!(
            stream,
            "GET {route} HTTP/1.1\r\nHost: {address}\r\nRange: bytes=2-5\r\n\r\n"
        )
        .expect("send request");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("read response");
        let text = String::from_utf8_lossy(&response);
        let (head, body) = text.split_once("\r\n\r\n").expect("headers end");
        assert!(head.starts_with("HTTP/1.1 206 Partial Content"), "{head}");
        assert!(head.contains("Content-Range: bytes 2-5/10"), "{head}");
        assert_eq!(body, "2345");

        let _ = std::fs::remove_file(&file);
    }
}
