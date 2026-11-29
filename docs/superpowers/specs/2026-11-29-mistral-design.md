# Replace OpenRouter with Mistral — design

Date: 2026-11-29
Status: implemented
Branch: `mistral`, from `code-fix` (PR #10)

## Goal

Remove OpenRouter, whose free models allow only about 50 requests a day,
and add Mistral as the second cloud provider. Groq stays first and local
Ollama stays last, for both dictation cleanup and code fixes.

## Today

- Cloud providers: Groq and OpenRouter (`Provider::OpenRouter`), endpoint
  `https://openrouter.ai/api/v1/chat/completions`, key `openrouter_api_key`
  in `keys.json` or env `OPENROUTER_API_KEY`, model
  `cleanup_openrouter_model` (default `meta-llama/llama-3.3-70b:free`).
- Cleanup "Auto" chain: Groq, then OpenRouter, then Ollama.
- `cleanup_provider` values: `auto`, `groq`, `openrouter`, `ollama`.
- Code fixes (`code_fix_provider = "groq"`): Groq `openai/gpt-oss-120b`,
  then Ollama `qwen2.5-coder:7b`.
- A failed cloud model is retried once with `cleanup_fallback_model`
  (default `qwen/qwen3.8-27b`, a Groq model id) on the same provider.
- OpenRouter appears in: `core/cleanup.rs` (provider, key, routing, key
  check, tests), `core/config.rs` (field, default, docs),
  `ui/settings.rs` (radio), `app/mod.rs` (provider and key menu items),
  `app/headless.rs` (comment), `README.md`.

## Approach

Swap in place: `Provider::OpenRouter` becomes `Provider::Mistral`, with
Mistral's endpoint, key and models. Routing, the skip store, `walk` and the
menu structure stay as they are. A general provider table was rejected as
more change than needed.

## Behaviour

### Providers and order

- Providers: Groq, Mistral, Ollama.
- Mistral endpoint: `https://api.mistral.ai/v1/chat/completions`
  (OpenAI-compatible).
- Cleanup "Auto" chain: Groq, then Mistral (`mistral-small-latest`), then
  Ollama.
- `cleanup_provider` values: `auto`, `groq`, `mistral`, `ollama`. Settings
  radio "Cleanup with": Auto, Groq, Mistral, Ollama. Menu bar: "Auto
  (Groq→Mistral→Ollama)", "Groq only", "Mistral only", "Ollama only".
- `cleanup_limit_fallback = "auto"` now means the other cloud provider with
  a key, then Ollama.
- Code fixes with `code_fix_provider = "groq"`: Groq `openai/gpt-oss-120b`,
  then Mistral `codestral-latest`, then Ollama `qwen2.5-coder:7b`. Mistral is
  left out when it has no key or is in a key-limit skip period, like Groq.
  `"ollama"` stays local only. Settings labels: "Cloud, then local" and
  "Local only".
- The retry with `cleanup_fallback_model` stays Groq-only: that setting
  holds a Groq model id, which Mistral would reject.
- Groq-only parts are unchanged: speech-to-text, context synthesis,
  "Get Groq Key…".

### Keys and menu

- Key: `mistral_api_key` in `keys.json`, or env `MISTRAL_API_KEY` (a
  nonempty env value overrides the file, as for Groq). Created at
  console.mistral.ai.
- AI Keys & Models menu: "Mistral API Key…" (the existing paste dialog,
  then save and check) and "Clear Mistral Key" replace the OpenRouter items.
- Test API Keys checks Groq and Mistral. The Mistral check is
  `GET https://api.mistral.ai/v1/models` with the key (no tokens used);
  verdicts read "Mistral: works", "not set", "rejected" or "couldn't check".

### Old settings

- A saved `cleanup_provider = "openrouter"` is changed to `"auto"` when the
  config loads, so Settings and the menu show "Auto" selected. The next save
  writes `"auto"`.
- A saved `cleanup_openrouter_model` is ignored (serde drops unknown
  fields). The new `cleanup_mistral_model` defaults to
  `mistral-small-latest`.
- `openrouter_api_key` in `keys.json` stays in the file, untouched and
  unused. `OPENROUTER_API_KEY` is ignored.

### Errors and limits

- Mistral HTTP 429 starts the usual skip period (Retry-After, at least 60 s,
  at most 1 h) with one notice, for example "Mistral is out of tokens; using
  Ollama for about 1 min." HTTP 402 means 1 hour, as today.
- HTTP 401 shows the existing "rejected the API key … AI Keys & Models"
  wording with "Mistral".
- The quota wording for Mistral is "tokens/rate limit exhausted".
- If the free plan does not serve `codestral-latest`, Mistral's error moves
  the code fix on to local qwen (any failure falls through). The live test
  shows which happens.

### Privacy

The README says that Mistral's free plan may use request data for
training, that code fixes can send the selected code and the copied error
to Mistral when Groq is unavailable, and that "Local only" keeps code fixes
on the Mac.

## Components

| Piece | Change |
|---|---|
| `core/cleanup.rs` | `Provider::OpenRouter` → `Provider::Mistral` (name "Mistral", quota wording). `openrouter_key` → `mistral_key` (`MISTRAL_API_KEY`, `mistral_api_key`). `try_provider_model` calls the Mistral endpoint. `route`'s auto chain and explicit `"mistral"`. `retry_model` only for Groq. `code_route` returns Groq, Mistral, Ollama (each cloud entry only with a key and not skipped). `code_chat` picks `CODE_MISTRAL_MODEL = "codestral-latest"` for Mistral. `check_keys` probes Mistral. Tests updated. |
| `core/config.rs` | `cleanup_openrouter_model` → `cleanup_mistral_model` (default `mistral-small-latest`). Load maps `cleanup_provider` `"openrouter"` to `"auto"`. Doc comments name Mistral. |
| `ui/settings.rs` | Radio `("mistral", "Mistral")` replaces OpenRouter; code fix labels "Cloud, then local" / "Local only". |
| `app/mod.rs` | Provider menu item `prov_mistral` and key items `key_mistral` / clear, replacing the OpenRouter ones, with the same handlers using `mistral_api_key`. Menu texts name Mistral. |
| `app/headless.rs` | Comment names Mistral. |
| `README.md` | Provider list, keys, limits and privacy text name Mistral; OpenRouter removed. |

## Testing

Unit tests, written before the code:

- `route`: the existing cases with Mistral in place of OpenRouter; an
  explicit `"mistral"`; `"openrouter"` (if ever passed) behaves as auto.
- `code_route`: Groq, Mistral, Ollama with both keys; Mistral left out
  without a key or while skipped; Groq skipped gives Mistral, Ollama;
  `"ollama"` gives Ollama only.
- `retry_model`: Groq retries; Mistral and Ollama do not.
- Config: a file with `"cleanup_provider":"openrouter"` loads as `"auto"`;
  a file with `cleanup_openrouter_model` loads without error and gets
  `cleanup_mistral_model = "mistral-small-latest"`; defaults.
- Keys: `mistral_key` reads env first, then `keys.json`.
- Key check verdict lines name "Mistral".
- Notice text for a Mistral skip.
- Existing Groq, Ollama, dictation and code fix tests stay green.

Live (ignored test): with a Mistral key, one cleanup with
`cleanup_provider = "mistral"` and one code fix with Groq skipped, printing
which provider answered. Then `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings` and the full `cargo test`.

## Out of scope

- Gemini, Cloudflare Workers AI.
- A "Get Mistral Key…" helper.
- Deleting the old OpenRouter key from `keys.json`.
- Choosing Mistral models in Settings.

## As built

- `load_config_from` maps a saved `"openrouter"` to `"auto"`; the old
  `cleanup_openrouter_model` is dropped by serde.
- The live check (`live_mistral_models_answer`) calls Mistral directly
  with `mistral-small-latest` and `codestral-latest`.
