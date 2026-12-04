# Configuration reference

KeyAI reads a single TOML file. A missing file yields the built-in defaults
(OpenRouter preset, no key), so first run works with zero setup; the
onboarding wizard writes the file for you. Saves are atomic and the file is
restricted to mode `0600` on Unix (it may contain the opt-in plaintext key
fallback).

## Paths

| What | Default path | Override |
| --- | --- | --- |
| Config | `~/.config/keyai/config.toml` | `XDG_CONFIG_HOME`, or `keyai --config PATH` |
| Session database | `~/.local/share/keyai/keyai.db` | `XDG_DATA_HOME` |
| Log | `~/.local/state/keyai/keyai.log` | `XDG_STATE_HOME` |
| Instance socket | `$XDG_RUNTIME_DIR/keyai.sock` | fallback `/tmp/keyai-<uid>.sock` |

`--config PATH` changes where the app loads **and saves** the config; the
database/log/socket still follow the XDG data/state dirs.

## Full reference

Every field is optional in the file — omitted fields fall back to the
defaults shown. Unknown fields are ignored.

```toml
version = 1                    # schema version; must be 1
active_provider = "openrouter" # id used for new sessions; must exist below

[app]
warm_minutes = 10              # hidden minutes before the process persists & quits
                               # (0 = quit as soon as hidden; a running stream
                               # always keeps the process alive until it finishes)
session_retention_days = 30    # days to keep sessions; 0 = in-memory only
theme = "dark"                 # "dark" | "light"
native_decorations = false     # true = OS title bar instead of the borderless popup
always_on_top = true           # keep the popup above other windows (x11/XWayland)
backend = "x11"                # "x11" | "wayland" — see note below
window_width = 760.0           # pixels
window_height = 520.0          # pixels
autocompact = true             # compact automatically at the threshold below
compact_threshold = 0.8        # fraction of context_limit (0.0–1.0]; 0.8 = 80%
max_tool_rounds = 0            # tool-round safety ceiling per turn; 0 = unlimited
tool_round_reminder = 6        # tool rounds before the soft wrap-up reminder; 0 = off

[providers.openrouter]         # one table per provider; the key is its id
preset = "openrouter"          # preset id (see docs/PROVIDERS.md)
base_url = "https://openrouter.ai/api/v1"
model = "anthropic/claude-haiku-5.5"
temperature = 0.2              # 0.0–2.0 in the UI
max_tokens = 8192              # per response (reasoning models need headroom)
context_limit = 1000000        # model's TOTAL context window (tokens) — match
                               # your model; drives autocompact & keep-tail size
supports_tools = true          # false = never send tool schemas
api_key_env = "OPENROUTER_API_KEY"  # env var checked first (optional)
# api_key = "sk-..."           # insecure plaintext fallback; omit unless you
                               # explicitly opted in (file mode is 0600)

[tools.web_search]
enabled = true
provider = "auto"              # auto | bing | duckduckgo | mojeek | brave | tavily | searxng
max_results = 5                # cap per query (model may request fewer)
# base_url = "https://searx.example.org"  # only for self-hosted searxng

[tools.web_fetch]
enabled = true
max_bytes = 2000000            # ~2 MB download cap per fetch
max_chars = 12000              # default cap on returned page text (model may override per call)
timeout_secs = 15              # total request timeout, including redirects
renderer = "auto"              # auto | static | reader (see below)
reader_url = "https://r.jina.ai/"  # JavaScript-rendering reader base; target URL is appended
# reader_api_key_env = "JINA_API_KEY"  # optional env var holding a reader API key

[tools.file_search]
enabled = true
roots = ["~/Workspace", "~/projects", "~/Documents"]  # ~ expands; missing roots skipped
max_results = 12
max_file_bytes = 1048576       # 1 MiB; larger files are skipped
respect_gitignore = true       # also honors global gitignore & .git/info/exclude

[tools.read_file]
enabled = true
max_bytes = 262144             # 256 KiB cap per read
```

### `[app]` details

- **`warm_minutes`** — the warm-hide window. Hiding keeps the process,
  session, and transcript in memory; showing resumes them. Once hidden for
  this many minutes with no stream in flight, KeyAI persists and quits.
  Applies immediately when changed in Settings.
- **`session_retention_days`** — sessions whose `last_active_at` is older
  than this many days are deleted by `keyai --purge` (and can be deleted
  manually in the History view). **`0` means no persistence at all:** the
  app uses a private in-memory SQLite database, nothing touches disk, and
  `--purge` reports there is nothing to purge.
