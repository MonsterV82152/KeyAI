//! `web_fetch` tool: GET a public web page and return its readable main text.
//!
//! Security: every URL (and every redirect target) passes the SSRF guard in
//! [`super::guard`] — http/https only, no loopback/private/link-local hosts or
//! resolved IPs. The vetted addresses are pinned on the HTTP client so the
//! connection cannot be rebound to a different IP after validation.
//!
//! Extraction uses `scraper` (html5ever): non-content nodes (script, style,
//! nav, header, footer, aside, form, svg, iframe, …) are detached, the first
//! `<article>`/`<main>`/`[role=main]` is preferred (else `<body>`), and the
//! remaining tree is walked with newline separators between block elements.
//! Only `text/html`, `application/xhtml+xml`, and `text/plain` are handled;
//! downloads and returned text are capped by config.

use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use scraper::node::Node;
use scraper::{ElementRef, Html, Selector};
use serde_json::{json, Value};
use url::Url;

use super::{collapse_whitespace, guard, required_str, Tool, ToolContext, ToolOutput};
use crate::error::{KeyAiError, Result};

/// Desktop-browser UA: some sites serve bots a challenge or stripped page.
const BROWSER_UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

/// Redirect hops allowed before giving up (each hop is re-validated).
const MAX_REDIRECTS: usize = 5;

/// Tags detached before extraction: chrome, scripting, and embedded objects.
const DROP_SELECTOR: &str =
    "script, style, noscript, nav, header, footer, aside, form, svg, iframe, template";

/// Block-level tags that get newline boundaries in the extracted text.
const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "blockquote",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "li",
    "main",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "ul",
];

pub struct WebFetchTool;

impl Tool for WebFetchTool {
    fn name(&self) -> &'static str {
        "web_fetch"
    }

    fn description(&self) -> &'static str {
        "Fetch a web page and return its readable main text (HTML stripped). Use after web_search \
         to read full content of the most relevant/authoritative results for detailed, accurate, \
         up-to-date answers. Returns {title,url,content,truncated}."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Absolute http/https URL of the page to fetch"},
                "max_chars": {"type": "integer", "minimum": 1, "description": "Max characters of page text to return (default from config, 12000; keep <= 15000 so the result fits the model's context window)"}
            },
            "required": ["url"]
        })
    }

    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw = required_str(&args, "url")?;
        if ctx.cancel.load(Ordering::SeqCst) {
            return Err(KeyAiError::Tool("web_fetch cancelled".to_string()));
        }
        let url = guard::parse_fetch_url(raw)?;
        // SSRF guard: vet the host and every resolved IP, then pin them.
        let addrs = guard::resolve_fetch_target(&url)?;
        let max_chars = match args.get("max_chars") {
            None | Some(Value::Null) => ctx.config.tools.web_fetch.max_chars.max(1) as usize,
            Some(v) => v
                .as_u64()
                .filter(|n| *n >= 1)
                .map(|n| n as usize)
                .ok_or_else(|| {
                    KeyAiError::Tool("'max_chars' must be an integer >= 1".to_string())
                })?,
        };
        fetch_validated(&url, &addrs, ctx, max_chars)
    }
}

/// Fetch an **already SSRF-validated** URL and extract readable text.
///
/// `addrs` are the vetted addresses to pin on the client (empty skips pinning,
/// which is how integration tests exercise the HTTP path against a loopback
/// mock server). Redirect targets are always re-validated by the guard.
/// Public so tests can call it directly; [`WebFetchTool::run`] is the guarded
/// entry point.
pub fn fetch_validated(
    url: &Url,
    addrs: &[SocketAddr],
    ctx: &ToolContext,
    max_chars: usize,
) -> Result<ToolOutput> {
    let cfg = &ctx.config.tools.web_fetch;
    // A dedicated client is required: reqwest has no per-request redirect
    // policy, and each hop must be re-checked against the SSRF guard. The
    // shared ctx.http client also caps requests at 10s (< the fetch timeout).
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
        .user_agent(BROWSER_UA)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.stop();
            }
            match guard::validate_fetch_url(attempt.url().as_str()) {
                Ok(()) => attempt.follow(),
                Err(_) => attempt.stop(),
            }
        }));
    if !addrs.is_empty() {
        if let Some(host) = url.host_str() {
            builder = builder.resolve_to_addrs(host, addrs);
        }
    }
    let client = builder
        .build()
        .map_err(|e| KeyAiError::Tool(format!("web_fetch: could not build HTTP client: {e}")))?;

    let mut response = client
        .get(url.as_str())
        .header(
            "Accept",
            "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5",
        )
        .send()
        .map_err(|e| KeyAiError::Tool(format!("web_fetch: request failed: {e}")))?;
    let final_url = response.url().clone();
    let status = response.status();
    // The custom policy `stop()`s on blocked/extra hops, surfacing the 3xx.
    if status.is_redirection() {
        return Err(KeyAiError::Tool(format!(
            "web_fetch: redirect to '{final_url}' blocked (private/loopback target or more than \
             {MAX_REDIRECTS} redirects)"
        )));
    }
    if !status.is_success() {
        return Err(KeyAiError::Tool(format!(
            "web_fetch: HTTP {status} for '{final_url}'"
        )));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        essence.as_str(),
        "text/html" | "application/xhtml+xml" | "text/plain"
    ) {
        return Err(KeyAiError::Tool(format!(
            "web_fetch: unsupported content type '{}' (only HTML and text/plain pages are \
             fetched; PDFs/images/etc. are not supported)",
            if content_type.is_empty() {
                "(none declared)"
            } else {
                &content_type
            }
        )));
    }

    // Cap the download: read at most max_bytes + 1 to detect overflow.
    let max_bytes = cfg.max_bytes.max(1);
    let mut body = Vec::new();
    (&mut response)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|e| KeyAiError::Tool(format!("web_fetch: download failed: {e}")))?;
    if ctx.cancel.load(Ordering::SeqCst) {
        return Err(KeyAiError::Tool("web_fetch cancelled".to_string()));
    }
    let byte_capped = body.len() as u64 > max_bytes;
    body.truncate(max_bytes as usize);
    let text = String::from_utf8_lossy(&body);

    let (title, content) = if essence == "text/plain" {
        (String::new(), normalize_plain(&text))
    } else {
        extract_readable(&text)
    };
    let (content, char_capped) = cap_chars(&content, max_chars);
    let truncated = byte_capped || char_capped;
    let n = content.chars().count();
    Ok(ToolOutput {
        content: json!({
            "title": title,
            "url": final_url.as_str(),
            "content": content,
            "truncated": truncated,
        })
        .to_string(),
        display: format!(
            "fetched {} ({n} chars)",
            final_url.host_str().unwrap_or("?")
        ),
    })
}

