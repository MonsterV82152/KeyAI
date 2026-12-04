# KeyAI

A popup AI chatbot for your Linux desktop. Press a hotkey, ask a question,
get a streamed answer, press the hotkey again to make it disappear. **Bring
your own provider (BYOP):** KeyAI never ships with API keys — you point it at
OpenRouter, OpenAI, Anthropic, Gemini, Groq, DeepSeek, Mistral, Together,
Alibaba Token Plan/Coding Plan, a local Ollama/LM Studio server, or any
OpenAI-compatible endpoint.

> **Screenshot placeholder:** add `assets/screenshot.png` (popup over a
> desktop, mid-answer with a tool status line) and embed it here before
> publishing.

## Features

- **Global-hotkey popup** — borderless, centered, rounded window; default
  binding `Ctrl+Alt+Space` on GNOME (one-command install, see below).
- **Warm hide/show** — hiding keeps the process and conversation alive;
  showing resumes instantly. After 10 hidden minutes (configurable) the
  process persists and quits; the next launch is a fresh session.
- **Always on top** — the popup stays above other windows by default
  (`app.always_on_top`, Settings → General). Honored on the X11/XWayland
  backend and reasserted on every show, so hide/show cycles never drop it.
- **Streaming answers** with Markdown rendering, stop button, and tool
  status lines. Tool research runs until the model answers — no hard round
  cutoff — with a soft wrap-up reminder and an optional safety cap
  (`app.tool_round_reminder`, `app.max_tool_rounds`).
- **Built-in tools** — `web_search` (keyless Bing/DuckDuckGo/Mojeek fallback
  chain; Brave, Tavily, self-hosted SearXNG optional), `web_fetch` (reads a
  page's full text so answers aren't limited to search snippets — and renders
  JavaScript pages/SPAs via an automatic reader fallback),
  `file_search` (gitignore-aware grep over your chosen roots), `read_file`
  (line-numbered reads). All read-only; file tools root-allowlisted with
  sensitive-file denial, web fetch SSRF-guarded (public sites only).
- **Local session history** — SQLite, 30-day retention by default, browse /
  resume / delete / clear-all in the app, `keyai --purge` on the CLI.
  Retention `0` keeps everything in memory only.
- **Large context (1M tokens by default)** — the full conversation and full
  tool results reach the model; no 20-message window, no payload trimming.
  Set `context_limit` per provider to your model's real window.
- **Conversation compaction** — type `/compact` (optionally
  `/compact <focus instructions>`) to fold older turns into a concise
  briefing, or let **autocompact** do it automatically at 80% context usage
  (configurable). The full history stays in the database and the chat UI;
  only the model context shrinks. A collapsible divider marks the
  compaction point, and a context-overflow error from the provider triggers
  an automatic compact-and-retry.
- **BYOP onboarding & settings** — 13 provider presets, keyring storage,
  env-var overrides, model fetching and connection testing, live
  reconfiguration without losing the conversation.
- **Single instance** — a second `keyai` invocation forwards `toggle` /
  `show` / `quit` to the running popup over a Unix socket.
- **Headless mode** — `keyai --ask "…"` streams an answer to stdout for
  scripts and pipes.

## Requirements

- **Linux** (X11, or Wayland with **XWayland**). Hide/show needs the `x11`
  backend (the default): winit cannot hide windows on native Wayland, so
  KeyAI strips the Wayland environment and runs through XWayland. See
  [docs/CONFIG.md](docs/CONFIG.md) for the `backend` setting.
- A Secret Service keyring (GNOME Keyring / KWallet) is recommended for key
  storage; env vars work without one.
- **To build:** stable Rust (tested with 1.97.1) and a C compiler (rusqlite
  bundles SQLite). No other system dependencies.
- **For the hotkey installer:** GNOME (`gsettings`). Other desktops get
  manual instructions — see [docs/HOTKEY.md](docs/HOTKEY.md).

## Build & install

The installer builds (or takes) a release binary and installs everything
into your user directories — no root needed:

```sh
git clone https://github.com/MonsterV82152/KeyAI.git keyai && cd keyai
./packaging/install-linux.sh                 # cargo build --release + install
./packaging/install-linux.sh --hotkey        # also register Ctrl+Alt+Space (GNOME)
```

From a release tarball (no Rust needed):

