# Code fix by voice — design

Date: 2026-11-29
Status: implemented

## Goal

Select broken code in a code editor, hold the push-to-talk key with
Shift, say "fix this", and Wiflow replaces the selection with fixed code.
The error message comes from the clipboard. Groq fixes it first; the local
`qwen2.5-coder:7b` model takes over when Groq is unavailable.

## Today

- Voice-edit (PTT + Shift) rewrites the selected text by a spoken
  instruction (`core/edit.rs`, prompt `src/edit_prompt.txt`).
- Limits: 1,500 characters, 8 s budget, Ollama output cap 400 tokens,
  Ollama context 4,096 tokens.
- Voice-edit follows the dictation cleanup provider (`cleanup_provider`,
  currently `ollama` for this user) and the key-limit fallback.
- The local cleanup model is `llama3.2:3b`, too weak for code.

## Model choice (tested 2026-11-28 on an Apple M4, 16 GB)

Two bugs (a Python `TypeError`, a Rust missing-lifetime error), instruct
mode:

| Model | Result | Speed |
|---|---|---|
| `qwen2.5-coder:7b` (Ollama, 4.7 GB) | both fixes correct, both compile | 22 tokens/s, 2–3 s per fix when loaded |
| Ternary Bonsai 2.5 27B Q2_0 (llama.cpp, 7.7 GB) | both fixes correct | 10.7 tokens/s; with thinking on, up to 6 min; Ollama cannot load it |

Chosen: Groq `openai/gpt-oss-120b` first, local `qwen2.5-coder:7b` as the
fallback. Bonsai was rejected: it needs a second local engine and does not
fit well in 16 GB next to Whisper and `llama3.2:3b`.

## Behaviour

### Trigger

Same keys as voice-edit. The hold is a code fix when the front app is a
code editor, matched by app name: Visual Studio Code (also "Code"),
Cursor, Windsurf, Xcode, Zed, Sublime Text, Nova, BBEdit, IntelliJ IDEA,
PyCharm, WebStorm, GoLand, RustRover, CLion, Android Studio, Fleet. In any
other app the hold is a normal voice-edit. Terminals stay excluded.

### Error message

At release, Wiflow reads the clipboard before it reads the selection
(reading the selection may use Cmd+C, which replaces the clipboard). The
clipboard is sent as the error only when it:

1. is not empty after trimming,
2. is at most 4,000 characters,
3. differs from the selection (after trimming both), and
4. contains an error marker, case-insensitive: `error`, `exception`,
   `traceback`, `panicked`, `failed`, `failure`, `warning`, `undefined`,
   `cannot`, `expected`, `not found`, `segmentation fault`, or a code of
   the form `E` + 4 digits (`E0106`) or `TS` + 4 digits (`TS2345`).

Otherwise nothing from the clipboard is sent; the spoken instruction and
the code go alone. The marker check keeps a stale clipboard (a copied
password, an unrelated note) out of the request.

### Provider order

New setting `code_fix_provider`, shown in Settings as "Code fixes use":

| Value | Label | Order |
|---|---|---|
| `"groq"` (default) | Groq, then local | Groq `openai/gpt-oss-120b`, then Ollama `qwen2.5-coder:7b` |
| `"ollama"` | Local only | Ollama `qwen2.5-coder:7b` |

Unknown or empty values read as `"groq"`. With `"groq"`, Groq is left out
when it has no key or is in a key-limit skip period, and any Groq failure
moves on to Ollama in the same call. A 429 or 402 starts the usual skip
period with its one notification. Dictation cleanup and normal voice-edit
keep using `cleanup_provider`; this setting does not touch them.

Groq requests for code use `reasoning_effort: "medium"` (cleanup keeps
`"low"`).

Privacy: with `"groq"`, the selected code and the accepted error are sent
to Groq. With `"ollama"`, nothing leaves the Mac.

### Limits

- Selection: at most 6,000 characters (about 150 lines); longer is refused
  before any model call: "The selection is too long to fix (max 6000
  characters)."
- Whole fix: 2 minutes. Each Groq request: 20 s.
- Ollama: output cap 2,500 tokens, context 8,192 tokens.

### Reply

- The prompt (`src/code_fix_prompt.txt`) asks for only the corrected code
  that replaces the selection: same language, style and indentation,
  changing only what the fix needs, no explanation, no fences.
