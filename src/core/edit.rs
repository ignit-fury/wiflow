//! Voice-edit: rewrite the selected text by a spoken instruction.
//!
//! Pure logic plus one provider call. The worker reads the selection and
//! passes it in; nothing here touches the OS (rules.md §3).

use crate::core::config::Config;

const EDIT_SYSTEM_PROMPT: &str = include_str!("../edit_prompt.txt");

/// About 250 words. The Ollama output cap (400 tokens) cannot hold a longer
/// rewrite, so longer selections are refused up front.
pub const MAX_SELECTION_CHARS: usize = 1500;

const CODE_SYSTEM_PROMPT: &str = include_str!("../code_fix_prompt.txt");

/// About 150 lines of code.
pub const MAX_CODE_CHARS: usize = 6000;

/// Longest clipboard text sent as the error.
pub const MAX_ERROR_CHARS: usize = 4000;

/// Apps whose voice-edit holds are code fixes (System Events process names).
const CODE_EDITORS: &[&str] = &[
    "Code",
    "Visual Studio Code",
    "Cursor",
    "Windsurf",
    "Xcode",
    "Zed",
    "Sublime Text",
    "Nova",
    "BBEdit",
    "IntelliJ IDEA",
    "PyCharm",
    "WebStorm",
    "GoLand",
    "RustRover",
    "CLion",
    "Android Studio",
    "Fleet",
    // Executable names, which is what System Events reports for these apps.
    "sublime_text",
    "idea",
    "studio",
];

/// Words that mark clipboard text as an error message (lowercase).
const ERROR_MARKERS: &[&str] = &[
    "error",
    "exception",
    "traceback",
    "panicked",
    "failed",
    "failure",
    "warning",
    "undefined",
    "cannot",
    "expected",
    "not found",
    "segmentation fault",
];

pub fn build_user_message(instruction: &str, selection: &str) -> String {
    format!(
        "INSTRUCTION: {}\n\nTEXT:\n{}",
        instruction.trim(),
        selection
    )
}

/// Checks before any model call. `Err` is the user-facing notice.
pub fn check_request(cfg: &Config, selection: Option<&str>) -> Result<(), String> {
    check_selection(cfg, selection, MAX_SELECTION_CHARS, "edit")
}

/// The same checks for a code fix, with the larger code limit.
pub fn check_code_request(cfg: &Config, selection: Option<&str>) -> Result<(), String> {
    check_selection(cfg, selection, MAX_CODE_CHARS, "fix")
}

fn check_selection(
    cfg: &Config,
    selection: Option<&str>,
    max: usize,
    verb: &str,
) -> Result<(), String> {
    if !cfg.cleanup_enabled {
        return Err("Editing needs AI cleanup: turn it on in Settings.".into());
    }
    let selection = selection.map(str::trim).unwrap_or_default();
    if selection.is_empty() {
        return Err("Select text first, then hold the key with Shift.".into());
    }
    if selection.chars().count() > max {
        return Err(format!(
            "The selection is too long to {verb} (max {max} characters)."
        ));
    }
    Ok(())
}

/// Drop a short "Here is the edited text:" style first line. Only a line that
/// ends with a colon is dropped, so real text such as "Results look good."
/// is never mistaken for a label.
fn strip_edit_preamble(s: &str) -> String {
    if let Some((first, rest)) = s.split_once('\n') {
        let f = first.trim().to_ascii_lowercase();
        let label = [
            "here is",
            "here's",
            "sure",
            "edited",
            "rewritten",
            "translated",
            "translation",
        ]
        .iter()
        .any(|p| f.starts_with(p));
        if label && f.ends_with(':') && f.len() <= 60 {
            return rest.trim().to_string();
        }
    }
    s.trim().to_string()
}

/// Clean the model's reply and refuse unusable ones. `Err` is the notice.
pub fn check_result(selection: &str, raw: &str) -> Result<String, String> {
    let mut text = strip_edit_preamble(raw.replace("```", "").trim());
    if !selection.trim_start().starts_with(['"', '\'', '“', '‘']) {
        text = crate::core::cleanup::strip_surrounding_quotes(&text);
    }
    if text.is_empty() {
        return Err("The edit came back empty.".into());
    }
    // A rewrite never grows the text many-fold; this catches a runaway answer.
    if text.len() > selection.len().saturating_mul(6).max(200) {
        return Err("The edit came back far too long; your text was left alone.".into());
    }
    if text == selection.trim() {
        return Err("The edit left your text unchanged.".into());
    }
    Ok(text)
}

