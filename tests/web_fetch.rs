//! HTTP-level tests for the `web_fetch` tool against the std-only mock server
//! (tests/common). The SSRF guard rejects loopback, so these call
//! `fetch_validated` — the post-validation fetch core — directly; the guarded
//! `run` path is covered by unit tests in src/tools/web_fetch.rs and guard.rs.

mod common;

use std::sync::Arc;

use common::{MockReply, MockServer};
use keyai::config::Config;
use keyai::secret::{InMemoryStore, SecretStore};
use keyai::tools::web_fetch::{self, WebFetchTool};
use keyai::tools::{Tool, ToolContext};
use serde_json::Value;
use url::Url;

const PAGE: &str = r#"<!DOCTYPE html>
<html><head><title>Mock &amp; Page</title><script>bad();</script></head>
<body><nav>menu junk</nav>
<article><h1>Heading</h1><p>Hello <b>world</b> from the mock server.</p>
<ul><li>one</li><li>two</li></ul></article>
<footer>footer junk</footer></body></html>"#;

fn ctx(config: Config) -> ToolContext {
    ToolContext::new(config, Arc::new(InMemoryStore::new())).unwrap()
}

fn html_reply(body: &str) -> MockReply {
    MockReply {
        content_type: "text/html; charset=utf-8".to_string(),
        ..MockReply::json(200, body)
    }
}

fn fetch(base_url: &str, config: Config, max_chars: usize) -> keyai::Result<keyai::ToolOutput> {
    let url = Url::parse(base_url).unwrap();
    web_fetch::fetch_validated(&url, &[], &ctx(config), max_chars)
}

fn payload(out: &keyai::ToolOutput) -> Value {
    serde_json::from_str(&out.content).unwrap()
}

#[test]
fn fetches_html_and_extracts_readable_text() {
    let server = MockServer::start(vec![html_reply(PAGE)]);
    let out = fetch(&server.base_url(), Config::default(), 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["title"], "Mock & Page");
    assert_eq!(
        v["content"],
        "Heading\nHello world from the mock server.\n- one\n- two"
    );
    assert_eq!(v["truncated"], false);
    assert_eq!(v["url"], format!("{}/", server.base_url()));
    assert!(
        out.display.starts_with("fetched 127.0.0.1 ("),
        "{}",
        out.display
    );
    assert!(out.display.ends_with("chars)"));

    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert!(requests[0]
        .header("user-agent")
        .unwrap()
        .contains("Mozilla/5.0"));
    assert!(requests[0].header("accept").unwrap().contains("text/html"));
}

#[test]
fn fetches_plain_text() {
    let server = MockServer::start(vec![MockReply {
        content_type: "text/plain".to_string(),
        ..MockReply::json(200, "just text\nsecond line\n")
    }]);
    let out = fetch(&server.base_url(), Config::default(), 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["content"], "just text\nsecond line");
    assert_eq!(v["title"], "");
    assert_eq!(v["truncated"], false);
    server.finish();
}

#[test]
fn unsupported_content_type_is_a_clear_tool_error() {
    for ctype in ["application/pdf", "image/png", "application/octet-stream"] {
        let server = MockServer::start(vec![MockReply {
            content_type: ctype.to_string(),
            ..MockReply::json(200, "binary-ish")
        }]);
        let err = fetch(&server.base_url(), Config::default(), 12_000).unwrap_err();
        assert!(
            err.to_string().contains("unsupported content type"),
            "{ctype}: {err}"
        );
        server.finish();
    }
}

#[test]
fn http_error_status_is_reported() {
    let server = MockServer::start(vec![MockReply::json(404, "gone")]);
    let err = fetch(&server.base_url(), Config::default(), 12_000).unwrap_err();
    assert!(err.to_string().contains("404"), "{err}");
    server.finish();
}

#[test]
fn download_cap_flags_truncation() {
    let big = format!("<html><body><p>{}</p></body></html>", "x".repeat(50_000));
    let server = MockServer::start(vec![html_reply(&big)]);
    let mut config = Config::default();
    config.tools.web_fetch.max_bytes = 1024;
    let out = fetch(&server.base_url(), config, 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["truncated"], true);
    // The cut HTML still parses; content is bounded by the byte cap.
    assert!(v["content"].as_str().unwrap().chars().count() <= 1024);
    server.finish();
}

