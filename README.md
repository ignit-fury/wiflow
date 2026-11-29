# Wiflow

Wiflow is a macOS menu-bar dictation app written in Rust. Hold a hotkey,
speak, then release to transcribe and paste into the focused app.

Local transcription uses Whisper with Metal acceleration and a CPU fallback.
You can choose Groq for cloud transcription and configure Groq, Mistral,
or local Ollama for text cleanup. Settings also include a microphone picker,
recording pill, audio ducking, and a browser for your last 50 transcripts.

## Run

Use macOS 13+ on Apple Silicon, Rust 1.81 or newer, and Xcode Command Line
Tools (`xcode-select --install`). From the project directory:

```sh
cargo run --release
```

This opens the Wiflow window (Home, History, Settings, Permissions) and a
menu-bar icon. Closing the window keeps Wiflow running in the menu bar; reopen
it with **Open Wiflow…**. Use `--app` to start in the menu bar only (the login
item does this). Grant Microphone permission and the
Accessibility/Input Monitoring permissions requested for your hotkey and
paste injection in System Settings → Privacy & Security. After granting
permissions, restart Wiflow if macOS still blocks recording or hotkeys.

**Edit selected text by voice:** select text in any app, hold the push-to-talk
key (Right Option or Fn) together with Shift and say what to change: "make it
shorter", "fix the grammar", "translate to Spanish". The selection is replaced;
Cmd+Z undoes it. It uses your AI cleanup provider (with the default `auto`, Groq or
Mistral whenever a key exists, and then the selected text is sent to that
cloud provider; otherwise Ollama), so AI cleanup must be on. Selections up to
about 250 words. Not for terminals.

**Fix code by voice:** in a code editor (VS Code, Cursor, Windsurf, Xcode,
Zed, Sublime Text, Nova, BBEdit, JetBrains IDEs), copy the error first,
then select the broken code, hold the push-to-talk key with Shift and say
"fix this". Wiflow replaces the selection with the fixed code; Cmd+Z
undoes it. The clipboard is sent as the error only when it looks like one
(for example it contains "error", "traceback" or a code such as `E0106`).
AI cleanup must be on. Selections up to about 150 lines. Settings →
"Code fixes use": "Cloud, then local" (default; Groq
`openai/gpt-oss-120b`, then Mistral `codestral-latest` when Groq has no
key or fails, receive the code and the error) or "Local only"
(`qwen2.5-coder:7b` in Ollama; nothing leaves your Mac). Install the local
model once with `ollama pull qwen2.5-coder:7b`.

**Live text:** while you hold the key, the recording pill shows the words
heard so far. The pasted text still comes from the full pass when you
release. Turn it off in Settings ("Show words in the pill while dictating").
It uses the local model only. The pill shows words as they are spoken even
while a password field is focused (the paste is still blocked there), so turn
live text off when screen-sharing if that matters.

The default hotkey is Ctrl+Space. Fn and Right Option are also available.
For Fn, set System Settings → Keyboard → “Press 🌐 key to” to “Do Nothing”.
Focus a text field, hold the hotkey, speak, and release. Wiflow leaves Esc
unassigned; taps shorter than 300 ms are discarded. Wiflow stops recording
at 60 seconds. If injection fails, check the clipboard for your transcript.

On first local transcription, Wiflow downloads `base.en` (about 148 MB).
Settings offers `tiny.en` (78 MB) and `small.en` (488 MB). Download URLs use
a pinned upstream revision; Wiflow checks file size and SHA-256 before
installing a model. Interrupted downloads remain in `.bin.part` files and
resume on the next attempt. Existing models also undergo verification.

## Providers and local data

Speech recognition defaults to local: audio stays on your Mac. Selecting
Groq transcription sends audio to Groq. Cleanup and context are enabled by
default; configured cloud cleanup providers receive transcript/context
text. Disable those options in Settings for a fully local workflow, or
choose local Ollama. Code fixes have their own setting: for a fully local
workflow also set Settings → "Code fixes use" to "Local only", because the
default "Cloud, then local" sends the selected code and the copied error to
Groq or Mistral when their keys are saved. Mistral's free plan may use
request data for training; check its terms. Cloud providers require your
own credentials.

Add API keys from the menu bar under **AI Keys & Models**. Saving a key
checks it, and **Test API Keys** checks both again later; the result
appears as a notification ("works", "not set" or "rejected"). The check
uses no tokens. **Get Groq Key…** opens console.groq.com/keys; sign in,
create a key and click Copy within 2 minutes, and Wiflow offers to save
it, clears it from the clipboard and checks it. Create a Mistral key at
console.mistral.ai and paste it with **Mistral API Key…**. Wiflow also
reads `GROQ_API_KEY` and `MISTRAL_API_KEY`; nonempty
environment values override saved keys. Keep credentials outside the
repository.

When Groq or Mistral says a key is out of tokens (HTTP 429 or 402),
Wiflow stops using it until the limit resets (at least 1 minute, or the
provider's longer wait; 1 hour when credits run out) and shows one
notification. Meanwhile dictation and
voice-edit use the fallback chosen in Settings under "When an API key
runs out of tokens": local Ollama (default) or the auto chain. Voice-edit's
selected text follows the same routing, so with "Auto chain" a limited or
rejected Groq key sends the selection to Mistral. That setting applies when
a single provider is chosen. With Auto (the default), Groq then Mistral are
used, so a saved Mistral key means dictation and voice-edit text can go to
Mistral when Groq is limited or fails. Code fixes always try Groq, then
Mistral, then local.

| Data | Location |
| --- | --- |
| Settings, keys, history, vocabulary | `~/Library/Application Support/wiflow/` |
| Whisper models | `~/Library/Application Support/wiflow/models/` |
| Logs | `~/Library/Logs/wiflow/wiflow.log` |

Add recognition hints to `prompt.txt` in the app support directory.
Use Settings to clear transcript history. Review logs when recording,
transcription, or paste fails; they can contain transcript text.

## Development

Sentence cleanup and optional personal word replacements are described in
[corrections.md](docs/corrections.md). Both local and cloud transcription
use the same conservative cleanup and AI fallback checks.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Device and recording diagnostics:

```sh
cargo run -- --list-devices
cargo run -- --simulate-hold-ms 1500 --no-inject --dump-wav
```

The headless command records from the microphone and writes trimmed audio
to `/tmp/wiflow_hold.wav`. It currently caps capture at three seconds;
use the app for the live 60-second watchdog check.

See [architecture.md](architecture.md) for the module boundaries and
session lifecycle, [manual validation](docs/manual-validation.md) for
release checks and the long-audio regression, and [task.md](task.md) for
remaining work. Older phase documents describe their state at the time.

## Package

```sh
sh packaging/build-app.sh
sh packaging/make-dmg.sh
```

To keep macOS permissions across rebuilds, run this once first (macOS asks
for your password to trust the certificate):

```sh
sh packaging/make-signing-cert.sh
```

`build-app.sh` then signs with this "Wiflow Dev" certificate instead of
ad-hoc. Grant the permissions one last time after the first signed build. If
launch at login was turned on from a terminal build, turn it off and on again
in Wiflow so the login item points at the signed app.

The build script creates `target/Wiflow.app`, signed with the "Wiflow Dev"
certificate when present, otherwise ad-hoc. Follow
[NOTARIZE.md](docs/NOTARIZE.md) for signing and notarization before distribution.
