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
//!
//! JavaScript pages: a static GET of a client-rendered SPA returns an empty
//! app shell (a bare `<div id="root">` plus scripts). The `renderer` config
//! selects how this is handled — `auto` (default) fetches statically first and
//! falls back to a JavaScript-rendering reader service (Jina Reader,
//! `https://r.jina.ai/<url>`) when [`looks_like_js_shell`] flags the result;
//! `static` never uses the reader; `reader` always renders through it. The
//! reader is optional-key (rate-limited keyless); see [`resolve_reader_key`].

use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use scraper::node::Node;
use scraper::{ElementRef, Html, Selector};
use serde_json::{json, Value};
use url::Url;

use super::{collapse_whitespace, guard, required_str, Tool, ToolContext, ToolOutput};
use crate::config::WebFetchConfig;
use crate::error::{KeyAiError, Result};
use crate::secret::{env_secret, SecretStore};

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

/// Reader requests get a longer timeout: rendering JavaScript is slower than
/// a static GET.
const READER_TIMEOUT_SECS: u64 = 30;

/// Reader responses are capped at `max(max_bytes, READER_MIN_MAX_BYTES)` — a
/// rendered page (markdown) can be larger than the raw static shell.
const READER_MIN_MAX_BYTES: u64 = 4_000_000;

/// Extracted text shorter than this *may* be a JS shell (needs shell signals).
const SHELL_TEXT_LIMIT: usize = 200;

/// A SPA mount node with less inner text than this counts as (near-)empty.
const MOUNT_TEXT_LIMIT: usize = 50;

/// At least this many `<script>` tags with minimal visible text is a signal.
const SCRIPT_HEAVY_COUNT: usize = 3;

/// Jina Reader separates its header block from the page with this marker line.
const READER_MARKER: &str = "Markdown Content:";

/// Keyring account for the optional reader API key (Settings → Tools).
pub const READER_KEY_ACCOUNT: &str = "tool:web_fetch:reader";

pub struct WebFetchTool;

impl Tool for WebFetchTool {
    fn name(&self) -> &'static str {
        "web_fetch"
    }

    fn description(&self) -> &'static str {
        "Fetch a web page and return its readable main text (HTML stripped). JavaScript-rendered \
         pages (React/Vue/etc. single-page apps) are handled automatically: when the static HTML is \
         an empty app shell, a reader service renders the page and returns its full text, so modern \
         client-rendered sites work too. Use after web_search to read full content of the most \
         relevant/authoritative results for detailed, accurate, up-to-date answers. Returns \
         {title,url,content,truncated,renderer}."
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
        // SSRF guard: vet the host and every resolved IP, then pin them. This
        // also vets the original target before any reader fallback uses it.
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

/// One fetched page, before it is serialized into a [`ToolOutput`].
struct FetchedPage {
    title: String,
    /// The page URL (final URL after redirects for static; the original target
    /// for reader — never the reader endpoint itself).
    url: String,
    host: String,
    content: String,
    truncated: bool,
    renderer: &'static str,
    /// Static HTML looked like a JavaScript app shell (auto-fallback hint).
    shell: bool,
    /// Optional note for the model (e.g. the reader fallback failed).
    note: Option<String>,
}

/// Fetch an **already SSRF-validated** URL and extract readable text, honoring
/// the configured `renderer` (auto/static/reader).
///
/// `addrs` are the vetted addresses to pin on the static client (empty skips
/// pinning, which is how integration tests exercise the HTTP path against a
/// loopback mock server). Redirect targets are always re-validated by the
/// guard. Public so tests can call it directly; [`WebFetchTool::run`] is the
/// guarded entry point.
pub fn fetch_validated(
    url: &Url,
    addrs: &[SocketAddr],
    ctx: &ToolContext,
    max_chars: usize,
) -> Result<ToolOutput> {
    let page = fetch_page(url, addrs, ctx, max_chars)?;
    Ok(page_output(&page))
}

