use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use winit::event_loop::EventLoopProxy;

use crate::core::hotkey::{PttEvent, PushToTalk};
use crate::core::traits::{CleanupProvider, ContextProvider, SpeechRecognizer};

/// Monotonic PTT session counter: every PttDown starts a new session and
/// all lifecycle log lines between that Down and its Up carry the same id,
/// so a wedged recording can be traced end-to-end through the log file.
static SESSION: AtomicU64 = AtomicU64::new(0);

/// Start a new PTT session (called on every PttDown) and return its id.
pub fn next_session() -> u64 {
    SESSION.fetch_add(1, Ordering::Relaxed) + 1
}

/// Current session id (0 before the first press).
pub fn current_session() -> u64 {
    SESSION.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HotkeyPreset {
    /// Bare Right Option — rides the CGEventTap (RegisterEventHotKey cannot
    /// see bare modifiers).
    RightOption,
    /// Bare Fn — rides the CGEventTap.
    Fn,
    #[default]
    CtrlSpace,
}

/// Idle-tooltip hint for the winning preset (no hardcoded hotkey anywhere else).
pub fn preset_hint(preset: HotkeyPreset) -> &'static str {
    match preset {
        HotkeyPreset::RightOption => "hold Right Option",
        HotkeyPreset::Fn => "hold Fn",
        HotkeyPreset::CtrlSpace => "hold Ctrl+Space",
    }
}

pub fn preset_hotkey(preset: HotkeyPreset) -> HotKey {
    match preset {
        HotkeyPreset::RightOption => HotKey::new(None, Code::AltRight),
        HotkeyPreset::Fn => HotKey::new(None, Code::Fn),
        HotkeyPreset::CtrlSpace => HotKey::new(Some(Modifiers::CONTROL), Code::Space),
    }
}

#[derive(Debug)]
pub enum DaemonEvent {
    PttDown,
    PttUp,
    /// Internal cancellation seam; no keyboard shortcut is bound to it.
    #[allow(dead_code)]
    Cancel,
    /// Worker reports that `AudioCapture::start(...)` succeeded.
    ///
    /// Carries the pre-duck media truth (probed worker-side, off the event
    /// loop — R17): the orchestrator fills the frozen session snapshot from
    /// these fields without blocking on OS queries. Ordering is still the
    /// core contract (sent immediately after capture start-ok).
    CaptureStarted {
        output_device: Option<String>,
        was_playing: bool,
    },
    /// Safety watchdog fired: the recording ran past the max duration
    /// because PttUp never arrived. The worker force-stopped the mic and is
    /// transcribing what it captured; the app must leave Recording.
    Watchdog {
        duration_ms: u64,
    },
    /// Event-tap health problem needing user attention (tap dead after a
    /// re-enable attempt, permission lost mid-run).
    TapIssue(String),
    Done {
        text: String,
        duration_ms: u64,
        rtf: f64,
    },
    Failed(String),
    /// Cleanup-chain alert (rate-limit exhausted, missing Ollama model):
    /// surfaced as the tray warn-note so the user can act on it.
    CleanupIssue(String),
    /// Wiflow was launched again while running: show the main window.
    OpenWindow,
    /// User-facing message from the worker (voice-edit could not run): shown
    /// as a native notification; the session state is untouched.
    Notice(String),
    /// Words heard so far while the key is held (live preview for the pill).
    LivePreview(String),
}

/// Register the preferred preset; fall back when the OS swallows it.
/// macOS rejects single-key holds (AltRight/Fn report "Unknown scancode"),
/// so a CtrlSpace default registers immediately; Fn-only fallback otherwise.
/// Returns the manager (must be kept alive), the hotkey, and which preset won.
pub fn register_ptt_hotkey(
    prefer: HotkeyPreset,
) -> Result<(GlobalHotKeyManager, HotKey, HotkeyPreset), String> {
    // NOTE: if/else (not match) — rustc's dead-code pass does not count a
    // variant as constructed when its only constructor sits inside a match
    // arm on the same enum, which falsely flags `CtrlSpace` under -D warnings.
    // Single-key presets (RightOption/Fn) fall back to WORKING combos, so
    // stale configs still get a usable hotkey at startup.
    let order = if prefer == HotkeyPreset::Fn {
        [HotkeyPreset::Fn, HotkeyPreset::CtrlSpace]
    } else if prefer == HotkeyPreset::CtrlSpace {
        [HotkeyPreset::CtrlSpace, HotkeyPreset::Fn]
    } else {
        [HotkeyPreset::RightOption, HotkeyPreset::CtrlSpace]
    };
    let manager = GlobalHotKeyManager::new().map_err(|e| format!("hotkey manager: {e:?}"))?;
    for preset in order {
        let hk = preset_hotkey(preset);
        match manager.register(hk) {
            Ok(()) => return Ok((manager, hk, preset)),
            Err(e) => tracing::warn!("hotkey register failed for {preset:?}: {e:?}"),
        }
    }
    Err("no push-to-talk hotkey registered".into())
}