- **`theme`** — applies immediately.
- **`autocompact`** — when `true` (default), KeyAI checks prompt usage before
  every turn and compacts the conversation once usage reaches
  `compact_threshold` of the active provider's `context_limit`. Manual
  `/compact` (type it as the prompt, optionally `/compact <focus>`) works
  regardless of this flag. Compaction summarizes older complete turns into
  a persisted `summary` row and keeps a clean recent tail (at least the last
  two turns); the full history stays in the database and the chat UI.
- **`compact_threshold`** — fraction of `context_limit` that triggers
  autocompact, in `(0.0, 1.0]`; default `0.8` (80%). Also editable in
  Settings → General. A context-length-exceeded provider error triggers a
  one-time compact-and-retry regardless of the threshold.
- **`max_tool_rounds`** — runaway safety ceiling on tool-call rounds per
  turn. **`0` (default) means unlimited**: the agent keeps calling tools
  until the model writes a final answer (there is no hard cutoff). When a
  nonzero cap is reached, KeyAI forces ONE final provider call with tools
  disabled and an instruction to answer from the gathered information; if
  that still yields empty text after retries, a non-empty fallback message
  is used — the turn never ends with an empty answer. Both fields are
  editable in Settings → General.
- **`tool_round_reminder`** — completed tool rounds after which a soft
  wrap-up reminder is injected into provider requests ("you have already
  used N tool calls … stop calling tools and write your final answer now"),
  re-injected every 4 rounds thereafter (6, 10, 14, … by default). The
  reminder is **request-only guidance**: it is never persisted to storage
  or shown in the UI, and the model may still continue. `0` disables
  reminders. Default `6`.
- **`always_on_top`** — when `true` (default), the popup is created with
  `WindowLevel::AlwaysOnTop` and stays above other windows. The level is
  **reasserted right after startup and on every show**: X11 window managers
  can drop the above-state when it races the initial window map or across
  hide/show cycles. Honored on the default **X11/XWayland** backend
  (`_NET_WM_STATE_ABOVE`); native Wayland has no always-on-top protocol, so
  the flag is a no-op there. Applies immediately when changed in Settings →
  General — no relaunch needed.
- **`backend`** — `x11` (default) removes `WAYLAND_DISPLAY`/`WAYLAND_SOCKET`
  before creating the window, so on Wayland sessions KeyAI runs through
  **XWayland**. This is required for hide/show: winit 0.30 ignores
  `Visible(false/true)` on native Wayland. Choosing `wayland` keeps the
  native backend, but the popup then cannot be hidden — the hotkey toggle
  degrades to show-only. Backend, decorations, and window size apply on
  next launch.

### `[providers.<id>]` details

- The table key is the provider **id** used by `active_provider`,
  `--provider`, and the keyring account `provider:<id>`. Adding a second
  OpenRouter entry in the UI creates e.g. `openrouter-2`.
- `base_url` must be an absolute http(s) URL. Plain `http` is allowed only
  for loopback or private-LAN hosts (see [PROVIDERS.md](PROVIDERS.md)).
- Key resolution order: `api_key_env` → `KEYAI_<ID>_API_KEY` →
  `KEYAI_API_KEY` (active provider only) → keyring → `api_key`.
- `preset` is informational after creation (it drives UI defaults); unknown
  presets behave like `custom`.
- **`context_limit`** — the model's total context window in tokens (default
  `1000000`). KeyAI sends the full sanitized history and full tool results;
  this value sizes the autocompact trigger and the compaction keep-tail
  (~25% of the limit). **Set it to your model's real limit** (e.g. `128000`
  for a 128K model, `8192` for a small local model) — an inflated value
  delays compaction until the provider itself rejects the request (KeyAI
  then compacts and retries once). Must be greater than 0.

### `[tools.*]` details

- Disabling a tool removes it from the model's tool schemas entirely.
- `file_search.roots` is also the allowlist for `read_file`: both tools
  refuse paths outside the (canonicalized) roots and refuse sensitive
  names (`.ssh`, `.gnupg`, `.aws`, `.git`, `node_modules`, `.env*`, `*.pem`,
  `*.key`, `id_rsa*`, `*secret*`, `credentials*`, …). See
  [PRIVACY.md](PRIVACY.md).
- Brave/Tavily search keys are **not** stored in the config; they live in
  the keyring under `tool:web_search:<provider>` (Settings → Tools).