- Wiflow removes a surrounding ``` fence and its language tag line. The
  first line's leading whitespace is kept (voice-edit trims it today).
- Refused, with the code left alone:
  - empty reply: "The fix came back empty.";
  - longer than 3 × the selection + 400 characters: "The fix came back
    far too long; your code was left alone.";
  - unchanged: "No change was needed."
- The fix replaces the selection by the existing paste path, so Cmd+Z
  undoes it. The moved-selection check and the password-field guard apply
  as for voice-edit.
- If Ollama reports that `qwen2.5-coder:7b` is not installed, the notice
  says: "Run `ollama pull qwen2.5-coder:7b` to fix code locally."

## Components

| Piece | Change |
|---|---|
| `core/edit.rs` | `Mode { Text, Code }`; `run` takes the mode. Pure `is_code_editor(app: &str) -> bool`. Pure `error_from_clipboard(clip: &str, selection: &str) -> Option<String>`. Code-mode request check (6,000 characters) and reply check (fences, indentation, length, unchanged). `build_code_message(instruction, error, selection)`. |
| `src/code_fix_prompt.txt` | The code fix system prompt. |
| `core/cleanup.rs` | `code_chat(system, user, cfg)`, shaped like `edit_chat`, reusing `route`, `walk`, `start_skip` and `edit_error`. Model constants `CODE_GROQ_MODEL = "openai/gpt-oss-120b"`, `CODE_OLLAMA_MODEL = "qwen2.5-coder:7b"`. `CleanupBudget::for_code()` with the limits above; the budget gains a cloud request cap, an Ollama context size and a reasoning effort. Ollama "model not found" maps to the pull hint. |
| `core/config.rs` | `code_fix_provider: String`, serde default `"groq"`. |
| `daemon.rs` | On an edit hold: read the clipboard first, then start the selection read; read the front app name in a thread while speech is transcribed; pick the mode from it and pass mode and accepted error to `edit::run`. |
| `platform/macos` | A clipboard text read, using the existing `arboard` dependency. |
| `ui/settings.rs` | Radio row "Code fixes use": "Groq, then local" / "Local only". |
| `README.md` | A "Fix code by voice" section, including the privacy note. |

## Error handling

Every failure leaves the code untouched and shows one notice: too long,
every provider failed (each named, as `edit_error` does today), model
missing, time out, selection moved. A failed clipboard read means no error
text, not a failed fix. A failed app name read means a normal voice-edit.

## Testing

Unit tests, written before the code:

- `is_code_editor`: listed editors match; Safari, Notes, Terminal, iTerm2
  do not.
- `error_from_clipboard`: a Rust error, a Python traceback and a `TS2345`
  message are accepted; empty text, text over 4,000 characters, text equal
  to the selection, and a password-like string without markers are
  refused.
- Reply check: fence and language tag removed, first-line indentation
  kept, too-long and unchanged replies refused.
- Request check: 6,000 characters allowed, 6,001 refused, in code mode
  only; text mode keeps 1,500.
- Provider order: `"groq"` gives Groq then Ollama; `"ollama"` gives Ollama
  only; Groq skipped or without a key gives Ollama only.
- `for_code()` budget values; Groq body uses `reasoning_effort: "medium"`
  for code and `"low"` for cleanup.
- Config: old files load with `"groq"`.
- Existing voice-edit and dictation tests stay green.

Live: an ignored test sends the Python and Rust bugs through `code_chat`
to Groq and to Ollama. By hand: fix a real compiler error in VS Code with
the error copied from the terminal.

Then `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
the full `cargo test`.

## Out of scope

- Compiling or running tests to check a fix.
- Reading errors from the editor itself (extensions, language servers).
- Code mode outside the listed editors, and a separate shortcut.
- Choosing other code models in Settings.

## As built

- `core/edit.rs` has a separate `run_code` instead of a `Mode` enum; the
  daemon picks `run` or `run_code` from the front app's name.
- The missing-model notice is the existing Ollama message: "model not
  installed — run `ollama pull qwen2.5-coder:7b`".
- Code fixes use Ollama `keep_alive` "5m" and skip the reload-on-timeout
  warm-up, so `qwen2.5-coder:7b` is not pinned in memory.
- Error texts name each provider as "<Provider> edit failed: …"
  (`edit_error`, shared with voice-edit).
- Editor names include executable names (`sublime_text`, `idea`,
  `studio`), because System Events reports those.
- The reply's first fenced block is used, wherever it appears.
- The front app is re-checked before a code fix is pasted; if it changed,
  the edit is not applied.