```sh
tar xzf keyai-0.1.0-x86_64-linux.tar.gz
cd keyai-0.1.0-x86_64-linux
./packaging/install-linux.sh --binary ./keyai
```

Installed files:

| What | Where |
| --- | --- |
| Binary | `~/.local/bin/keyai` |
| Desktop entry | `~/.local/share/applications/dev.keyai.KeyAI.desktop` |
| Icon | `~/.local/share/icons/hicolor/scalable/apps/keyai.svg` |

Uninstall (keeps your config/data unless `--purge-data`):

```sh
./packaging/install-linux.sh --uninstall [--hotkey] [--purge-data]
```

Make sure `~/.local/bin` is on your `PATH`.

## First run (BYOP quickstart)

1. Run `keyai` (or launch **KeyAI** from your app grid). With no provider
   configured, the 4-step onboarding opens: Welcome → Provider → Tools →
   Done.
2. Pick a preset (OpenRouter is the default), paste your API key — it goes
   to the OS keyring — and pick a model (**Fetch models** lists what your
   key can use; **Test connection** verifies it).
3. Save & finish. Ask away.

Prefer environment variables? Export the conventional key before launching
and skip key storage entirely:

```sh
export OPENROUTER_API_KEY=sk-or-...
keyai
```

Local and keyless: install [Ollama](https://ollama.com), pick the **Ollama
(local)** preset (`http://localhost:11434/v1`), fetch models, done. See
[docs/PROVIDERS.md](docs/PROVIDERS.md) for all presets, env vars, and the
keyring layout.

## Hotkey

On GNOME:

```sh
keyai --install-hotkey                     # Ctrl+Alt+Space
keyai --install-hotkey '<Control><Super>k' # any binding you like
keyai --remove-hotkey                      # undo
```

This registers a dedicated custom-shortcut slot named **KeyAI** that runs
`keyai --toggle`; your other custom shortcuts are never touched, and
re-running just updates the binding. On KDE/Sway/Hyprland, bind a key to
`keyai --toggle` manually — examples in [docs/HOTKEY.md](docs/HOTKEY.md).

## Usage

| Command | Effect |
| --- | --- |
| `keyai` | Start the popup, or toggle it if already running |
| `keyai --show` | Start or reveal the popup (app-grid launch uses this) |
| `keyai --toggle` | Toggle visibility (what the hotkey runs) |
| `keyai --quit` | Ask the running instance to persist and quit |
| `keyai --ask "PROMPT"` | Headless one-shot answer on stdout (tools on stderr) |
| `keyai --ask "…" --continue` | One-shot that continues the most recent session |
| `keyai --ask "/compact [focus]"` | Headless compaction of the most recent session |
| `keyai --provider ID --ask "…"` | One-shot with a specific configured provider |
| `printf '%s' "$KEY" \| keyai --set-key ID` | Store a piped API key in the OS keyring (never echoed) |
| `keyai --purge` | Delete sessions older than the retention window |
| `keyai --config PATH` | Use an alternate config file |
| `keyai --verbose` | Debug logging (stderr + state log file) |
| `keyai --install-hotkey [BINDING]` / `--remove-hotkey` | GNOME hotkey management |

In the popup:

| Shortcut | Action |
| --- | --- |
| `Enter` | Send the prompt |
| `Shift+Enter` | Newline in the prompt |
| `/compact [focus]` | Compact the conversation (type it as the prompt) |
| `Esc` | Hide the popup (or go back from History/Settings) |
| `Ctrl+N` | New session |
| `Ctrl+H` | History (browse, resume, delete sessions) |
| `Ctrl+,` | Settings (Providers / Tools / General / About) |
| `Ctrl+C` | Copy the selection, or the last answer when nothing is selected |
| `Ctrl+Q` | Persist and quit |

## Tools

The model can call four read-only tools (each can be disabled in Settings →
Tools or `[tools.*]` in the config):

- **`web_search`** — current facts from the web; returns title/URL/snippet
  JSON and the model cites sources. Keyless auto chain (Bing → DuckDuckGo →
  Mojeek); Brave/Tavily keys live in the keyring; SearXNG uses your own
  instance. An optional `site` parameter (or `site:` in the query) filters
  results to one domain.
- **`web_fetch`** — fetches a page and returns its readable main text (HTML
  stripped via the `scraper` crate), so the model can read full content
  instead of relying on short search snippets. **JavaScript pages work too:**
  in `auto` mode (default) a static fetch that comes back as an empty SPA shell
  falls back to a reader service (Jina Reader, `r.jina.ai`) that renders the
  page and returns its full text; `static` mode disables this, `reader` mode
  always renders. HTML and plain text only; 2 MB download / 12 000 char caps by
  default. An SSRF guard rejects localhost, private, and link-local targets —
  including hostnames that resolve to them — and re-checks every redirect.
  Note: `auto`/`reader` modes send the target URL to the third-party renderer
  (see [docs/PRIVACY.md](docs/PRIVACY.md)); an optional reader key lifts rate
  limits.
- **`file_search`** — literal or regex search over configured roots
  (default `~/Workspace`, `~/projects`, `~/Documents`), gitignore-aware.
- **`read_file`** — line-numbered file reads with optional line ranges,
  capped at 256 KiB by default.

File tools are confined to the configured roots (symlink/traversal-safe) and
refuse sensitive paths (`.ssh`, `.env`, `*.pem`, `id_rsa*`, `*secret*`, …).
Details: [docs/PRIVACY.md](docs/PRIVACY.md).

## Context & compaction

KeyAI keeps the **full conversation** in the model request — every message
and every tool result, verbatim — up to the provider's `context_limit`
(default **1 000 000 tokens**; set it to your model's real window in
Settings → Providers or `[providers.<id>]`). Prompt usage is tracked from
the provider's `usage.prompt_tokens` when available, with a chars/4 estimate
as fallback.

When usage reaches **80%** of the limit (`app.compact_threshold`), or when
you type **`/compact`** (optionally `/compact <focus instructions>`), KeyAI
summarizes the older turns into a briefing and keeps a clean recent tail
(at least the last two complete turns, never splitting a tool call from its
results). The summary is persisted as a `summary` row: the chat shows a
collapsible "earlier conversation compacted" divider, the **full history
stays in the database**, and subsequent requests carry only the latest
summary plus the kept tail. If the provider rejects a request with a
context-length error, KeyAI compacts once and retries automatically.

Tuning: `app.autocompact` (default `true`), `app.compact_threshold`
(default `0.8`), per-provider `context_limit`. See
[docs/CONFIG.md](docs/CONFIG.md) and
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Privacy

No telemetry, no accounts, no bundled keys. Sessions stay in a local SQLite
database for 30 days (or in memory only with retention `0`); keys live in the
OS keyring, env vars, or — only if you opt in — the 0600 config file. Prompts
go to the provider **you** choose; search queries go to the search provider
you choose. Full statement: [docs/PRIVACY.md](docs/PRIVACY.md).

## Config & data paths

| What | Path (XDG overrides honored) |
| --- | --- |
| Config | `~/.config/keyai/config.toml` |
| Sessions | `~/.local/share/keyai/keyai.db` |
| Log | `~/.local/state/keyai/keyai.log` |
| Instance socket | `$XDG_RUNTIME_DIR/keyai.sock` (fallback `/tmp/keyai-<uid>.sock`) |

Full config reference: [docs/CONFIG.md](docs/CONFIG.md).

## Documentation

- [docs/PROVIDERS.md](docs/PROVIDERS.md) — presets, env vars, keyring, local models
- [docs/CONFIG.md](docs/CONFIG.md) — `config.toml` reference
- [docs/HOTKEY.md](docs/HOTKEY.md) — GNOME CLI/GUI setup, KDE/Sway/Hyprland
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — module map, traits, worker model
- [docs/PRIVACY.md](docs/PRIVACY.md) — data flows and guarantees
- [CHANGELOG.md](CHANGELOG.md)

## Development

```sh
cargo test                          # unit + integration tests
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
cargo run -- --ask "hello"          # headless smoke test
```

The crate is a UI-independent library (`src/lib.rs`) plus a thin binary
(`src/main.rs`); the egui app lives in `src/app/`. See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how to add a provider or a
tool.

> The About-tab repository links use the single `REPO_URL` constant in
> `src/app/settings.rs` (`https://github.com/MonsterV82152/KeyAI`); the
> clone command above and the CHANGELOG release link mirror it.

## License

MIT — see [LICENSE](LICENSE).