/// Commands from the winit thread to the dictation worker.
/// The winit thread never blocks: it only `send()`s these and renders
/// `DaemonEvent::Done/Failed` results.
#[derive(Debug, Clone)]
pub(crate) enum Control {
    Down,
    Up,
    Cancel,
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Forward global-hotkey presses to the winit loop as `DaemonEvent`s.
/// Runs on its own thread; `receiver().recv()` blocks here, never on winit.
/// Forwards ANY known PTT preset id (not just the startup winner) so a
/// menu-driven hotkey switch needs no bridge restart and loses no events.
pub fn spawn_hotkey_bridge(proxy: EventLoopProxy<DaemonEvent>) {
    std::thread::spawn(move || {
        while let Ok(ev) = GlobalHotKeyEvent::receiver().recv() {
            let out = ptt_hotkey_event(ev.id, ev.state);
            if let Some(out) = out {
                // Session-tagged so combo-preset cycles are traceable in the
                // log file the same way tap-preset cycles are.
                let name = match &out {
                    DaemonEvent::PttDown => "PttDown",
                    DaemonEvent::PttUp => "PttUp",
                    _ => "other",
                };
                let session = match out {
                    DaemonEvent::PttDown => next_session(),
                    _ => current_session(),
                };
                tracing::info!("[session={session}] hotkey bridge -> {name}");
                if proxy.send_event(out).is_err() {
                    tracing::error!(
                        "[session={session}] hotkey bridge: event loop gone, {name} lost"
                    );
                    break;
                }
            }
        }
        tracing::warn!("hotkey bridge receiver closed — global hotkey events stop here");
    });
}

/// Only the supported push-to-talk bindings can enter the app event loop.
fn ptt_hotkey_event(id: u32, state: HotKeyState) -> Option<DaemonEvent> {
    let ids = [
        preset_hotkey(HotkeyPreset::RightOption).id(),
        preset_hotkey(HotkeyPreset::Fn).id(),
        preset_hotkey(HotkeyPreset::CtrlSpace).id(),
    ];
    ids.contains(&id).then_some(match state {
        HotKeyState::Pressed => DaemonEvent::PttDown,
        HotKeyState::Released => DaemonEvent::PttUp,
    })
}

#[cfg(test)]
mod hotkey_bridge_tests {
    use super::*;

