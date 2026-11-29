use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// Variant names intentionally match the model filenames (ggml-tiny.en.bin etc.).
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ModelChoice {
    TinyEn,
    #[default]
    BaseEn,
    SmallEn,
}

// HotkeyPreset owned by daemon.rs (single-key holds rejected by macOS live);
// re-exported here so config serializes the same type the daemon registers.
pub use crate::daemon::HotkeyPreset;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hotkey_preset: HotkeyPreset,
    #[serde(default)]
    pub mic_name: Option<String>,
    #[serde(default)]
    pub model: ModelChoice,
    #[serde(default)]
    pub launch_at_login: bool,
    /// LLM cleanup (provider chain: Groq → Mistral → Ollama local): on by
    /// default, skips instantly when nothing is configured/reachable so the
    /// deterministic output stands.
    #[serde(default = "default_true")]
    pub cleanup_enabled: bool,
    /// Ollama model for the local fallback.
    #[serde(default = "default_ollama_model")]
    pub cleanup_model: String,
    #[serde(default = "default_groq_model")]
    pub cleanup_groq_model: String,
    #[serde(default = "default_mistral_model")]
    pub cleanup_mistral_model: String,
    /// "auto" = Groq → Mistral → Ollama chain; explicit "groq" /
    /// "mistral" / "ollama" = only that provider; on key or limit errors an
    /// explicit provider falls back per `cleanup_limit_fallback`. A saved
    /// "openrouter" (removed provider) loads as "auto".
    #[serde(default)]
    pub cleanup_provider: String,
    /// Used while a cloud key is skipped after a token limit (HTTP 429/402):
    /// "ollama" (default) or "auto" (the other cloud provider with a key,
    /// then Ollama). Any other value behaves as "ollama".
    #[serde(default = "default_limit_fallback")]
    pub cleanup_limit_fallback: String,
    /// Code fixes (voice-edit in a code editor): "groq" (default) = Groq
    /// gpt-oss-120b, then Mistral Codestral, then local qwen2.5-coder;
    /// "ollama" = local only. Any other value behaves as "groq". Dictation
    /// cleanup does not use it.
    #[serde(default = "default_code_fix_provider")]
    pub code_fix_provider: String,
    /// Post-Processing Fallback: when the primary model fails on Groq, Groq
    /// is retried with this model (a Groq model id) before moving down the
    /// chain. Mistral and Ollama never retry with it.
    #[serde(default = "default_fallback_model")]
    pub cleanup_fallback_model: String,
    /// Context-synthesis layer (focused app → 2-sentence context hint).
    #[serde(default = "default_true")]
    pub context_enabled: bool,
    /// Duck competing laptop audio while the mic is hot (output-volume dip
    /// + delayed Music/Spotify pause, both restored exactly after).
    #[serde(default = "default_true")]
    pub duck_audio: bool,
    /// Show the words heard so far in the recording pill while the key is held.
    #[serde(default = "default_true")]
    pub live_preview: bool,
    /// Small model for context synthesis.
    #[serde(default = "default_context_model")]
    pub context_model: String,
    /// Speech-to-text provider: "local" (on-device whisper) or "groq" (cloud,
    /// opt-in — audio leaves the device only when explicitly chosen).
    #[serde(default = "default_stt_provider")]
    pub stt_provider: String,
    /// STT language: "auto" (detect) or an ISO code like "en".
    #[serde(default = "default_stt_language")]
    pub stt_language: String,
}

fn default_true() -> bool {
    true
}
fn default_ollama_model() -> String {
    "llama3.2:3b".into()
}
fn default_groq_model() -> String {
    "openai/gpt-oss-20b".into()
}
fn default_mistral_model() -> String {
    "mistral-small-latest".into()
}
fn default_fallback_model() -> String {
    "qwen/qwen3.8-27b".into()
}
fn default_context_model() -> String {
    "qwen/qwen3.8-27b".into()
}
fn default_limit_fallback() -> String {
    "ollama".into()
}
fn default_code_fix_provider() -> String {
    "groq".into()
}
fn default_stt_provider() -> String {
    "local".into()
}
fn default_stt_language() -> String {
    "auto".into()
}