/// Renderer dispatch. The original target's IP-level SSRF vetting already
/// happened in [`WebFetchTool::run`] (`resolve_fetch_target`); the reader path
/// re-checks scheme/host via the guard and treats `reader_url` as a
/// config-trusted endpoint (like a provider `base_url`).
fn fetch_page(
    url: &Url,
    addrs: &[SocketAddr],
    ctx: &ToolContext,
    max_chars: usize,
) -> Result<FetchedPage> {
    let cfg = &ctx.config.tools.web_fetch;
    match cfg.renderer.trim().to_ascii_lowercase().as_str() {
        "static" => fetch_static(url, addrs, ctx, max_chars),
        "reader" => {
            let key = resolve_reader_key(cfg, ctx.secrets.as_ref())?;
            fetch_via_reader(url, ctx, max_chars, key.as_deref())
        }
        "" | "auto" => auto_fetch(url, addrs, ctx, max_chars),
        other => Err(KeyAiError::Tool(format!(
            "web_fetch: unknown renderer '{other}' (use auto, static, or reader)"
        ))),
    }
}

/// `auto`: static first; when the result is empty or a JS app shell, try the
/// reader and keep whichever yields more text. If the reader fails, keep the
/// static result (with a note) or error clearly when both are empty.
fn auto_fetch(
    url: &Url,
    addrs: &[SocketAddr],
    ctx: &ToolContext,
    max_chars: usize,
) -> Result<FetchedPage> {
    let cfg = &ctx.config.tools.web_fetch;
    let mut static_page = fetch_static(url, addrs, ctx, max_chars)?;
    let static_len = static_page.content.chars().count();
    if static_len > 0 && !static_page.shell {
        return Ok(static_page);
    }
    if ctx.cancel.load(Ordering::SeqCst) {
        return Err(KeyAiError::Tool("web_fetch cancelled".to_string()));
    }
    let key = resolve_reader_key(cfg, ctx.secrets.as_ref())?;
    match fetch_via_reader(url, ctx, max_chars, key.as_deref()) {
        Ok(reader_page) if reader_page.content.chars().count() > static_len => Ok(reader_page),
        // Reader returned no improvement; the static text stands.
        Ok(_) => Ok(static_page),
        Err(e) => {
            if static_len > 0 {
                static_page.note = Some(format!(
                    "JavaScript rendering via the reader failed ({e}); returning the static HTML \
                     text, which may be an incomplete app shell."
                ));
                Ok(static_page)
            } else {
                Err(KeyAiError::Tool(format!(
                    "web_fetch: '{url}' returned no readable text (likely a JavaScript app shell) \
                     and the reader fallback failed: {e}"
                )))
            }
        }
    }
}

/// Static fetch + readable-text extraction (the original `web_fetch` core).
fn fetch_static(
    url: &Url,
    addrs: &[SocketAddr],
    ctx: &ToolContext,
    max_chars: usize,
) -> Result<FetchedPage> {
    let cfg = &ctx.config.tools.web_fetch;
    // A dedicated client is required: reqwest has no per-request redirect
    // policy, and each hop must be re-checked against the SSRF guard. The
    // shared ctx.http client also caps requests at 10s (< the fetch timeout).
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
        .user_agent(BROWSER_UA)
        .redirect(guarded_redirects());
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

    let (body, byte_capped) = read_capped(&mut response, cfg.max_bytes.max(1), ctx)?;
    let text = String::from_utf8_lossy(&body);

    let (title, raw_content) = if essence == "text/plain" {
        (String::new(), normalize_plain(&text))
    } else {
        extract_readable(&text)
    };
    // Shell detection uses the uncapped extracted length so a char-capped
    // real article is never mistaken for an empty shell.
    let shell = looks_like_js_shell(&text, raw_content.chars().count());
    let (content, char_capped) = cap_chars(&raw_content, max_chars);
    Ok(FetchedPage {
        title,
        host: final_url.host_str().unwrap_or("?").to_string(),
        url: final_url.to_string(),
        content,
        truncated: byte_capped || char_capped,
        renderer: "static",
        shell,
        note: None,
    })
}