/// Selection + spoken instruction in, edited text out. `Err` is a notice for
/// the user; the caller leaves their text untouched.
pub fn run(instruction: &str, selection: Option<&str>, cfg: &Config) -> Result<String, String> {
    check_request(cfg, selection)?;
    let selection = selection.unwrap_or_default();
    let raw = crate::core::cleanup::edit_chat(
        EDIT_SYSTEM_PROMPT,
        &build_user_message(instruction, selection),
        cfg,
    )?;
    check_result(selection, &raw)
}

/// True when `app` (the front app's name) is a code editor: an exact match
/// or the name followed by a space ("PyCharm CE", "Code - Insiders").
pub fn is_code_editor(app: &str) -> bool {
    let app = app.trim().to_lowercase();
    CODE_EDITORS.iter().any(|e| {
        let e = e.to_lowercase();
        app == e || app.starts_with(&format!("{e} "))
    })
}

/// The clipboard text to send as the error, or `None`. Only text that looks
/// like an error is sent, so a stale clipboard (a password, a note) never
/// leaves the Mac.
pub fn error_from_clipboard(clip: &str, selection: &str) -> Option<String> {
    let clip = clip.trim();
    if clip.is_empty() || clip.chars().count() > MAX_ERROR_CHARS || clip == selection.trim() {
        return None;
    }
    let lower = clip.to_lowercase();
    let marked = ERROR_MARKERS.iter().any(|m| lower.contains(m)) || has_error_code(clip);
    marked.then(|| clip.to_string())
}

/// A compiler code such as `E0106` or `TS2345`.
fn has_error_code(s: &str) -> bool {
    s.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
        w.strip_prefix("TS")
            .or_else(|| w.strip_prefix('E'))
            .is_some_and(|d| d.len() == 4 && d.bytes().all(|b| b.is_ascii_digit()))
    })
}

pub fn build_code_message(instruction: &str, error: Option<&str>, selection: &str) -> String {
    let error = error.map_or(String::new(), |e| format!("ERROR:\n{e}\n\n"));
    format!(
        "INSTRUCTION: {}\n\n{error}CODE:\n{selection}",
        instruction.trim()
    )
}

/// Drop a ``` fence (and its language tag line) around the whole reply.
fn strip_code_fence(raw: &str) -> &str {
    let t = raw.trim();
    let mut off = 0;
    for line in t.split_inclusive('\n') {
        if line.starts_with("```") {
            let after = &t[off + line.len()..];
            let open = line.trim_end();
            // "```x = 1```": opened and closed on one line.
            if open.len() > 6 && open.ends_with("```") && after.is_empty() {
                return open[3..open.len() - 3].trim();
            }
            let mut end = after.len();
            let mut at = 0;
            for l in after.split_inclusive('\n') {
                if l.starts_with("```") {
                    end = at;
                    break;
                }
                at += l.len();
            }
            return after[..end].trim();
        }
        off += line.len();
    }
    t
}

/// Give the fix the selection's first-line indentation and trailing newline,
/// so pasting it over the selection keeps the surrounding code aligned.
/// shortcut: only the first line is re-indented; if models start shifting
/// whole blocks, re-indent every line by the difference.
fn match_edges(selection: &str, code: &str) -> String {
    let lead =
        &selection[..selection.len() - selection.trim_start_matches(['\n', '\r', ' ', '\t']).len()];
    let tail = if selection.ends_with('\n') { "\n" } else { "" };
    format!("{lead}{}{tail}", code.trim())
}

/// Clean the model's code and refuse unusable replies. `Err` is the notice.
pub fn check_code_result(selection: &str, raw: &str) -> Result<String, String> {
    let code = strip_code_fence(raw);
    if code.trim().is_empty() {
        return Err("The fix came back empty.".into());
    }
    let code = match_edges(selection, code);
    if code.len() > selection.len().saturating_mul(3) + 400 {
        return Err("The fix came back far too long; your code was left alone.".into());
    }
    if code.trim() == selection.trim() {
        return Err("No change was needed.".into());
    }
    Ok(code)
}

