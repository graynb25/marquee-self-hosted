use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration as StdDuration;
use std::time::Duration;

use url::Url;

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl RecordedRequest {
    /// The token from the documented `Authorization` header, never a legacy one.
    pub fn jellyfin_token(&self) -> Option<&str> {
        assert!(!self.headers.contains_key("x-emby-token"));
        let value = self.headers.get("authorization")?;
        value.split_once(", Token=\"")?.1.strip_suffix('"')
    }
}

#[derive(Debug, Clone)]
pub enum Reply {
    Json(u16, String),
    Status(u16),
    Raw {
        status: u16,
        content_type: String,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
    },
}

impl Reply {
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self::Json(status, body.into())
    }

    pub fn status(status: u16) -> Self {
        Self::Status(status)
    }

    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self::Raw {
            status,
            content_type: content_type.to_string(),
            body,
            headers: Vec::new(),
        }
    }

    pub fn bytes_with_headers(
        status: u16,
        content_type: &str,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
    ) -> Self {
        Self::Raw {
            status,
            content_type: content_type.to_string(),
            body,
            headers,
        }
    }
}

/// A tiny blocking HTTP server for offline media-server contract tests. It
/// answers one request at a time on a loopback port and records the headers and
/// body so a test can assert that no token ever travels in a URL.
pub struct MockJellyfin {
    base_url: Url,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockJellyfin {
    pub fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> Reply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let address = listener.local_addr().expect("mock address");
        let base_url = Url::parse(&format!("http://{address}/")).expect("mock base url");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Windows can inherit the listener's nonblocking mode on
                        // an accepted socket. Each connection is read and written
                        // with blocking calls and its own timeout.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let handler = Arc::clone(&handler);
                        let thread_requests = Arc::clone(&thread_requests);
                        thread::spawn(move || {
                            if let Some(request) = read_request(stream.try_clone().expect("stream"))
                            {
                                let reply = handler(&request);
                                let method = request.method.clone();
                                thread_requests.lock().expect("request log").push(request);
                                write_reply(stream, &method, reply);
                            }
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => {
                        if thread_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        });

        Self {
            base_url,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }
}

impl Drop for MockJellyfin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(mut stream: TcpStream) -> Option<RecordedRequest> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_default();
    let body_start = header_end + 4;
    while buffer.len() < body_start + length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let mut body = buffer
        .get(body_start..(body_start + length).min(buffer.len()))
        .map(|value| String::from_utf8_lossy(value).to_string())
        .unwrap_or_default();

    // A client that uses chunked framing must be drained before the reply, or
    // the close can abort the request write on Windows.
    if length == 0
        && headers
            .get("transfer-encoding")
            .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        loop {
            while !buffer.windows(2).any(|window| window == b"\r\n") {
                let read = stream.read(&mut chunk).ok()?;
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let position = buffer.windows(2).position(|window| window == b"\r\n")?;
            let size_text = String::from_utf8_lossy(&buffer[..position]).to_string();
            let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
            buffer.drain(..position + 2);
            if size == 0 {
                break;
            }
            while buffer.len() < size + 2 {
                let read = stream.read(&mut chunk).ok()?;
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            body.push_str(&String::from_utf8_lossy(&buffer[..size]));
            buffer.drain(..(size + 2).min(buffer.len()));
        }
    }

    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn write_reply(mut stream: TcpStream, method: &str, reply: Reply) {
    let (status, content_type, body, extra) = match reply {
        Reply::Json(status, body) => (
            status,
            "application/json".to_string(),
            body.into_bytes(),
            Vec::new(),
        ),
        Reply::Status(status) => (
            status,
            "application/json".to_string(),
            Vec::new(),
            Vec::new(),
        ),
        Reply::Raw {
            status,
            content_type,
            body,
            headers,
        } => (status, content_type, body, headers),
    };
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(&body);
    }
    let _ = stream.flush();
    // Give the client a moment to read the reply before the socket closes.
    thread::sleep(StdDuration::from_millis(10));
}