/// Fetch through the JavaScript-rendering reader (Jina Reader style):
/// `GET {reader_url}{target}` returns `Title: …\nURL Source: …\nMarkdown
/// Content:\n<markdown>`. The original target is re-checked for scheme/host
/// via the guard (its IP-level vetting happened in `run`); `reader_url` is a
/// config-trusted endpoint. Optional bearer key; longer timeout; larger cap.
fn fetch_via_reader(
    target: &Url,
    ctx: &ToolContext,
    max_chars: usize,
    key: Option<&str>,
) -> Result<FetchedPage> {
    let cfg = &ctx.config.tools.web_fetch;
    guard::parse_fetch_url(target.as_str())?;
    let request_url = reader_request_url(&cfg.reader_url, target.as_str());
    let reader_url = guard::parse_fetch_url(&request_url).map_err(|e| {
        KeyAiError::Tool(format!(
            "web_fetch: invalid reader_url '{}' ({e}); set [tools.web_fetch] reader_url to an \
             absolute http/https base like https://r.jina.ai/",
            cfg.reader_url
        ))
    })?;
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(READER_TIMEOUT_SECS))
        .user_agent(BROWSER_UA)
        .redirect(guarded_redirects())
        .build()
        .map_err(|e| KeyAiError::Tool(format!("web_fetch: could not build HTTP client: {e}")))?;

    let mut request = client
        .get(reader_url.as_str())
        .header("Accept", "text/plain")
        .header("X-Return-Format", "markdown");
    if let Some(k) = key {
        request = request.header("Authorization", format!("Bearer {k}"));
    }
    let mut response = request
        .send()
        .map_err(|e| KeyAiError::Tool(format!("web_fetch (reader): request failed: {e}")))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(KeyAiError::Tool(format!(
            "web_fetch (reader): redirect to '{}' blocked (private/loopback target or more than \
             {MAX_REDIRECTS} redirects)",
            response.url()
        )));
    }
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err(reader_http_error(status, &body));
    }

    let max_bytes = cfg.max_bytes.max(READER_MIN_MAX_BYTES);
    let (body, byte_capped) = read_capped(&mut response, max_bytes, ctx)?;
    let text = String::from_utf8_lossy(&body);
    let (title, raw_content) = parse_reader_response(&text);
    let raw_content = normalize_reader_text(&raw_content);
    if raw_content.is_empty() {
        return Err(KeyAiError::Tool(
            "web_fetch (reader): the rendered page returned no content".to_string(),
        ));
    }
    let (content, char_capped) = cap_chars(&raw_content, max_chars);
    Ok(FetchedPage {
        title,
        host: target.host_str().unwrap_or("?").to_string(),
        url: target.to_string(),
        content,
        truncated: byte_capped || char_capped,
        renderer: "reader",
        shell: false,
        note: None,
    })
}

