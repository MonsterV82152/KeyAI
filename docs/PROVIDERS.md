# Providers

KeyAI is BYOP — bring your own provider. Every preset speaks the
**OpenAI-compatible chat-completions wire format** (streaming SSE, function
tool calls, `GET /models`), so any endpoint that implements that dialect
works, including ones not listed here. Presets are starting points: every
field (base URL, model, temperature, …) stays editable in Settings →
Providers or `config.toml`.

## Preset table

| Id | Preset | Base URL | Key needed? | Suggested model | Suggested env var |
| --- | --- | --- | --- | --- | --- |
| `openrouter` | OpenRouter | `https://openrouter.ai/api/v1` | yes | `anthropic/claude-haiku-5.5` | `OPENROUTER_API_KEY` |
| `openai` | OpenAI | `https://api.openai.com/v1` | yes | *(fetch or type)* | `OPENAI_API_KEY` |
| `anthropic` | Anthropic (OpenAI-compatible) | `https://api.anthropic.com/v1` | yes | *(fetch or type)* | `ANTHROPIC_API_KEY` |
| `gemini` | Google Gemini | `https://generativelanguage.googleapis.com/v1beta/openai/` | yes | *(fetch or type)* | `GEMINI_API_KEY` |
| `groq` | Groq | `https://api.groq.com/openai/v1` | yes | *(fetch or type)* | `GROQ_API_KEY` |
| `deepseek` | DeepSeek | `https://api.deepseek.com/v1` | yes | `deepseek-chat` | `DEEPSEEK_API_KEY` |
| `mistral` | Mistral | `https://api.mistral.ai/v1` | yes | *(fetch or type)* | `MISTRAL_API_KEY` |
| `together` | Together | `https://api.together.xyz/v1` | yes | *(fetch or type)* | `TOGETHER_API_KEY` |
| `alibaba-token-plan` | Alibaba Token Plan | `https://token-plan.maas.qwencloudapi.com/compatible-mode/v1` | yes | `qwen4-max` | `ALIBABA_TOKEN_PLAN_API_KEY` |
| `alibaba-coding-plan` | Alibaba Coding Plan | `https://coding-intl.dashscope.aliyuncs.com/v1` | yes | *(fetch or type)* | `ALIBABA_CODING_PLAN_API_KEY` |
| `ollama` | Ollama (local) | `http://localhost:11434/v1` | **no** | *(fetch or type)* | — |
| `lmstudio` | LM Studio (local) | `http://localhost:1234/v1` | **no** | *(fetch or type)* | — |
| `custom` | Custom (OpenAI-compatible) | *(you enter it)* | optional | *(you enter it)* | `KEYAI_API_KEY` |

Notes:

- The Anthropic preset uses Anthropic's **OpenAI-compatible** endpoint, not
  the native Messages API.
- "Key needed" only controls onboarding guidance; an unknown/custom preset
  is permissive and the provider itself rejects unauthenticated requests.
- Selecting a preset in the UI fills the base URL, suggested model, and the
  conventional env-var name; nothing else is locked in.

## API-key resolution (precedence order)

For a provider with config id `<id>` (e.g. `openrouter`, or `openrouter-2`
if you added a second one), keys are resolved in this order — first
non-empty wins. Empty/whitespace env values count as unset.

1. The env var named by the profile's `api_key_env`
   (e.g. `OPENROUTER_API_KEY`, `OPENAI_API_KEY`).
2. `KEYAI_<ID>_API_KEY` — the id uppercased, e.g. `KEYAI_OPENROUTER_API_KEY`.
3. `KEYAI_API_KEY` — generic override, honored **only for the active
   provider** (`active_provider` in the config).
4. The OS keyring account `provider:<id>` (see below).
5. `api_key` in `config.toml` — the explicit, less-secure fallback. The file
   is written with mode `0600`; prefer the keyring or env vars.

Env vars always beat stored keys, which makes scripting and CI easy:

```sh
export OPENROUTER_API_KEY=sk-or-...
keyai --ask "What is the capital of France?"
```

Secrets are never logged; debug output redacts the config fallback.

## Keyring layout

Keys are stored via the Secret Service (GNOME Keyring / KWallet) under:

- **Service:** `dev.keyai.KeyAI`
- **Accounts:**
  - `provider:<id>` — chat provider keys, e.g. `provider:openrouter`
  - `tool:web_search:brave` — Brave Search API key
  - `tool:web_search:tavily` — Tavily API key

Inspect or manage them with `secret-tool` (libsecret):

