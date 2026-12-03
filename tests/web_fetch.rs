//! HTTP-level tests for the `web_fetch` tool against the std-only mock server
//! (tests/common). The SSRF guard rejects loopback, so these call
//! `fetch_validated` — the post-validation fetch core — directly; the guarded
//! `run` path is covered by unit tests in src/tools/web_fetch.rs and guard.rs.

mod common;

use std::sync::Arc;

use common::{MockReply, MockServer};
use keyai::config::Config;
use keyai::secret::InMemoryStore;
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