/// Resolve the optional reader API key. Precedence: the configured
/// `reader_api_key_env` var → `KEYAI_READER_API_KEY` → `JINA_API_KEY` → the
/// keyring account [`READER_KEY_ACCOUNT`]. `Ok(None)` when no source has a key
/// (the reader works keyless, rate-limited). Secret values are never logged.
pub(crate) fn resolve_reader_key(
    cfg: &WebFetchConfig,
    store: &dyn SecretStore,
) -> Result<Option<String>> {
    if let Some(var) = &cfg.reader_api_key_env {
        if let Some(v) = env_secret(var) {
            return Ok(Some(v));
        }
    }
    if let Some(v) = env_secret("KEYAI_READER_API_KEY") {
        return Ok(Some(v));
    }
    if let Some(v) = env_secret("JINA_API_KEY") {
        return Ok(Some(v));
    }
    if let Some(v) = store.get(READER_KEY_ACCOUNT)? {
        if !v.trim().is_empty() {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// Build the reader request URL: the raw absolute target appended to the base
/// (a single `/` separator is ensured). Pure, fixture-tested.
pub(crate) fn reader_request_url(base: &str, target: &str) -> String {
    let base = base.trim();
    if base.ends_with('/') {
        format!("{base}{target}")
    } else {
        format!("{base}/{target}")
    }
}

/// Parse a Jina Reader response into (title, markdown content). The header
/// block (`Title:`, `URL Source:`, …) ends at the `Markdown Content:` marker
/// line; everything after it is the page. With no marker the whole body is
/// used as content (a leading `Title:` line is still lifted for metadata).
/// Pure, fixture-tested.
pub(crate) fn parse_reader_response(body: &str) -> (String, String) {
    let marker = if body.starts_with(READER_MARKER) {
        Some(0)
    } else {
        body.find(&format!("\n{READER_MARKER}")).map(|p| p + 1)
    };
    let (header, content) = match marker {
        Some(pos) => {
            let after = &body[pos + READER_MARKER.len()..];
            // Skip the remainder of the marker line itself.
            let content = after.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
            (&body[..pos], content)
        }
        None => ("", body),
    };
    let mut title = String::new();
    // With a marker, the title lives in the header block; without one, lift a
    // leading Title: line but keep the whole body as content.
    let title_source = if marker.is_some() { header } else { body };
    for line in title_source.lines().take(8) {
        if let Some(t) = line.strip_prefix("Title:") {
            title = collapse_whitespace(t);
            break;
        }
    }
    (title, content.trim().to_string())
}

/// Light cleanup of reader markdown: normalize line endings, trim trailing
/// whitespace, and collapse runs of 3+ blank lines to two. The text is already
/// markdown, so inner spacing/structure is preserved.
fn normalize_reader_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut blank_run = 0usize;
    for line in normalized.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank_run += 1;
            if blank_run <= 2 {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

/// Map a reader HTTP failure to a clear tool error with an actionable hint
/// (rate limits / optional key / service outage).
fn reader_http_error(status: reqwest::StatusCode, body: &str) -> KeyAiError {
    let hint = match status.as_u16() {
        401 | 403 => {
            "the reader API key was rejected (check the keyring account tool:web_fetch:reader or \
             JINA_API_KEY)"
        }
        402 | 429 => {
            "reader rate limit reached; wait and retry, or configure a free Jina API key (keyring \
             account tool:web_fetch:reader, or JINA_API_KEY) for higher limits"
        }
        500..=599 => "the reader service failed; retry later",
        _ => "reader request failed",
    };
    let snippet = super::truncate_chars(body.trim(), 200);
    if snippet.is_empty() {
        KeyAiError::Tool(format!("web_fetch (reader): HTTP {status} — {hint}"))
    } else {
        KeyAiError::Tool(format!(
            "web_fetch (reader): HTTP {status} — {hint} ({snippet})"
        ))
    }
}

/// Redirect policy shared by the static and reader clients: re-validate every
/// hop against the SSRF guard, stopping on blocked targets or too many hops.
fn guarded_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.stop();
        }
        match guard::validate_fetch_url(attempt.url().as_str()) {
            Ok(()) => attempt.follow(),
            Err(_) => attempt.stop(),
        }
    })
}

/// Read at most `max_bytes + 1` (to detect overflow), check cancellation, and
/// truncate. Returns (body, was_byte_capped).
fn read_capped(
    response: &mut reqwest::blocking::Response,
    max_bytes: u64,
    ctx: &ToolContext,
) -> Result<(Vec<u8>, bool)> {
    let mut body = Vec::new();
    (&mut *response)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|e| KeyAiError::Tool(format!("web_fetch: download failed: {e}")))?;
    if ctx.cancel.load(Ordering::SeqCst) {
        return Err(KeyAiError::Tool("web_fetch cancelled".to_string()));
    }
    let capped = body.len() as u64 > max_bytes;
    body.truncate(max_bytes as usize);
    Ok((body, capped))
}

/// Serialize a fetched page into the model payload + UI display summary.
fn page_output(page: &FetchedPage) -> ToolOutput {
    let n = page.content.chars().count();
    let mut payload = json!({
        "title": page.title,
        "url": page.url,
        "content": page.content,
        "truncated": page.truncated,
        "renderer": page.renderer,
    });
    if let Some(note) = &page.note {
        payload["note"] = json!(note);
    }
    let display = if page.renderer == "reader" {
        format!("fetched {} via reader ({n} chars)", page.host)
    } else {
        format!("fetched {} ({n} chars)", page.host)
    };
    ToolOutput {
        content: payload.to_string(),
        display,
    }
}