```sh
secret-tool lookup service dev.keyai.KeyAI account provider:openrouter
secret-tool clear service dev.keyai.KeyAI account provider:openrouter
```

Or store a key headlessly — the secret is read from STDIN (trailing newline
trimmed) and never echoed:

```sh
printf '%s' "$OPENROUTER_API_KEY" | keyai --set-key openrouter
printf '%s' "$BRAVE_KEY" | keyai --set-key tool:web_search:brave
```

The app's Settings → Providers tab shows the detected key source
(env / keyring / config file) and offers Replace/Delete. If no keyring is
available, onboarding offers the env-var fallback or the opt-in config
fallback instead of failing.

## Keyless local providers

`ollama` and `lmstudio` need no key and use plain `http` on loopback, which
the config validator explicitly allows:

```sh
ollama serve            # then: ollama pull llama3.2
keyai                   # pick "Ollama (local)", Fetch models, choose one
```

LM Studio: start its local server (default port 1234) and load a model.
Both expose `/v1/models`, so **Fetch models** works the same as with cloud
providers.

## URL policy (https everywhere, http only locally)

`config.toml` validation enforces:

- `https://` — allowed for any host.
- `http://` — allowed **only** for loopback (`localhost`, `*.localhost`,
  `127.0.0.0/8`, `::1`) or private LAN hosts (`10.0.0.0/8`,
  `192.168.0.0/16`, `172.16.0.0/12`) — e.g. Ollama on this machine or a
  GPU box on your home network.
- Anything else (public http, other schemes) is rejected at load/save time.

## Fetching models & testing a connection

In onboarding (Provider step) and Settings → Providers:

- **Fetch models** calls `GET <base_url>/models` with the current key
  (a freshly typed key is used for the probe even before saving) and fills
  a filterable model picker.
- **Test connection** runs the same request and reports `OK — N models` or
  the provider's error (a 401/403 becomes a friendly "check your API key"
  message).

Provider requests have a 10 s connect timeout; streaming itself is
unbounded. Network/5xx failures are retried once, and a tool-related 400 is
retried once without tools (for models/endpoints that reject function
calling). You can also untick **Supports tools** per provider.

## Multiple providers

Add as many providers as you like (Settings → Providers → **+ Add**); each
gets its own id, key, and model. `active_provider` picks the one used for
new sessions; `keyai --provider <id> --ask "…"` overrides per invocation.
See [CONFIG.md](CONFIG.md) for the file format.

## Web search providers

The `web_search` tool (Settings → Tools, or `[tools.web_search]` in
`config.toml`) is separate from the chat provider above. It defaults to
**`auto`**, a keyless fallback chain, and needs no API key to work out of the
box.

| Id | Key needed? | How it works |
| --- | --- | --- |
| `auto` | **no** (default) | Tries **Bing → DuckDuckGo → Mojeek** in order; returns the first engine that yields results; errors only if all fail. |
| `bing` | **no** | Scrapes `bing.com/search` result blocks (`b_algo`), decoding the real target URL from Bing's base64url `u=a1…` redirect param. |
| `duckduckgo` | **no** | Scrapes DuckDuckGo Lite (`lite.duckduckgo.com`), decoding the `uddg` redirect param. |
| `mojeek` | **no** | Scrapes `mojeek.com/search` (`a.title` + `p.s`). Captcha-prone; last resort in `auto`. |
| `brave` | yes | Brave Search JSON API (`X-Subscription-Token`). |
| `tavily` | yes | Tavily JSON API (`api_key`). |
| `searxng` | self-hosted | Your SearXNG instance's JSON endpoint; set `base_url`. |

All returned URLs are sanitized to public `http`/`https` (no `file:`,
`javascript:`, loopback, or search-engine redirect wrappers).

### Reliability note

Keyless HTML engines are **bot-challenge-prone** and vary by network:
DuckDuckGo Lite answers HTTP 202 (challenge) from some networks, and Mojeek
serves captchas. Bing is the most reliable keyless engine (HTTP 200 with real
results), which is why `auto` tries it first. **For heavy or production use,
configure a keyed provider** (`brave` or `tavily`) — they are stable,
rate-limit-friendly, and return clean structured results.

Store a search key in the keyring (never in the config):

```sh
printf '%s' "$BRAVE_KEY"  | keyai --set-key tool:web_search:brave
printf '%s' "$TAVILY_KEY" | keyai --set-key tool:web_search:tavily
```

Then set `provider = "brave"` (or `"tavily"`) under `[tools.web_search]`, or
pick it in Settings → Tools. If `auto` exhausts all keyless engines it reports
an error suggesting exactly this.
