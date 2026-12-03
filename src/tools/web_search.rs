//! `web_search` tool: keyless by default via an `auto` fallback chain
//! (Bing → DuckDuckGo → Mojeek), with selectable single engines and keyed
//! adapters for Brave, Tavily, and self-hosted SearXNG.
//!
//! Keyless HTML engines are bot-challenge-prone on some networks (DuckDuckGo
//! Lite answers HTTP 202 here; Mojeek captchas), so `auto` tries Bing first
//! (reliable keyless HTTP 200) and falls back. For heavy use a keyed provider
//! (brave/tavily) is recommended.
//!
//! Every HTML parser is a pure function ([`parse_bing`], [`parse_ddg_lite`],
//! [`parse_mojeek`]) unit tested against fixtures without network access, and
//! the fallback chain ([`auto_chain`]) is tested with injected engine results.

use std::sync::atomic::Ordering;

use base64::Engine;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use url::Url;

use super::{collapse_whitespace, required_str, Tool, ToolContext, ToolOutput};
use crate::error::{KeyAiError, Result};

/// Browser-ish UA: DDG Lite serves bots a challenge page otherwise.
const BROWSER_UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

pub struct WebSearchTool;

/// One sanitized search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

impl Tool for WebSearchTool {
    fn name(&self) -> &'static str {
        "web_search"
    }

    fn description(&self) -> &'static str {
        "Search the web for current information. Returns a JSON array of {title, url, snippet}; \
         snippets are short previews, not page content — use web_fetch on the most relevant URLs \
         to read the full text for detailed answers. Optional `site` restricts results to one \
         domain; you can also use site: and recency words (e.g. '2026', 'latest') directly in the \
         query. Cite the source URLs in your answer."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query; may include site: and recency words"},
                "count": {"type": "integer", "minimum": 1, "description": "Max results to return (capped by config)"},
                "site": {"type": "string", "description": "Optional domain filter, e.g. 'rust-lang.org' or 'blog.rust-lang.org'; appends site:<domain> to the query"}
            },
            "required": ["query"]
        })
    }

    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let mut query = required_str(&args, "query")?.to_string();
        if let Some(site) = args
            .get("site")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            query = apply_site_filter(&query, site)?;
        }
        let cfg = &ctx.config.tools.web_search;
        let max = cfg.max_results.max(1) as u64;
        let count = args
            .get("count")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .unwrap_or(max)
            .min(max);
        if ctx.cancel.load(Ordering::SeqCst) {
            return Err(KeyAiError::Tool("web_search cancelled".to_string()));
        }
        let provider = cfg.provider.to_ascii_lowercase();
        let hits = match provider.as_str() {
            "auto" => auto(ctx, &query, count)?,
            other => dispatch_engine(other, ctx, &query, count)?,
        };
        if hits.is_empty() {
            return Err(KeyAiError::Tool(format!(
                "web_search ({provider}) returned no results; if this persists, configure a keyed \
                 provider (brave/tavily/searxng) under [tools.web_search]"
            )));
        }
        let content = serde_json::to_string(&hits)
            .map_err(|e| KeyAiError::Tool(format!("could not serialize results: {e}")))?;
        Ok(ToolOutput {
            display: format!("{} results", hits.len()),
            content,
        })
    }
}

/// Append an engine-agnostic `site:<domain>` filter to the query. The domain
/// must be a bare hostname (letters/digits/dots/hyphens) so it cannot inject
/// extra operators or break the query string.
fn apply_site_filter(query: &str, site: &str) -> Result<String> {
    let site = site.trim().trim_start_matches("site:").trim();
    if site.is_empty()
        || !site
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err(KeyAiError::Tool(format!(
            "web_search: invalid site filter '{site}' (expected a bare domain like example.com)"
        )));
    }
    Ok(format!("{query} site:{site}"))
}

/// Keyless engines tried by `auto`, in order. Bing is first because it serves
/// real results keyless from networks where DDG/Mojeek bot-challenge.
const AUTO_ENGINES: &[&str] = &["bing", "duckduckgo", "mojeek"];

/// Route a single engine id to its adapter. Unknown ids are a friendly error.
fn dispatch_engine(
    engine: &str,
    ctx: &ToolContext,
    query: &str,
    count: u64,
) -> Result<Vec<SearchHit>> {
    match engine {
        "duckduckgo" => duckduckgo(ctx, query, count),
        "bing" => bing(ctx, query, count),
        "mojeek" => mojeek(ctx, query, count),
        "brave" => brave(ctx, query, count),
        "tavily" => tavily(ctx, query, count),
        "searxng" => searxng(ctx, query, count),
        other => Err(KeyAiError::Tool(format!(
            "unknown web_search provider '{other}' (use auto, bing, duckduckgo, mojeek, brave, \
             tavily, or searxng)"
        ))),
    }
}

