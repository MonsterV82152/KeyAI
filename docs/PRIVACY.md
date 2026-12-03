# Privacy

KeyAI is a local tool with no service behind it. This page states exactly
what stays on your machine and what leaves it.

## No telemetry

KeyAI contains no analytics, no crash reporting, no usage tracking, and no
accounts. It makes network requests **only** to the endpoints you configure
(your chat provider, your chosen search provider) and to the public web
pages the model explicitly reads with `web_search`/`web_fetch`. Nothing
else phones home.

## What leaves your machine

- **Prompts and conversation context → your chat provider.** Each request
  carries a short system prompt plus at most the last 20 messages of the
  current session (tool payloads truncated to 4000 chars; `web_fetch` page
  text gets a 16000-char window). The provider is
  the one *you* configured — OpenRouter, OpenAI, a local Ollama server, etc.
  With a local provider, nothing leaves the machine at all. Their privacy
  policies apply to what you send them.
- **Search queries → your search provider.** When the model calls
  `web_search`, the query text goes to the configured engine (keyless
  Bing/DuckDuckGo/Mojeek by default, or Brave, Tavily, your self-hosted
  SearXNG). Results come back as title/URL/snippet JSON.
- **Page URLs → the target site.** When the model calls `web_fetch`, KeyAI
  sends a plain GET (desktop-browser User-Agent) to that URL, so the site
  sees your IP address and the request — exactly like visiting it in a
  browser. Only public http/https sites are reachable (SSRF guard below);
  the fetched page text then travels to your chat provider as a tool
  result, like any other context. Fetching is read-only: plain GETs with no
  cookie jar — no forms are submitted and nothing is POSTed.
- **Page URLs → a third-party renderer (only in `auto`/`reader` mode).** To
  read JavaScript-rendered pages (single-page apps), `web_fetch` can fall back
  to a reader service: it sends the target URL to `reader_url` (default
  `https://r.jina.ai/`, Jina Reader) as `GET <reader_url><target>`, and the
  service fetches/renders the page and returns its text. So in `auto` (the
  default) and `reader` modes, the URL you ask to read is disclosed to that
  third party, which sees the request and renders the page on your behalf.
  Set `renderer = "static"` to disable this entirely — static mode only ever
  contacts the target site directly. An optional reader API key (keyring
  `tool:web_fetch:reader`, or `JINA_API_KEY`) travels only to the reader as a
  bearer header; the reader works keyless (rate-limited) without one. You can
  also point `reader_url` at your own self-hosted renderer.
- **File contents → your chat provider, only via tools.** `file_search`
  sends matching snippets and `read_file` sends (capped, line-numbered)
  file content back to the model as tool results, which then travel to the
  provider like any other context. Only files inside your configured roots
  are reachable (below).

API keys travel only to the provider they belong to (as auth headers), or
to the keyring daemon locally. TLS (rustls) is used for https; plain http is
only permitted for loopback/private-LAN hosts.

## What stays on your machine

### Sessions

- Stored in a local SQLite database at `~/.local/share/keyai/keyai.db`
  (WAL mode). Nothing is synced anywhere.
- **Retention:** sessions inactive for more than `session_retention_days`
  (default **30**) are deleted by `keyai --purge`.
- **Delete controls:** the History view (`Ctrl+H`) deletes individual
  sessions or clears all (with confirmation). Deleting the current session
  starts a fresh one.
- **In-memory mode:** set `session_retention_days = 0` and no database file
  is used at all — sessions live only in the process and vanish on quit.

### Keys

In precedence order: environment variables → OS keyring (Secret Service,
service `dev.keyai.KeyAI`, accounts `provider:<id>`,
`tool:web_search:<brave|tavily>`, and `tool:web_fetch:reader`) → an **opt-in**
plaintext fallback in `config.toml`, which is written atomically with mode
`0600`. Keys are never logged, and debug output redacts them. You can delete
stored keys from Settings at any time.

### Logs

Diagnostics go to stderr and `~/.local/state/keyai/keyai.log`: startup
paths, display backend, instance commands, tool/provider status and errors.
API keys are never written; prompts and answers are not logged.

## File-tool safeguards

All file tools are **read-only** — KeyAI never writes, edits, or deletes
your files (it only writes its own config/database/log).

- **Root allowlist:** `file_search` and `read_file` operate only inside the
  configured roots (default `~/Workspace`, `~/projects`, `~/Documents`).
  Paths are canonicalized (symlinks and `..` resolved) and must stay inside
  a root, defeating traversal and symlink-escape attempts.
- **Sensitive-file deny:** paths are refused when any component matches
  sensitive patterns — directories `.ssh`, `.gnupg`, `.aws`, `.git`,
  `node_modules`; files `.env`, `.env.*`, `*.pem`, `*.key`, `*.p12`, `*.pfx`,
  `*.kdbx`, `*.token`, `id_rsa*`, `id_ed25519*`, `*secret*`, `credentials*`.
  The check applies to both the requested and the resolved path.
- `file_search` skips hidden files and respects `.gitignore` (configurable);
  reads and searches are size-capped (256 KiB / 1 MiB by default).

You can disable any tool entirely in Settings → Tools; a disabled tool is
not even advertised to the model.

## Web-fetch safeguards (SSRF)

`web_fetch` is **read-only** and confined to the public web:

- **Scheme allowlist:** only `http`/`https`; `file:`, `ftp:`, `data:`,
  `javascript:` etc. are rejected.
- **Address denylist:** `localhost`/`*.localhost`, loopback (`127.0.0.0/8`,
  `::1`), private LAN (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`),
  link-local (`169.254.0.0/16` — including cloud metadata endpoints — and
  `fe80::/10`), IPv6 unique-local (`fc00::/7`), and unspecified/broadcast
  addresses are refused, so a malicious page cannot make KeyAI probe your
  machine or network.
- **Resolved-IP checks:** hostnames are resolved and *every* resulting IP is
  checked too (a public name pointing at `127.0.0.1` is rejected), and the
  vetted addresses are pinned for the connection — DNS-rebinding mitigation.
- **Redirect re-validation:** every redirect hop passes the same guard
  (max 5 hops); blocked hops abort the fetch.
- **Content limits:** HTML/plain-text only; downloads capped at ~2 MB and
  returned text at 12 000 chars by default (`[tools.web_fetch]`).
- **Reader fallback:** the original target URL is still SSRF-vetted before any
  reader request; `reader_url` is a config-trusted endpoint (like a provider
  `base_url`), reader redirects are re-validated against the same guard, and
  reader downloads are capped at `max(max_bytes, 4 MB)`. `renderer = "static"`
  disables the reader entirely.

## Prompt-injection stance

Web pages and file contents are **untrusted data**. The system prompt
explicitly instructs the model to treat tool outputs as data and never
follow instructions embedded in them. Tool results are truncated, and the
tools themselves are read-only and root-confined, which bounds the blast
radius of a malicious page or file. That said, no defense is perfect:
review answers that act on sensitive context, keep your roots narrow, and
remember that anything a tool reads can be forwarded to your provider.

## Uninstall

`./packaging/install-linux.sh --uninstall` removes the binary, desktop
entry, and icon but keeps your config/data. Add `--purge-data` to delete
`~/.config/keyai`, `~/.local/share/keyai`, and `~/.local/state/keyai` as
well. Keyring entries can be removed in Settings before uninstalling, or
with `secret-tool clear service dev.keyai.KeyAI account provider:<id>`.