/// Extract (title, readable text) from an HTML document. Pure, fixture-tested.
pub(crate) fn extract_readable(html: &str) -> (String, String) {
    let mut doc = Html::parse_document(html);
    let title = Selector::parse("title")
        .ok()
        .and_then(|sel| doc.select(&sel).next())
        .map(|el| collapse_whitespace(&el.text().collect::<String>()))
        .unwrap_or_default();

    // Detach chrome/scripting nodes wherever they appear (even inside the
    // chosen content root). Collect ids first: selection borrows the tree.
    if let Ok(sel) = Selector::parse(DROP_SELECTOR) {
        let ids: Vec<_> = doc.select(&sel).map(|el| el.id()).collect();
        for id in ids {
            if let Some(mut node) = doc.tree.get_mut(id) {
                node.detach();
            }
        }
    }

    // Prefer the main content container; fall back to body, then the root.
    let root = ["article", "main", "[role=\"main\"]", "body"]
        .iter()
        .filter_map(|s| Selector::parse(s).ok())
        .find_map(|sel| doc.select(&sel).next())
        .map(|el| el.id());
    let mut raw = String::new();
    match root
        .and_then(|id| doc.tree.get(id))
        .and_then(ElementRef::wrap)
    {
        Some(el) => walk(el, &mut raw),
        None => walk(doc.root_element(), &mut raw),
    }
    (title, normalize_blocks(&raw))
}

/// Depth-first text walk: block elements get newline boundaries, `<br>` a
/// newline, list items a bullet; inline elements flow into the paragraph.
fn walk(el: ElementRef<'_>, out: &mut String) {
    for child in el.children() {
        match child.value() {
            Node::Text(text) => push_collapsed(out, text),
            Node::Element(_) => {
                let Some(child_el) = ElementRef::wrap(child) else {
                    continue;
                };
                let tag = child_el.value().name.local.as_ref();
                if tag == "br" {
                    out.push('\n');
                } else if BLOCK_TAGS.contains(&tag) {
                    block_boundary(out);
                    if tag == "li" {
                        out.push_str("- ");
                    }
                    walk(child_el, out);
                    block_boundary(out);
                } else {
                    walk(child_el, out);
                }
            }
            _ => {} // comments, doctype, processing instructions
        }
    }
}

/// Start a new block line (idempotent at line starts).
fn block_boundary(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Append a text node with whitespace runs collapsed to single spaces,
/// keeping boundary spaces so adjacent inline elements stay separated.
fn push_collapsed(out: &mut String, text: &str) {
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.ends_with('\n') {
            out.push(' ');
        }
        pending_space = false;
        out.push(c);
    }
    if pending_space && !out.is_empty() && !out.ends_with('\n') {
        out.push(' ');
    }
}