/// `auto`: try each keyless engine in order, returning the first that yields
/// results; error only when all fail (suggesting a keyed provider).
fn auto(ctx: &ToolContext, query: &str, count: u64) -> Result<Vec<SearchHit>> {
    auto_chain(|engine| dispatch_engine(engine, ctx, query, count))
}

/// Pure fallback chain (injectable engine fetcher so it is unit tested without
/// network). The first engine returning non-empty hits wins; empty results and
/// errors both fall through to the next engine.
fn auto_chain(
    mut try_engine: impl FnMut(&str) -> Result<Vec<SearchHit>>,
) -> Result<Vec<SearchHit>> {
    let mut failures = Vec::new();
    for engine in AUTO_ENGINES {
        match try_engine(engine) {
            Ok(hits) if !hits.is_empty() => return Ok(hits),
            Ok(_) => failures.push(format!("{engine}: no results")),
            Err(e) => failures.push(format!("{engine}: {e}")),
        }
    }
    Err(KeyAiError::Tool(format!(
        "web_search (auto): all keyless engines failed [{}]; configure a keyed provider \
         (brave/tavily) under [tools.web_search] for reliable search",
        failures.join("; ")
    )))
}

/// GET Bing web search and parse the `b_algo` result blocks.
fn bing(ctx: &ToolContext, query: &str, count: u64) -> Result<Vec<SearchHit>> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let url = format!("https://www.bing.com/search?q={encoded}&count={count}");
    let response = ctx
        .http
        .get(&url)
        .header("User-Agent", BROWSER_UA)
        .send()
        .map_err(|e| KeyAiError::Tool(format!("web_search (bing) request failed: {e}")))?;
    let status = response.status();
    let html = response.text().unwrap_or_default();
    // A real result page is HTTP 200 with b_algo blocks; anything else is a
    // challenge/consent page and unusable.
    if status.as_u16() != 200 || !html.contains("b_algo") {
        return Err(KeyAiError::Tool(format!(
            "web_search (bing): HTTP {status} or no result markup (likely a bot challenge); \
             configure a keyed provider (brave/tavily) under [tools.web_search]"
        )));
    }
    Ok(parse_bing(&html, count as usize))
}

/// Snippet cap (chars). Bing captions carry the full description even when
/// CSS (`b_lineclamp`) clamps it visually; keep snippets informative but
/// bounded — full page content is `web_fetch`'s job.
const SNIPPET_CHAR_CAP: usize = 400;