/// Whether a static HTML result looks like a client-rendered JavaScript app
/// shell rather than a real (possibly short) page. Pure, fixture-tested.
///
/// Empty extracted text always triggers the fallback. Otherwise the text must
/// be very short (`< SHELL_TEXT_LIMIT`) **and** carry a shell signal:
/// an empty/near-empty SPA mount node (`#root`, `#app`, `#__next`, `#__nuxt`),
/// a `<noscript>` asking the user to enable JavaScript, or a script-heavy
/// document. Genuinely short static pages without these signals are left alone.
pub(crate) fn looks_like_js_shell(html: &str, extracted_text_len: usize) -> bool {
    if extracted_text_len == 0 {
        return true;
    }
    if extracted_text_len >= SHELL_TEXT_LIMIT {
        return false;
    }
    let doc = Html::parse_document(html);
    let script_count = Selector::parse("script")
        .map(|sel| doc.select(&sel).count())
        .unwrap_or(0);
    // Signal 1: an empty (or near-empty, script-backed) SPA mount node.
    if let Ok(sel) = Selector::parse("#root, #app, #__next, #__nuxt") {
        for el in doc.select(&sel) {
            let n = mount_text_len(el);
            if n == 0 || (n < MOUNT_TEXT_LIMIT && script_count > 0) {
                return true;
            }
        }
    }
    // Signal 2: a <noscript> telling the user to enable JavaScript.
    if let Ok(sel) = Selector::parse("noscript") {
        for el in doc.select(&sel) {
            let t = el.text().collect::<String>().to_ascii_lowercase();
            if t.contains("javascript") || t.contains("enable") {
                return true;
            }
        }
    }
    // Signal 3: script-heavy document with minimal visible text (the short-text
    // gate above already holds).
    script_count >= SCRIPT_HEAVY_COUNT
}

/// Collapsed visible-text length of a mount node, excluding scripting/style
/// descendants (their source is not page content).
fn mount_text_len(el: ElementRef<'_>) -> usize {
    let mut raw = String::new();
    collect_visible_text(el, &mut raw);
    collapse_whitespace(&raw).chars().count()
}