// Manual Default (not derive): cleanup_enabled must default ON (user intent),
// matching the serde missing-field default.
impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey_preset: HotkeyPreset::default(),
            mic_name: None,
            model: ModelChoice::default(),
            launch_at_login: false,
            cleanup_enabled: true,
            cleanup_model: "llama3.2:3b".into(),
            cleanup_groq_model: "openai/gpt-oss-20b".into(),
            cleanup_mistral_model: "mistral-small-latest".into(),
            cleanup_provider: "auto".into(),
            cleanup_limit_fallback: "ollama".into(),
            code_fix_provider: "groq".into(),
            cleanup_fallback_model: "qwen/qwen3.8-27b".into(),
            context_enabled: true,
            duck_audio: true,
            live_preview: true,
            context_model: "qwen/qwen3.8-27b".into(),
            stt_provider: "local".into(),
            stt_language: "auto".into(),
        }
    }
}

/// App support dir (shared home for config/history/keys).
pub fn app_support_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/Application Support/wiflow")
}

pub fn config_path() -> PathBuf {
    app_support_dir().join("config.json")
}

/// Whisper initial-prompt vocabulary file: plain text, one line (artist
/// names, jargon the model mishears). Plain .txt instead of a JSON config
/// field so hand-editing can never corrupt the real config (corrupt config
/// falls back to defaults and loses hotkey/mic/model settings).
pub fn prompt_path() -> PathBuf {
    app_support_dir().join("prompt.txt")
}

/// Optional, user-confirmed word/phrase replacements, outside the repository.
pub fn corrections_path() -> PathBuf {
    app_support_dir().join("corrections.json")
}

pub fn load_config_from(path: &Path) -> Config {
    let mut cfg: Config = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // OpenRouter was removed; its saved choice now means the auto chain.
    if cfg.cleanup_provider == "openrouter" {
        cfg.cleanup_provider = "auto".into();
    }
    cfg
}

pub fn load_config() -> Config {
    load_config_from(&config_path())
}

pub fn save_config_to(path: &Path, cfg: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir config: {e:?}"))?;
    }
    atomic_write_json(path, cfg)
}

pub fn save_config(cfg: &Config) -> Result<(), String> {
    save_config_to(&config_path(), cfg)
}

/// Crash-safe write for small JSON docs: tmp + rename (never partial).
pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value).map_err(|e| format!("encode: {e:?}"))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("write tmp: {e:?}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {e:?}"))
}

pub const LAUNCH_AGENT_LABEL: &str = "com.wiflow.dictation";

pub fn launch_agent_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(format!("Library/LaunchAgents/{LAUNCH_AGENT_LABEL}.plist"))
}

/// Enable/disable launch-at-login. Applies immediately via launchctl when asked.
pub fn set_launch_at_login(enable: bool, exe_path: &Path, apply_now: bool) -> Result<(), String> {
    let path = launch_agent_path();
    if !enable {
        let _ = std::process::Command::new("launchctl")
            .args([
                "bootout",
                &format!("gui/{}", current_uid()),
                path.to_string_lossy().as_ref(),
            ])
            .status();
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir agents: {e:?}"))?;
    }
    atomic_write_raw(&path, &launch_agent_plist(&launch_target(exe_path)))?;
    if apply_now {
        let _ = std::process::Command::new("launchctl")
            .args([
                "bootstrap",
                &format!("gui/{}", current_uid()),
                path.to_string_lossy().as_ref(),
            ])
            .status();
    }
    Ok(())
}

fn launch_agent_plist(exe: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>{LAUNCH_AGENT_LABEL}</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t\t<string>--app</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n</dict>\n</plist>\n",
        exe.display()
    )
}

fn in_app_bundle(exe: &Path) -> bool {
    exe.parent().and_then(Path::file_name) == Some("MacOS".as_ref())
}