    #[test]
    fn escape_never_becomes_a_dictation_event() {
        let escape = HotKey::new(None, Code::Escape).id();
        assert!(ptt_hotkey_event(escape, HotKeyState::Pressed).is_none());
        assert!(ptt_hotkey_event(escape, HotKeyState::Released).is_none());
        let ptt = preset_hotkey(HotkeyPreset::CtrlSpace).id();
        assert!(matches!(
            ptt_hotkey_event(ptt, HotKeyState::Pressed),
            Some(DaemonEvent::PttDown)
        ));
        assert!(matches!(
            ptt_hotkey_event(ptt, HotKeyState::Released),
            Some(DaemonEvent::PttUp)
        ));
    }
}

/// Opt-in debugging: when `~/Library/Logs/wiflow/clips/` exists (created by
/// hand), keep each STT input as a 16 kHz WAV there. Off by default; audio
/// stays on this Mac. Delete the folder to stop.
fn save_debug_clip(samples_16k: &[f32]) {
    let dir = crate::logfile::log_path().with_file_name("clips");
    if samples_16k.is_empty() || !dir.is_dir() {
        return;
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let wav = crate::core::groq_stt::encode_wav16(samples_16k, crate::core::vad::VAD_SAMPLE_RATE);
    if let Err(e) = std::fs::write(dir.join(format!("{ms}.wav")), wav) {
        tracing::warn!("debug clip not saved: {e}");
    }
}

/// Per-stage worker times for one dictation, logged as one line when the
/// pipeline returns (any path). Paste runs later on the main thread.
struct StageTimes {
    start: Instant,
    hold_ms: u64,
    prep_ms: u128,
    stt_ms: u128,
    context_ms: u128,
    cleanup_ms: u128,
}

impl StageTimes {
    fn line(&self) -> String {
        format!(
            "timing hold={}ms prep={}ms stt={}ms context={}ms cleanup={}ms worker_total={}ms",
            self.hold_ms,
            self.prep_ms,
            self.stt_ms,
            self.context_ms,
            self.cleanup_ms,
            self.start.elapsed().as_millis()
        )
    }
}

impl Drop for StageTimes {
    fn drop(&mut self) {
        tracing::info!("{}", self.line());
    }
}

/// Model-switch-failure semantics (via `stt::transcribe_shared`): a failed
/// new-model load returns Err and keeps the previously loaded model cached,
/// so the caller only needs to warn and can retry with a fixed path.
fn pipeline_on_worker(
    capture: crate::core::audio::AudioCapture,
    duration_ms: u64,
    proxy: &EventLoopProxy<DaemonEvent>,
) {
    let mut times = StageTimes {
        start: Instant::now(),
        hold_ms: duration_ms,
        prep_ms: 0,
        stt_ms: 0,
        context_ms: 0,
        cleanup_ms: 0,
    };
    // Taken at release, before the (slow) stop, so a quick re-press cannot
    // set a flag this hold would consume: true when the hold had Shift.
    let edit_mode = crate::platform::macos::tap::take_edit_held();
    let out = capture.stop();
    let mut vad = crate::core::vad::Vad::new();
    let kept = crate::core::vad::transcribe_ready(&out.samples_mono, out.sample_rate, &mut vad);
    tracing::info!(
        "captured {} vad-ready samples ({} raw @ {}Hz)",
        kept.len(),
        out.samples_mono.len(),
        out.sample_rate
    );
    times.prep_ms = times.start.elapsed().as_millis();
    save_debug_clip(&kept);
    if kept.is_empty() {
        tracing::info!("no speech detected, nothing to transcribe");
        let _ = proxy.send_event(DaemonEvent::Done {
            text: String::new(),
            duration_ms,
            rtf: 0.0,
        });
        return;
    }
    let cfg = crate::core::config::load_config();
    // Voice-edit hold: read the selection and the front app while the
    // instruction is transcribed. Skipped when cleanup is off: the edit is
    // refused then, so no Cmd+C.
    let edit_inputs = if edit_mode && cfg.cleanup_enabled {
        EditInputs {
            // First: the selection read's Cmd+C fallback replaces the clipboard.
            clipboard: crate::platform::macos::selection::clipboard_text(),
            selection: Some(std::thread::spawn(
                crate::platform::macos::selection::selected_text,
            )),
            app: Some(std::thread::spawn(
                crate::platform::macos::context::focused_app_name,
            )),
            app_now: Some(crate::platform::macos::context::focused_app_name),
        }
    } else {
        EditInputs::default()
    };
    // Context needs the focused app (~200 ms osascript); read it while STT
    // runs instead of after. Same gate as the context step below.
    let key_present = crate::core::cleanup::groq_key().is_some();
    let mut app_probe = (cfg.cleanup_enabled && cfg.context_enabled && key_present).then(|| {
        std::thread::spawn(|| crate::platform::macos::context::OsascriptContext.focused_app())
    });
    let t0 = std::time::Instant::now();
    // STT via trait (groq→local fallback, same logic).
    let recognizer = crate::core::traits::RouterRecognizer;
    let transcript = match recognizer.transcribe(&kept, crate::core::vad::VAD_SAMPLE_RATE, &cfg) {
        Ok(t) => t,
        Err(e) => {
            let _ = proxy.send_event(DaemonEvent::Failed(format!("transcribe failed: {e}")));
            return;
        }
    };
    // Surface provider warnings as tray alerts (exact pre-task message text).
    for warning in &transcript.warnings {
        let _ = proxy.send_event(DaemonEvent::CleanupIssue(warning.clone()));
    }
    let text = transcript.text;
    let ms = t0.elapsed().as_millis();
    times.stt_ms = ms;
    let kept_ms = kept.len() as f64 / crate::core::vad::VAD_SAMPLE_RATE as f64 * 1000.0;
    let rtf = ms as f64 / kept_ms.max(1.0);
    tracing::info!(
        "transcribed in {ms}ms (RTF {rtf:.2}, {} words from {:.1}s of audio)",
        text.split_whitespace().count(),
        kept_ms / 1000.0
    );
    if edit_mode {
        finish_edit(
            edit_inputs,
            &text,
            &cfg,
            duration_ms,
            rtf,
            proxy,
            crate::platform::macos::selection::selected_text_ax,
        );
        return;
    }
    // Cleanup via trait (route decision + context gate + chain).
    let cleanup_provider = crate::core::traits::ChainProvider;
    // Context gate: transcript must carry value AND app must be
    // context-sensitive — otherwise the ~200ms osascript query and the
    // model call are skipped.
    let t_ctx = Instant::now();
    let route = cleanup_provider.prepare_route(&text, &cfg);
    let ctx = match &route {
        crate::core::analyze::CleanupRoute::Llm(a) => {
            if a.wants_context() && cfg.cleanup_enabled && cfg.context_enabled && key_present {
                let app = app_probe.take().and_then(|h| h.join().ok().flatten());
                if crate::core::analyze::context_allowed(
                    app.as_deref(),
                    a,
                    cfg.cleanup_enabled,
                    cfg.context_enabled,
                    key_present,
                ) {
                    crate::core::cleanup::synthesize_context(app.as_deref(), &cfg)
                } else {
                    String::new()
                }
            } else {
                String::new()
            }
        }
        _ => String::new(),
    };
    times.context_ms = t_ctx.elapsed().as_millis();
    let t_clean = Instant::now();
    let outcome = cleanup_provider.clean_prepared(
        route,
        if ctx.is_empty() { None } else { Some(&ctx) },
        &cfg,
    );
    times.cleanup_ms = t_clean.elapsed().as_millis();
    let cleaned = outcome.text;
    let issues = outcome.issues;
    for issue in &issues {
        let _ = proxy.send_event(DaemonEvent::CleanupIssue(issue.clone()));
    }
    if let Some(notice) = crate::core::cleanup::take_limit_notice() {
        let _ = proxy.send_event(DaemonEvent::Notice(notice));
    }
    if crate::core::cleanup::is_filler_result(&cleaned) {
        // Filler-only transcript (or "EMPTY" sentinel) — nothing to inject.
        tracing::info!("transcript empty or filler-only after cleanup");
        let _ = proxy.send_event(DaemonEvent::Done {
            text: String::new(),
            duration_ms,
            rtf,
        });
        return;
    }
    let text = cleaned;
    if text.trim().is_empty() {
        let _ = proxy.send_event(DaemonEvent::Done {
            text: String::new(),
            duration_ms,
            rtf,
        });
        return;
    }
    // History BEFORE inject: a paste failure must not lose the transcript.
    if let Err(e) = crate::core::history::push_history(crate::core::history::HistoryEntry {
        text: text.clone(),
        at_ms: now_ms(),
        duration_ms,
        rtf,
    }) {
        tracing::warn!("history push failed: {e}");
    }
    // Inject MUST run on the MAIN thread (user_event Done handler): enigo's
    // HIToolbox keycode mapping is main-queue-only — dispatch_assert_queue
    // traps (EXC_BREAKPOINT) on background threads (crash report 2026-09-30).
    let _ = proxy.send_event(DaemonEvent::Done {
        text,
        duration_ms,
        rtf,
    });
}

/// What an edit hold reads at release: the selection and the front app
/// (threads, joined after transcription) and the clipboard (read first).
#[derive(Default)]
struct EditInputs {
    selection: Option<std::thread::JoinHandle<Option<String>>>,
    app: Option<std::thread::JoinHandle<Option<String>>>,
    clipboard: Option<String>,
    /// Front app now; code fixes re-check it before pasting.
    app_now: Option<fn() -> Option<String>>,
}

/// Voice-edit tail of the pipeline: spoken instruction + selection in, edited
/// text out. Every failure leaves the user's text alone: a notice goes out and
/// the session ends with an empty `Done`.
fn finish_edit(
    inputs: EditInputs,
    instruction: &str,
    cfg: &crate::core::config::Config,
    duration_ms: u64,
    rtf: f64,
    proxy: &impl DaemonEventSender,
    // AX-only read of the current selection, to catch a moved selection.
    recheck: impl FnOnce() -> Option<String>,
) {
    let selected = inputs.selection.and_then(|h| h.join().ok().flatten());
    let end = |text: String| {
        let _ = proxy.send_event(DaemonEvent::Done {
            text,
            duration_ms,
            rtf,
        });
    };
    if instruction.trim().is_empty() {
        tracing::info!("edit hold: no instruction heard");
        return end(String::new());
    }
    let t0 = Instant::now();
    let app = inputs.app.and_then(|h| h.join().ok().flatten());
    let is_code = app
        .as_deref()
        .is_some_and(crate::core::edit::is_code_editor);
    let result = if is_code {
        let error = inputs
            .clipboard
            .as_deref()
            .zip(selected.as_deref())
            .and_then(|(clip, sel)| crate::core::edit::error_from_clipboard(clip, sel));
        tracing::info!(
            "code fix in {} (error from clipboard: {})",
            app.as_deref().unwrap_or_default(),
            error.is_some()
        );
        crate::core::edit::run_code(instruction, selected.as_deref(), error.as_deref(), cfg)
            .and_then(|code| match inputs.app_now {
                // A code fix can take minutes; the user may have switched apps.
                Some(now) if selection_moved(app.as_deref(), now()) => {
                    Err("The selection changed, so the edit was not applied.".to_string())
                }
                _ => Ok(code),
            })
    } else {
        crate::core::edit::run(instruction, selected.as_deref(), cfg)
    };
    if let Some(notice) = crate::core::cleanup::take_limit_notice() {
        let _ = proxy.send_event(DaemonEvent::Notice(notice));
    }
    match result {
        Ok(_) if selection_moved(selected.as_deref(), recheck()) => {
            let notice = "The selection changed, so the edit was not applied.".to_string();
            tracing::warn!("edit not applied: {notice}");
            let _ = proxy.send_event(DaemonEvent::Notice(notice));
            end(String::new())
        }
        Ok(text) => {
            tracing::info!(
                "edit done in {}ms ({} -> {} chars)",
                t0.elapsed().as_millis(),
                selected.as_deref().map_or(0, |s| s.chars().count()),
                text.chars().count()
            );
            end(text)
        }
        Err(notice) => {
            tracing::warn!("edit not applied: {notice}");
            let _ = proxy.send_event(DaemonEvent::Notice(notice));
            end(String::new())
        }
    }
}

/// True when AX can read the selection now and it is no longer the text that
/// was edited. AX `None` (original came from Cmd+C) proceeds as before.
fn selection_moved(original: Option<&str>, now: Option<String>) -> bool {
    matches!((original, now), (Some(o), Some(n)) if o != n)
}

trait DaemonEventSender {
    fn send_event(&self, event: DaemonEvent) -> Result<(), ()>;
}

impl DaemonEventSender for EventLoopProxy<DaemonEvent> {
    fn send_event(&self, event: DaemonEvent) -> Result<(), ()> {
        self.send_event(event).map_err(|_| ())
    }
}

fn worker_on_control_down<S: DaemonEventSender>(
    sender: &S,
    ptt: &mut PushToTalk,
    capture: &mut Option<crate::core::audio::AudioCapture>,
    capture_start: &mut Option<Instant>,
    duck: &crate::platform::macos::duck::AudioDuck<crate::platform::macos::duck::OsBackend>,
) {
    let now = now_ms();
    match ptt.on_key_down(now) {
        PttEvent::Started => {
            // Menu-selected mic + duck toggle, re-read per hold.
            let live = crate::core::config::load_config();
            duck.set_enabled(live.duck_audio);
            crate::core::cleanup::wake_ollama_if_idle(&live);
            crate::core::traits::wake_stt_if_idle(&live);
            let mic = live.mic_name;
            match crate::core::audio::AudioCapture::start(mic) {
                Ok(cap) => {
                    *capture = Some(cap);
                    *capture_start = Some(Instant::now());
                    tracing::info!("[session={}] capture started — mic open", current_session());
                    // Close any previous hold first (a retap while its
                    // Done is still queued), then duck fresh.
                    duck.restore();
                    duck.duck();

                    // Pre-duck media truth for the session snapshot, probed
                    // here on the worker (never on the event loop — R17).
                    // Cost when nothing plays: one CoreAudio query + two
                    // pgrep calls (~ms). Duck state is unaffected by probing.
                    let probe_device = duck.current_device().map(|d| d.to_string());
                    let probe_playing = duck.any_playing();

                    // Emit before any transcription begins.
                    if sender
                        .send_event(DaemonEvent::CaptureStarted {
                            output_device: probe_device,
                            was_playing: probe_playing,
                        })
                        .is_err()
                    {
                        tracing::error!(
                            "[session={}] capture-start notice lost — dropping capture",
                            current_session()
                        );
                        // Mirror capture-failure semantics: clear hold
                        // bookkeeping so the NEXT press is a fresh cycle.
                        let _ = ptt.on_cancel();
                        *capture = None;
                        *capture_start = None;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "[session={}] capture failed: {e} — recording cannot start",
                        current_session()
                    );
                    *capture = None;
                    *capture_start = None;
                    // Failed leaves the app's Recording phase and
                    // this clears the hold bookkeeping, so the
                    // NEXT press is a fresh cycle (not dead).
                    let _ = ptt.on_cancel();
                    if sender
                        .send_event(DaemonEvent::Failed(format!("capture failed: {e}")))
                        .is_err()
                    {
                        tracing::error!(
                            "[session={}] capture-failure notice lost",
                            current_session()
                        );
                    }
                }
            }
        }
        e => tracing::debug!("ptt down ignored: {e:?}"),
    }
}

/// Safety watchdog (PRD §6): the mic is open but the PttUp that should
/// have stopped it never arrived. Force-stop the capture (mic dies here),
/// warn loudly, transcribe what was captured, and tell the app so the
/// tray leaves Recording. This is a SAFETY NET — a watchdog fire always
/// means the PttUp path broke somewhere above, and the WARN line says so.
fn watchdog(
    ptt: &mut PushToTalk,
    capture: &mut Option<crate::core::audio::AudioCapture>,
    capture_start: &mut Option<Instant>,
    proxy: &EventLoopProxy<DaemonEvent>,
    max_ms: u64,
    duck: &crate::platform::macos::duck::AudioDuck<crate::platform::macos::duck::OsBackend>,
) {
    let duration_ms = capture_start
        .map(|s| s.elapsed().as_millis() as u64)
        .unwrap_or(max_ms)
        .min(max_ms);
    *capture_start = None;
    // Clear the hold bookkeeping: the key-up will never be processed for
    // this cycle (and a late one is dropped by app-side admission anyway).
    let _ = ptt.on_cancel();
    // Restore audio before force-transcribing (same guarantee as normal exits).
    duck.restore();
    tracing::warn!(
        "[session={}] WATCHDOG: PttUp LOST — force-stopping recording after {duration_ms}ms (mic would have stayed open forever)",
        current_session()
    );
    match capture.take() {
        Some(cap) => {
            if proxy
                .send_event(DaemonEvent::Watchdog { duration_ms })
                .is_err()
            {
                tracing::error!(
                    "[session={}] watchdog notice lost (event loop gone)",
                    current_session()
                );
            }
            pipeline_on_worker(cap, duration_ms, proxy);
        }
        None => {
            tracing::warn!(
                "[session={}] watchdog fired with no live capture — nothing to stop",
                current_session()
            );
        }
    }
}

/// How often the pill's live text refreshes while the key is held.
const PREVIEW_EVERY: Duration = Duration::from_millis(1000);
/// No preview starts this close to the watchdog: a pass would delay it past
/// the app's own supervision tick, which would then error the session.
const PREVIEW_DEADLINE_MARGIN: Duration = Duration::from_secs(2);

fn preview_allowed(now: Instant, deadline: Instant) -> bool {
    deadline.saturating_duration_since(now) > PREVIEW_DEADLINE_MARGIN
}
/// Most recent audio one preview pass transcribes: keeps passes short on
/// long holds (about 0.1–0.3 s).
const PREVIEW_TAIL_SECS: usize = 15;

/// One live-preview pass while the key is held: transcribe the latest audio
/// and show it in the pill. Never affects the final transcript.
fn live_preview(
    capture: &mut Option<crate::core::audio::AudioCapture>,
    proxy: &EventLoopProxy<DaemonEvent>,
) {
    let Some(cap) = capture.as_mut() else { return };
    // Re-read each pass so the Settings toggle applies mid-session too.
    let cfg = crate::core::config::load_config();
    // Preview is local-only: Groq users may have no local model loaded.
    if !cfg.live_preview || cfg.stt_provider == "groq" {
        return;
    }
    let rate = cap.sample_rate();
    let all = cap.snapshot();
    let tail = &all[all.len().saturating_sub(rate as usize * PREVIEW_TAIL_SECS)..];
    if !crate::core::vad::has_speech_energy(tail, rate) {
        return;
    }
    let audio = crate::core::vad::resample_to_16k(tail, rate);
    let t0 = Instant::now();
    match crate::core::stt::transcribe_preview(&audio, &cfg.stt_language) {
        Ok(text) if !text.is_empty() => {
            tracing::info!(
                "live preview: {} words in {}ms",
                text.split_whitespace().count(),
                t0.elapsed().as_millis()
            );
            let _ = proxy.send_event(DaemonEvent::LivePreview(text));
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("live preview failed: {e}"),
    }
}

/// Worker entry: owns `PushToTalk` + the live `AudioCapture`, so every
/// `Duration`-blocking call (device open, capture stop, model download,
/// transcribe, inject) runs here, never on the winit thread.
///
/// While the mic is open the receive is armed with the watchdog deadline
/// (`WIFLOW_MAX_RECORDING_MS`, default 60s per PRD §6), so a lost PttUp
/// can never leave the microphone running indefinitely.
pub fn worker_main(
    proxy: EventLoopProxy<DaemonEvent>,
    rx: mpsc::Receiver<Control>,
    duck: crate::platform::macos::duck::AudioDuck<crate::platform::macos::duck::OsBackend>,
) {
    let mut ptt = PushToTalk::new(300, 60_000);
    let mut capture: Option<crate::core::audio::AudioCapture> = None;
    let mut capture_start: Option<Instant> = None;
    let max_ms: u64 = std::env::var("WIFLOW_MAX_RECORDING_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    tracing::info!(
        "[session={}] worker started (recording watchdog max {max_ms}ms)",
        current_session()
    );
    // Next live-preview time while the mic is open (None between holds).
    let mut preview_at: Option<Instant> = None;
    loop {
        // Mic closed → block normally. Mic open → block only until the
        // watchdog deadline; on expiry the watchdog fires instead.
        let ctl = match capture_start {
            Some(start) => {
                let deadline = start + Duration::from_millis(max_ms);
                let now = Instant::now();
                if now >= deadline {
                    watchdog(
                        &mut ptt,
                        &mut capture,
                        &mut capture_start,
                        &proxy,
                        max_ms,
                        &duck,
                    );
                    continue;
                }
                // Wake at the earlier of the watchdog and the next preview.
                let preview_due = *preview_at.get_or_insert(start + PREVIEW_EVERY);
                let wake = deadline.min(preview_due);
                match rx.recv_timeout(wake.saturating_duration_since(now)) {
                    Ok(c) => c,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if Instant::now() >= deadline {
                            watchdog(
                                &mut ptt,
                                &mut capture,
                                &mut capture_start,
                                &proxy,
                                max_ms,
                                &duck,
                            );
                        } else {
                            if preview_allowed(Instant::now(), deadline) {
                                live_preview(&mut capture, &proxy);
                            }
                            preview_at = Some(Instant::now() + PREVIEW_EVERY);
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            None => {
                preview_at = None;
                match rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                }
            }
        };
        match ctl {
            Control::Down => {
                tracing::info!("[session={}] worker Control::Down", current_session());
                worker_on_control_down(&proxy, &mut ptt, &mut capture, &mut capture_start, &duck);
            }
            Control::Up => {
                tracing::info!("[session={}] worker Control::Up", current_session());
                match ptt.on_key_up(now_ms()) {
                    PttEvent::Transcribe { duration_ms } => {
                        capture_start = None;
                        match capture.take() {
                            Some(cap) => {
                                tracing::info!(
                                    "[session={}] capture stop requested ({duration_ms}ms hold)",
                                    current_session()
                                );
                                // Restore happens on the MAIN thread after injection
                                // completes — duck stays through transcription so
                                // speech + processing stay clean.
                                pipeline_on_worker(cap, duration_ms, &proxy);
                            }
                            None => {
                                tracing::warn!(
                                    "[session={}] no live capture to stop for this Up",
                                    current_session()
                                );
                                if proxy
                                    .send_event(DaemonEvent::Failed(
                                        "no capture for transcribe".into(),
                                    ))
                                    .is_err()
                                {
                                    tracing::error!(
                                        "[session={}] failure notice lost",
                                        current_session()
                                    );
                                }
                            }
                        }
                    }
                    // <300ms discards never touch the model: drop audio, reset tray.
                    PttEvent::DiscardedShort { duration_ms } => {
                        capture = None;
                        capture_start = None;
                        duck.restore();
                        tracing::info!(
                            "[session={}] discarded short hold ({duration_ms}ms)",
                            current_session()
                        );
                        if proxy
                            .send_event(DaemonEvent::Done {
                                text: String::new(),
                                duration_ms,
                                rtf: 0.0,
                            })
                            .is_err()
                        {
                            tracing::error!("[session={}] discard notice lost", current_session());
                        }
                    }
                    e => {
                        // App-side admission (PttMachine) already drops stray
                        // releases before they reach here; this only logs if
                        // one slips through. NEVER fake a Done from here —
                        // that masked the very lost-PttUp bug we're hunting.
                        tracing::warn!(
                            "[session={}] worker Control::Up ignored: {e:?}",
                            current_session()
                        );
                    }
                }
            }
            Control::Cancel => {
                tracing::info!("[session={}] worker Control::Cancel", current_session());
                match ptt.on_cancel() {
                    PttEvent::Cancelled => {
                        capture = None;
                        capture_start = None;
                        duck.restore();
                        tracing::info!(
                            "[session={}] dictation cancelled — mic released",
                            current_session()
                        );
                        if proxy
                            .send_event(DaemonEvent::Failed("cancelled".into()))
                            .is_err()
                        {
                            tracing::error!("[session={}] cancel notice lost", current_session());
                        }
                    }
                    e => tracing::debug!("cancel ignored: {e:?}"),
                }
            }
        }
    }
    tracing::warn!(
        "[session={}] worker control channel closed — worker exiting",
        current_session()
    );
}
#[cfg(test)]
mod tests {
    #[test]
    fn preview_skipped_near_watchdog_deadline() {
        let now = Instant::now();
        assert!(preview_allowed(now, now + Duration::from_secs(30)));
        assert!(!preview_allowed(now, now + Duration::from_millis(1999)));
        assert!(!preview_allowed(now, now + PREVIEW_DEADLINE_MARGIN));
        assert!(!preview_allowed(now + Duration::from_secs(1), now));
    }

    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<String>>);

    impl DaemonEventSender for Recorder {
        fn send_event(&self, event: DaemonEvent) -> Result<(), ()> {
            self.0.lock().unwrap().push(match event {
                DaemonEvent::Notice(m) => format!("notice:{m}"),
                DaemonEvent::Done { text, .. } => format!("done:{text}"),
                _ => "other".into(),
            });
            Ok(())
        }
    }

    #[test]
    fn edit_without_selection_notices_then_ends_empty() {
        let rec = Recorder::default();
        let cfg = crate::core::config::Config::default();
        finish_edit(
            EditInputs::default(),
            "make it shorter",
            &cfg,
            1,
            0.0,
            &rec,
            || None,
        );
        let ev = rec.0.lock().unwrap();
        assert_eq!(ev.len(), 2);
        assert!(ev[0].starts_with("notice:") && ev[0].contains("Select text first"));
        assert_eq!(ev[1], "done:");
    }

    #[test]
    fn edit_without_instruction_only_ends_empty() {
        let rec = Recorder::default();
        let cfg = crate::core::config::Config::default();
        finish_edit(EditInputs::default(), "  ", &cfg, 1, 0.0, &rec, || None);
        assert_eq!(*rec.0.lock().unwrap(), vec!["done:".to_string()]);
    }

    fn long_selection_notice(app: &'static str) -> String {
        let rec = Recorder::default();
        let cfg = crate::core::config::Config::default();
        let inputs = EditInputs {
            selection: Some(std::thread::spawn(|| Some("x".repeat(7000)))),
            app: Some(std::thread::spawn(move || Some(app.to_string()))),
            clipboard: Some("error: boom".into()),
            app_now: None,
        };
        finish_edit(inputs, "fix this", &cfg, 1, 0.0, &rec, || None);
        let ev = rec.0.lock().unwrap();
        assert_eq!(ev[1], "done:");
        ev[0].clone()
    }

    #[test]
    fn a_hold_in_a_code_editor_is_a_code_fix() {
        assert!(long_selection_notice("Code").contains("too long to fix"));
        assert!(long_selection_notice("Notes").contains("too long to edit"));
    }

    #[test]
    fn selection_moved_only_when_ax_disagrees() {
        assert!(selection_moved(Some("a"), Some("b".into())));
        assert!(!selection_moved(Some("a"), Some("a".into())));
        assert!(!selection_moved(Some("a"), None));
        assert!(!selection_moved(None, Some("b".into())));
    }

    #[test]
    fn stage_times_line_lists_every_stage() {
        let t = super::StageTimes {
            start: std::time::Instant::now(),
            hold_ms: 1200,
            prep_ms: 3,
            stt_ms: 380,
            context_ms: 0,
            cleanup_ms: 210,
        };
        let line = t.line();
        assert!(line.starts_with(
            "timing hold=1200ms prep=3ms stt=380ms context=0ms cleanup=210ms worker_total="
        ));
    }

    use super::*;

    #[test]
    fn test_capture_started_not_emitted_on_capture_failure() {
        // CI runs without a real mic; still, make the failure deterministic
        // by pointing the config at a known-missing device.
        let home = std::env::temp_dir().join(format!(
            "wiflow-test-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::env::set_var("HOME", &home);

        let support_dir = crate::core::config::app_support_dir();
        std::fs::create_dir_all(&support_dir).unwrap();
        std::fs::write(
            support_dir.join("config.json"),
            r#"{"mic_name":"no-such-device-xyz"}"#,
        )
        .unwrap();

        let cfg = crate::core::config::load_config();
        assert_eq!(cfg.mic_name.as_deref(), Some("no-such-device-xyz"));

        struct FakeSender {
            failed_msg: std::sync::Mutex<Option<String>>,
            capture_started_seen: std::sync::Mutex<bool>,
        }

        impl DaemonEventSender for FakeSender {
            fn send_event(&self, event: DaemonEvent) -> Result<(), ()> {
                match event {
                    DaemonEvent::Failed(msg) => {
                        *self.failed_msg.lock().unwrap() = Some(msg);
                    }
                    DaemonEvent::CaptureStarted { .. } => {
                        *self.capture_started_seen.lock().unwrap() = true;
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let sender = FakeSender {
            failed_msg: Default::default(),
            capture_started_seen: Default::default(),
        };

        let mut ptt = PushToTalk::new(300, 60_000);
        let mut capture: Option<crate::core::audio::AudioCapture> = None;
        let mut capture_start: Option<Instant> = None;
        let duck = crate::platform::macos::duck::AudioDuck::new(
            crate::platform::macos::duck::OsBackend,
            false, // duck_audio is false in the test config; irrelevant for this test
            crate::platform::macos::duck::PAUSE_DELAY,
        );
        worker_on_control_down(&sender, &mut ptt, &mut capture, &mut capture_start, &duck);

        let failed = sender.failed_msg.lock().unwrap().clone();
        let started = *sender.capture_started_seen.lock().unwrap();
        assert!(failed.is_some());
        let msg = failed.unwrap();
        assert!(msg.starts_with("capture failed:"), "{msg}");
        assert!(!started);
    }

    #[test]
    fn test_presets_are_distinct_ids() {
        let a = preset_hotkey(HotkeyPreset::RightOption);
        let b = preset_hotkey(HotkeyPreset::Fn);
        let c = preset_hotkey(HotkeyPreset::CtrlSpace);
        assert_ne!(a.id(), b.id());
        assert_ne!(a.id(), c.id());
        assert_ne!(b.id(), c.id());
    }
}
