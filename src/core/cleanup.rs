use serde_json::json;
use std::time::{Duration, Instant};

/// The literal dictation cleanup layer system prompt (verbatim, user-provided).
const SYSTEM_PROMPT: &str = include_str!("../cleanup_prompt.txt");

/// The literal context-synthesis system prompt (verbatim, user-provided):
/// two sentences describing what the user is doing and what they are about
/// to dictate, used only as a formatting hint by the cleanup model.
const CONTEXT_PROMPT: &str = include_str!("../context_prompt.txt");

pub const OLLAMA_ENDPOINT: &str = "http://localhost:11434";
/// Filler-only sentinel the system prompt returns for empty/filler input.
pub const EMPTY_SENTINEL: &str = "EMPTY";
const CLEANUP_BUDGET: Duration = Duration::from_secs(2);
/// Extra cleanup time per 10 dictated words: long dictations take longer to
/// tidy, and a fixed 1.5 s timed out on 50+ words and pasted raw text.
const PER_10_WORDS: Duration = Duration::from_millis(400);
/// Most a dictation ever waits for cleanup.
const DICTATION_CAP: Duration = Duration::from_secs(6);

/// `base` plus 0.4 s per whole 10 words, capped at 6 s.
fn scaled_for(base: Duration, words: usize) -> Duration {
    (base + PER_10_WORDS * (words / 10) as u32).min(DICTATION_CAP)
}

/// Time limit for one voice-edit request (rewrites take longer than cleanup).
const EDIT_BUDGET: Duration = Duration::from_secs(8);
/// A whole code fix: enough for ~2,500 tokens from the local coder model.
const CODE_BUDGET: Duration = Duration::from_secs(120);
/// One cloud (Groq or Mistral) code request; past this the next provider takes over.
const CODE_CLOUD_TIMEOUT: Duration = Duration::from_secs(20);
pub const CODE_GROQ_MODEL: &str = "openai/gpt-oss-120b";
pub const CODE_OLLAMA_MODEL: &str = "qwen2.5-coder:7b";
pub const CODE_MISTRAL_MODEL: &str = "codestral-latest";
/// Context runs before the cleanup budget starts, so it gets its own short cap.
const CONTEXT_TIMEOUT: Duration = Duration::from_millis(1500);

/// One HTTP client for every provider call: reuses TCP/TLS connections, so
/// repeat calls skip the handshake. Timeouts are set per request.
pub(crate) fn http() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| ureq::AgentBuilder::new().build())
}

struct CleanupBudget {
    deadline: std::time::Instant,
    /// Per-request cap for the local Ollama call.
    ollama_timeout: Duration,
    /// Stop sequences for Ollama; dictation only (an edit may legitimately
    /// contain "Context:" or blank lines).
    ollama_stop: &'static [&'static str],
    /// Fixed Ollama output cap; `None` scales with the prompt (dictation).
    ollama_token_cap: Option<usize>,
    /// Per-request cap for a cloud call (Groq, Mistral).
    cloud_timeout: Duration,
    /// Ollama context window (`num_ctx`).
    ollama_num_ctx: usize,
    /// Ollama `keep_alive`: `None` keeps the model resident (-1, cleanup);
    /// code fixes pass "5m" so the 4.8 GB coder model is not pinned.
    ollama_keep_alive: Option<&'static str>,
    /// gpt-oss `reasoning_effort`.
    reasoning_effort: &'static str,
}

const DICTATION_STOP: &[&str] = &["</transcript>", "</Input>", "<Input>", "\n\n\n", "Context:"];

impl CleanupBudget {
    /// Dictation cleanup; limits grow with the transcript's word count.
    fn new(words: usize) -> Self {
        Self {
            deadline: std::time::Instant::now() + scaled_for(CLEANUP_BUDGET, words),
            ollama_timeout: scaled_for(OLLAMA_TIMEOUT, words),
            ollama_stop: DICTATION_STOP,
            ollama_token_cap: None,
            cloud_timeout: Duration::MAX,
            ollama_num_ctx: OLLAMA_NUM_CTX,
            ollama_keep_alive: None,
            reasoning_effort: "low",
        }
    }
    /// Edits rewrite a whole selection: far longer than tidying a sentence.
    fn for_edit() -> Self {
        Self {
            deadline: std::time::Instant::now() + EDIT_BUDGET,
            ollama_timeout: EDIT_BUDGET,
            ollama_stop: &[],
            ollama_token_cap: Some(400),
            cloud_timeout: Duration::MAX,
            ollama_num_ctx: OLLAMA_NUM_CTX,
            ollama_keep_alive: None,
            reasoning_effort: "low",
        }
    }
    /// Code fixes rewrite up to ~150 lines, locally at ~22 tokens/s.
    fn for_code() -> Self {
        Self {
            deadline: std::time::Instant::now() + CODE_BUDGET,
            ollama_timeout: CODE_BUDGET,
            ollama_stop: &[],
            ollama_token_cap: Some(2500),
            cloud_timeout: CODE_CLOUD_TIMEOUT,
            ollama_num_ctx: 8192,
            ollama_keep_alive: Some("5m"),
            reasoning_effort: "medium",
        }
    }
    fn ollama_options(&self, prompt: &str) -> serde_json::Value {
        json!({
            "temperature": 0.0,
            "num_predict": self.ollama_token_cap.unwrap_or_else(|| ollama_token_cap(prompt)),
            "num_ctx": self.ollama_num_ctx,
            "stop": self.ollama_stop,
        })
    }
    fn remaining(&self) -> Result<Duration, String> {
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            Err("cleanup time budget exhausted".into())
        } else {
            Ok(remaining)
        }
    }
}
/// Strict circuit-breaker for the local cleanup call: a hanging 1B model must
/// never block injection for seconds — timeout Err falls back to the
/// deterministic offline transcript in `clean_chain`. Sized for a warm 1B
/// model writing ~400 tokens; cold loads are handled by `warm_ollama`.
const OLLAMA_TIMEOUT: Duration = Duration::from_millis(1500);

/// Context window for cleanup: prompt (~700 tokens) + 60 s transcript + output
/// fits easily. Ollama's 64K default reserved ~10 GB for llama3.2:3b.
const OLLAMA_NUM_CTX: usize = 4096;

/// Output token cap that scales with the input, so long dictations are not
/// cut short (a fixed 100 truncated anything past ~70 words).
fn ollama_token_cap(prompt: &str) -> usize {
    (prompt.split_whitespace().count() * 2 + 32).clamp(100, 400)
}

fn tags_contain(tags: &serde_json::Value, model: &str) -> bool {
    tags["models"].as_array().is_some_and(|models| {
        models
            .iter()
            .filter_map(|m| m["name"].as_str())
            .any(|name| name == model || name.split(':').next() == Some(model))
    })
}

/// The model the app last asked Ollama to keep resident (startup, switch or
/// timeout warm-up), so a switch knows which pinned model to free.
static WARMED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Load `model` into Ollama memory, keep it resident, and prime the prompt
/// cache. Blocking; cold loads take seconds.
pub fn warm_ollama(model: &str) -> Result<(), String> {
    model.clone_into(&mut WARMED.lock().unwrap_or_else(|e| e.into_inner()));
    mark_ollama_used();
    http()
        .post(&format!("{OLLAMA_ENDPOINT}/api/generate"))
        .timeout(Duration::from_secs(60))
        .send_json(json!({
            "model": model,
            // Process the system prompt now so the first real cleanup reuses
            // Ollama's prompt cache (1.9 s cold vs 0.2 s cached, measured).
            "system": SYSTEM_PROMPT,
            "prompt": "ok",
            "stream": false,
            "keep_alive": -1,
            // Must match `ollama_chat`, or Ollama reloads the model on first use.
            "options": {"num_ctx": OLLAMA_NUM_CTX, "num_predict": 1},
        }))
        .map(|_| ())
        .map_err(|e| format!("ollama warm-up: {e}"))
}

/// Wall-clock ms of the last request sent to Ollama (0 = none yet).
static OLLAMA_USED_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The first cleanup after ~1 h idle took 1.21 s inside Ollama (its log),
/// against 0.2–0.3 s back to back, even with the model pinned.
const OLLAMA_IDLE_MS: u64 = 5 * 60 * 1000;

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn mark_ollama_used() {
    OLLAMA_USED_MS.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
}

/// On key press: if Ollama cleanup is on and Ollama has been idle a while,
/// wake the model in the background so it is fast by the time the user
/// stops speaking.
pub fn wake_ollama_if_idle(cfg: &crate::core::config::Config) {
    let last = OLLAMA_USED_MS.load(std::sync::atomic::Ordering::Relaxed);
    if cfg.cleanup_enabled
        && cfg.cleanup_provider == "ollama"
        && !cfg.cleanup_model.is_empty()
        && idle_long(last, now_ms())
    {
        let model = cfg.cleanup_model.clone();
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            match warm_ollama(&model) {
                Ok(()) => tracing::info!(
                    "ollama woken after idle in {}ms ({model})",
                    t0.elapsed().as_millis()
                ),
                Err(e) => tracing::warn!("{e}"),
            }
        });
    }
}

pub(crate) fn idle_long(last_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_ms) > OLLAMA_IDLE_MS
}

/// After a settings save: load the Ollama model in the background when it
/// changed, so the first cleanup after a switch is not a cold-load timeout.
pub fn warm_ollama_on_change(cfg: &crate::core::config::Config) {
    let mut last = WARMED.lock().unwrap_or_else(|e| e.into_inner());
    if !should_warm_on_change(&last, cfg) {
        return;
    }
    let previous = std::mem::replace(&mut *last, cfg.cleanup_model.clone());
    drop(last); // warm_ollama below takes the lock again
    let model = cfg.cleanup_model.clone();
    std::thread::spawn(move || {
        // keep_alive -1 pins models, so free the one switched away from.
        if !previous.is_empty() {
            let _ = unload_ollama(&previous);
        }
        match warm_ollama(&model) {
            Ok(()) => tracing::info!("ollama model loaded after switch ({model})"),
            Err(e) => tracing::warn!("{e}"),
        }
    });
}