/// The binary the login item should start. A bare build
/// (`target/release/wiflow-dictation`) is signed ad hoc, so macOS treats it
/// as a different app from the signed `Wiflow.app` and it has none of the
/// bundle's permissions; prefer the bundle `build-app.sh` puts beside it.
pub fn launch_target(exe: &Path) -> PathBuf {
    if !in_app_bundle(exe) {
        if let (Some(dir), Some(name)) = (exe.parent().and_then(Path::parent), exe.file_name()) {
            let bundled = dir.join("Wiflow.app/Contents/MacOS").join(name);
            if bundled.is_file() {
                return bundled;
            }
        }
    }
    exe.to_path_buf()
}

/// Re-point an existing login item at this app when it names another binary
/// (written by an older or bare build). Runs only from inside the bundle, so
/// a dev run never takes the login item away from the signed app. It starts
/// nothing: launchd reads the file at the next login.
pub fn repair_launch_agent(exe: &Path) {
    repair_launch_agent_at(&launch_agent_path(), exe);
}

fn repair_launch_agent_at(agent: &Path, exe: &Path) -> bool {
    if !in_app_bundle(exe) {
        return false;
    }
    let Ok(current) = std::fs::read_to_string(agent) else {
        return false;
    };
    let want = launch_agent_plist(exe);
    if current == want {
        return false;
    }
    match atomic_write_raw(agent, &want) {
        Ok(()) => {
            tracing::info!("login item now starts {}", exe.display());
            true
        }
        Err(e) => {
            tracing::warn!("login item repair failed: {e}");
            false
        }
    }
}

fn atomic_write_raw(path: &Path, content: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).map_err(|e| format!("write tmp: {e:?}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {e:?}"))
}

/// uid without a libc dep: `id -u`, fallback 501.
fn current_uid() -> String {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "501".into())
}

pub mod permissions {
    /// System Settings deep links (macOS 13+). Fall back to the root pane when they fail.
    pub const MIC_PRIVACY: &str =
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";
    pub const ACCESSIBILITY_PRIVACY: &str =
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
    pub const INPUT_MONITORING_PRIVACY: &str =
        "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";

