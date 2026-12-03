# Architecture

KeyAI is a small harness: a UI-independent library plus a thin binary. The
design goal is that providers, tools, and the GUI are pluggable parts around
a stable agent core, and that everything fallible returns `Result` instead
of panicking.

```
src/main.rs            binary: logger, config load, CLI dispatch, eframe startup
src/lib.rs             library root + re-exports
src/cli.rs             clap surface (flags only; dispatch in main.rs)
src/paths.rs           XDG locations (config/data/state/socket), ensure_dirs
src/config.rs          TOML schema, defaults, atomic 0600 saves, validation
src/secret.rs          SecretStore trait, keyring backend, key precedence
src/storage.rs         SQLite sessions/messages (WAL), retention purge
src/instance.rs        Unix-socket single-instance guard (unix only)
src/error.rs           KeyAiError + Result alias
src/hotkey.rs          GNOME custom-shortcut install/remove via gsettings
src/provider/          ChatProvider trait + OpenAI-compatible implementation
  mod.rs               ChatMessage/ToolCall wire shapes, ProviderEvent, factory
  openai.rs            streaming chat completions, retries, /models, HTTP errors
  sse.rs               pure SSE line parser (unit-tested without network)
src/agent.rs           the agent loop: stream → tools → persist → repeat
src/tools/             Tool trait, registry, shared context + security guards
  mod.rs               Registry, ToolContext, ToolOutput, helpers
  web_search.rs        bing/ddg/mojeek keyless chain + brave/tavily/searxng
  web_fetch.rs         page scraping → readable text (scraper/html5ever)
  file_search.rs       gitignore-aware literal/regex search (ignore crate)
  read_file.rs         line-numbered reads with ranges and byte caps
  guard.rs             file: root allowlist + sensitive-name deny (symlink-safe)
                       web: SSRF guard (public http/https only, resolved-IP checks)
src/app/               egui popup (eframe 0.38)
  mod.rs               KeyAiApp: views, actions, frame logic, warm expiry
  state.rs             AppState + pure transcript/warm helpers
  chat.rs              chat view (streaming markdown, tool chips, input)
  history.rs           session list: resume / delete / clear-all
  markdown.rs          egui_commonmark renderer
  onboarding.rs        4-step BYOP wizard (Welcome/Provider/Tools/Done)
  presets.rs           provider preset table + profile factory
  settings.rs          Providers/Tools/General/About tabs (draft until Save)
  setup.rs             pure setup logic: key sources, sanitize, save flows
  theme.rs             dark/light visuals
  worker.rs            agent actor thread: requests in, events out
tests/                 integration: CLI ask, provider against a local HTTP
                       server, app setup/worker flows (headless)
```

## Core traits

### `ChatProvider` (provider/mod.rs)

```rust
pub trait ChatProvider: Send {
    fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],          // OpenAI function envelopes
        cancel: &Arc<AtomicBool>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<()>;
    fn list_models(&self) -> Result<Vec<String>>;
}
```

`ProviderEvent` is the incremental stream vocabulary: `ContentDelta(String)`,
`ToolCalls(Vec<ToolCall>)` (complete, accumulated), `Done`, `Error(String)`.
`ChatMessage`/`ToolCall` convert to the OpenAI wire shape via `to_wire()`.
The only implementation today is `openai::OpenAiProvider` (all presets speak
that dialect); `build_provider(profile, api_key)` is the factory.

### `Tool` (tools/mod.rs)

```rust
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn schema(&self) -> serde_json::Value;    // JSON Schema for arguments
    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput>;
}
```

`ToolOutput` separates `content` (full payload for the model, usually JSON)
from `display` (short UI status). `ToolContext` carries the config, a shared
HTTP client (5 s connect / 10 s total timeout), the cancellation flag, and
the secret store. `Registry::from_config` instantiates only enabled tools;
`schemas()` produces the request envelopes; unknown tool names become error
tool-results, not crashes.

