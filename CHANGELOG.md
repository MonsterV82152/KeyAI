# Changelog

All notable changes to KeyAI are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[SemVer](https://semver.org/).

## [0.1.0] - Unreleased

Initial public release.

### Added

- **Popup GUI** (egui/eframe): borderless centered window, dark/light
  themes, streaming Markdown answers, stop button, tool status lines.
- **Warm hide/show**: hiding keeps the session alive; configurable warm
  window (default 10 min) then persists and quits. X11/XWayland backend.
- **Always-on-top popup**: `app.always_on_top` (default **true**, Settings →
  General) keeps the window above others via `WindowLevel::AlwaysOnTop`.
  Honored on the X11/XWayland backend (`_NET_WM_STATE_ABOVE`) and reasserted
  after startup and on every show, so the initial window map and hide/show
  cycles never drop it. Applies live — no relaunch needed.
- **Global hotkey**: `keyai --install-hotkey [BINDING]` /
  `--remove-hotkey` manage a dedicated GNOME custom-shortcut slot
  (default `Ctrl+Alt+Space`); other desktops get manual instructions.
- **BYOP onboarding**: 4-step wizard (Welcome → Provider → Tools → Done),
  13 provider presets (OpenRouter, OpenAI, Anthropic, Gemini, Groq,
  DeepSeek, Mistral, Together, Alibaba Token Plan, Alibaba Coding Plan,
  Ollama, LM Studio, custom), keyring storage with env-var and opt-in
  config fallbacks, model fetching and connection testing.
- **Streaming provider**: OpenAI-compatible chat completions over SSE with
  cancellation, one network/5xx retry, tool-less retry on tool-related 400,
  friendly auth errors, `GET /models` listing.
- **Agent loop**: **unbounded tool rounds** — the model keeps calling tools
  until it writes a final answer (the hard 6-round cutoff is gone; it used to
  end long research turns with an empty answer). A soft **wrap-up reminder**
  nudges it to conclude after `app.tool_round_reminder` tool rounds
  (default 6, re-injected every 4 rounds; request-only, never persisted), and
  an optional `app.max_tool_rounds` safety cap (default **0 = unlimited**)
  forces one final tools-disabled answer that is **guaranteed non-empty**
  (canned fallback if the model still returns nothing). **Full history
  retention** (no message-count window, tool payloads sent verbatim),
  sanitized tool exchanges, injection-aware system prompt, 3-attempt
  provider retries with adaptive token-budget bumps.
- **Large context**: per-provider `context_limit` (default **1 000 000
  tokens**, Settings → Providers) — match it to your model's window.
  Provider `usage.prompt_tokens` is captured from stream-end usage chunks
  (`ProviderEvent::Usage`) with a chars/4 estimate fallback.
- **Conversation compaction**: manual **`/compact [focus]`** (GUI prompt and
  headless `--ask`) and **autocompact at 80%** of the context limit
  (`app.autocompact`, `app.compact_threshold`). Older complete turns are
  summarized into a persisted `summary` row (keep-boundary in `tool_args`);
  requests carry the latest summary + a clean recent tail (≥2 turns, ~25%
  of the limit, tool groups never split). The full history stays in the
  database; the chat shows a collapsible compaction divider.
  Context-length-exceeded provider errors trigger one compact-and-retry.
- **Tools** (read-only, configurable): `web_search` (keyless
  Bing/DuckDuckGo/Mojeek chain; Brave/Tavily keyed; self-hosted SearXNG),
  `web_fetch` (scrapes a page into readable main text via `scraper`;
  SSRF-guarded: public http/https only, resolved-IP checks, redirect
  re-validation, byte/char caps), `file_search` (gitignore-aware
  literal/regex grep), `read_file` (line-numbered, ranges, byte caps);
  root allowlist + sensitive-path denial, symlink/traversal-safe.
- **Search relevance**: fuller Bing snippets (complete caption text,
  ~400-char cap), optional `site` domain filter on `web_search`, and a
  system prompt that directs the model to read authoritative pages with
  `web_fetch` and cite the URLs it actually read.
- **JavaScript-page support in `web_fetch`**: client-rendered SPAs no longer
  come back as empty shells. New `[tools.web_fetch] renderer` (`auto` default,
  `static`, `reader`): `auto` fetches statically first and, when the HTML looks
  like a JS app shell (empty `#root`/`#app` mount, enable-JavaScript
  `<noscript>`, or script-heavy with minimal text), falls back to a
  JavaScript-rendering reader (Jina Reader, `reader_url`, default
  `https://r.jina.ai/`) and keeps the richer result. Optional reader API key
  (keyring `tool:web_fetch:reader`, or `reader_api_key_env` /
  `KEYAI_READER_API_KEY` / `JINA_API_KEY`) lifts rate limits; keyless works.
  Output JSON gains a `renderer` field; the UI shows `via reader`. Configurable
  in Settings → Tools and onboarding. `static` mode never contacts the reader
  (privacy); see docs/PRIVACY.md.
- **Session history**: local SQLite (WAL), 30-day retention with
  `keyai --purge`, browse/resume/delete/clear-all in the app, in-memory
  mode with retention 0.
- **Settings**: Providers / Tools / General / About tabs; live
  reconfiguration without losing the conversation.
- **Single instance**: Unix-socket guard; second invocations forward
  `--toggle` / `--show` / `--quit` to the running popup.
- **Headless CLI**: `keyai --ask "…"` streams answers to stdout;
  `--continue` chains the most recent session (implied by `/compact`);
  `--set-key ID` stores a piped API key in the OS keyring (never echoed);
  `--provider`, `--config`, `--verbose`, `--purge`.
- **Packaging**: user-local installer (`packaging/install-linux.sh`,
  `--uninstall` / `--purge-data`), desktop entry, SVG icon, release
  workflow producing `keyai-<version>-x86_64-linux.tar.gz`.
- **Docs**: README plus provider, config, hotkey, architecture, and
  privacy guides.

<!-- Mirrors REPO_URL in src/app/settings.rs. -->
[0.1.0]: https://github.com/MonsterV82152/KeyAI/releases/tag/v0.1.0
