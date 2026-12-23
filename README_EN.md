# AeroDive 0.4.1

[简体中文](README.md) · [MIT license](LICENSE) · [Example configuration](aerodive.example.toml)

AeroDive is a desktop AI agent for Windows and macOS. Ask it to inspect a window, guide you to a control, or carry out a task. Change the instructions while it works, or press **Esc twice** to stop an active task. It runs as a command bar, CLI, or local MCP server.

The Rust core handles planning, approval, cancellation, skill replay and MCP. Windows uses DXGI/GDI, UI Automation and WinRT OCR. The macOS preview pairs the core with a Swift helper for ScreenCaptureKit, Accessibility, Vision, CoreGraphics and audio. Validate permissions and controls on the intended Mac before relying on unattended tasks.

## Language

On startup AeroDive checks the Windows user interface language or the Mac's preferred languages. Unsupported locales fall back to English. The first matching setting wins in this order.

1. `--lang` on the command line
2. `AERODIVE_LANG` in the environment
3. `language` under `[general]` in `aerodive.toml`
4. System preferences

Use `auto` to follow the OS, including when overriding another setting. Restart the process after changes. For help before the configuration file loads, use the flag or environment variable.

| Language | Example | Local shortcut | Stop command |
| --- | --- | --- | --- |
| Simplified Chinese | `zh-CN` | 复制 | 急停 |
| Traditional Chinese | `zh-TW` | 複製 | 停止 |
| English | `en` | copy | stop |
| Japanese | `ja` | コピー | 止めて |
| Korean | `ko` | 복사 | 중지 |

Regional tags such as `zh-HK`, `zh-Hant`, `en-US`, `ja-JP` and `ko-KR` are accepted. The command bar, CLI descriptions, diagnostics, approval guidance, replay controls and MCP tool descriptions use the selected language. Protocol names and saved actions stay stable. Raw technical diagnostics, approval evidence, historical results and configuration comments may still contain Chinese. Model-generated replies depend on the selected provider.

Edit the appropriate sections of the generated file. Keep any other settings you already have.

```toml
[general]
language = "auto"
mode = "approve"
allow_shell = false

[capture]
ocr_lang = "auto"

[voice]
language = "auto"
```

Voice `auto` follows the interface. Explicit voice language codes remain in effect. OCR uses its own system language settings and installed recognition resources. Changing the interface does not install OCR packs or speech models.

## Build on Windows

Install Rust stable with rustup, Git and the Windows build prerequisites for your Rust toolchain. The checkout defaults to x64 Windows gnullvm. The build script also uses import libraries from the GNU toolchain.

```powershell
git clone --branch v0.4.1 https://github.com/chenxueping613-hue/AeroDive.git
cd AeroDive
rustup target add x86_64-pc-windows-gnullvm x86_64-pc-windows-gnu
cargo build --release --locked
$exe = (Resolve-Path .\target\x86_64-pc-windows-gnullvm\release\aerodive.exe).Path
& $exe --lang en --help
& $exe init
& $exe doctor
```

For an MSVC installation with Visual Studio C++ build tools, pass `--target x86_64-pc-windows-msvc` to Cargo and use the matching output directory.

## Build on macOS 14+

Use Xcode command line tools, Rust stable with rustup and Python 3. From the checkout, run the following commands. Omit `--universal` for the host architecture only.

```bash
bash scripts/build-macos.sh --universal
BIN="$PWD/dist/AeroDive.app/Contents/MacOS"
echo '{}' | "$BIN/aerodive-native" authorize
echo '{}' | "$BIN/aerodive-native" permissions
"$BIN/aerodive" --lang en doctor
python3 scripts/smoke-macos.py "$BIN"
```

Keep both binaries inside the app. This is a locally signed development build. In System Settings, review Screen Recording, Accessibility and Input Monitoring for the requesting app. Restart after granting permissions. The microphone is only needed for voice. The interactive smoke test reads the current screen, so close sensitive windows first. CI uses a headless smoke test and synthetic Mac frames for Rust unit tests.

## First session

Run `init` once in a dedicated working directory. The default file is `aerodive.toml`. For a different file use `--config PATH`. Configure a vision-capable planner before running a goal. For example, select `openai` and set `OPENAI_API_KEY` in your environment, or point the `ollama` provider at a local vision model. Third-party endpoints require their own credentials. Claude and Anthropic endpoints are disabled.

```powershell
& $exe --lang en inspect --json
& $exe --lang en --mode guide app
& $exe --lang ja --mode guide run "保存ボタンを探して"
& $exe --lang ko skills list
```

Use **Alt+Space** (Option+Space on Mac) for the command bar. Enter submits a goal. During a task, submit again to steer it. The voice button needs a working microphone and a transcription service. Supported routes include a local HTTP endpoint, Whisper, Gemini Live and OpenAI Realtime.

| Mode | Behavior |
| --- | --- |
| `guide` | Show guidance without automated desktop input. |
| `approve` | Default. Request approval for actions that require it. Headless requests cannot accept a dialog. |
| `background` | Allow supported accessibility and other background actions. Block physical keyboard, mouse and focus changes. |
| `drive` | Execute routine actions automatically. High-risk actions require confirmation. |

Background text entry and invocation depend on the target application's accessibility support. An incomplete Enter action may leave text in a field. Check the state before retrying. A stop cancels pending work but cannot undo an action that already happened.

## MCP

Use absolute paths. Replace the example paths with your own. On macOS use the executable in the app bundle.

```json
{
  "mcpServers": {
    "aerodive": {
      "command": "C:\\AeroDive\\aerodive.exe",
      "args": ["--config", "C:\\AeroDive\\aerodive.toml", "--lang", "en", "--mode", "guide", "--no-overlay", "mcp"]
    }
  }
}
```

The server speaks JSON-RPC over stdio. Start with `desktop_inspect`. Other tools are `desktop_act`, `desktop_run_goal`, `desktop_highlight`, `desktop_windows`, `desktop_clipboard`, `desktop_shell`, `desktop_cdp`, `skill_manage`, `desktop_steer` and `desktop_stop`. Use `notifications/cancelled` for one request. A server configured for Guide prevents per-call escalation to a writable mode.

## Privacy and limits

- Use HTTPS for remote model and speech endpoints, including LAN servers. Only localhost, 127.0.0.0/8 and [::1] allow HTTP. This applies even without API keys.

- A cloud planner can receive screen images and element text. Review `blocked_windows` and `mask_background_windows`. Set `privacy_shield_local_too` if the same restrictions should apply to local planners. Close sensitive windows before testing.
- Tracing is enabled by default. Trace files under `runs/` can include screenshots and task history. Keep these, `skills/`, credentials and local configuration private. Set `enable_trace = false` to disable replay recording.
- Shell access and browser debugging are off by default. Only enable them in a trusted environment. Keep `prefer_clipboard_paste = false` to avoid races with other clipboard writers.
- The example limits a run to 180 seconds and 30 model calls. Adjust `max_run_secs` and `max_api_calls_per_run` to suit your setup.

## Development

Run `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings` on Windows. On Mac, specify the native Rust target explicitly or use the build script above. Report the OS, language, mode and steps to reproduce in an issue. Redact secrets and private screen contents.