`web_fetch` is the one tool that builds its own HTTP client: reqwest has no
per-request redirect policy, and every redirect hop must be re-validated
against the SSRF guard (`guard::validate_fetch_url`). The guard checks the
scheme (http/https only), the host (no localhost/private/link-local names),
and **every IP the host resolves to**; the vetted addresses for the initial
host are pinned on the client (`resolve_to_addrs`) so DNS cannot rebind
between validation and connect (redirect hops are re-validated as they
occur). Extraction uses `scraper` (html5ever): chrome/script nodes are
detached, `<article>`/`<main>`/`[role=main]` is preferred over `<body>`, and
block elements become newline-separated text. Downloads are byte-capped and
returned text char-capped (`[tools.web_fetch]`).

### `SecretStore` (secret.rs)

`get/set/delete` over accounts; `KeyringStore` (OS keyring) and
`InMemoryStore` (tests). `resolve_api_key` implements the env → keyring →
config precedence. Secrets never appear in logs or `Debug` output.

## Events and the agent loop

`AgentEvent` (agent.rs) is what the UI/CLI consumes: `AssistantDelta`,
`ToolStarted { name, summary }`, `ToolFinished { name, summary, ok }`,
`Done { full_text }`, `Error`.

`Agent::run_turn(session_id, prompt, on_event)`:

1. Persist the user message; set the session title from the first prompt.
2. Build the request: system prompt (date injected, tool outputs declared
   untrusted) + last **20** history messages, sanitized so assistant
   tool-call messages only appear with complete tool results; tool payloads
   truncated to **4000** chars (**16000** for `web_fetch` results, so full
   page text actually reaches the model).
3. Stream one provider round. On tool calls: persist the call message,
   execute each call (failures become `{"error": …}` results so the model
    can react), persist results, loop — at most **6** rounds
   (`MAX_TOOL_ROUNDS`).
4. Persist the final assistant text and emit `Done`.

Cancellation (`Arc<AtomicBool>`) is checked between rounds and tools;
cancelled calls get synthetic results so persisted history stays valid.
Storage conventions (roles, `tool_name="tool_calls"`, args/result columns)
are documented at the top of `agent.rs`.

## The worker actor (app/worker.rs)

The `Agent` owns a SQLite connection: `Send` but **not** `Sync`. Instead of
sharing it behind a mutex, the GUI runs it on a dedicated thread:

- UI → worker: `WorkerRequest` over an mpsc channel (`RunTurn`,
  `NewSession`, `ListSessions`, `LoadSession`, `DeleteSession`, `ClearAll`,
  `Reconfigure`, `ListModels`, `SaveKey`/`DeleteKey`/`ProbeKey`,
  `ProbeProviderKey`, `Shutdown`), processed sequentially.
- worker → UI: `WorkerEvent` (`Ready`, `SessionCreated`, `Agent { turn,
  event }`, `TurnEnded`, `SessionsListed`, `SessionLoaded`, `Reconfigured`,
  `ModelsResult`, `KeySaved`, `Failed`, `Stopped`, …). Every send is
  followed by `ctx.request_repaint()` so events drain promptly — even while
  the window is hidden (an in-flight stream keeps running).

Turn counters and model-listing tokens let the UI drop stale results after
Ctrl+N / view switches. All keyring and network work happens on the worker,
never the UI thread. A worker can run in **setup mode** (no agent yet) so
onboarding can fetch models and store keys before any provider exists; the
first `Reconfigure` assembles the agent. Settings saves reconfigure in
place — the conversation survives; onboarding finish starts a fresh
session.

## Single instance (instance.rs)

`Instance::acquire(socket_path)` tries to bind a Unix socket
(`$XDG_RUNTIME_DIR/keyai.sock`, mode 0600). Success → `FirstInstance`: a
background accept loop reads one-line commands ("toggle", "show", "quit")
into a channel. `AddrInUse` → probe: a live listener means `SecondInstance`
(forwards the command and exits); a dead socket file is stale and gets
reclaimed. `main.rs` maps flags to commands (no flags = toggle) and a
forwarder thread bridges the channel into the app with `request_repaint`.