/// Depth-first text collection skipping script/style/noscript/template/svg.
fn collect_visible_text(el: ElementRef<'_>, out: &mut String) {
    for child in el.children() {
        match child.value() {
            Node::Text(text) => out.push_str(text),
            Node::Element(_) => {
                let Some(child_el) = ElementRef::wrap(child) else {
                    continue;
                };
                let tag = child_el.value().name.local.as_ref();
                if matches!(tag, "script" | "style" | "noscript" | "template" | "svg") {
                    continue;
                }
                collect_visible_text(child_el, out);
            }
            _ => {}
        }
    }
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
    use crate::testutil::{env_lock, EnvGuard};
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

    #[test]
    fn description_mentions_javascript_rendering() {
        let desc = WebFetchTool.description();
        assert!(desc.contains("JavaScript"), "{desc}");
        assert!(desc.contains("renderer"), "{desc}");
    }

    // ---- JS-shell detection ----

    #[test]
    fn shell_empty_root_div_with_scripts_is_detected() {
        let html = r#"<!DOCTYPE html><html><head><title>React App</title>
<script defer="defer" src="/static/js/main.js"></script></head>
<body><noscript>You need to enable JavaScript to run this app.</noscript>
<div id="root"></div></body></html>"#;
        // The static extraction of this shell is empty.
        let (_, content) = extract_readable(html);
        assert!(content.is_empty(), "{content}");
        assert!(looks_like_js_shell(html, content.chars().count()));
        // Even with a little extracted text, the empty mount + scripts flag it.
        assert!(looks_like_js_shell(html, 86));
    }

    #[test]
    fn shell_normal_article_is_not_detected() {
        // A real article with substantial text (>= 200 chars) is never a shell,
        // even with script/noscript chrome around it: the long-text gate wins.
        let long = "This is a genuinely long article paragraph. ".repeat(6);
        let html = format!(
            "<html><head><title>News</title><script>analytics()</script></head><body><nav>menu</nav>\
             <article><h1>Headline</h1><p>{long}</p></article><noscript>enable js</noscript></body></html>"
        );
        let (_, content) = extract_readable(&html);
        assert!(content.chars().count() >= SHELL_TEXT_LIMIT, "{content}");
        assert!(!looks_like_js_shell(&html, content.chars().count()));
    }

    #[test]
    fn shell_short_static_paragraph_without_signals_is_not_detected() {
        let html = "<html><body><p>Just a short note.</p></body></html>";
        let (_, content) = extract_readable(html);
        assert!(!content.is_empty());
        assert!(!looks_like_js_shell(html, content.chars().count()));
        // A mount node with real text and no scripts is not a shell either.
        let stub = "<body><div id=\"app\">Welcome to my site</div></body>";
        assert!(!looks_like_js_shell(stub, 20));
    }

    #[test]
    fn shell_noscript_enable_javascript_is_detected() {
        let html = "<body><noscript>Enable JavaScript to continue.</noscript><p>Hi</p></body>";
        assert!(looks_like_js_shell(html, 2));
        let html = "<body><noscript>This app requires JavaScript.</noscript><div>x</div></body>";
        assert!(looks_like_js_shell(html, 1));
    }

    #[test]
    fn shell_empty_text_always_triggers_and_script_heavy_minimal_text() {
        // Zero extracted text triggers regardless of signals.
        assert!(looks_like_js_shell("<html><body></body></html>", 0));
        assert!(looks_like_js_shell("", 0));
        // Script-heavy with minimal visible text.
        let html =
            "<body><script>a()</script><script>b()</script><script>c()</script><p>ok</p></body>";
        assert!(looks_like_js_shell(html, 2));
        // Long text gates out even with many scripts.
        assert!(!looks_like_js_shell(html, 500));
    }

    #[test]
    fn shell_mount_text_excludes_script_source() {
        // A mount whose only "text" is inline script source is still empty.
        let html = "<body><div id=\"root\"><script>var x = 1; /* lots of code here */</script></div></body>";
        assert!(looks_like_js_shell(html, 0));
        assert!(looks_like_js_shell(html, 10));
    }

    // ---- reader URL construction + response parsing ----

    #[test]
    fn reader_url_appends_raw_target() {
        assert_eq!(
            reader_request_url(
                "https://r.jina.ai/",
                "https://todomvc.com/examples/react/dist/"
            ),
            "https://r.jina.ai/https://todomvc.com/examples/react/dist/"
        );
        // Missing trailing slash on the base is tolerated.
        assert_eq!(
            reader_request_url("https://r.jina.ai", "https://example.com/a?b=c#d"),
            "https://r.jina.ai/https://example.com/a?b=c#d"
        );
        assert_eq!(
            reader_request_url("  https://reader.example.org/  ", "http://x.test/"),
            "https://reader.example.org/http://x.test/"
        );
    }

    #[test]
    fn reader_response_parses_title_and_markdown() {
        let body = "Title: TodoMVC React\nURL Source: https://todomvc.com/examples/react/dist/\n\
                    Markdown Content:\n# TodoMVC React\n\nThis example demonstrates the React \
                    framework.\n\n- item one\n- item two\n";
        let (title, content) = parse_reader_response(body);
        assert_eq!(title, "TodoMVC React");
        assert!(content.starts_with("# TodoMVC React"), "{content}");
        assert!(content.contains("- item one"));
        assert!(!content.contains("Title:"), "{content}");
        assert!(!content.contains("URL Source:"), "{content}");
        assert!(!content.contains("Markdown Content:"), "{content}");
    }

    #[test]
    fn reader_response_without_marker_uses_whole_body() {
        let body = "# Just markdown\n\nNo header block here.";
        let (title, content) = parse_reader_response(body);
        assert_eq!(title, "");
        assert_eq!(content, body);
        // A leading Title line is still lifted, content stays the whole body.
        let body = "Title: T\n\nbody text";
        let (title, content) = parse_reader_response(body);
        assert_eq!(title, "T");
        assert_eq!(content, "Title: T\n\nbody text");
        // Marker at the very start.
        let (title, content) = parse_reader_response("Markdown Content:\nhello");
        assert_eq!(title, "");
        assert_eq!(content, "hello");
        assert_eq!(parse_reader_response(""), (String::new(), String::new()));
    }

    #[test]
    fn reader_text_normalization_is_light() {
        assert_eq!(normalize_reader_text("a  \r\nb\t\r\nc\n\n"), "a\nb\nc");
        // Markdown structure (single blank line between paragraphs) survives.
        assert_eq!(normalize_reader_text("# H\n\npara\n"), "# H\n\npara");
        // 3+ blank lines collapse to two.
        assert_eq!(normalize_reader_text("a\n\n\n\n\nb"), "a\n\n\nb");
        assert_eq!(normalize_reader_text(""), "");
    }

    // ---- reader key resolution ----

    const READER_ENV_KEYS: &[&str] = &[
        "KEYAI_TEST_READER_KEY",
        "KEYAI_READER_API_KEY",
        "JINA_API_KEY",
    ];

    #[test]
    fn reader_key_absent_yields_none() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(READER_ENV_KEYS);
        let cfg = WebFetchConfig::default();
        let store = InMemoryStore::new();
        assert_eq!(resolve_reader_key(&cfg, &store).unwrap(), None);
    }

    #[test]
    fn reader_key_precedence_env_then_keyring() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(READER_ENV_KEYS);
        let mut cfg = WebFetchConfig {
            reader_api_key_env: Some("KEYAI_TEST_READER_KEY".to_string()),
            ..WebFetchConfig::default()
        };
        let store = InMemoryStore::new();
        store.set(READER_KEY_ACCOUNT, "from-keyring").unwrap();
        // Keyring only.
        assert_eq!(
            resolve_reader_key(&cfg, &store).unwrap().as_deref(),
            Some("from-keyring")
        );
        // JINA_API_KEY beats keyring.
        std::env::set_var("JINA_API_KEY", "from-jina");
        assert_eq!(
            resolve_reader_key(&cfg, &store).unwrap().as_deref(),
            Some("from-jina")
        );
        // KEYAI_READER_API_KEY beats JINA_API_KEY.
        std::env::set_var("KEYAI_READER_API_KEY", "from-keyai");
        assert_eq!(
            resolve_reader_key(&cfg, &store).unwrap().as_deref(),
            Some("from-keyai")
        );
        // The configured var beats both.
        std::env::set_var("KEYAI_TEST_READER_KEY", "from-custom");
        assert_eq!(
            resolve_reader_key(&cfg, &store).unwrap().as_deref(),
            Some("from-custom")
        );
        // Empty env values are treated as unset.
        std::env::set_var("KEYAI_TEST_READER_KEY", "   ");
        assert_eq!(
            resolve_reader_key(&cfg, &store).unwrap().as_deref(),
            Some("from-keyai")
        );
        cfg.reader_api_key_env = None;
        std::env::remove_var("KEYAI_READER_API_KEY");
        std::env::remove_var("JINA_API_KEY");
        assert_eq!(
            resolve_reader_key(&cfg, &store).unwrap().as_deref(),
            Some("from-keyring")
        );
    }

    #[test]
    fn unknown_renderer_is_a_clear_error_without_network() {
        let mut config = Config::default();
        config.tools.web_fetch.renderer = "bogus".to_string();
        let ctx = ToolContext::new(config, Arc::new(InMemoryStore::new())).unwrap();
        let url = Url::parse("https://example.com/").unwrap();
        let err = fetch_validated(&url, &[], &ctx, 12_000).unwrap_err();
        assert!(err.to_string().contains("renderer"), "{err}");
        assert!(err.to_string().contains("bogus"), "{err}");
    }
}