#[test]
fn max_chars_cap_adds_marker() {
    let server = MockServer::start(vec![html_reply(PAGE)]);
    let out = fetch(&server.base_url(), Config::default(), 10).unwrap();
    let v = payload(&out);
    assert_eq!(v["truncated"], true);
    let content = v["content"].as_str().unwrap();
    assert!(content.ends_with("…[truncated]"), "{content}");
    assert_eq!(content.chars().count(), 10 + "…[truncated]".chars().count());
    server.finish();
}

#[test]
fn redirect_to_private_target_is_blocked() {
    // The mock redirects to another loopback address; the redirect policy
    // must re-validate and refuse to follow it.
    let server = MockServer::start(vec![MockReply::redirect(302, "http://127.0.0.1:1/admin")]);
    let err = fetch(&server.base_url(), Config::default(), 12_000).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("redirect"), "{msg}");
    assert!(msg.contains("blocked"), "{msg}");
    // Only the first hop was requested; the private target was never hit.
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn tool_run_rejects_loopback_urls_before_any_request() {
    let server = MockServer::start(vec![html_reply(PAGE)]);
    let err = WebFetchTool
        .run(
            serde_json::json!({"url": server.base_url()}),
            &ctx(Config::default()),
        )
        .unwrap_err();
    assert!(err.to_string().contains("private/loopback"), "{err}");
    // No connection was made: the scripted reply is still pending.
    assert!(server.requests().is_empty());
    drop(server);
}

// ---- JavaScript rendering: auto / static / reader ----

/// A client-rendered SPA shell: an empty mount node, a noscript asking for
/// JavaScript, and a bundled script. Static extraction yields no text.
const SPA_SHELL: &str = r#"<!DOCTYPE html><html><head><title>React App</title>
<script defer="defer" src="/static/js/main.js"></script></head>
<body><noscript>You need to enable JavaScript to run this app.</noscript>
<div id="root"></div></body></html>"#;

/// A shell that still has a little static text ("Loading…") so the auto flow
/// can fall back to it when the reader fails.
const LOADING_SHELL: &str = r#"<html><head><script src="a.js"></script><script src="b.js"></script></head>
<body><div id="root">Loading…</div></body></html>"#;

/// A Jina Reader response: header block + markdown content.
const READER_BODY: &str = "Title: TodoMVC React\nURL Source: https://todomvc.com/examples/react/dist/\nMarkdown Content:\n# TodoMVC React\n\nThis example demonstrates the React framework with a full todo list application.\n\n- Add todos\n- Toggle completion\n- Filter by status\n";

fn reader_reply(body: &str) -> MockReply {
    MockReply {
        content_type: "text/plain; charset=utf-8".to_string(),
        ..MockReply::json(200, body)
    }
}

fn renderer_config(renderer: &str, reader_base: &str) -> Config {
    let mut config = Config::default();
    config.tools.web_fetch.renderer = renderer.to_string();
    config.tools.web_fetch.reader_url = reader_base.to_string();
    config
}

fn fetch_with_store(
    base_url: &str,
    config: Config,
    max_chars: usize,
    store: Arc<InMemoryStore>,
) -> keyai::Result<keyai::ToolOutput> {
    let url = Url::parse(base_url).unwrap();
    let ctx = ToolContext::new(config, store).unwrap();
    web_fetch::fetch_validated(&url, &[], &ctx, max_chars)
}

#[test]
fn auto_falls_back_to_reader_for_js_shell() {
    // First connection: the static SPA shell. Second: the reader endpoint.
    let server = MockServer::start(vec![html_reply(SPA_SHELL), reader_reply(READER_BODY)]);
    let base = server.base_url();
    let config = renderer_config("auto", &format!("{base}/"));
    let out = fetch(&base, config, 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["renderer"], "reader");
    assert_eq!(v["title"], "TodoMVC React");
    let content = v["content"].as_str().unwrap();
    assert!(content.contains("TodoMVC React"), "{content}");
    assert!(content.contains("- Add todos"), "{content}");
    assert!(!content.contains("Markdown Content:"), "{content}");
    assert_eq!(v["url"], format!("{base}/"));
    assert!(out.display.contains("via reader"), "{}", out.display);

    let requests = server.finish();
    assert_eq!(requests.len(), 2, "static then reader");
    // The reader request appends the raw target URL to the reader base.
    assert!(
        requests[1].path.contains("http://127.0.0.1"),
        "{}",
        requests[1].path
    );
    assert_eq!(requests[1].header("x-return-format"), Some("markdown"));
    assert!(requests[1].header("accept").unwrap().contains("text/plain"));
    assert!(requests[1]
        .header("user-agent")
        .unwrap()
        .contains("Mozilla/5.0"));
}