## Warm hide/show & session model

- **Show/hide** are `ViewportCommand::Visible(true/false)` + focus. eframe
  0.38 splits `App::logic` (runs even while hidden) from `App::ui`; all
  state changes happen in `logic`, including instance commands and warm
  expiry (a 1 s repaint timer keeps it ticking while hidden).
- **Warm window**: hiding records an `Instant`; after `warm_minutes` hidden
  with no stream in flight, the app persists and quits. `0` quits as soon
  as hidden. Showing resumes the same session and transcript.
- **Sessions**: cold start creates a fresh session; Ctrl+N starts another
  in the same process; History loads past sessions from SQLite. Retention
  `0` swaps the file database for `Storage::open_in_memory` everywhere
  (worker spec, headless ask). `--purge` deletes sessions whose
  `last_active_at` is older than the retention window.
- **Quit** cancels streams, sends `Shutdown`, and waits (bounded 3 s) for
  the worker to close storage; WAL makes even a detached exit crash-safe.

## Why XWayland

winit 0.30 ignores `Visible(false/true)` on native Wayland — a hidden
popup is impossible there. With `backend = "x11"` (default), `main.rs`
removes `WAYLAND_DISPLAY`/`WAYLAND_SOCKET` before eframe picks a backend,
so the window runs through XWayland on Wayland sessions and natively on
X11. The app logs the backend winit actually chose at startup. The window
sets `app_id("dev.keyai.KeyAI")` (matching the desktop entry's
`StartupWMClass`); transparency + no decorations give the rounded popup.

## Adding a provider

1. If it speaks OpenAI chat-completions: add a `Preset` entry in
   `app/presets.rs` (id, label, base URL, needs_key, suggested model) and a
   `suggested_env_var` arm. Nothing else — `build_provider` already handles
   the dialect, and config validation covers the URL.
2. If it needs a different wire format: implement `ChatProvider` in
   `src/provider/<name>.rs`, translate `ChatMessage`/`ToolCall` to/from the
   native shapes, emit `ProviderEvent`s, and dispatch on `profile.preset`
   in `build_provider`. Keep `Send`, honor `cancel`, and never log secrets.
3. Add unit tests with a scripted/fake provider (see `agent.rs` tests) and,
   for wire behavior, an integration test against a local HTTP server (see
   `tests/provider_agent.rs`).

## Adding a tool

1. Create `src/tools/<name>.rs` implementing `Tool` (name, description,
   JSON schema, `run`). Return `ToolOutput { content, display }`; convert
   failures to `KeyAiError::Tool` — the agent turns them into error results
   the model can react to. Check `ctx.cancel` before slow work; use
   `ctx.http` (bounded timeouts) for network calls.
2. For file access, go through `guard::resolve_within_roots` — never touch
   paths outside the configured roots or sensitive names. For URL fetches,
   go through `guard::validate_fetch_url` / `guard::resolve_fetch_target`
   (SSRF) and re-validate redirect targets, like `web_fetch` does.
3. Add a config section under `ToolsConfig` (with `enabled` + defaults),
   register it in `Registry::from_config`, and expose it in the settings
   Tools tab if it needs UI (the onboarding Tools step shares that editor).
4. Unit-test the pure parts (parsers, guards) without network; the registry
   tests assert schema envelopes and enablement. For HTTP-level behavior,
   use the std-only mock server in `tests/common` (see `tests/web_fetch.rs`;
   loopback mock URLs bypass the guard only via the post-validation
   `fetch_validated` entry point — the tool's `run` always validates).

## Testing

`cargo test` runs unit tests in every module plus integration tests:
headless CLI `--ask` against a local mock provider, provider wire/retry
behavior, and headless app setup/worker flows (`KeyAiApp::new_headless`
with an injected `InMemoryStore`, so tests never touch the live keyring).
Tests that mutate environment variables hold a global env lock
(`lib.rs::testutil`). Hotkey list/command helpers are pure and tested
without calling gsettings.