/// Trim each line, collapse inner whitespace, drop empty lines.
fn normalize_blocks(raw: &str) -> String {
    raw.split('\n')
        .map(collapse_whitespace)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Plain-text pages: normalize line endings and trim trailing whitespace.
fn normalize_plain(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Char-safe cap with a truncation marker. Returns (text, was_capped).
fn cap_chars(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false);
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("…[truncated]");
    (out, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::secret::InMemoryStore;
    use std::sync::Arc;

    /// Page with chrome (nav/header/footer/aside), scripting (script/style/
    /// noscript/iframe/svg/form), and a real article with headings,
    /// paragraphs, entities, and a list.
    const FIXTURE: &str = r#"<!DOCTYPE html>
<html><head><title>Test &amp; Demo Page</title>
<style>body { color: red; }</style>
<script>var secret = "do not extract";</script>
</head><body>
<header><h1>Site Banner</h1></header>
<nav><a href="/">Home</a> <a href="/about">About</a></nav>
<aside>Buy our stuff! Newsletter signup.</aside>
<article>
<h2>Main Heading</h2>
<p>First   paragraph with <b>bold</b> and <a href="/x">a link</a> &amp; entities.</p>
<p>Second paragraph.</p>
<ul><li>alpha</li><li>beta</li></ul>
<script>track();</script>
<form><input name="q"></form>
<svg><text>vector</text></svg>
<iframe src="https://ads.example"></iframe>
<noscript>enable js</noscript>
</article>
<footer>Copyright junk</footer>
</body></html>"#;

    #[test]
    fn extraction_keeps_article_and_drops_chrome() {
        let (title, content) = extract_readable(FIXTURE);
        assert_eq!(title, "Test & Demo Page");
        assert_eq!(
            content,
            "Main Heading\nFirst paragraph with bold and a link & entities.\nSecond paragraph.\n- \
             alpha\n- beta"
        );
        for junk in [
            "Site Banner",
            "Home",
            "About",
            "Buy our stuff",
            "Copyright",
            "do not extract",
            "track()",
            "vector",
            "enable js",
            "color: red",
        ] {
            assert!(!content.contains(junk), "should drop {junk}: {content}");
        }
    }

    #[test]
    fn extraction_falls_back_to_body_and_prefers_main() {
        let (title, content) = extract_readable(
            "<html><head><title>T</title></head><body><p>Only body text.</p></body></html>",
        );
        assert_eq!(title, "T");
        assert_eq!(content, "Only body text.");

        // <main> wins over surrounding body chrome; [role=main] also works.
        let (_, content) = extract_readable(
            "<body><div>teaser</div><main><p>main text</p></main><div>tail</div></body>",
        );
        assert_eq!(content, "main text");
        let (_, content) = extract_readable(
            "<body><div role=\"main\"><p>role text</p></div><div>tail</div></body>",
        );
        assert_eq!(content, "role text");
        // Fragments without any container still extract.
        let (_, content) = extract_readable("<p>fragment</p>");
        assert_eq!(content, "fragment");
        assert_eq!(extract_readable("").1, "");
    }

    #[test]
    fn extraction_preserves_block_structure_and_br() {
        let (_, content) = extract_readable(
            "<body><h1>Head</h1><p>line one<br>line two</p><table><tr><td>c1</td><td>c2</td></tr></table></body>",
        );
        assert_eq!(content, "Head\nline one\nline two\nc1\nc2");
    }

    #[test]
    fn char_cap_adds_marker_and_flag() {
        let (text, capped) = cap_chars("abcdef", 10);
        assert_eq!(text, "abcdef");
        assert!(!capped);
        let (text, capped) = cap_chars("abcdef", 3);
        assert_eq!(text, "abc…[truncated]");
        assert!(capped);
        // Char-safe on multibyte input.
        let (text, capped) = cap_chars(&"é".repeat(10), 3);
        assert_eq!(text, "ééé…[truncated]");
        assert!(capped);
        assert_eq!(cap_chars("", 5), (String::new(), false));
    }

    #[test]
    fn plain_text_normalization() {
        assert_eq!(normalize_plain("a  \r\nb\t\r\nc\n\n"), "a\nb\nc");
        assert_eq!(normalize_plain(""), "");
    }

    fn ctx() -> ToolContext {
        ToolContext::new(Config::default(), Arc::new(InMemoryStore::new())).unwrap()
    }

    #[test]
    fn run_rejects_bad_args_and_schemes_without_network() {
        let ctx = ctx();
        let err = WebFetchTool.run(json!({}), &ctx).unwrap_err();
        assert!(err.to_string().contains("url"));
        let err = WebFetchTool
            .run(json!({"url": "file:///etc/passwd"}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("http/https"));
        let err = WebFetchTool
            .run(json!({"url": "http://127.0.0.1:9/"}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("private/loopback"));
        let err = WebFetchTool
            .run(json!({"url": "http://localhost/"}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("loopback"));
        let err = WebFetchTool
            .run(json!({"url": "https://example.com/", "max_chars": 0}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("max_chars"));
    }

    #[test]
    fn run_respects_cancel_before_network() {
        let ctx = ctx();
        ctx.cancel.store(true, Ordering::SeqCst);
        let err = WebFetchTool
            .run(json!({"url": "https://example.com/"}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
    }

    #[test]
    fn schema_requires_url() {
        let schema = WebFetchTool.schema();
        assert_eq!(schema["required"][0], "url");
        assert_eq!(schema["properties"]["url"]["type"], "string");
        assert_eq!(schema["properties"]["max_chars"]["type"], "integer");
    }
}