/// Selected code + spoken instruction (+ the copied error) in, fixed code
/// out. `Err` is a notice; the caller leaves the code untouched.
pub fn run_code(
    instruction: &str,
    selection: Option<&str>,
    error: Option<&str>,
    cfg: &Config,
) -> Result<String, String> {
    check_code_request(cfg, selection)?;
    let selection = selection.unwrap_or_default();
    let raw = crate::core::cleanup::code_chat(
        CODE_SYSTEM_PROMPT,
        &build_code_message(instruction, error, selection),
        cfg,
    )?;
    check_code_result(selection, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn user_message_carries_instruction_and_text() {
        assert_eq!(
            build_user_message(" make it shorter ", "Hello there, how are you?"),
            "INSTRUCTION: make it shorter\n\nTEXT:\nHello there, how are you?"
        );
    }

    #[test]
    fn request_needs_ai_cleanup_and_a_usable_selection() {
        assert!(check_request(&cfg(), Some("Hello there")).is_ok());
        let off = Config {
            cleanup_enabled: false,
            ..cfg()
        };
        assert!(check_request(&off, Some("Hello"))
            .unwrap_err()
            .contains("Settings"));
        assert!(check_request(&cfg(), None)
            .unwrap_err()
            .contains("Select text first"));
        assert!(check_request(&cfg(), Some("  \n "))
            .unwrap_err()
            .contains("Select text first"));
        let long = "a".repeat(MAX_SELECTION_CHARS + 1);
        assert!(check_request(&cfg(), Some(&long))
            .unwrap_err()
            .contains("too long"));
        assert!(check_request(&cfg(), Some(&long[..MAX_SELECTION_CHARS])).is_ok());
    }

    #[test]
    fn result_passes_through_a_clean_edit() {
        assert_eq!(
            check_result("Hello there, how are you today?", "Hi, how are you?").unwrap(),
            "Hi, how are you?"
        );
    }

    #[test]
    fn result_drops_preamble_quotes_and_fences() {
        assert_eq!(
            check_result("long text here", "Here is the edited text:\nShort text.").unwrap(),
            "Short text."
        );
        assert_eq!(
            check_result("long text here", "\"Short text.\"").unwrap(),
            "Short text."
        );
        assert_eq!(
            check_result("long text here", "```\nShort text.\n```").unwrap(),
            "Short text."
        );
    }

    #[test]
    fn result_keeps_quotes_when_the_selection_was_quoted() {
        assert_eq!(check_result("\"Hello there\"", "\"Hi\"").unwrap(), "\"Hi\"");
    }

    #[test]
    fn result_keeps_a_first_line_that_only_looks_like_a_label() {
        let raw = "Results look good.\nNext steps are below.";
        assert_eq!(
            check_result("The results look good.\nNext steps are below, ok?", raw).unwrap(),
            raw
        );
    }

    #[test]
    fn result_rejects_empty_runaway_and_unchanged() {
        assert!(check_result("hello", "").unwrap_err().contains("empty"));
        assert!(check_result("hello", "``` ```")
            .unwrap_err()
            .contains("empty"));
        assert!(check_result("hello world", &"x".repeat(300))
            .unwrap_err()
            .contains("too long"));
        assert!(check_result("Hello world", " Hello world ")
            .unwrap_err()
            .contains("unchanged"));
    }

    #[test]
    fn run_refuses_before_calling_any_model() {
        // No selection: must return the notice without touching a provider.
        let err = run("make it shorter", None, &cfg()).unwrap_err();
        assert!(err.contains("Select text first"));
    }

    #[test]
    fn code_editors_are_recognised_by_app_name() {
        for app in [
            "Code",
            "Visual Studio Code",
            "Code - Insiders",
            "cursor",
            "Xcode",
            "Zed",
            "PyCharm",
            "PyCharm CE",
            "IntelliJ IDEA",
            "Android Studio",
            "Sublime Text",
            "sublime_text",
            "pycharm",
            "idea",
            "studio",
        ] {
            assert!(is_code_editor(app), "{app}");
        }
        for app in ["Safari", "Notes", "Terminal", "iTerm2", "Codex", ""] {
            assert!(!is_code_editor(app), "{app}");
        }
    }

    #[test]
    fn clipboard_counts_as_an_error_only_when_it_looks_like_one() {
        let code = "raise ValueError('bad')";
        let rust = "error[E0106]: missing lifetime specifier\n --> src/main.rs:1:36";
        assert_eq!(error_from_clipboard(rust, code).as_deref(), Some(rust));
        let py = "Traceback (most recent call last):\n  File \"a.py\", line 3\nTypeError: bad";
        assert!(error_from_clipboard(py, code).is_some());
        assert!(error_from_clipboard("src/a.ts(3,5): TS2345 Argument of type", code).is_some());
        assert!(error_from_clipboard("  \n", code).is_none());
        assert!(error_from_clipboard("hunter2!Xy9", code).is_none());
        // The selection itself contains "Error" but is not an error message.
        assert!(error_from_clipboard(code, code).is_none());
        let long = format!("error: {}", "x".repeat(MAX_ERROR_CHARS));
        assert!(error_from_clipboard(&long, code).is_none());
    }

    #[test]
    fn code_requests_allow_150_lines_and_text_edits_keep_their_limit() {
        let long = "a".repeat(MAX_CODE_CHARS);
        assert!(check_code_request(&cfg(), Some(&long)).is_ok());
        let longer = "a".repeat(MAX_CODE_CHARS + 1);
        assert!(check_code_request(&cfg(), Some(&longer))
            .unwrap_err()
            .contains("too long to fix (max 6000 characters)"));
        assert!(check_request(&cfg(), Some(&long))
            .unwrap_err()
            .contains("too long to edit"));
        assert!(check_code_request(&cfg(), None)
            .unwrap_err()
            .contains("Select text first"));
    }

    #[test]
    fn code_result_drops_fences_and_keeps_the_selection_edges() {
        let sel = "    return 'Total: ' + total\n";
        let raw = "```python\nreturn 'Total: ' + str(total)\n```";
        assert_eq!(
            check_code_result(sel, raw).unwrap(),
            "    return 'Total: ' + str(total)\n"
        );
        let sel = "fn a() {\n    1\n}";
        assert_eq!(
            check_code_result(sel, "fn a() {\n    2\n}\n").unwrap(),
            "fn a() {\n    2\n}"
        );
    }

    #[test]
    fn fence_is_taken_from_the_first_block_anywhere_in_the_reply() {
        assert_eq!(
            strip_code_fence("Here is the fix:\n```py\nx = 2\n```"),
            "x = 2"
        );
        assert_eq!(
            strip_code_fence("```py\nx = 2\n```\n\nThis converts it."),
            "x = 2"
        );
        assert_eq!(strip_code_fence("```py\nx = 2"), "x = 2");
        assert_eq!(strip_code_fence("```x = 1```"), "x = 1");
        assert_eq!(strip_code_fence("  x = 1  "), "x = 1");
    }

    #[test]
    fn match_edges_keeps_leading_newlines() {
        assert_eq!(
            check_code_result("\n    return x\n", "return y").unwrap(),
            "\n    return y\n"
        );
    }

    #[test]
    fn code_length_limit_is_exact() {
        let sel = "abc";
        let limit = sel.len() * 3 + 400;
        assert!(check_code_result(sel, &"y".repeat(limit)).is_ok());
        assert!(check_code_result(sel, &"y".repeat(limit + 1))
            .unwrap_err()
            .contains("too long"));
    }

    #[test]
    fn code_result_rejects_empty_runaway_and_unchanged() {
        assert!(check_code_result("x = 1", "```\n```")
            .unwrap_err()
            .contains("empty"));
        assert!(check_code_result("x = 1", &"y".repeat(500))
            .unwrap_err()
            .contains("too long"));
        assert!(check_code_result("x = 1\n", "x = 1")
            .unwrap_err()
            .contains("No change"));
    }

    #[test]
    fn code_message_carries_the_error_only_when_there_is_one() {
        assert_eq!(
            build_code_message(" fix this ", Some("TypeError: x"), "a + 1"),
            "INSTRUCTION: fix this\n\nERROR:\nTypeError: x\n\nCODE:\na + 1"
        );
        assert_eq!(
            build_code_message("fix this", None, "a + 1"),
            "INSTRUCTION: fix this\n\nCODE:\na + 1"
        );
    }

    #[test]
    fn run_code_refuses_before_calling_any_model() {
        let err = run_code("fix this", None, Some("error: x"), &cfg()).unwrap_err();
        assert!(err.contains("Select text first"));
    }

    /// Sends a real bug to Groq (when the key works) and to local Ollama.
    /// `cargo test live_code_fix -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_code_fix() {
        let code = "def total_price(items):\n    total = 0\n    for item in items:\n        total += item['price'] * item['qty']\n    return 'Total: ' + total\n";
        let error = "TypeError: can only concatenate str (not \"int\") to str";
        for provider in ["groq", "ollama"] {
            let cfg = Config {
                code_fix_provider: provider.into(),
                ..Config::default()
            };
            let t = std::time::Instant::now();
            let fixed = run_code("fix this", Some(code), Some(error), &cfg).unwrap();
            println!("{provider} in {:?}:\n{fixed}", t.elapsed());
            assert!(fixed.contains("str(total)") || fixed.contains("f'") || fixed.contains("f\""));
        }
    }
}