    pub fn open_mic_settings() {
        if open::that(MIC_PRIVACY).is_err() {
            let _ = open::that("x-apple.systempreferences:com.apple.preference.security");
        }
    }
    pub fn open_input_monitoring_settings() {
        if open::that(INPUT_MONITORING_PRIVACY).is_err() {
            let _ = open::that("x-apple.systempreferences:com.apple.preference.security");
        }
    }
    pub fn open_accessibility_settings() {
        if open::that(ACCESSIBILITY_PRIVACY).is_err() {
            let _ = open::that("x-apple.systempreferences:com.apple.preference.security");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Config {
        Config {
            hotkey_preset: HotkeyPreset::Fn,
            mic_name: Some("Test Mic".into()),
            model: ModelChoice::SmallEn,
            launch_at_login: true,
            cleanup_enabled: true,
            cleanup_model: "llama3.2:1b".into(),
            cleanup_groq_model: "openai/gpt-oss-20b".into(),
            cleanup_mistral_model: "mistral-small-latest".into(),
            cleanup_provider: "auto".into(),
            cleanup_limit_fallback: "auto".into(),
            code_fix_provider: "ollama".into(),
            cleanup_fallback_model: "qwen/qwen3.8-27b".into(),
            context_enabled: true,
            duck_audio: true,
            live_preview: true,
            context_model: "qwen/qwen3.8-27b".into(),
            stt_provider: "local".into(),
            stt_language: "auto".into(),
        }
    }

    #[test]
    fn test_config_roundtrip() {
        let p = std::env::temp_dir().join("wiflow_cfg_test.json");
        let _ = std::fs::remove_file(&p);
        save_config_to(&p, &sample()).unwrap();
        assert_eq!(load_config_from(&p), sample());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn test_config_missing_is_default() {
        let p = std::env::temp_dir().join("wiflow_cfg_missing_xyz.json");
        let _ = std::fs::remove_file(&p);
        assert_eq!(load_config_from(&p), Config::default());
    }

    #[test]
    fn test_config_corrupt_is_default() {
        let p = std::env::temp_dir().join("wiflow_cfg_corrupt_xyz.json");
        std::fs::write(&p, "{nope").unwrap();
        assert_eq!(load_config_from(&p), Config::default());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn live_preview_defaults_on() {
        assert!(Config::default().live_preview);
    }

    #[test]
    fn test_duck_audio_defaults_on() {
        assert!(Config::default().duck_audio);
    }

    #[test]
    fn test_default_cleanup_provider_is_auto() {
        assert_eq!(Config::default().cleanup_provider, "auto");
    }

    #[test]
    fn old_config_falls_back_to_ollama_on_key_limits() {
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.cleanup_limit_fallback, "ollama");
        assert_eq!(Config::default().cleanup_limit_fallback, "ollama");
    }

    #[test]
    fn old_config_sends_code_fixes_to_groq_first() {
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.code_fix_provider, "groq");
        assert_eq!(Config::default().code_fix_provider, "groq");
    }

    #[test]
    fn test_image_model_defaults() {
        let cfg = Config::default();
        assert_eq!(cfg.cleanup_groq_model, "openai/gpt-oss-20b");
        assert_eq!(cfg.cleanup_fallback_model, "qwen/qwen3.8-27b");
        assert!(cfg.context_enabled);
        assert_eq!(cfg.context_model, "qwen/qwen3.8-27b");
        assert_eq!(cfg.stt_provider, "local");
        assert_eq!(cfg.stt_language, "auto");
    }

    #[test]
    fn test_default_preset_is_ctrl_space() {
        assert_eq!(Config::default().hotkey_preset, HotkeyPreset::CtrlSpace);
    }

    #[test]
    fn test_atomic_write_leaves_no_partial() {
        let p = std::env::temp_dir().join("wiflow_cfg_atomic_xyz.json");
        let tmp = p.with_extension("tmp");
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&tmp);
        save_config_to(&p, &sample()).unwrap();
        // Winner file parses to the same value; no tmp residue left behind.
        assert_eq!(load_config_from(&p), sample());
        assert!(!tmp.exists(), "tmp residue must not remain");
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn test_launch_agent_path_name() {
        assert_eq!(
            launch_agent_path().file_name().unwrap().to_string_lossy(),
            format!("{LAUNCH_AGENT_LABEL}.plist")
        );
    }

    fn fake_build(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("wiflow_launch_{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        let bare = root.join("release/wiflow-dictation");
        let bundled = root.join("Wiflow.app/Contents/MacOS/wiflow-dictation");
        for p in [&bare, &bundled] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        (root, bare, bundled)
    }

    #[test]
    fn login_item_prefers_the_signed_bundle_over_a_bare_build() {
        let (root, bare, bundled) = fake_build("target");
        assert_eq!(launch_target(&bare), bundled);
        assert_eq!(launch_target(&bundled), bundled);
        std::fs::remove_file(&bundled).unwrap();
        assert_eq!(launch_target(&bare), bare, "no bundle: keep the bare build");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_login_item_is_repointed_only_from_the_bundle() {
        let (root, bare, bundled) = fake_build("repair");
        let agent = root.join("agent.plist");
        std::fs::write(&agent, launch_agent_plist(&bare)).unwrap();

        assert!(
            !repair_launch_agent_at(&agent, &bare),
            "bare build never rewrites"
        );
        assert!(repair_launch_agent_at(&agent, &bundled));
        assert_eq!(
            std::fs::read_to_string(&agent).unwrap(),
            launch_agent_plist(&bundled)
        );
        assert!(!repair_launch_agent_at(&agent, &bundled), "already right");

        std::fs::remove_file(&agent).unwrap();
        assert!(
            !repair_launch_agent_at(&agent, &bundled),
            "login item off stays off"
        );
        assert!(!agent.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn old_openrouter_settings_load_as_auto_with_mistral_defaults() {
        let p =
            std::env::temp_dir().join(format!("wiflow_cfg_openrouter_{}.json", std::process::id()));
        std::fs::write(
            &p,
            r#"{"cleanup_provider":"openrouter","cleanup_openrouter_model":"meta-llama/llama-3.3-70b:free"}"#,
        )
        .unwrap();
        let cfg = load_config_from(&p);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(cfg.cleanup_provider, "auto");
        assert_eq!(cfg.cleanup_mistral_model, "mistral-small-latest");
        assert_eq!(
            Config::default().cleanup_mistral_model,
            "mistral-small-latest"
        );
    }
}