/// Parse Bing HTML. Each result is a `<li class="b_algo">` block with a
/// `<h2><a href="…">Title</a></h2>` and a snippet. Bing hrefs are redirect
/// wrappers carrying the real target in a base64url `u=a1…` query param;
/// [`resolve_bing_href`] decodes it. Tags/entities are stripped, whitespace
/// collapsed, and only public http/https targets survive.
///
/// Snippets prefer the **complete** `b_caption` text (all its paragraphs
/// joined), falling back to the `b_lineclamp` paragraph, then any paragraph
/// in the block; capped at [`SNIPPET_CHAR_CAP`] chars.
pub(crate) fn parse_bing(html: &str, limit: usize) -> Vec<SearchHit> {
    let block_re =
        Regex::new(r#"(?s)<li\b[^>]*class\s*=\s*["'][^"']*b_algo[^"']*["'][^>]*>(.*?)</li>"#)
            .expect("static regex");
    let h2_re = Regex::new(r"(?s)<h2\b[^>]*>\s*<a\b([^>]*)>(.*?)</a>").expect("static regex");
    let href_re = Regex::new(r#"href\s*=\s*["']([^"']+)["']"#).expect("static regex");
    let lineclamp_re =
        Regex::new(r#"(?s)<p\b[^>]*class\s*=\s*["'][^"']*b_lineclamp[^"']*["'][^>]*>(.*?)</p>"#)
            .expect("static regex");
    let caption_re =
        Regex::new(r#"(?s)<div\b[^>]*class\s*=\s*["'][^"']*b_caption[^"']*["'][^>]*>(.*?)</div>"#)
            .expect("static regex");
    let p_re = Regex::new(r"(?s)<p\b[^>]*>(.*?)</p>").expect("static regex");
    let tag_re = Regex::new(r"<[^>]*>").expect("static regex");
    let clean = |raw: &str| collapse_whitespace(&decode_entities(&tag_re.replace_all(raw, "")));

    block_re
        .captures_iter(html)
        .filter_map(|cap| {
            let block = &cap[1];
            let h2 = h2_re.captures(block)?;
            let title = clean(&h2[2]);
            let href = href_re.captures(&h2[1])?.get(1)?.as_str();
            let url = resolve_bing_href(href)?;
            let snippet = caption_re
                .captures(block)
                .map(|c| {
                    p_re.captures_iter(&c[1])
                        .map(|p| clean(&p[1]))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|s| !s.is_empty())
                .or_else(|| lineclamp_re.captures(block).map(|c| clean(&c[1])))
                .or_else(|| p_re.captures(block).map(|c| clean(&c[1])))
                .unwrap_or_default();
            Some(SearchHit {
                title,
                url,
                snippet: super::truncate_chars(&snippet, SNIPPET_CHAR_CAP),
            })
        })
        .take(limit)
        .collect()
}

/// Resolve a Bing result href to the real target URL. Prefers the base64url
/// `u=a1…` redirect param; otherwise keeps a direct http(s) URL and drops
/// bing.com wrappers. Sanitizes scheme/host.
fn resolve_bing_href(href: &str) -> Option<String> {
    let decoded = decode_entities(href);
    let parsed = Url::parse(&decoded).ok()?;
    if let Some((_, u)) = parsed.query_pairs().find(|(k, _)| k == "u") {
        if let Some(target) = decode_bing_u(&u) {
            if let Some(clean) = sanitize_url(&target) {
                return Some(clean);
            }
        }
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "bing.com" || host.ends_with(".bing.com") {
        return None; // redirect wrapper without a usable target
    }
    sanitize_url(&decoded)
}

/// Decode Bing's `u=a1<BASE64URL>` param: strip the `a1` prefix, re-pad to a
/// multiple of 4, base64url-decode, and interpret as UTF-8.
fn decode_bing_u(value: &str) -> Option<String> {
    let core = value.strip_prefix("a1")?.trim_end_matches('=');
    let mut padded = core.to_string();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::URL_SAFE
        .decode(padded.as_bytes())
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// GET Mojeek and parse results. Captcha-prone, so `auto` treats it as a last
/// resort; a non-200 or captcha page is an error.
fn mojeek(ctx: &ToolContext, query: &str, count: u64) -> Result<Vec<SearchHit>> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let url = format!("https://www.mojeek.com/search?q={encoded}");
    let response = ctx
        .http
        .get(&url)
        .header("User-Agent", BROWSER_UA)
        .send()
        .map_err(|e| KeyAiError::Tool(format!("web_search (mojeek) request failed: {e}")))?;
    let status = response.status();
    let html = response.text().unwrap_or_default();
    if status.as_u16() != 200 || html.to_ascii_lowercase().contains("captcha") {
        return Err(KeyAiError::Tool(format!(
            "web_search (mojeek): HTTP {status} or captcha (bot challenge); configure a keyed \
             provider (brave/tavily) under [tools.web_search]"
        )));
    }
    Ok(parse_mojeek(&html, count as usize))
}

/// Parse Mojeek HTML: results are `<a class="title" href="…">Title</a>` paired
/// in document order with `<p class="s">snippet</p>`. Links are direct URLs.
pub(crate) fn parse_mojeek(html: &str, limit: usize) -> Vec<SearchHit> {
    let link_re = Regex::new(r"(?s)<a\b([^>]*)>(.*?)</a>").expect("static regex");
    let class_re = Regex::new(r#"class\s*=\s*["']([^"']*)["']"#).expect("static regex");
    let href_re = Regex::new(r#"href\s*=\s*["']([^"']+)["']"#).expect("static regex");
    let snippet_re =
        Regex::new(r#"(?s)<p\b[^>]*class\s*=\s*["']s["'][^>]*>(.*?)</p>"#).expect("static regex");
    let tag_re = Regex::new(r"<[^>]*>").expect("static regex");
    let clean = |raw: &str| collapse_whitespace(&decode_entities(&tag_re.replace_all(raw, "")));

    let links: Vec<(String, String)> = link_re
        .captures_iter(html)
        .filter(|cap| {
            class_re
                .captures(&cap[1])
                .is_some_and(|c| c[1].split_whitespace().any(|w| w == "title"))
        })
        .filter_map(|cap| {
            let href = href_re.captures(&cap[1])?.get(1)?.as_str();
            Some((href.to_string(), clean(&cap[2])))
        })
        .collect();
    let snippets: Vec<String> = snippet_re
        .captures_iter(html)
        .map(|cap| clean(&cap[1]))
        .collect();

    links
        .into_iter()
        .zip(snippets)
        .filter_map(|((href, title), snippet)| {
            let url = sanitize_url(&decode_entities(&href))?;
            Some(SearchHit {
                title,
                url,
                snippet,
            })
        })
        .take(limit)
        .collect()
}

/// GET DuckDuckGo Lite and parse the result table.
fn duckduckgo(ctx: &ToolContext, query: &str, count: u64) -> Result<Vec<SearchHit>> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let url = format!("https://lite.duckduckgo.com/lite/?q={encoded}");
    let response = ctx
        .http
        .get(&url)
        .header("User-Agent", BROWSER_UA)
        .send()
        .map_err(|e| {
            KeyAiError::Tool(format!(
                "web_search (duckduckgo) request failed: {e}; consider a keyed provider \
                 (brave/tavily/searxng) under [tools.web_search]"
            ))
        })?;
    let status = response.status();
    let html = response.text().unwrap_or_default();
    // DDG answers bot challenges with HTTP 202 (and sometimes a 200 anomaly
    // page); only a real 200 result page is usable.
    if status.as_u16() != 200 || html.contains("anomaly-modal") {
        return Err(KeyAiError::Tool(format!(
            "web_search (duckduckgo): HTTP {status} (likely a bot challenge from this network); \
             configure a keyed provider (brave/tavily/searxng) under [tools.web_search]"
        )));
    }
    Ok(parse_ddg_lite(&html, count as usize))
}

/// Parse DDG Lite HTML. Links look like
/// `<a ... href="//duckduckgo.com/l/?uddg=<PERCENT_ENCODED_URL>&rut=..." class='result-link'>Title</a>`
/// (single or double quotes) and snippets like
/// `<td class='result-snippet'>...text...</td>`. The `uddg` parameter is
/// decoded to the real URL; tags/entities are stripped and whitespace
/// collapsed; only public http/https URLs survive.
pub(crate) fn parse_ddg_lite(html: &str, limit: usize) -> Vec<SearchHit> {
    let link_re = Regex::new(r"(?s)<a\b([^>]*)>(.*?)</a>").expect("static regex");
    let href_re = Regex::new(r#"href\s*=\s*["']([^"']+)["']"#).expect("static regex");
    let snippet_re =
        Regex::new(r#"(?s)<td\b[^>]*class\s*=\s*["']result-snippet["'][^>]*>(.*?)</td>"#)
            .expect("static regex");
    let tag_re = Regex::new(r"<[^>]*>").expect("static regex");

    let clean = |raw: &str| collapse_whitespace(&decode_entities(&tag_re.replace_all(raw, "")));

    let links: Vec<(String, String)> = link_re
        .captures_iter(html)
        .filter(|cap| cap[1].contains("result-link"))
        .filter_map(|cap| {
            let href = href_re.captures(&cap[1])?.get(1)?.as_str();
            Some((href.to_string(), clean(&cap[2])))
        })
        .collect();
    let snippets: Vec<String> = snippet_re
        .captures_iter(html)
        .map(|cap| clean(&cap[1]))
        .collect();

    // Pair in document order first, then sanitize, so dropping a bad URL
    // never shifts snippets onto the wrong result.
    links
        .into_iter()
        .zip(snippets)
        .filter_map(|((href, title), snippet)| {
            let url = resolve_ddg_href(&href)?;
            Some(SearchHit {
                title,
                url,
                snippet,
            })
        })
        .take(limit)
        .collect()
}

/// Decode a DDG redirect href to the real target URL, sanitizing the scheme
/// and host. Returns `None` for non-http(s), loopback, or unparseable URLs.
fn resolve_ddg_href(href: &str) -> Option<String> {
    let absolute = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href.to_string()
    };
    let parsed = Url::parse(&absolute).ok()?;
    let target = if parsed
        .host_str()
        .is_some_and(|h| h.ends_with("duckduckgo.com"))
        && parsed.path() == "/l/"
    {
        parsed
            .query_pairs()
            .find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned())?
    } else {
        absolute
    };
    sanitize_url(&target)
}

/// Only public http/https URLs are allowed: no file:, javascript:, localhost,
/// or loopback hosts.
fn sanitize_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host == "[::1]"
        || host.starts_with("127.")
    {
        return None;
    }
    Some(url.to_string())
}

/// Decode the handful of entities DDG emits (order matters: `&amp;` last).
fn decode_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// Fetch the API key for a keyed adapter from the secret store.
fn adapter_key(ctx: &ToolContext, provider: &str) -> Result<String> {
    let account = format!("tool:web_search:{provider}");
    ctx.secrets
        .get(&account)?
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(|| {
            KeyAiError::Tool(format!(
                "web_search ({provider}) needs an API key; store it in the keyring under \
                 account '{account}'"
            ))
        })
}

/// Map a JSON results array (`title`, `url`, and a snippet field) into hits.
fn hits_from_array(arr: Option<&Value>, snippet_key: &str, limit: u64) -> Vec<SearchHit> {
    arr.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let url = sanitize_url(item.get("url")?.as_str()?)?;
                    Some(SearchHit {
                        title: item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        url,
                        snippet: item
                            .get(snippet_key)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .take(limit as usize)
                .collect()
        })
        .unwrap_or_default()
}

/// Shared non-2xx / network error reporting for keyed adapters.
fn adapter_http_error(provider: &str, status: u16, body: &str) -> KeyAiError {
    KeyAiError::Tool(format!(
        "web_search ({provider}): HTTP {status} — {}",
        super::truncate_chars(body.trim(), 200)
    ))
}

fn brave(ctx: &ToolContext, query: &str, count: u64) -> Result<Vec<SearchHit>> {
    let key = adapter_key(ctx, "brave")?;
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let url = format!("https://api.search.brave.com/res/v1/web/search?q={encoded}&count={count}");
    let response = ctx
        .http
        .get(&url)
        .header("X-Subscription-Token", key)
        .header("Accept", "application/json")
        .send()
        .map_err(|e| KeyAiError::Tool(format!("web_search (brave) request failed: {e}")))?;
    let status = response.status();
    let body = response.text().unwrap_or_default();
    if !status.is_success() {
        return Err(adapter_http_error("brave", status.as_u16(), &body));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|e| KeyAiError::Tool(format!("web_search (brave): invalid JSON: {e}")))?;
    Ok(hits_from_array(
        parsed.get("web").and_then(|w| w.get("results")),
        "description",
        count,
    ))
}

fn tavily(ctx: &ToolContext, query: &str, count: u64) -> Result<Vec<SearchHit>> {
    let key = adapter_key(ctx, "tavily")?;
    let response = ctx
        .http
        .post("https://api.tavily.com/search")
        .json(&json!({"api_key": key, "query": query, "max_results": count}))
        .send()
        .map_err(|e| KeyAiError::Tool(format!("web_search (tavily) request failed: {e}")))?;
    let status = response.status();
    let body = response.text().unwrap_or_default();
    if !status.is_success() {
        return Err(adapter_http_error("tavily", status.as_u16(), &body));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|e| KeyAiError::Tool(format!("web_search (tavily): invalid JSON: {e}")))?;
    Ok(hits_from_array(parsed.get("results"), "content", count))
}

fn searxng(ctx: &ToolContext, query: &str, count: u64) -> Result<Vec<SearchHit>> {
    let base = ctx
        .config
        .tools
        .web_search
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            KeyAiError::Tool(
                "web_search (searxng) requires tools.web_search.base_url (your instance URL)"
                    .to_string(),
            )
        })?;
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let url = format!(
        "{}/search?q={encoded}&format=json",
        base.trim_end_matches('/')
    );
    let response = ctx
        .http
        .get(&url)
        .header("Accept", "application/json")
        .send()
        .map_err(|e| KeyAiError::Tool(format!("web_search (searxng) request failed: {e}")))?;
    let status = response.status();
    let body = response.text().unwrap_or_default();
    if !status.is_success() {
        return Err(adapter_http_error("searxng", status.as_u16(), &body));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|e| KeyAiError::Tool(format!("web_search (searxng): invalid JSON: {e}")))?;
    Ok(hits_from_array(parsed.get("results"), "content", count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::secret::InMemoryStore;
    use std::sync::Arc;

    /// Fixture matching DDG Lite markup: single-quoted attributes, a
    /// uddg-percent-encoded target, HTML/entities in the snippet, plus a
    /// double-quoted variant and a localhost result that must be dropped.
    const FIXTURE: &str = r#"
<html><body>
<table>
<tr><td>
<a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F&rut=abc123" class='result-link'>Rust Programming Language</a>
</td></tr>
<tr><td class='result-snippet'>A language empowering everyone to build reliable &amp; efficient software. <b>Fast</b> &nbsp; and safe.</td></tr>
<tr><td>
<a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fbook%2F&rut=def456" class="result-link">The Rust Book</a>
</td></tr>
<tr><td class="result-snippet">The Rust Programming   Language
book.</td></tr>
<tr><td>
<a rel="nofollow" href="//duckduckgo.com/l/?uddg=http%3A%2F%2Flocalhost%3A8080%2Fadmin&rut=xxx" class='result-link'>Local admin</a>
</td></tr>
<tr><td class='result-snippet'>should be dropped</td></tr>
<tr><td><a href="https://example.com/direct" class='result-link'>Direct &lt;link&gt;</a></td></tr>
<tr><td class='result-snippet'>direct snippet</td></tr>
</table>
</body></html>
"#;

    #[test]
    fn ddg_parser_decodes_uddg_and_cleans_markup() {
        let hits = parse_ddg_lite(FIXTURE, 10);
        assert_eq!(hits.len(), 3, "localhost result must be dropped: {hits:?}");
        assert_eq!(hits[0].title, "Rust Programming Language");
        assert_eq!(hits[0].url, "https://www.rust-lang.org/");
        assert_eq!(
            hits[0].snippet,
            "A language empowering everyone to build reliable & efficient software. Fast and safe."
        );
        assert_eq!(hits[1].title, "The Rust Book");
        assert_eq!(hits[1].url, "https://doc.rust-lang.org/book/");
        assert_eq!(hits[1].snippet, "The Rust Programming Language book.");
        assert_eq!(hits[2].title, "Direct <link>");
        assert_eq!(hits[2].url, "https://example.com/direct");
    }

    #[test]
    fn ddg_parser_respects_limit_and_empty_html() {
        assert_eq!(parse_ddg_lite(FIXTURE, 1).len(), 1);
        assert!(parse_ddg_lite("", 5).is_empty());
        assert!(parse_ddg_lite("<html>no results here</html>", 5).is_empty());
    }

    #[test]
    fn url_sanitization_rejects_dangerous_targets() {
        assert!(sanitize_url("file:///etc/passwd").is_none());
        assert!(sanitize_url("javascript:alert(1)").is_none());
        assert!(sanitize_url("http://localhost/x").is_none());
        assert!(sanitize_url("http://127.0.0.1/x").is_none());
        assert!(sanitize_url("http://foo.localhost/x").is_none());
        assert!(sanitize_url("not a url").is_none());
        assert_eq!(
            sanitize_url("https://example.com/a").as_deref(),
            Some("https://example.com/a")
        );
        // uddg pointing at a non-http scheme is dropped.
        assert!(
            resolve_ddg_href("//duckduckgo.com/l/?uddg=file%3A%2F%2F%2Fetc%2Fpasswd").is_none()
        );
    }

    #[test]
    fn missing_query_is_rejected_without_network() {
        let ctx = ToolContext::new(Config::default(), Arc::new(InMemoryStore::new())).unwrap();
        let err = WebSearchTool.run(json!({}), &ctx).unwrap_err();
        assert!(err.to_string().contains("query"));
    }

    #[test]
    fn unknown_provider_is_rejected() {
        let mut config = Config::default();
        config.tools.web_search.provider = "altavista".into();
        let ctx = ToolContext::new(config, Arc::new(InMemoryStore::new())).unwrap();
        let err = WebSearchTool
            .run(json!({"query": "rust"}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("altavista"));
    }

    #[test]
    fn keyed_adapters_require_keys_before_any_network() {
        for provider in ["brave", "tavily"] {
            let mut config = Config::default();
            config.tools.web_search.provider = provider.into();
            let ctx = ToolContext::new(config, Arc::new(InMemoryStore::new())).unwrap();
            let err = WebSearchTool
                .run(json!({"query": "rust"}), &ctx)
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("tool:web_search:{provider}")),
                "{provider}: {err}"
            );
        }
        // searxng needs a base_url instead of a key.
        let mut config = Config::default();
        config.tools.web_search.provider = "searxng".into();
        let ctx = ToolContext::new(config, Arc::new(InMemoryStore::new())).unwrap();
        let err = WebSearchTool
            .run(json!({"query": "rust"}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("base_url"));
    }

    /// Fixture matching real Bing markup: `b_algo` blocks, an `&amp;`-encoded
    /// redirect href with a `u=a1<base64url>` target, a `b_lineclamp` snippet,
    /// a `b_caption` snippet, a direct href, a bing wrapper without `u`, and a
    /// `u` decoding to localhost (all but the first three must be dropped).
    const BING_FIXTURE: &str = r#"
<html><body><ol id="b_results">
<li class="b_algo"><h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=abc&amp;u=a1aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8&amp;ntb=1">Rust <strong>Programming</strong> Language</a></h2>
<div class="b_caption"><p class="b_lineclamp2 b_algoDesc">A language empowering everyone to build reliable &amp; efficient software. <b>Fast</b> &nbsp; and safe.</p></div></li>
<li class="b_algo"><h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=def&amp;u=a1aHR0cHM6Ly9kb2MucnVzdC1sYW5nLm9yZy9ib29rLz94PTEmeT0y&amp;ntb=1">The Rust Book</a></h2>
<div class="b_caption"><p>The Rust Programming   Language
book.</p></div></li>
<li class="b_algo"><h2><a href="https://example.org/direct">Direct &lt;link&gt;</a></h2>
<p class="b_lineclamp3">direct snippet</p></li>
<li class="b_algo"><h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=ghi&amp;ntb=1">Bing wrapper no target</a></h2>
<p class="b_lineclamp2">should be dropped</p></li>
<li class="b_algo"><h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=jkl&amp;u=a1aHR0cDovL2xvY2FsaG9zdDo4MDgwL2FkbWlu&amp;ntb=1">Local admin</a></h2>
<p class="b_lineclamp2">should be dropped</p></li>
</ol></body></html>
"#;

    #[test]
    fn bing_parser_decodes_u_param_and_cleans_markup() {
        let hits = parse_bing(BING_FIXTURE, 10);
        assert_eq!(hits.len(), 3, "wrapper/localhost must be dropped: {hits:?}");
        assert_eq!(hits[0].title, "Rust Programming Language");
        assert_eq!(hits[0].url, "https://www.rust-lang.org/");
        assert_eq!(
            hits[0].snippet,
            "A language empowering everyone to build reliable & efficient software. Fast and safe."
        );
        assert_eq!(hits[1].title, "The Rust Book");
        // The decoded target keeps its query string (base64 hid the &).
        assert_eq!(hits[1].url, "https://doc.rust-lang.org/book/?x=1&y=2");
        assert_eq!(hits[1].snippet, "The Rust Programming Language book.");
        assert_eq!(hits[2].title, "Direct <link>");
        assert_eq!(hits[2].url, "https://example.org/direct");
        assert_eq!(hits[2].snippet, "direct snippet");
    }

    #[test]
    fn bing_parser_respects_limit_and_empty_html() {
        assert_eq!(parse_bing(BING_FIXTURE, 1).len(), 1);
        assert!(parse_bing("", 5).is_empty());
        assert!(parse_bing("<html>no results</html>", 5).is_empty());
    }

    #[test]
    fn bing_snippet_prefers_full_caption_and_combines_paragraphs() {
        // The lineclamp paragraph is a visual clamp; the caption carries the
        // full description, possibly split across several <p> elements.
        let html = r#"
<li class="b_algo"><h2><a href="https://example.org/a">A</a></h2>
<div class="b_caption"><p class="b_lineclamp2">Short clamped preview…</p>
<p>The full description continues here with much more detail about the page.</p>
<p>And a second caption paragraph.</p></div></li>"#;
        let hits = parse_bing(html, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].snippet,
            "Short clamped preview… The full description continues here with much more detail \
             about the page. And a second caption paragraph."
        );
    }

    #[test]
    fn bing_snippet_is_capped_at_400_chars() {
        let long = "word ".repeat(200); // 1000 chars
        let html = format!(
            r#"<li class="b_algo"><h2><a href="https://example.org/a">A</a></h2>
<div class="b_caption"><p>{long}</p></div></li>"#
        );
        let hits = parse_bing(&html, 5);
        assert_eq!(hits[0].snippet.chars().count(), SNIPPET_CHAR_CAP + 1);
        assert!(hits[0].snippet.ends_with('…'));
    }

    #[test]
    fn site_filter_appends_operator_and_validates_domain() {
        assert_eq!(
            apply_site_filter("rust release", "rust-lang.org").unwrap(),
            "rust release site:rust-lang.org"
        );
        // A leading site: is tolerated, surrounding whitespace trimmed.
        assert_eq!(
            apply_site_filter("rust", " site:blog.rust-lang.org ").unwrap(),
            "rust site:blog.rust-lang.org"
        );
        for bad in ["", "  ", "has space", "a/b", "x\"y", "a;b", "site:"] {
            assert!(apply_site_filter("q", bad).is_err(), "should reject: {bad}");
        }
    }

    #[test]
    fn search_schema_offers_site_and_description_points_to_web_fetch() {
        let schema = WebSearchTool.schema();
        assert_eq!(schema["properties"]["site"]["type"], "string");
        assert_eq!(schema["required"][0], "query");
        let desc = WebSearchTool.description();
        assert!(desc.contains("web_fetch"));
        assert!(desc.contains("site"));
    }

    #[test]
    fn bing_u_decode_handles_padding_and_prefix() {
        assert_eq!(
            decode_bing_u("a1aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8").as_deref(),
            Some("https://www.rust-lang.org/")
        );
        // Already-padded input is tolerated; missing prefix is rejected.
        assert_eq!(
            decode_bing_u("a1aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8=").as_deref(),
            Some("https://www.rust-lang.org/")
        );
        assert!(decode_bing_u("aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8").is_none());
        assert!(decode_bing_u("a1!!!not-base64!!!").is_none());
    }

    #[test]
    fn bing_href_amp_entities_and_wrapper_drop() {
        assert_eq!(
            resolve_bing_href(
                "https://www.bing.com/ck/a?!&amp;&amp;p=x&amp;u=a1aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8"
            )
            .as_deref(),
            Some("https://www.rust-lang.org/")
        );
        // A bing wrapper with no usable u param is dropped.
        assert!(resolve_bing_href("https://www.bing.com/ck/a?!&amp;&amp;p=x&amp;ntb=1").is_none());
        // A u decoding to a non-http scheme is dropped.
        assert!(
            resolve_bing_href("https://www.bing.com/ck/a?u=a1ZmlsZTovLy9ldGMvcGFzc3dk").is_none()
        );
    }

    #[test]
    fn mojeek_parser_pairs_titles_and_snippets() {
        let html = r#"
<ul class="results">
<li class="result"><a class="title" href="https://www.rust-lang.org/">Rust Language</a>
<p class="s">Reliable &amp; efficient software.</p></li>
<li class="result"><a class="title" href="http://localhost/x">Local</a>
<p class="s">dropped</p></li>
<li class="result"><a class="title" href="https://doc.rust-lang.org/book/">The Book</a>
<p class="s">Learn   Rust.</p></li>
</ul>"#;
        let hits = parse_mojeek(html, 10);
        assert_eq!(hits.len(), 2, "localhost dropped: {hits:?}");
        assert_eq!(hits[0].title, "Rust Language");
        assert_eq!(hits[0].url, "https://www.rust-lang.org/");
        assert_eq!(hits[0].snippet, "Reliable & efficient software.");
        assert_eq!(hits[1].url, "https://doc.rust-lang.org/book/");
        assert_eq!(hits[1].snippet, "Learn Rust.");
        assert!(parse_mojeek("", 5).is_empty());
    }

    #[test]
    fn default_provider_is_auto() {
        assert_eq!(Config::default().tools.web_search.provider, "auto");
    }

    #[test]
    fn auto_chain_picks_first_successful_engine() {
        let mut called = Vec::new();
        let hits = auto_chain(|engine| {
            called.push(engine.to_string());
            assert_eq!(engine, "bing", "must stop at the first success");
            Ok(vec![SearchHit {
                title: "B".into(),
                url: "https://b.example/".into(),
                snippet: "s".into(),
            }])
        })
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(called, vec!["bing"]);
    }

    #[test]
    fn auto_chain_falls_through_errors_and_empty_results() {
        let mut called = Vec::new();
        let hits = auto_chain(|engine| {
            called.push(engine.to_string());
            match engine {
                "bing" => Err(KeyAiError::Tool("challenge".into())),
                "duckduckgo" => Ok(vec![]), // empty falls through too
                "mojeek" => Ok(vec![SearchHit {
                    title: "M".into(),
                    url: "https://m.example/".into(),
                    snippet: "s".into(),
                }]),
                other => unreachable!("{other}"),
            }
        })
        .unwrap();
        assert_eq!(hits[0].url, "https://m.example/");
        assert_eq!(called, vec!["bing", "duckduckgo", "mojeek"]);
    }

    #[test]
    fn auto_chain_all_fail_suggests_keyed_provider() {
        let err = auto_chain(|_| Err(KeyAiError::Tool("down".into()))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("auto"), "{msg}");
        assert!(msg.contains("brave/tavily"), "{msg}");
        assert!(msg.contains("bing"), "{msg}");
    }
}