- **`web_search.provider`** selects the search backend:
  - `auto` (default) — keyless fallback chain **Bing → DuckDuckGo → Mojeek**;
    returns the first engine that yields results and only errors if all fail.
  - `bing`, `duckduckgo`, `mojeek` — individual keyless HTML engines.
  - `brave`, `tavily` — keyed JSON APIs (recommended for heavy use).
  - `searxng` — your self-hosted instance (needs `base_url`).
  - Keyless engines are bot-challenge-prone on some networks (DuckDuckGo Lite
    returns HTTP 202, Mojeek captchas); Bing is the most reliable keyless
    option, which is why `auto` tries it first. For frequent/heavy search,
    configure a keyed `brave` or `tavily` provider. See
    [PROVIDERS.md](PROVIDERS.md#web-search-providers).
  - `web_search` accepts an optional `site` argument (a bare domain like
    `rust-lang.org`) that appends `site:<domain>` to the query on any engine;
    the model can also put `site:` and recency words in the query itself.
- **`web_fetch`** reads the full readable text of a page (the follow-up to
  `web_search`'s short snippets). Only `text/html`, `application/xhtml+xml`,
  and `text/plain` are fetched — PDFs/images/etc. return an "unsupported
  content type" tool error. Every URL and every redirect target passes an
  SSRF guard: http/https only, and localhost, loopback (`127.0.0.0/8`, `::1`),
  private (`10/8`, `172.16/12`, `192.168/16`), link-local (`169.254/16`,
  `fe80::/10`), and unique-local (`fc00::/7`) targets are rejected — both as
  literal hosts and as IPs a hostname resolves to. There is no allowlist
  override; the guard is not configurable.
  - `max_bytes` caps the download (overflow is cut and flagged
    `truncated: true`); `max_chars` is the default text cap (the model can
    pass its own `max_chars` per call); overflow appends `…[truncated]`.
  - `timeout_secs` bounds the whole request including redirects (max 5 hops).
  - **`renderer`** selects how pages are fetched:
    - `auto` (default) — static GET + extraction first; when the result is
      empty or looks like a client-rendered JavaScript app shell (an empty
      `#root`/`#app`/`#__next`/`#__nuxt` mount, a `<noscript>` asking to enable
      JavaScript, or a script-heavy page with minimal text), it falls back to
      the reader and keeps whichever yields more text. If the reader fails,
      the static result is returned with a `note` (or a clear error when both
      are empty).
    - `static` — never use the reader (the original behavior).
    - `reader` — always render through the reader service.
    The output JSON carries a `renderer` field (`"static"` or `"reader"`), and
    the UI status shows `fetched <host> via reader (N chars)` for rendered pages.
  - **`reader_url`** is the reader service base; the absolute target URL is
    appended (`https://r.jina.ai/<target>`). It is config-trusted like a
    provider `base_url`, so a self-hosted reader on a local host works. Reader
    requests get a 30 s timeout and a `max(max_bytes, 4 MB)` download cap.
    **Privacy:** in `auto`/`reader` modes the target URL is sent to this
    third-party renderer (default `r.jina.ai`); `static` mode never leaves your
    machine except to the target site. See [PRIVACY.md](PRIVACY.md).
  - **Reader API key (optional):** the reader works keyless (rate-limited). For
    higher limits, store a key in the keyring under `tool:web_fetch:reader`
    (Settings → Tools), or set `reader_api_key_env` / `KEYAI_READER_API_KEY` /
    `JINA_API_KEY`. Resolution order: `reader_api_key_env` →
    `KEYAI_READER_API_KEY` → `JINA_API_KEY` → keyring. The key is never written
    to the config.

## Example: local Ollama as the active provider

```toml
version = 1
active_provider = "ollama"

[app]
session_retention_days = 7

[providers.ollama]
preset = "ollama"
base_url = "http://localhost:11434/v1"
model = "llama3.2"
supports_tools = false   # many local models don't support tool calling

[tools.web_search]
enabled = true
provider = "auto"
```

## Validation

`keyai` validates the config at startup and before every save:

- `version` must be `1`;
- `active_provider` must name an existing `[providers.<id>]`;
- every `base_url` must pass the URL policy above;
- every `context_limit` must be greater than 0;
- `app.compact_threshold` must be in `(0.0, 1.0]`;
- `app.max_tool_rounds` and `app.tool_round_reminder` are unsigned (`>= 0`
  by type; negative values fail to parse). `0` means unlimited / disabled
  respectively.

Errors name the file/provider and exit non-zero (GUI: shown in the settings
error banner) rather than silently falling back.