#[test]
fn auto_keeps_static_for_a_normal_page_without_reader_call() {
    // Only one reply is scripted; a reader call would hang/fail the test.
    let server = MockServer::start(vec![html_reply(PAGE)]);
    let base = server.base_url();
    let config = renderer_config("auto", &format!("{base}/"));
    let out = fetch(&base, config, 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["renderer"], "static");
    assert!(v["content"].as_str().unwrap().contains("Hello world"));
    assert_eq!(server.finish().len(), 1, "no reader call for a real page");
}

#[test]
fn static_mode_never_calls_reader_even_for_a_shell() {
    let server = MockServer::start(vec![html_reply(SPA_SHELL)]);
    let base = server.base_url();
    let config = renderer_config("static", &format!("{base}/"));
    let out = fetch(&base, config, 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["renderer"], "static");
    // The shell extracts to nothing, but static mode returns it as-is.
    assert_eq!(v["content"], "");
    assert_eq!(
        server.finish().len(),
        1,
        "static mode must not hit the reader"
    );
}

#[test]
fn reader_mode_goes_direct_to_reader() {
    let server = MockServer::start(vec![reader_reply(READER_BODY)]);
    let base = server.base_url();
    let config = renderer_config("reader", &format!("{base}/"));
    let out = fetch(&base, config, 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["renderer"], "reader");
    assert!(v["content"].as_str().unwrap().contains("TodoMVC React"));
    let requests = server.finish();
    assert_eq!(requests.len(), 1, "reader mode skips the static fetch");
    assert!(requests[0].path.contains("http://127.0.0.1"));
}

#[test]
fn reader_rate_limit_falls_back_to_static_with_note() {
    // Static shell has a little text; the reader answers 429.
    let server = MockServer::start(vec![
        html_reply(LOADING_SHELL),
        MockReply::json(429, "rate limited"),
    ]);
    let base = server.base_url();
    let config = renderer_config("auto", &format!("{base}/"));
    let out = fetch(&base, config, 12_000).unwrap();
    let v = payload(&out);
    assert_eq!(v["renderer"], "static");
    assert_eq!(v["content"], "Loading…");
    let note = v["note"].as_str().expect("a note about the reader failure");
    assert!(note.contains("reader"), "{note}");
    assert!(
        note.contains("429") || note.to_lowercase().contains("rate"),
        "{note}"
    );
    assert_eq!(server.finish().len(), 2);
}

#[test]
fn reader_rate_limit_and_empty_static_is_a_clear_error() {
    let server = MockServer::start(vec![
        html_reply(SPA_SHELL),
        MockReply::json(429, "slow down"),
    ]);
    let base = server.base_url();
    let config = renderer_config("auto", &format!("{base}/"));
    let err = fetch(&base, config, 12_000).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("reader"), "{msg}");
    assert!(
        msg.contains("429") || msg.to_lowercase().contains("rate"),
        "{msg}"
    );
    assert_eq!(server.finish().len(), 2);
}

#[test]
fn reader_http_errors_are_actionable() {
    for (status, needle) in [
        (401u16, "key"),
        (402, "rate"),
        (429, "rate"),
        (503, "service"),
    ] {
        let server = MockServer::start(vec![MockReply::json(status, "err")]);
        let base = server.base_url();
        let config = renderer_config("reader", &format!("{base}/"));
        let err = fetch(&base, config, 12_000).unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(msg.contains(&status.to_string()), "{status}: {msg}");
        assert!(msg.contains(needle), "{status}: {msg}");
        server.finish();
    }
}

#[test]
fn reader_sends_bearer_key_when_stored() {
    let store = Arc::new(InMemoryStore::new());
    store
        .set("tool:web_fetch:reader", "test-reader-key")
        .unwrap();
    let server = MockServer::start(vec![reader_reply(READER_BODY)]);
    let base = server.base_url();
    let config = renderer_config("reader", &format!("{base}/"));
    let out = fetch_with_store(&base, config, 12_000, store).unwrap();
    assert_eq!(payload(&out)["renderer"], "reader");
    let requests = server.finish();
    let auth = requests[0].header("authorization").expect("bearer header");
    assert!(auth.starts_with("Bearer "), "{auth}");
}

#[test]
fn reader_empty_content_is_an_error() {
    let server = MockServer::start(vec![reader_reply("Title: X\nMarkdown Content:\n   \n")]);
    let base = server.base_url();
    let config = renderer_config("reader", &format!("{base}/"));
    let err = fetch(&base, config, 12_000).unwrap_err();
    assert!(err.to_string().contains("no content"), "{err}");
    server.finish();
}
