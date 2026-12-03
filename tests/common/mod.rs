//! Tiny std-only HTTP mock server for integration tests (no heavy dev-deps).
//!
//! Serves a scripted list of replies, one per accepted connection, recording
//! every request. Bodies are sent with `Connection: close` and no
//! Content-Length so the client reads to EOF — exactly how SSE streams end.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// One recorded HTTP request.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json_body(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).expect("request body should be JSON")
    }
}

/// One scripted reply.
#[derive(Debug, Clone)]
pub struct MockReply {
    pub status: u16,
    pub content_type: String,
    pub body: String,
    /// Delay between body lines (simulates a slow stream).
    pub line_delay: Duration,
    /// Accept the connection and drop it without responding (network error).
    pub disconnect: bool,
    /// Extra response headers (e.g. Location for redirects).
    pub headers: Vec<(String, String)>,
}

impl MockReply {
    /// A 200 text/event-stream reply.
    pub fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".to_string(),
            body: body.into(),
            line_delay: Duration::ZERO,
            disconnect: false,
            headers: Vec::new(),
        }
    }

    /// A JSON reply with an explicit status.
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json".to_string(),
            body: body.into(),
            line_delay: Duration::ZERO,
            disconnect: false,
            headers: Vec::new(),
        }
    }

    /// A reply whose lines are written slowly (for cancellation tests).
    pub fn slow_sse(body: impl Into<String>, line_delay: Duration) -> Self {
        Self {
            line_delay,
            ..Self::sse(body)
        }
    }

    /// Accept then immediately close: the client sees a network failure.
    pub fn dropped() -> Self {
        Self {
            disconnect: true,
            ..Self::json(500, "")
        }
    }

    /// A redirect reply carrying a Location header.
    pub fn redirect(status: u16, location: impl Into<String>) -> Self {
        Self {
            headers: vec![("Location".to_string(), location.into())],
            ..Self::json(status, "")
        }
    }
}

/// A running mock server bound to an ephemeral loopback port.
pub struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    /// Start serving `replies` in order, one per connection.
    pub fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let sink = requests.clone();
        let handle = std::thread::spawn(move || {
            for reply in replies {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                if reply.disconnect {
                    drop(stream);
                    continue;
                }
                serve(stream, &reply, &sink);
            }
        });
        Self {
            addr,
            requests,
            handle: Some(handle),
        }
    }

    /// Base URL to use as a provider `base_url`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Requests recorded so far.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// Wait for all scripted replies to be served and return the requests.
    pub fn finish(mut self) -> Vec<RecordedRequest> {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.requests.lock().unwrap().clone()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn serve(mut stream: TcpStream, reply: &MockReply, sink: &Arc<Mutex<Vec<RecordedRequest>>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body);
    }
    sink.lock().unwrap().push(RecordedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    });

    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\n",
        reply.status,
        reason(reply.status),
        reply.content_type
    );
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    if reply.line_delay.is_zero() {
        let _ = stream.write_all(reply.body.as_bytes());
    } else {
        for line in reply.body.split_inclusive('\n') {
            if stream.write_all(line.as_bytes()).is_err() {
                return;
            }
            let _ = stream.flush();
            std::thread::sleep(reply.line_delay);
        }
    }
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

/// Build an OpenAI-style SSE body from content deltas.
pub fn sse_text(deltas: &[&str]) -> String {
    let mut body = String::new();
    for d in deltas {
        body.push_str(&format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{}}},\"finish_reason\":null}}]}}\n\n",
            serde_json::json!(d)
        ));
    }
    body.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    );
    body.push_str("data: [DONE]\n\n");
    body
}

/// Build an SSE body from content deltas plus a stream-end usage chunk
/// (the qwen/DashScope shape: usage arrives on a final empty-choices chunk).
pub fn sse_text_with_usage(deltas: &[&str], prompt_tokens: u64, total_tokens: u64) -> String {
    let mut body = String::new();
    for d in deltas {
        body.push_str(&format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{}}},\"finish_reason\":null}}]}}\n\n",
            serde_json::json!(d)
        ));
    }
    body.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    );
    body.push_str(&format!(
        "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{prompt_tokens},\"total_tokens\":{total_tokens}}}}}\n\n"
    ));
    body.push_str("data: [DONE]\n\n");
    body
}

/// Build an SSE body that streams one tool call in argument fragments.
pub fn sse_tool_call(id: &str, name: &str, arg_fragments: &[&str]) -> String {
    let mut body = String::new();
    body.push_str(&format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":{},\"type\":\"function\",\"function\":{{\"name\":{},\"arguments\":\"\"}}}}]}},\"finish_reason\":null}}]}}\n\n",
        serde_json::json!(id),
        serde_json::json!(name)
    ));
    for frag in arg_fragments {
        body.push_str(&format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":{}}}}}]}},\"finish_reason\":null}}]}}\n\n",
            serde_json::json!(frag)
        ));
    }
    body.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    );
    body.push_str("data: [DONE]\n\n");
    body
}

/// Build an SSE body that streams only `reasoning_content` (thinking) and
/// ends with finish_reason="length" and zero content — the reasoning-model
/// budget-exhaustion shape.
pub fn sse_reasoning_length(thinking: &[&str]) -> String {
    let mut body = String::new();
    for t in thinking {
        body.push_str(&format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning_content\":{}}},\"finish_reason\":null}}]}}\n\n",
            serde_json::json!(t)
        ));
    }
    body.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
    );
    body.push_str("data: [DONE]\n\n");
    body
}