fn unload_ollama(model: &str) -> Result<(), String> {
    http()
        .post(&format!("{OLLAMA_ENDPOINT}/api/generate"))
        .timeout(Duration::from_secs(5))
        .send_json(json!({"model": model, "keep_alive": 0}))
        .map(|_| ())
        .map_err(|e| format!("ollama unload: {e}"))
}

fn should_warm_on_change(last: &str, cfg: &crate::core::config::Config) -> bool {
    cfg.cleanup_enabled
        && cfg.cleanup_provider == "ollama"
        && !cfg.cleanup_model.is_empty()
        && cfg.cleanup_model != last
}

fn warm_ollama_in_background(model: &str) {
    static WARMING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARMING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let model = model.to_string();
    std::thread::spawn(move || {
        if let Err(e) = warm_ollama(&model) {
            tracing::warn!("{e}");
        }
        WARMING.store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

/// Provider chain (user-specified): Groq → Mistral → Ollama local →
/// deterministic output. Keys come from env first (`GROQ_API_KEY`,
/// `MISTRAL_API_KEY`), then `~/Library/Application Support/wiflow/keys.json`
/// (`groq_api_key` / `mistral_api_key` fields) — never stored in the repo.
pub fn groq_key() -> Option<String> {
    resolve_key(
        std::env::var("GROQ_API_KEY").ok(),
        &keys_file_path(),
        "groq_api_key",
    )
}

pub fn mistral_key() -> Option<String> {
    resolve_key(
        std::env::var("MISTRAL_API_KEY").ok(),
        &keys_file_path(),
        "mistral_api_key",
    )
}

fn resolve_key(env_value: Option<String>, path: &std::path::Path, field: &str) -> Option<String> {
    env_value
        .filter(|k| !k.is_empty())
        .or_else(|| key_from_file(path, field))
}

/// keys.json field reader in the app support dir. Empty strings count as
/// missing (hand-edited placeholders must not be sent as auth headers).
fn key_from_file(path: &std::path::Path, field: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v[field]
        .as_str()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

fn keys_file_path() -> std::path::PathBuf {
    crate::core::config::app_support_dir().join("keys.json")
}

/// Save one API key field (`groq_api_key` / `mistral_api_key`), preserving
/// the sibling field. Empty value clears the field. Atomic write (never
/// partial). Env vars still override the file at read time.
pub fn save_key(field: &str, value: &str) -> Result<(), String> {
    save_key_to(&keys_file_path(), field, value)
}

fn save_key_to(path: &std::path::Path, field: &str, value: &str) -> Result<(), String> {
    let mut map: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let v = value.trim();
    if v.is_empty() {
        map.remove(field);
    } else {
        map.insert(field.to_string(), serde_json::Value::String(v.to_string()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir keys: {e:?}"))?;
    }
    crate::core::config::atomic_write_json(path, &map)
}

/// Clear one API key field (sibling preserved).
pub fn clear_key(field: &str) -> Result<(), String> {
    save_key(field, "")
}

/// Installed local models for the Ollama picker, sorted/deduped. Empty when
/// Ollama is down (menu shows "not running"). Short timeout: menu builds on
/// the winit thread, so this must never hang.
pub fn list_ollama_models() -> Vec<String> {
    let Ok(resp) = http()
        .get(&format!("{OLLAMA_ENDPOINT}/api/tags"))
        .timeout(Duration::from_millis(500))
        .call()
    else {
        return Vec::new();
    };
    let v: serde_json::Value = resp.into_json().unwrap_or_default();
    let mut names: Vec<String> = v["models"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| m["name"].as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.dedup();
    names
}

/// Native secure key prompt (tray app has no windows): osascript `display
/// dialog … with hidden answer`. None on cancel/empty/failure.
pub fn prompt_for_key(title: &str, prompt: &str) -> Option<String> {
    let script = format!(
        "display dialog \"{prompt}\" default answer \"\" with hidden answer with title \"{title}\""
    );
    let out = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .ok()?;
    if !out.status.success() {
        return None; // Cancel pressed.
    }
    parse_dialog_text(&String::from_utf8_lossy(&out.stdout))
}

/// Where Groq API keys are created (needs the user's own sign-in).
pub const GROQ_KEYS_URL: &str = "https://console.groq.com/keys";

/// A Groq API key as copied from the Groq console: "gsk_" then 40–80
/// letters and digits, nothing around it. Callers trim first.
pub fn looks_like_groq_key(s: &str) -> bool {
    s.strip_prefix("gsk_").is_some_and(|rest| {
        (40..=80).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Save/Cancel dialog; true only when the user clicks Save.
pub fn confirm_save(prompt: &str) -> bool {
    let script = format!(
        "display dialog \"{prompt}\" buttons {{\"Cancel\", \"Save\"}} default button \"Save\" with title \"Wiflow\""
    );
    std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Parse osascript dialog stdout (`text returned:secret, button
/// returned:OK`). None when canceled or empty.
pub fn parse_dialog_text(out: &str) -> Option<String> {
    let (_, after) = out.split_once("text returned:")?;
    let val = after.split(", button returned:").next().unwrap_or(after);
    let v = val.trim().to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Result of the cleanup chain: cleaned text (input unchanged when every
/// provider failed) + user-facing issues (rate limits, missing model).
#[derive(Debug, Clone, PartialEq)]
pub struct CleanupOutcome {
    pub text: String,
    pub issues: Vec<String>,
}

/// Cleanup providers for the LLM cleanup layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    Groq,
    Mistral,
    Ollama,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Provider::Groq => "Groq",
            Provider::Mistral => "Mistral",
            Provider::Ollama => "Ollama",
        }
    }

    /// Quota-exhausted wording (differs per provider: rate limit vs credits).
    /// A 401 is a rejected key, not a quota, so it says what to fix instead.
    fn quota_issue(self, err: &str, fallback: Provider) -> String {
        let detail = match self {
            _ if status_is(err, 401) => {
                "rejected the API key (HTTP 401); update it in AI Keys & Models in the menu bar"
            }
            Provider::Groq | Provider::Mistral => "tokens/rate limit exhausted",
            Provider::Ollama => "quota exhausted",
        };
        format!(
            "{} {detail} — falling back to {}",
            self.name(),
            fallback.name()
        )
    }
}

/// Model id a provider uses (per-provider config field).
fn provider_model(p: Provider, cfg: &crate::core::config::Config) -> &str {
    match p {
        Provider::Groq => &cfg.cleanup_groq_model,
        Provider::Mistral => &cfg.cleanup_mistral_model,
        Provider::Ollama => &cfg.cleanup_model,
    }
}

/// Try one provider + model: key (env → keys.json) + HTTP call. Err carries a
/// user-facing reason (missing key, HTTP status, unparseable response).
fn try_provider_model(
    p: Provider,
    model: &str,
    transcript: &str,
    system: Option<&str>,
    budget: &CleanupBudget,
) -> Result<String, String> {
    let timeout = budget.remaining()?.min(budget.cloud_timeout);
    match p {
        Provider::Groq => {
            let key = groq_key()
                .ok_or("no Groq API key — set GROQ_API_KEY or add groq_api_key to keys.json")?;
            chat_completion(
                "https://api.groq.com/openai/v1/chat/completions",
                &key,
                model,
                transcript,
                system,
                budget.reasoning_effort,
                timeout,
            )
        }
        Provider::Mistral => {
            let key = mistral_key().ok_or(
                "no Mistral API key — set MISTRAL_API_KEY or add mistral_api_key to keys.json",
            )?;
            chat_completion(
                "https://api.mistral.ai/v1/chat/completions",
                &key,
                model,
                transcript,
                system,
                budget.reasoning_effort,
                timeout,
            )
        }
        Provider::Ollama => ollama_chat(transcript, system, model, budget),
    }
}

/// Model to retry with after the primary fails, if any. Only Groq retries:
/// the shared fallback setting holds a Groq model id (default
/// `qwen/qwen3.8-27b`), which Mistral rejects and Ollama does not have.
fn retry_model<'a>(p: Provider, primary: &str, fallback: &'a str) -> Option<&'a str> {
    (p == Provider::Groq && fallback != primary).then_some(fallback)
}

/// Explicit retry: after the primary model fails on a provider, retry the
/// SAME provider with `cleanup_fallback_model` before moving down the chain.
/// The fallback error stands when the fallback equals the primary.
/// Only Groq retries with the fallback model (see `retry_model`).
fn try_provider_with_retry(
    p: Provider,
    cfg: &crate::core::config::Config,
    transcript: &str,
    budget: &CleanupBudget,
) -> Result<String, String> {
    let primary = provider_model(p, cfg);
    match try_provider_model(p, primary, transcript, None, budget)
        .map(|t| sanitize_llm_response(&t, transcript))
    {
        Ok(t) => Ok(t),
        // 402 is account-wide: another model on the same key cannot help.
        Err(e) if status_is(&e, 402) => Err(e),
        Err(e) => match retry_model(p, primary, &cfg.cleanup_fallback_model) {
            Some(fallback) => {
                tracing::warn!("retry with fallback model {fallback}: {e}");
                try_provider_model(p, fallback, transcript, None, budget)
                    .map(|t| sanitize_llm_response(&t, transcript))
                    .map_err(|r| retry_error(e, r))
            }
            None => Err(e),
        },
    }
}

/// The error to report after a model retry also failed: a token limit on
/// the primary stays visible so `walk` can start a skip.
fn retry_error(primary: String, retry: String) -> String {
    if skip_for(&primary).is_some() && skip_for(&retry).is_none() {
        primary
    } else {
        retry
    }
}

fn has_key(p: Provider) -> bool {
    match p {
        Provider::Groq => groq_key().is_some(),
        Provider::Mistral => mistral_key().is_some(),
        Provider::Ollama => true,
    }
}

/// Providers to try, in order, for one cleanup or edit. `configured` is
/// `cleanup_provider`, `fallback` is `cleanup_limit_fallback`. Skipped and
/// keyless providers are left out; Ollama is never skipped and always last. The
/// bool is true when the first entry is the explicitly chosen provider:
/// its non-key, non-limit errors end the call (today's rule).
fn route(
    configured: &str,
    fallback: &str,
    has_key: impl Fn(Provider) -> bool,
    skipped: impl Fn(Provider) -> bool,
) -> (Vec<Provider>, bool) {
    let auto = |leave_out: Option<Provider>| -> Vec<Provider> {
        [Provider::Groq, Provider::Mistral]
            .into_iter()
            .filter(|&p| Some(p) != leave_out && has_key(p) && !skipped(p))
            .chain([Provider::Ollama])
            .collect()
    };
    let chosen = match configured {
        "groq" => Provider::Groq,
        "mistral" => Provider::Mistral,
        "ollama" => return (vec![Provider::Ollama], true),
        _ => return (auto(None), false),
    };
    let rest = if fallback == "auto" {
        auto(Some(chosen))
    } else {
        vec![Provider::Ollama]
    };
    // A chosen provider without a saved key falls back like a skipped one.
    if skipped(chosen) || !has_key(chosen) {
        (rest, false)
    } else {
        (std::iter::once(chosen).chain(rest).collect(), true)
    }
}

/// Try `order` until one provider succeeds. A token limit (429/402) calls
/// `on_limit(provider, skip time, next provider)`. With `strict`, the first
/// provider falls back only on key or limit errors. Issue texts match the
/// old chain. Err carries every failure, in order.
fn walk(
    order: &[Provider],
    strict: bool,
    issues: &mut Vec<String>,
    mut try_one: impl FnMut(Provider) -> Result<String, String>,
    mut on_limit: impl FnMut(Provider, Duration, Provider),
) -> Result<String, Vec<(Provider, String)>> {
    let mut failures = Vec::new();
    for (i, &p) in order.iter().enumerate() {
        let e = match try_one(p) {
            Ok(text) => return Ok(text),
            Err(e) => e,
        };
        tracing::warn!("{} cleanup failed: {e}", p.name().to_lowercase());
        let first_strict = strict && i == 0;
        let next = order
            .get(i + 1)
            .copied()
            .filter(|_| !first_strict || is_quota_error(&e));
        if let Some(d) = skip_for(&e) {
            on_limit(p, d, next.unwrap_or(Provider::Ollama));
        }
        match next {
            Some(n) if is_quota_error(&e) => issues.push(p.quota_issue(&e, n)),
            Some(n) => issues.push(format!(
                "{} failed ({e}) — falling back to {}",
                p.name(),
                n.name()
            )),
            None if first_strict => issues.push(format!("{} failed: {e}", p.name())),
            None => issues.push(format!("{} fallback failed: {e}", p.name())),
        }
        failures.push((p, e));
        if next.is_none() {
            break;
        }
    }
    Err(failures)
}

fn start_skip(p: Provider, d: Duration, next: Provider) {
    skips().start(p, d, Instant::now(), next);
}

fn route_for(cfg: &crate::core::config::Config) -> (Vec<Provider>, bool) {
    let now = Instant::now();
    route(
        &cfg.cleanup_provider,
        &cfg.cleanup_limit_fallback,
        has_key,
        |p| skips().is_skipped(p, now),
    )
}

/// Providers for a code fix: Groq, then Mistral, each only with a key and
/// not skipped, unless `provider` is "ollama"; Ollama always last.
fn code_route(
    provider: &str,
    has_key: impl Fn(Provider) -> bool,
    skipped: impl Fn(Provider) -> bool,
) -> Vec<Provider> {
    let cloud = provider != "ollama";
    [Provider::Groq, Provider::Mistral]
        .into_iter()
        .filter(|&p| cloud && has_key(p) && !skipped(p))
        .chain([Provider::Ollama])
        .collect()
}

/// Run the full provider chain. Never fails: worst case the input is
/// returned unchanged with issues recorded for the UI alert.
pub fn clean_chain(transcript: &str, cfg: &crate::core::config::Config) -> CleanupOutcome {
    let mut issues = Vec::new();
    if !cfg.cleanup_enabled || transcript.trim().is_empty() {
        return CleanupOutcome {
            text: transcript.to_string(),
            issues,
        };
    }
    let budget = CleanupBudget::new(plain_transcript_of(transcript).split_whitespace().count());
    let (order, strict) = route_for(cfg);
    let text = walk(
        &order,
        strict,
        &mut issues,
        |p| try_provider_with_retry(p, cfg, transcript, &budget),
        start_skip,
    )
    .ok();
    CleanupOutcome {
        text: text.unwrap_or_else(|| transcript.to_string()),
        issues,
    }
}

/// One edit, routed like dictation cleanup (skipped keys left out, the
/// fallback setting applies). A failed edit leaves the user's text alone
/// and says why.
pub fn edit_chat(
    system: &str,
    user: &str,
    cfg: &crate::core::config::Config,
) -> Result<String, String> {
    let budget = CleanupBudget::for_edit();
    let (order, strict) = route_for(cfg);
    walk(
        &order,
        strict,
        &mut Vec::new(),
        |p| try_provider_model(p, provider_model(p, cfg), user, Some(system), &budget),
        start_skip,
    )
    .map_err(|f| edit_error(&f))
}

/// One code fix: Groq gpt-oss-120b, then Mistral Codestral, then the local
/// coder model (see `code_route`). Any failure moves down the list; a token
/// limit starts the usual skip period.
pub fn code_chat(
    system: &str,
    user: &str,
    cfg: &crate::core::config::Config,
) -> Result<String, String> {
    let budget = CleanupBudget::for_code();
    let now = Instant::now();
    let order = code_route(&cfg.code_fix_provider, has_key, |p| {
        skips().is_skipped(p, now)
    });
    let model = |p| match p {
        Provider::Groq => CODE_GROQ_MODEL,
        Provider::Mistral => CODE_MISTRAL_MODEL,
        Provider::Ollama => CODE_OLLAMA_MODEL,
    };
    walk(
        &order,
        false,
        &mut Vec::new(),
        |p| try_provider_model(p, model(p), user, Some(system), &budget),
        start_skip,
    )
    .map_err(|f| edit_error(&f))
}

fn edit_error(failures: &[(Provider, String)]) -> String {
    failures
        .iter()
        .map(|(p, e)| format!("{} edit failed: {e}{}", p.name(), key_hint(e)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// One line per provider for the "Test API Keys" menu item: does each saved
/// key work? Makes a free authenticated GET (no tokens used); blocking, so
/// call it off the event loop.
pub fn check_keys() -> String {
    let probe = |url: &str, key: Option<String>| {
        key.map(|k| {
            http()
                .get(url)
                .timeout(Duration::from_secs(8))
                .set("Authorization", &format!("Bearer {k}"))
                .call()
                .map(|_| ())
                .map_err(|e| match e {
                    ureq::Error::Status(code, _) => format!("HTTP {code}"),
                    other => format!("{other}"),
                })
        })
    };
    [
        key_verdict(
            "Groq",
            probe("https://api.groq.com/openai/v1/models", groq_key()),
        ),
        key_verdict(
            "Mistral",
            probe("https://api.mistral.ai/v1/models", mistral_key()),
        ),
    ]
    .join("\n")
}

fn key_verdict(name: &str, result: Option<Result<(), String>>) -> String {
    match result {
        None => format!("{name}: not set"),
        Some(Ok(())) => format!("{name}: works"),
        Some(Err(e)) if e.contains("401") || e.contains("403") => {
            format!("{name}: rejected, paste a new key")
        }
        Some(Err(e)) => format!("{name}: couldn't check ({})", truncate(&e)),
    }
}

/// Finish reasons meaning the reply was cut short (Mistral adds the last two).
fn cut_off(reason: Option<&str>) -> bool {
    matches!(reason, Some("length" | "model_length" | "error"))
}

/// True when `err` carries this HTTP status ("HTTP 429 …"). Matching the
/// prefix keeps a Retry-After of 401 s from reading as a rejected key.
fn status_is(err: &str, code: u16) -> bool {
    err.contains(&format!("HTTP {code}"))
}

/// 429 (rate limit), 402 (payment/credits), or 401 (quota/auth exhausted).
pub fn is_quota_error(err: &str) -> bool {
    status_is(err, 429) || status_is(err, 402) || status_is(err, 401)
}

/// Error text for an HTTP status. A numeric Retry-After is kept so the
/// skip period can use it; a date form is ignored (60 s default applies).
fn status_error(code: u16, retry_after: Option<&str>) -> String {
    match retry_after.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(s) => format!("HTTP {code} (retry after {s}s)"),
        None => format!("HTTP {code}"),
    }
}

const DEFAULT_SKIP: Duration = Duration::from_secs(60);
const MAX_SKIP: Duration = Duration::from_secs(3600);

/// How long to skip a provider after this error: only token or credit
/// limits (429/402) count; a rejected key (401) does not fix itself in time.
/// 429: its Retry-After, at least 60 s; 402 (no credits): the maximum.
fn skip_for(err: &str) -> Option<Duration> {
    if !(status_is(err, 429) || status_is(err, 402)) {
        return None;
    }
    if status_is(err, 402) {
        return Some(MAX_SKIP);
    }
    let secs = err
        .split_once("(retry after ")
        .and_then(|(_, rest)| rest.split_once("s)"))
        .and_then(|(n, _)| n.parse::<u64>().ok());
    Some(
        secs.map_or(DEFAULT_SKIP, Duration::from_secs)
            .clamp(DEFAULT_SKIP, MAX_SKIP),
    )
}

/// Cloud providers skipped after a token limit, until the limit resets,
/// plus the one notice to show when a skip period starts. Memory only.
#[derive(Debug, Default)]
struct Skips {
    until: Vec<(Provider, Instant)>,
    notice: Option<String>,
}

impl Skips {
    fn is_skipped(&self, p: Provider, now: Instant) -> bool {
        self.until.iter().any(|&(q, t)| q == p && now < t)
    }

    /// Skip `p` for `d` from `now`; `next` is what is used meanwhile.
    fn start(&mut self, p: Provider, d: Duration, now: Instant, next: Provider) {
        if p == Provider::Ollama {
            return;
        }
        self.until.retain(|&(q, _)| q != p);
        self.until.push((p, now + d));
        self.notice = Some(format!(
            "{} is out of tokens; using {} for about {} min.",
            p.name(),
            next.name(),
            d.as_secs().div_ceil(60).max(1)
        ));
    }
}

static SKIPS: std::sync::Mutex<Skips> = std::sync::Mutex::new(Skips {
    until: Vec::new(),
    notice: None,
});

fn skips() -> std::sync::MutexGuard<'static, Skips> {
    SKIPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The notice from a skip period that just started, once.
pub fn take_limit_notice() -> Option<String> {
    skips().notice.take()
}

/// Tells the user what to fix when a provider rejects the API key.
fn key_hint(err: &str) -> &'static str {
    if status_is(err, 401) {
        " (API key rejected; update it in AI Keys & Models in the menu bar)"
    } else {
        ""
    }
}

/// Request body for an OpenAI-compatible chat completion.
fn chat_body(
    model: &str,
    user_content: &str,
    system: Option<&str>,
    reasoning_effort: &str,
) -> serde_json::Value {
    let mut body = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": system.unwrap_or(SYSTEM_PROMPT)},
            {"role": "user", "content": user_content}
        ],
        "temperature": 0.0,
    });
    // gpt-oss reasons at "medium" by default; cleanup asks for "low".
    if model.contains("gpt-oss") {
        body["reasoning_effort"] = json!(reasoning_effort);
    }
    body
}

/// OpenAI-compatible chat completion (Groq + Mistral share the shape).
/// `system: None` uses the cleanup SYSTEM_PROMPT (existing behavior).
fn chat_completion(
    url: &str,
    key: &str,
    model: &str,
    user_content: &str,
    system: Option<&str>,
    reasoning_effort: &str,
    timeout: Duration,
) -> Result<String, String> {
    let body = chat_body(model, user_content, system, reasoning_effort);
    let resp = http()
        .post(url)
        .timeout(timeout)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .send_json(body)
        .map_err(|e| match e {
            ureq::Error::Status(code, resp) => status_error(code, resp.header("retry-after")),
            other => format!("{other}"),
        })?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("bad json: {e:?}"))?;
    if cut_off(v["choices"][0]["finish_reason"].as_str()) {
        return Err("cleanup output truncated".into());
    }
    v["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| format!("unparseable response: {}", truncate(&v.to_string())))
}

fn ollama_chat(
    prompt: &str,
    system: Option<&str>,
    model: &str,
    budget: &CleanupBudget,
) -> Result<String, String> {
    // One bounded readiness request; share the budget with generation and retries.
    let response = http()
        .get(&format!("{OLLAMA_ENDPOINT}/api/tags"))
        .timeout(budget.remaining()?.min(Duration::from_millis(200)))
        .call()
        .map_err(|_| {
            "Ollama not running — install from ollama.com and run `ollama serve`".to_string()
        })?;
    let models: serde_json::Value = response
        .into_json()
        .map_err(|e| format!("bad Ollama models: {e}"))?;
    if !tags_contain(&models, model) {
        return Err(format!("model not installed — run `ollama pull {model}`"));
    }
    let resp = http()
        .post(&format!("{OLLAMA_ENDPOINT}/api/generate"))
        .timeout(budget.remaining()?.min(budget.ollama_timeout))
        .set("Content-Type", "application/json")
        .send_json(json!({
            "model": model,
            "system": system.unwrap_or(SYSTEM_PROMPT),
            "prompt": prompt,
            "stream": false,
            // Hardened for 1B SLMs: deterministic, generation-capped, stops
            // the moment the model reaches for XML or a new section.
            "options": budget.ollama_options(prompt),
            // Keep weights resident in unified memory (no reload latency).
            "keep_alive": budget.ollama_keep_alive.map_or(json!(-1), |k| json!(k)),
        }))
        .map_err(|e| {
            // A timeout almost always means the model was unloaded (3.4 s cold
            // vs 0.12 s warm, measured): reload it so the next call is fast.
            // Not for code fixes: that would pin the coder model in memory.
            if budget.ollama_keep_alive.is_none() {
                warm_ollama_in_background(model);
            }
            format!("generate failed: {e:?}")
        })?;
    mark_ollama_used();
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("bad json: {e:?}"))?;
    // Hit the token cap: a cut-off sentence is worse than the raw transcript.
    if v["done_reason"] == "length" {
        return Err("cleanup output truncated".into());
    }
    v["response"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| format!("unparseable response: {}", truncate(&v.to_string())))
}

/// Background check: is Ollama running AND is the model pulled?
/// Returns Err with user-facing guidance (the "tell the user to install" path).
pub fn check_ollama_ready(model: &str) -> Result<(), String> {
    if !ollama_reachable() {
        return Err("Ollama not running — install from ollama.com and run `ollama serve`".into());
    }
    if !ollama_model_installed(model) {
        return Err(format!("model not installed — run `ollama pull {model}`"));
    }
    Ok(())
}

fn ollama_reachable() -> bool {
    http()
        .get(&format!("{OLLAMA_ENDPOINT}/api/tags"))
        .timeout(Duration::from_secs(2))
        .call()
        .is_ok()
}

fn ollama_model_installed(model: &str) -> bool {
    match http()
        .get(&format!("{OLLAMA_ENDPOINT}/api/tags"))
        .timeout(Duration::from_secs(2))
        .call()
    {
        Ok(resp) => tags_contain(&resp.into_json().unwrap_or_default(), model),
        Err(_) => false,
    }
}

/// True when the cleaned text is the filler-only sentinel (or empty).
pub fn is_filler_result(cleaned: &str) -> bool {
    cleaned.trim() == EMPTY_SENTINEL || cleaned.trim().is_empty()
}

/// Flat, SLM-safe cleanup input: small models (1B–3B) echo nested XML back
/// into the output (`<Input>`, `<transcript>`…), so no angle-bracket tags
/// here. Non-empty, non-vague context → `[Context: …]` header + plain
/// `Transcript to clean:` line; otherwise the bare transcript.
pub fn format_cleanup_input(context: Option<&str>, transcript: &str) -> String {
    match context {
        Some(c) if !is_vague_context(c) => format!(
            "[Context: {}]\nTranscript to clean: {}",
            c.trim(),
            transcript
        ),
        _ => transcript.to_string(),
    }
}

/// Vague/placeholder context carries no signal — injecting it only confuses
/// the cleanup model (and gives 1B models scaffolding to echo), so the
/// caller passes the plain transcript instead. Besides exact placeholders,
/// synthesized paragraphs hedging on 2+ markers ("unknown field… not
/// visible… unclear") count as vague; a single marker inside otherwise
/// concrete text is kept.
fn is_vague_context(c: &str) -> bool {
    let t = c.trim();
    if t.is_empty() {
        return true;
    }
    let l = t.to_ascii_lowercase();
    if matches!(l.as_str(), "unknown" | "generic" | "n/a" | "none" | "empty") {
        return true;
    }
    const HEDGES: &[&str] = &[
        "unknown",
        "unclear",
        "not visible",
        "no specific",
        "not clear",
        "not shown",
        "cannot see",
        "can't see",
        "no names",
        "nothing visible",
    ];
    HEDGES.iter().filter(|m| l.contains(*m)).count() >= 2
}

/// Vague frontmost-app names: synthesizing context for these burns a second
/// sequential LLM call for zero signal, so skip it (cleanup proceeds alone).
pub(crate) fn is_vague_app(app: &str) -> bool {
    let t = app.trim();
    if t.is_empty() {
        return true;
    }
    matches!(
        t.to_ascii_lowercase().as_str(),
        "unknown" | "generic" | "n/a" | "none"
    )
}

/// Post-LLM sanitizer: strips the pseudo-XML / chatty wrappers lightweight
/// local models emit, so broken tags never reach the user's document.
///
/// Pipeline: extract `<transcript>` (else `<translated>`) inner → drop code
/// fences → strip every remaining `<…>` tag → strip preamble line/prefix →
/// strip surrounding quotes. `EMPTY` passes through (caller drops filler);
/// empty / non-alphanumeric / runaway-long results fall back to the plain
/// (header-stripped) transcript instead of injecting garbage.
pub fn sanitize_llm_response(raw: &str, fallback_transcript: &str) -> String {
    let fallback = plain_transcript_of(fallback_transcript);
    let mut text = raw.trim().to_string();
    if text.is_empty() {
        return fallback;
    }
    // 1. Most relevant tagged payload wins (1B models wrap + continue tags).
    if let Some(inner) =
        extract_tag_inner(&text, "transcript").or_else(|| extract_tag_inner(&text, "translated"))
    {
        text = inner;
    }
    // 2. Code fences (``` … ```) — block or stray.
    if text.contains("```") {
        text = text.replace("```", "");
        text = text.trim().to_string();
    }
    // 3. Scaffolding blocks (<context>…</context>) go whole — their inner
    // notes are hints, not dictation. All other leftover <…> tags are then
    // stripped but their inner text kept (</Input>, stray <transcript>…).
    text = remove_tag_blocks(&text, "context");
    text = strip_tags(&text);
    text = text.trim().to_string();
    // 4. Echoed scaffolding (our flat "[Context: …]" header + "Transcript to
    // clean:" label) and conversational preamble ("Here is the cleaned
    // text:", "Cleaned: …"). Looped: preamble can sit above the header.
    for _ in 0..3 {
        let next = strip_flat_header(&strip_preamble(&text));
        if next == text {
            break;
        }
        text = next;
    }
    // 5. Surrounding quotes ('…', "…", “…”).
    text = strip_surrounding_quotes(&text).trim().to_string();
    if text.is_empty() {
        return fallback;
    }
    // Sentinel stays sentinel — the caller treats it as drop, not inject.
    if text == EMPTY_SENTINEL {
        return text;
    }
    // Corrupted: no word characters at all (only punctuation/symbols left).
    if !text.chars().any(|c| c.is_alphanumeric()) {
        return fallback;
    }
    // Runaway hallucination: far longer than what went in (cleanup only
    // fixes punctuation/caps — it never grows the text several-fold).
    if !fallback.is_empty() && text.len() > fallback.len().saturating_mul(4).max(200) {
        return fallback;
    }
    text
}

/// Case-insensitive first `<tag>…</tag>` inner text (trimmed). None when the
/// pair is missing.
fn extract_tag_inner(hay: &str, tag: &str) -> Option<String> {
    let lower = hay.to_ascii_lowercase();
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = lower.find(open.as_str())?;
    let content_start = s + open.len();
    let e = lower[content_start..].find(close.as_str())?;
    Some(hay[content_start..content_start + e].trim().to_string())
}

/// Delete every `<tag>…</tag>` block including its inner text
/// (case-insensitive; unclosed opener deletes through end of string).
fn remove_tag_blocks(s: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = s.to_string();
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(s0) = lower.find(open.as_str()) else {
            break;
        };
        let from = s0 + open.len();
        let e0 = match lower[from..].find(close.as_str()) {
            Some(e) => from + e + close.len(),
            None => out.len(),
        };
        out = format!("{} {}", &out[..s0], &out[e0..]);
    }
    out
}

/// Remove every `<…>` span; a `<` with no closing `>` is kept literally
/// ("a < b" survives).
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        match rest[lt..].find('>') {
            Some(gt) => rest = &rest[lt + gt + 1..],
            None => {
                out.push_str(&rest[lt..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Drop (or unwrap) a leading preamble line: "Here is the cleaned text:",
/// "Cleaned transcript: …", "Cleaned: \"hi\"", "Transcript: …". When the
/// prefix carries the payload after a colon it is kept, otherwise the bare
/// label line is dropped.
fn strip_preamble(s: &str) -> String {
    let mut text = s.to_string();
    for _ in 0..2 {
        let Some(nl) = text.find('\n') else { break };
        let (first, rest) = (&text[..nl], text[nl + 1..].trim_start().to_string());
        let fl = first.trim().to_ascii_lowercase();
        let is_label = fl.starts_with("here is")
            || fl.starts_with("here's")
            || fl.starts_with("cleaned")
            || fl.starts_with("transcript")
            || fl.starts_with("translated")
            || fl.starts_with("translation")
            || fl.starts_with("output")
            || fl.starts_with("result");
        if !is_label {
            // Bare trailing label ("Transcript:") with payload below.
            if first.trim().len() <= 60 && first.trim().ends_with(':') {
                text = rest;
                continue;
            }
            break;
        }
        if let Some(colon) = first.find(':') {
            let after = first[colon + 1..].trim();
            text = if after.is_empty() {
                rest
            } else {
                format!("{after}\n{rest}").trim().to_string()
            };
        } else {
            text = rest;
        }
    }
    // Single-line "Cleaned: hello" (no newline to split on).
    if !text.contains('\n') {
        let tl = text.to_ascii_lowercase();
        for prefix in [
            "cleaned transcript:",
            "cleaned text:",
            "cleaned:",
            "transcript:",
            "output:",
            "result:",
        ] {
            if tl.starts_with(prefix) {
                text = text[prefix.len()..].trim().to_string();
                break;
            }
        }
        if tl.starts_with("here is") || tl.starts_with("here's") {
            if let Some(colon) = text.find(':') {
                text = text[colon + 1..].trim().to_string();
            }
        }
    }
    text.trim().to_string()
}

/// Strip our own echoed input scaffolding: a leading "[Context: …]" header
/// (drop through the closing bracket; unclosed → drop the first line, or
/// everything when header-only) plus the "Transcript to clean:" label (any
/// case). Payload after the label is kept.
fn strip_flat_header(s: &str) -> String {
    let mut text = s.trim_start().to_string();
    if text.to_ascii_lowercase().starts_with("[context:") {
        if let Some(end) = text.find(']') {
            text = text[end + 1..].trim_start().to_string();
        } else if let Some(nl) = text.find('\n') {
            text = text[nl + 1..].trim_start().to_string();
        } else {
            return String::new();
        }
    }
    const LABEL: &str = "transcript to clean:";
    if text.to_ascii_lowercase().starts_with(LABEL) {
        text = text[LABEL.len()..].trim_start().to_string();
    }
    text
}

/// Strip one pair of surrounding quotes: "…" '…' “…” ‘…’.
pub(crate) fn strip_surrounding_quotes(s: &str) -> String {
    let t = s.trim();
    let pairs: &[(&str, &str)] = &[("\"", "\""), ("'", "'"), ("“", "”"), ("‘", "’")];
    for (o, c) in pairs {
        if t.len() >= o.len() + c.len() && t.starts_with(o) && t.ends_with(c) {
            return t[o.len()..t.len() - c.len()].trim().to_string();
        }
    }
    t.to_string()
}

/// Plain transcript for fallback: strips our own `[Context: …]` header (and
/// the legacy `<context>`/`<transcript>` wrappers) so a fallback never
/// injects formatting scaffolding.
fn plain_transcript_of(input: &str) -> String {
    let t = input.trim();
    if let Some(pos) = t.to_ascii_lowercase().find("transcript to clean:") {
        return t[pos + "transcript to clean:".len()..].trim().to_string();
    }
    if t.contains('<') {
        if let Some(inner) = extract_tag_inner(t, "transcript") {
            let rest = strip_tags(&inner);
            if !rest.trim().is_empty() {
                return rest.trim().to_string();
            }
        }
        let stripped = strip_tags(t).trim().to_string();
        if !stripped.is_empty() {
            return stripped;
        }
    }
    t.to_string()
}

/// Two-sentence context via the context model. "" when disabled, no/vague
/// app name, no cloud key, or any failure — never invent (the cleanup
/// proceeds without it). Cloud-only on purpose: on all-local setups a second
/// sequential 1B call costs ~1s and yields hedge-filled text ("unknown
/// field… unclear") that confuses the cleanup SLM, so it is skipped and the
/// plain transcript goes to cleanup.
pub fn synthesize_context(app_name: Option<&str>, cfg: &crate::core::config::Config) -> String {
    synthesize_context_with_key(app_name, cfg, groq_key())
}

/// Key-injected core (testable without touching env/keys.json or network).
fn synthesize_context_with_key(
    app_name: Option<&str>,
    cfg: &crate::core::config::Config,
    key: Option<String>,
) -> String {
    let Some(app) = app_name.filter(|a| !is_vague_app(a)) else {
        return String::new();
    };
    if !cfg.context_enabled {
        return String::new();
    }
    let Some(key) = key else {
        return String::new();
    };
    if skips().is_skipped(Provider::Groq, Instant::now()) {
        return String::new();
    }
    // The answer depends only on (app, model), so each pair costs one call
    // per process. Failures are not cached; the next dictation retries.
    static CACHE: std::sync::Mutex<Vec<(String, String, String)>> =
        std::sync::Mutex::new(Vec::new());
    let hit = |c: &(String, String, String)| c.0 == app && c.1 == cfg.context_model;
    if let Some(c) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|c| hit(c))
    {
        return c.2.clone();
    }
    let prompt = format!("App: {app}");
    if let Ok(text) = chat_completion(
        "https://api.groq.com/openai/v1/chat/completions",
        &key,
        &cfg.context_model,
        &prompt,
        Some(CONTEXT_PROMPT),
        "low",
        CONTEXT_TIMEOUT,
    ) {
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).push((
            app.to_string(),
            cfg.context_model.clone(),
            text.clone(),
        ));
        return text;
    }
    String::new()
}

fn truncate(s: &str) -> String {
    if s.len() > 200 {
        let mut end = 200;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_groq_retries_with_the_fallback_model() {
        assert_eq!(retry_model(Provider::Groq, "a", "b"), Some("b"));
        assert_eq!(
            retry_model(Provider::Mistral, "a", "b"),
            None,
            "the shared fallback is a Groq model id"
        );
        assert_eq!(
            retry_model(Provider::Groq, "a", "a"),
            None,
            "same model: no retry"
        );
        assert_eq!(
            retry_model(Provider::Ollama, "llama3.2:3b", "qwen/qwen3.8-27b"),
            None,
            "the shared fallback is a cloud model id, never installed in Ollama"
        );
    }

    use Provider::{Groq, Mistral, Ollama};

    #[test]
    fn route_without_limits_matches_todays_order() {
        let keys = |_: Provider| true;
        let no_keys = |_: Provider| false;
        let free = |_: Provider| false;
        assert_eq!(
            route("auto", "ollama", keys, free),
            (vec![Groq, Mistral, Ollama], false)
        );
        // OpenRouter was removed: a stray "openrouter" behaves as auto.
        assert_eq!(
            route("openrouter", "ollama", keys, free),
            (vec![Groq, Mistral, Ollama], false)
        );
        assert_eq!(route("", "auto", no_keys, free), (vec![Ollama], false));
        assert_eq!(
            route("groq", "ollama", keys, free),
            (vec![Groq, Ollama], true)
        );
        assert_eq!(route("ollama", "auto", keys, free), (vec![Ollama], true));
        assert_eq!(
            route("mistral", "auto", keys, free),
            (vec![Mistral, Groq, Ollama], true)
        );
        assert_eq!(
            route("groq", "bogus", keys, free),
            (vec![Groq, Ollama], true)
        );
    }

    #[test]
    fn route_leaves_out_skipped_providers() {
        let keys = |_: Provider| true;
        let groq_limited = |p: Provider| p == Groq;
        assert_eq!(
            route("groq", "ollama", keys, groq_limited),
            (vec![Ollama], false)
        );
        assert_eq!(
            route("groq", "auto", keys, groq_limited),
            (vec![Mistral, Ollama], false)
        );
        assert_eq!(
            route("auto", "ollama", keys, groq_limited),
            (vec![Mistral, Ollama], false)
        );
        assert_eq!(
            route("groq", "auto", |p| p != Mistral, groq_limited),
            (vec![Ollama], false)
        );
    }

    #[test]
    fn route_explicit_provider_without_a_key_falls_back() {
        let no_skips = |_: Provider| false;
        assert_eq!(
            route("mistral", "ollama", |p| p != Mistral, no_skips),
            (vec![Ollama], false)
        );
        assert_eq!(
            route("mistral", "auto", |p| p != Mistral, no_skips),
            (vec![Groq, Ollama], false)
        );
        assert_eq!(
            route("groq", "auto", |p| p != Groq, no_skips),
            (vec![Mistral, Ollama], false)
        );
    }

    #[test]
    fn route_auto_with_only_a_groq_key() {
        assert_eq!(
            route("auto", "ollama", |p| p == Groq, |_| false),
            (vec![Groq, Ollama], false)
        );
    }

    #[test]
    fn retry_error_keeps_a_limit_from_the_primary() {
        let limit = "HTTP 429 (retry after 90s)".to_string();
        assert_eq!(retry_error(limit.clone(), "timeout".into()), limit);
        assert_eq!(retry_error("HTTP 500".into(), "timeout".into()), "timeout");
        assert_eq!(
            retry_error(limit, "HTTP 402".into()),
            "HTTP 402".to_string()
        );
    }

    #[test]
    fn edit_error_names_every_failed_provider() {
        let e = edit_error(&[
            (Groq, "HTTP 401".into()),
            (Ollama, "Ollama not running".into()),
        ]);
        assert_eq!(
            e,
            "Groq edit failed: HTTP 401 (API key rejected; update it in AI Keys & Models in the menu bar); Ollama edit failed: Ollama not running"
        );
    }

    #[test]
    fn walk_records_limits_and_keeps_issue_texts() {
        let mut issues = Vec::new();
        let mut limits = Vec::new();
        let out = walk(
            &[Groq, Ollama],
            false,
            &mut issues,
            |p| match p {
                Groq => Err("HTTP 429 (retry after 12s)".into()),
                _ => Ok("clean".into()),
            },
            |p, d, next| limits.push((p, d, next)),
        );
        assert_eq!(out, Ok("clean".to_string()));
        assert_eq!(limits, [(Groq, Duration::from_secs(60), Ollama)]);
        assert_eq!(
            issues,
            ["Groq tokens/rate limit exhausted — falling back to Ollama"]
        );
    }

    #[test]
    fn walk_moves_from_a_limited_groq_to_mistral() {
        let mut issues = Vec::new();
        let mut limits = Vec::new();
        let out = walk(
            &[Groq, Mistral, Ollama],
            false,
            &mut issues,
            |p| match p {
                Groq => Err("HTTP 429 (retry after 30s)".into()),
                _ => Ok("fixed".into()),
            },
            |p, d, next| limits.push((p, d, next)),
        );
        assert_eq!(out, Ok("fixed".to_string()));
        assert_eq!(limits, [(Groq, Duration::from_secs(60), Mistral)]);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("falling back to Mistral"), "{issues:?}");
    }

    #[test]
    fn cut_off_reasons_count_as_truncation() {
        for r in ["length", "model_length", "error"] {
            assert!(cut_off(Some(r)), "{r}");
        }
        assert!(!cut_off(Some("stop")) && !cut_off(None));
    }

    #[test]
    fn walk_explicit_provider_falls_back_only_on_key_or_limit_errors() {
        let mut tried = Vec::new();
        let mut issues = Vec::new();
        let out = walk(
            &[Groq, Ollama],
            true,
            &mut issues,
            |p| {
                tried.push(p);
                Err("HTTP 500".into())
            },
            |_, _, _| panic!("500 is not a limit"),
        );
        assert_eq!(out, Err(vec![(Groq, "HTTP 500".to_string())]));
        assert_eq!(tried, [Groq]);
        assert_eq!(issues, ["Groq failed: HTTP 500"]);

        let mut issues = Vec::new();
        let out = walk(
            &[Groq, Ollama],
            true,
            &mut issues,
            |p| match p {
                Groq => Err("HTTP 401".into()),
                _ => Err("down".into()),
            },
            |_, _, _| panic!("401 starts no skip"),
        );
        assert_eq!(
            out,
            Err(vec![
                (Groq, "HTTP 401".to_string()),
                (Ollama, "down".to_string())
            ])
        );
        assert_eq!(issues.len(), 2);
        assert!(issues[0].contains("API key"), "{issues:?}");
        assert_eq!(issues[1], "Ollama fallback failed: down");
    }

    #[test]
    fn edit_budget_allows_long_rewrites_and_dictation_keeps_its_limits() {
        let edit = CleanupBudget::for_edit();
        assert!(edit.remaining().unwrap() > Duration::from_secs(5));
        assert_eq!(edit.ollama_timeout, EDIT_BUDGET);
        assert_eq!(CleanupBudget::new(0).ollama_timeout, OLLAMA_TIMEOUT);
    }

    #[test]
    fn edit_ollama_options_have_no_stop_list_and_full_cap() {
        let short = "ship it";
        let edit = CleanupBudget::for_edit().ollama_options(short);
        assert_eq!(edit["num_predict"], 400);
        assert_eq!(edit["stop"], json!([]));
        let dict = CleanupBudget::new(0).ollama_options(short);
        assert_eq!(dict["num_predict"], 100);
        assert_eq!(dict["stop"][4], "Context:");
        assert_eq!(dict["stop"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn cleanup_budget_is_shared_and_exhaustion_is_explicit() {
        let budget = CleanupBudget::new(0);
        let first = budget.remaining().unwrap();
        assert!(first <= CLEANUP_BUDGET);
        assert!(budget.remaining().unwrap() <= first);
        let expired = CleanupBudget {
            deadline: std::time::Instant::now() - Duration::from_millis(1),
            ..CleanupBudget::new(0)
        };
        assert_eq!(
            expired.remaining().unwrap_err(),
            "cleanup time budget exhausted"
        );
    }

    #[test]
    fn dictation_time_grows_with_length_and_caps() {
        assert_eq!(scaled_for(OLLAMA_TIMEOUT, 0), OLLAMA_TIMEOUT);
        assert_eq!(
            scaled_for(OLLAMA_TIMEOUT, 9),
            OLLAMA_TIMEOUT,
            "under 10 words: unchanged"
        );
        assert_eq!(scaled_for(OLLAMA_TIMEOUT, 50), Duration::from_millis(3500));
        assert_eq!(scaled_for(CLEANUP_BUDGET, 50), Duration::from_millis(4000));
        assert_eq!(scaled_for(OLLAMA_TIMEOUT, 500), DICTATION_CAP);
        let long = CleanupBudget::new(150);
        assert_eq!(long.ollama_timeout, DICTATION_CAP);
        assert!(long.remaining().unwrap() > Duration::from_secs(5));
        assert_eq!(CleanupBudget::new(3).ollama_timeout, OLLAMA_TIMEOUT);
    }

    #[test]
    fn cleanup_time_counts_only_dictated_words() {
        let input = format_cleanup_input(
            Some("The user is writing an email to a colleague about the budget."),
            "ship it",
        );
        assert_eq!(plain_transcript_of(&input).split_whitespace().count(), 2);
    }

    #[test]
    fn wakes_only_after_five_idle_minutes() {
        let min = 60 * 1000;
        assert!(idle_long(0, 10 * min), "never used yet");
        assert!(!idle_long(10 * min, 14 * min));
        assert!(idle_long(10 * min, 16 * min));
        assert!(!idle_long(20 * min, 10 * min), "clock went back");
    }

    #[test]
    fn warms_only_when_ollama_model_changes() {
        let mut cfg = crate::core::config::Config {
            cleanup_enabled: true,
            cleanup_provider: "ollama".into(),
            cleanup_model: "llama3.2:3b".into(),
            ..Default::default()
        };
        assert!(should_warm_on_change("", &cfg));
        assert!(should_warm_on_change("llama3.2:1b", &cfg));
        assert!(!should_warm_on_change("llama3.2:3b", &cfg));
        cfg.cleanup_provider = "groq".into();
        assert!(!should_warm_on_change("", &cfg));
        cfg.cleanup_provider = "ollama".into();
        cfg.cleanup_enabled = false;
        assert!(!should_warm_on_change("", &cfg));
    }

    #[test]
    fn ollama_token_cap_scales_with_input() {
        assert_eq!(ollama_token_cap("ship it"), 100);
        assert_eq!(ollama_token_cap(&"word ".repeat(100)), 232);
        assert_eq!(ollama_token_cap(&"word ".repeat(1000)), 400);
    }

    #[test]
    fn tags_match_exact_or_untagged_name() {
        let tags = json!({"models": [{"name": "llama3.2:1b"}]});
        assert!(tags_contain(&tags, "llama3.2:1b"));
        assert!(tags_contain(&tags, "llama3.2"));
        assert!(!tags_contain(&tags, "qwen/qwen3.8-27b"));
        assert!(!tags_contain(&json!({}), "llama3.2"));
    }

    #[test]
    fn provider_diagnostics_preserve_utf8_boundaries() {
        let text = "界".repeat(100);
        assert_eq!(truncate(&text), format!("{}…", "界".repeat(66)));
    }

    #[test]
    fn test_is_quota_error() {
        assert!(is_quota_error("HTTP 429"));
        assert!(is_quota_error("HTTP 402"));
        assert!(is_quota_error("HTTP 401"));
        assert!(!is_quota_error("HTTP 500"));
        assert!(!is_quota_error("network down"));
    }

    #[test]
    fn limit_errors_set_a_skip_time() {
        for (e, secs) in [
            ("HTTP 429 (retry after 12s)", 60),
            ("HTTP 429 (retry after 90s)", 90),
            ("HTTP 429", 60),
            ("HTTP 429 (retry after 0s)", 60),
            ("HTTP 429 (retry after 99999s)", 3600),
            ("HTTP 402", 3600),
            ("HTTP 402 (retry after 30s)", 3600),
        ] {
            assert_eq!(skip_for(e), Some(Duration::from_secs(secs)), "{e}");
        }
        for e in ["HTTP 401", "HTTP 500", "timeout", "model not installed"] {
            assert_eq!(skip_for(e), None, "{e}");
        }
    }

    #[test]
    fn status_errors_keep_retry_after_seconds_only() {
        assert_eq!(
            status_error(429, Some(" 12 ")),
            "HTTP 429 (retry after 12s)"
        );
        assert_eq!(
            status_error(429, Some("Wed, 21 Oct 2026 07:28:00 GMT")),
            "HTTP 429"
        );
        assert_eq!(status_error(500, None), "HTTP 500");
        // A wait of 401 s is a limit, not a rejected key.
        let e = status_error(429, Some("401"));
        assert!(!status_is(&e, 401) && status_is(&e, 429), "{e}");
        assert!(!Provider::Groq
            .quota_issue(&e, Provider::Ollama)
            .contains("API key"));
    }

    #[test]
    fn skip_period_ends_and_names_the_fallback() {
        let now = Instant::now();
        let mut s = Skips::default();
        s.start(
            Provider::Groq,
            Duration::from_secs(12),
            now,
            Provider::Ollama,
        );
        assert!(s.is_skipped(Provider::Groq, now + Duration::from_secs(11)));
        assert!(!s.is_skipped(Provider::Groq, now + Duration::from_secs(12)));
        assert!(!s.is_skipped(Provider::Mistral, now));
        assert_eq!(
            s.notice.take().as_deref(),
            Some("Groq is out of tokens; using Ollama for about 1 min.")
        );
        s.start(
            Provider::Mistral,
            Duration::from_secs(150),
            now,
            Provider::Groq,
        );
        assert_eq!(
            s.notice.as_deref(),
            Some("Mistral is out of tokens; using Groq for about 3 min.")
        );
        s.notice = None;
        s.start(
            Provider::Ollama,
            Duration::from_secs(60),
            now,
            Provider::Ollama,
        );
        assert!(!s.is_skipped(Provider::Ollama, now));
        assert_eq!(s.notice, None);
    }

    /// Network: checks the real saved keys. Prints only the verdict.
    /// `cargo test live_key_check -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_key_check() {
        let verdict = check_keys();
        println!("{verdict}");
        assert!(verdict.starts_with("Groq: ") && verdict.contains("\nMistral: "));
    }

    #[test]
    fn copied_groq_keys_are_recognised() {
        let key = format!("gsk_{}", "aB3".repeat(17) + "x");
        assert_eq!(key.len(), 56);
        assert!(looks_like_groq_key(&key));
        for not_a_key in [
            "gsk_short",
            "sk-or-v1-0123456789abcdef0123456789abcdef0123456789",
            "the gsk_ key is below",
            &format!("{key} and more"),
            &format!("gsk_{}", "a-b".repeat(18)),
            "",
        ] {
            assert!(!looks_like_groq_key(not_a_key), "{not_a_key}");
        }
    }

    #[test]
    fn key_check_says_what_to_do() {
        assert_eq!(key_verdict("Groq", None), "Groq: not set");
        assert_eq!(key_verdict("Groq", Some(Ok(()))), "Groq: works");
        for code in ["HTTP 401", "HTTP 403"] {
            assert_eq!(
                key_verdict("Groq", Some(Err(code.into()))),
                "Groq: rejected, paste a new key"
            );
        }
        assert_eq!(
            key_verdict("Mistral", Some(Err("HTTP 503".into()))),
            "Mistral: couldn't check (HTTP 503)"
        );
    }

    #[test]
    fn rejected_key_is_not_reported_as_rate_limit() {
        let msg = Provider::Groq.quota_issue("HTTP 401", Provider::Ollama);
        assert!(msg.contains("API key"), "{msg}");
        assert!(!msg.contains("rate limit"), "{msg}");
        assert!(msg.ends_with("falling back to Ollama"), "{msg}");
        let msg = Provider::Groq.quota_issue("HTTP 429", Provider::Ollama);
        assert!(msg.contains("rate limit"), "{msg}");
        assert!(key_hint("HTTP 401").contains("AI Keys"));
        assert_eq!(key_hint("HTTP 500"), "");
    }

    #[test]
    fn test_is_filler_result() {
        assert!(is_filler_result("EMPTY"));
        assert!(is_filler_result("  EMPTY  "));
        assert!(is_filler_result(""));
        assert!(!is_filler_result("Hello world."));
    }

    #[test]
    fn test_clean_chain_disabled_and_empty() {
        let cfg = crate::core::config::Config {
            cleanup_enabled: false,
            ..crate::core::config::Config::default()
        };
        let out = clean_chain("hello world", &cfg);
        assert_eq!(out.text, "hello world");
        assert!(out.issues.is_empty());
        let cfg = crate::core::config::Config::default();
        let out = clean_chain("", &cfg);
        assert_eq!(out.text, "");
        assert!(out.issues.is_empty());
    }

    #[test]
    fn test_clean_chain_ollama_provider_live() {
        // Explicit "ollama" provider: never calls the cloud APIs from tests
        // (the real Groq key lives in keys.json — live cloud verification is
        // Task 5's job). Ollama may or may not be running locally.
        let cfg = crate::core::config::Config {
            cleanup_provider: "ollama".into(),
            ..crate::core::config::Config::default()
        };
        let out = clean_chain("hello world", &cfg);
        assert!(!out.text.is_empty(), "cleaned text must not be empty");
        eprintln!("chain output: {:?}", out.text);
        if out.issues.is_empty() {
            eprintln!("ollama cleaned it live");
        } else {
            eprintln!("issues: {:?}", out.issues);
        }
    }

    #[test]
    fn test_keys_env_overrides_file() {
        let dir = std::env::temp_dir().join(format!("wiflow-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keys.json");
        std::fs::write(
            &path,
            r#"{"groq_api_key":"file-key","mistral_api_key":"file-mistral-key"}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_key(None, &path, "groq_api_key"),
            Some("file-key".into())
        );
        assert_eq!(
            resolve_key(None, &path, "mistral_api_key"),
            Some("file-mistral-key".into())
        );
        assert_eq!(
            resolve_key(Some("env-key".into()), &path, "groq_api_key"),
            Some("env-key".into())
        );
        assert_eq!(
            resolve_key(Some(String::new()), &path, "groq_api_key"),
            Some("file-key".into())
        );
        std::fs::write(&path, r#"{"groq_api_key":""}"#).unwrap();
        assert_eq!(resolve_key(None, &path, "groq_api_key"), None);
        std::fs::write(&path, "invalid json").unwrap();
        assert_eq!(resolve_key(None, &path, "groq_api_key"), None);
        assert_eq!(
            resolve_key(Some("env-key".into()), &path, "groq_api_key"),
            Some("env-key".into())
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(resolve_key(None, &path, "groq_api_key"), None);
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn test_context_formatting() {
        let out = format_cleanup_input(
            Some("The user is dictating into Firefox. Likely a chat reply."),
            "hello world",
        );
        // Flat SLM-safe syntax — no angle-bracket tags (1B models echo them).
        assert!(out.contains("[Context: The user is dictating into Firefox."));
        assert!(out.contains("Transcript to clean: hello world"));
        assert!(!out.contains('<'));
        let bare = format_cleanup_input(None, "hello world");
        assert_eq!(bare, "hello world"); // no context → plain transcript
                                         // Vague context → plain transcript (no header injected).
        assert_eq!(format_cleanup_input(Some(""), "hi"), "hi");
        assert_eq!(format_cleanup_input(Some("unknown"), "hi"), "hi");
        assert_eq!(format_cleanup_input(Some("  Generic "), "hi"), "hi");
    }

    #[test]
    fn test_synthesize_context_disabled_or_missing_app() {
        let cfg = crate::core::config::Config::default();
        // No app name → empty context (never invent — prompt rule).
        assert_eq!(synthesize_context(None, &cfg), "");
        // Vague/generic apps skip the second LLM call entirely (latency).
        assert_eq!(synthesize_context(Some(""), &cfg), "");
        assert_eq!(synthesize_context(Some("unknown"), &cfg), "");
        assert_eq!(synthesize_context(Some("Generic"), &cfg), "");
    }

    #[test]
    fn test_sanitize_nested_input_tags() {
        let raw = "<Input><transcript>hello world</transcript><translated>hola mundo</translated></Input>";
        assert_eq!(sanitize_llm_response(raw, "fallback"), "hello world");
    }

    #[test]
    fn test_sanitize_strips_context_tags() {
        assert_eq!(
            sanitize_llm_response("<context>note about mail</context> hello world", "fallback"),
            "hello world"
        );
        assert_eq!(
            sanitize_llm_response("hello world </context> <Input>", "fallback"),
            "hello world"
        );
    }

    #[test]
    fn test_sanitize_preamble_quotes_and_fences() {
        assert_eq!(
            sanitize_llm_response("Cleaned: \"hello world\"", "fallback"),
            "hello world"
        );
        assert_eq!(
            sanitize_llm_response("Here is the cleaned text:\nhello world", "fallback"),
            "hello world"
        );
        assert_eq!(
            sanitize_llm_response("```hello world```", "fallback"),
            "hello world"
        );
        assert_eq!(
            sanitize_llm_response("<transcript>\"hello world\"</transcript>", "fallback"),
            "hello world"
        );
    }

    #[test]
    fn test_sanitize_strips_flat_header_echo() {
        // Exact user repro: 1B model echoed the flat input scaffolding back.
        let raw = "[Context: The user is working in an Electron-based application, but no specific window title, document, or content is visible. They are likely dictating text into an unknown field, and the specific topic, tone, and any names are unclear.]\nTranscript to clean: Hello there, today's plan is to make everything faster on v-flow.";
        assert_eq!(
            sanitize_llm_response(raw, "fallback"),
            "Hello there, today's plan is to make everything faster on v-flow."
        );
        // Label-only echo, mixed case.
        assert_eq!(
            sanitize_llm_response("TRANSCRIPT TO CLEAN: hello world", "fallback"),
            "hello world"
        );
        // Header without closing bracket still stripped, not injected.
        assert_eq!(
            sanitize_llm_response("[Context: some note\nhello world", "fallback"),
            "hello world"
        );
    }

    #[test]
    fn test_vague_synthesized_context_dropped() {
        // Synthesized paragraph full of hedges carries no signal → bare transcript.
        let vague = "The user is working in an Electron-based application, but no specific window title, document, or content is visible. They are likely dictating text into an unknown field, and the specific topic, tone, and any names are unclear.";
        assert_eq!(format_cleanup_input(Some(vague), "hi"), "hi");
        // End-to-end: vague context never becomes an injectable header.
        let input = format_cleanup_input(Some(vague), "hello world");
        assert_eq!(input, "hello world");
        assert_eq!(sanitize_llm_response(&input, &input), "hello world");
    }

    #[test]
    fn test_synthesize_context_skips_local_without_cloud_key() {
        // All-local setups must not burn a second sequential 1B call for
        // context. Key-injected: no env/file/network involved, race-free.
        let cfg = crate::core::config::Config {
            context_enabled: true,
            ..crate::core::config::Config::default()
        };
        assert_eq!(
            synthesize_context_with_key(Some("Electron"), &cfg, None),
            ""
        );
    }

    #[test]
    fn test_save_key_roundtrip_preserves_sibling() {
        let p = std::env::temp_dir().join("wiflow_keys_test.json");
        let _ = std::fs::remove_file(&p);
        save_key_to(&p, "groq_api_key", "gsk-test").unwrap();
        save_key_to(&p, "mistral_api_key", "mistral-test").unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["groq_api_key"], "gsk-test");
        assert_eq!(v["mistral_api_key"], "mistral-test");
        // Overwrite one, sibling untouched; clear removes the field.
        save_key_to(&p, "groq_api_key", "gsk-new").unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["groq_api_key"], "gsk-new");
        assert_eq!(v["mistral_api_key"], "mistral-test");
        save_key_to(&p, "groq_api_key", "").unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(v.get("groq_api_key").is_none());
        assert_eq!(v["mistral_api_key"], "mistral-test");
        // Corrupt file never blocks a save (starts fresh, keeps valid keys).
        std::fs::write(&p, "{nope").unwrap();
        save_key_to(&p, "groq_api_key", "gsk-again").unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["groq_api_key"], "gsk-again");
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn test_parse_dialog_text() {
        assert_eq!(
            parse_dialog_text("text returned:sk-abc123, button returned:OK"),
            Some("sk-abc123".into())
        );
        assert_eq!(parse_dialog_text(""), None); // cancel / empty
        assert_eq!(
            parse_dialog_text("text returned:  , button returned:OK"),
            None
        );
        assert_eq!(parse_dialog_text("button returned:Cancel"), None);
    }

    #[test]
    fn test_sanitize_medium_complex_sentences() {
        // Medium-length complex dictation survives the pipeline byte-identical
        // when the model behaves; scaffolding echoes get stripped.
        let cases = [
            "Although the quarterly report, which Priya finalized late last night, shows revenue up twenty percent, we still need to cut travel before Thursday.",
            "When you finish the migration, which should take about three hours if the database cooperates, please tag release two point one and notify the on-call engineer.",
            "Because the client moved the deadline, itself already tight after the scope change, let's meet Wednesday after lunch instead of Thursday morning.",
        ];
        for want in cases {
            // Well-behaved model output passes through untouched.
            assert_eq!(sanitize_llm_response(want, "fallback"), want);
            // 1B echo with header + wrapper tags still yields the sentence.
            let echo = format!(
                "[Context: The user is dictating an email.]\nTranscript to clean: <transcript>\"{want}\"</transcript>"
            );
            assert_eq!(sanitize_llm_response(&echo, "fallback"), want);
            // Preamble + fences + quotes around a complex sentence.
            let chatty = format!("Here is the cleaned text:\n```\"{want}\"```");
            assert_eq!(sanitize_llm_response(&chatty, "fallback"), want);
        }
    }

    #[test]
    fn test_sanitize_empty_and_sentinel() {
        // Empty/corrupted → deterministic fallback (never inject tags).
        assert_eq!(sanitize_llm_response("", "hello world"), "hello world");
        assert_eq!(sanitize_llm_response("   ", "hello world"), "hello world");
        assert_eq!(
            sanitize_llm_response("<Input></Input>", "hello world"),
            "hello world"
        );
        assert_eq!(
            sanitize_llm_response("!!! ???", "hello world"),
            "hello world"
        );
        // Sentinel passes through so the caller drops filler instead of injecting it.
        assert_eq!(sanitize_llm_response("EMPTY", "um uh"), "EMPTY");
        assert_eq!(sanitize_llm_response("  EMPTY  ", "um uh"), "EMPTY");
        // Fallback never carries our own formatting header.
        let formatted = format_cleanup_input(Some("mail context here"), "hello world");
        assert_eq!(sanitize_llm_response("", &formatted), "hello world");
        assert_eq!(
            sanitize_llm_response("<Input></Input>", &formatted),
            "hello world"
        );
    }

    #[test]
    fn test_check_ollama_ready_live() {
        // Live: Ollama may or may not be running (CI skips honestly).
        match check_ollama_ready("llama3.2:3b") {
            Ok(()) => {} // running + model installed
            Err(e) => eprintln!("skipped (ollama not ready here): {e}"),
        }
    }

    /// Needs Ollama running. A skipped Groq is never called: with a working
    /// or a rejected Groq key alike, the only provider used is Ollama.
    /// `cargo test live_skipped_groq_uses_ollama -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_skipped_groq_uses_ollama() {
        start_skip(Groq, Duration::from_secs(30), Ollama);
        assert_eq!(
            take_limit_notice().as_deref(),
            Some("Groq is out of tokens; using Ollama for about 1 min.")
        );
        let cfg = crate::core::config::Config {
            cleanup_provider: "groq".into(),
            ..Default::default()
        };
        let out = clean_chain("um so the meeting is on friday", &cfg);
        println!("{out:?}");
        assert!(out.issues.is_empty(), "Groq was called: {:?}", out.issues);
        assert!(!out.text.trim().is_empty());
    }

    #[test]
    fn code_route_tries_groq_then_mistral_then_local() {
        let yes = |_: Provider| true;
        let no = |_: Provider| false;
        assert_eq!(code_route("groq", yes, no), vec![Groq, Mistral, Ollama]);
        assert_eq!(code_route("", yes, no), vec![Groq, Mistral, Ollama]);
        assert_eq!(code_route("ollama", yes, no), vec![Ollama]);
        assert_eq!(code_route("groq", no, no), vec![Ollama]);
        assert_eq!(code_route("groq", |p| p == Groq, no), vec![Groq, Ollama]);
        assert_eq!(
            code_route("groq", yes, |p| p == Groq),
            vec![Mistral, Ollama]
        );
        assert_eq!(
            code_route("groq", yes, |p| p == Mistral),
            vec![Groq, Ollama]
        );
    }

    #[test]
    fn mistral_limits_read_like_groq() {
        assert_eq!(
            Mistral.quota_issue("HTTP 429 (retry after 30s)", Ollama),
            "Mistral tokens/rate limit exhausted — falling back to Ollama"
        );
    }

    /// Network: needs a Mistral key. Checks both Mistral models answer.
    /// `cargo test live_mistral_models_answer -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_mistral_models_answer() {
        let budget = CleanupBudget::for_code();
        let cleanup_model = crate::core::config::Config::default().cleanup_mistral_model;
        for model in [cleanup_model.as_str(), CODE_MISTRAL_MODEL] {
            let t = Instant::now();
            let reply = try_provider_model(
                Mistral,
                model,
                "Fix this line: return 'Total: ' + total\nError: TypeError: can only concatenate str (not \"int\") to str",
                Some("You fix code. Reply with only the corrected line."),
                &budget,
            );
            println!("{model} in {:?}: {reply:?}", t.elapsed());
            let reply = reply.unwrap();
            assert!(
                reply.contains("str(total)") || reply.contains("{total}"),
                "{reply}"
            );
        }
    }

    #[test]
    fn code_budget_is_long_and_lets_the_coder_unload() {
        let code = CleanupBudget::for_code();
        assert!(code.remaining().unwrap() > Duration::from_secs(100));
        assert_eq!(code.cloud_timeout, Duration::from_secs(20));
        assert_eq!(code.ollama_keep_alive, Some("5m"));
        assert_eq!(code.reasoning_effort, "medium");
        let opts = code.ollama_options("x");
        assert_eq!(opts["num_predict"], 2500);
        assert_eq!(opts["num_ctx"], 8192);
        assert_eq!(opts["stop"], json!([]));
        // Cleanup and text edits keep their limits.
        assert_eq!(
            CleanupBudget::for_edit().ollama_options("x")["num_ctx"],
            4096
        );
        assert_eq!(CleanupBudget::new(0).ollama_keep_alive, None);
        assert_eq!(CleanupBudget::new(0).reasoning_effort, "low");
    }

    #[test]
    fn gpt_oss_reasoning_effort_comes_from_the_caller() {
        let body = chat_body("openai/gpt-oss-120b", "u", None, "medium");
        assert_eq!(body["reasoning_effort"], "medium");
        let body = chat_body("openai/gpt-oss-20b", "u", None, "low");
        assert_eq!(body["reasoning_effort"], "low");
        let body = chat_body("llama-3.3-70b", "u", Some("s"), "medium");
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["messages"][0]["content"], "s");
        assert_eq!(body["temperature"], 0.0);
    }
}
