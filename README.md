# LLM-Grammarly

A fast, local, private Windows & macOS grammar and spelling corrector written in Rust (`eframe`/`egui` + embedded `llama.cpp` with Vulkan GPU on Windows, Apple Metal GPU on macOS, and automatic CPU fallback on both).

Use **Live Fix** to press a system-wide hotkey in any text field (with automatic image protection and optional contextual wrong-word fixing), switch to **Review Docs** to inspect and apply local AI fixes across `.txt`, `.md`, and `.docx` files with word diffs, formatting preservation, and automatic backups, or add custom terms to **Ignore Words** so usernames, slang, and jargon stay untouched — no cloud APIs, no Python runtime, and no external Ollama server required.

- **Download for Windows (x64)**: [`LLM-Grammarly.exe`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly.exe)
- **Download for macOS (Apple Silicon & Intel)**: [`LLM-Grammarly-macOS.dmg`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly-macOS.dmg)
- **GitHub Releases**: [Latest Release](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest) · [All Releases](https://github.com/revisionhiep-create/LLM-Grammarly/releases)

---

## Demo Video

[![Watch the LLM-Grammarly Demo on YouTube](assets/demo-thumbnail-v5.jpg)](https://www.youtube.com/watch?v=tPXEYWDcJTQ)

▶ **[Watch the demo on YouTube](https://www.youtube.com/watch?v=tPXEYWDcJTQ)** — Portable GitHub download & quick setup, F8 Live Fix with instant floating word-diff popup, Review Docs (`.docx`/`.md`/`.txt`) batch diffs with automatic backups, and Ignore Words lore/name protection.

---

## Download & Launch on macOS (Universal — Apple Silicon & Intel)

A single self-contained Universal macOS `.app` (`arm64` + `x86_64`, macOS 12+) with Apple Metal GPU shaders and `llama.cpp` compiled directly into the binary — no Homebrew libraries, Python, or Ollama required:

- **Direct Download (Latest macOS)**: [`LLM-Grammarly-macOS.dmg`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly-macOS.dmg)
- **GitHub Releases (macOS & Windows)**: [Latest Release](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest) · [All Releases](https://github.com/revisionhiep-create/LLM-Grammarly/releases)

### Launching on macOS

1. **Download [`LLM-Grammarly-macOS.dmg`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly-macOS.dmg)** from GitHub Releases and double-click it in **Finder**.
2. **Drag `LLM-Grammarly.app` into `Applications`**.
3. **Allow the unsigned open-source app on first launch**:
   - Double-click **LLM-Grammarly** in **Applications** (if macOS Gatekeeper warns about an unidentified developer, open **System Settings → Privacy & Security → Open Anyway**, or run `xattr -cr /Applications/LLM-Grammarly.app` in Terminal).
4. **Download the AI model on first launch**:
   - Click **Download & Turn On** in the app window (models are saved by default to `~/Library/Application Support/LLM-Grammarly/Models`, or click **Browse...** first to choose another folder).
   - Once loaded, the status badge turns **green** (**Ready**) with **Metal GPU** (or **CPU** fallback).
5. **Grant Accessibility permission for Live Fix**:
   - When prompted (or via the **Open Settings...** button inside the app), enable **LLM Grammarly** under **System Settings → Privacy & Security → Accessibility** so Live Fix can read (`Cmd+C`) and replace (`Cmd+V`) text in other apps.
   - *(Note: **Review Docs** for `.txt`, `.md`, and `.docx` files works immediately without Accessibility permission.)*
6. **Start fixing text anywhere**:
   - **Live Fix tab**: Place your cursor in any app and press **`Ctrl + Shift + G`** (default macOS hotkey; avoids MacBook media keys on `F8`, and can be rebound to any shortcut including `Cmd`/`Option`/`Ctrl`/`Shift` or `F1`–`F12`).
   - **Review Docs tab**: Drag-and-drop or browse for a `.txt`, `.md`, or `.docx` document for batch offline diffing and timestamped backups.
   - **Ignore Words tab**: Add usernames, slang, acronyms, or multi-word phrases (with per-word **Match Case** and **Ignore Word Boundary** toggles) that should stay untouched across both **Live Fix** and **Review Docs**.

---

## Download & Launch on Windows (File Explorer)

No installation, Python, or external dependencies required — just download and run:

- **Direct Download (Latest Windows)**: [`LLM-Grammarly.exe`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly.exe) (Windows 10/11 64-bit; Vulkan GPU recommended, automatic CPU fallback built in)
- **GitHub Releases (Windows & macOS)**: [Latest Release](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest) · [All Releases](https://github.com/revisionhiep-create/LLM-Grammarly/releases)

### Launching via File Explorer

1. **Download [`LLM-Grammarly.exe`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly.exe)** from GitHub Releases.
2. **Open File Explorer** (press **`Win + E`** or click the folder icon on your taskbar) and go to your **Downloads** folder.
3. **Move `LLM-Grammarly.exe` to its own folder (recommended)** — for example, create `C:\Users\<YourName>\LLM-Grammarly` and drag `LLM-Grammarly.exe` into it.
   > **Why?** By default, the app stores its ~2.52 GB `.gguf` AI model and document `Backups\` folder alongside `LLM-Grammarly.exe` (automatically falling back to `%LOCALAPPDATA%\LLM Grammarly\Backups` if the `.exe` folder is read-only), so keeping it in a dedicated folder keeps your Downloads folder tidy.
4. **Double-click `LLM-Grammarly.exe`** to open the app.
   - **If Windows Defender SmartScreen appears** (*"Windows protected your PC"* because the open-source binary is unsigned): click **More info** → **Run anyway**.
   - Alternatively, right-click `LLM-Grammarly.exe` → **Properties** → check **Unblock** → click **OK**, then double-click to launch.
5. **Download the AI model on first launch**:
   - Click **Download & Turn On** in the app window (or click **Browse...** first if you want to store models in a different folder).
   - Once the download finishes and loads, the top toggle switch slides right and turns **green** (**Ready**).
6. **Start fixing text anywhere — or review whole documents**:
   - **Live Fix tab**: Click into any text box (browser, Discord/Slack, Notepad, email, IDE, etc.) and press **`F8`** (default hotkey) to fix spelling, grammar, and punctuation in place.
   - **Review Docs tab**: Switch to **Review Docs** below the header bar and drag-and-drop (or click **Browse File...**) to open a `.txt`, `.md`, or `.docx` file for chunked offline review.
   - **Ignore Words tab**: Add usernames, slang, acronyms, or multi-word phrases (with per-word **Match Case** and **Ignore Word Boundary** toggles) to keep them untouched across both **Live Fix** and **Review Docs**.
   - *(Optional)* Right-click `LLM-Grammarly.exe` in File Explorer and choose **Pin to Start**, **Show more options → Pin to taskbar**, or **Create shortcut** for quick access later.

---

## Features

- **Self-Contained Portable Binaries (Windows & macOS)**:
  - **Windows**: Compiles into one portable `.exe` (`LLM-Grammarly.exe`) with `llama.cpp` and Vulkan shaders compiled directly in, linking only standard Windows OS / MSVC runtime libraries and `vulkan-1.dll`.
  - **macOS**: Compiles into a self-contained Universal `.app` (`LLM-Grammarly-macOS.dmg` supporting both Apple Silicon `arm64` and Intel `x86_64`) with `llama.cpp` and Apple Metal kernels (`GGML_METAL_EMBED_LIBRARY=ON`) embedded inside the binary, linking only macOS system frameworks.
- **Curated Local Models & Automatic CPU Speedups**: Ships with 4 curated presets across 3 tiers in **Settings → Models** (**Best Quality**: `Qwen3.5-4B` Uncensored default ~2.5 GB; **Balanced CPU**: `Gemma 4 E2B` ~2.9 GB & `Qwen3.5-2B` Uncensored ~1.2 GB; **Ultra-Light CPU**: `Qwen3.5-0.8B` ~774 MB for grammar/spelling only), plus support for custom GGUF URLs (`Qwen3.5`, `Gemma 4`, `Granite 4`, embedded templates, or ChatML fallback). Automatically reuses the system-prompt KV cache across requests and runs lossless greedy prompt-lookup speculative decoding on CPU/attention models for sub-second responses.
- **Customizable System-Wide Hotkeys**:
  - **Fix Text**: Defaults to **`F8`** on Windows and **`Ctrl + Shift + G`** on macOS; rebind live via **Change Hotkey** / **Reset** to any modifier combo (`Ctrl` / `Alt`/`Option` / `Shift` / `Cmd` + key) or standalone function key (`F1`–`F12`), shown on tactile beveled keycaps.
  - **Optional Power & Clarity Hotkeys**: Assign global hotkeys for **On / Off** and **Rewrite clarity** (`No hotkey set` by default; assignable via **Set Hotkey** / **Change Hotkey**, removable via **Clear**, and saved in `settings.json`). Pressing **Rewrite clarity** improves flow and readability without altering your main grammar-only Live Fix hotkey (supported on **Qwen3.5-4B**, **Gemma 4 E2B**, **Qwen3.5-2B**, and custom models).
  - **Smart Selection-First Live Fix**: Waits for physical key/modifier release, then probes your current selection first (`Ctrl+C` on Windows, `Cmd+C` on macOS). If you already highlighted text, it fixes and replaces only that selection without touching surrounding content or images; if nothing is highlighted, it automatically falls back to Select All (`Ctrl+A` / `Cmd+A`) + Copy. Displays a subtle **`Fixing...` / `Rewriting...`** pill near your cursor if inference takes longer than `350 ms`, runs local LLM correction, pastes the result only if changed (or copies it to your clipboard with a notification if you switched windows/apps during inference), polls clipboard change sequences adaptively, and restores your previous clipboard contents (`ClipboardSnapshot` preserving text, images, screenshots, and rich formats up to 64 MiB).
- **Live Fix Image Protection**:
  - Before sending captured clipboard contents to the model or overwriting your selection, Live Fix checks for embedded or direct images (`\u{FFFC}` object-replacement markers, HTML `<img>`/`<picture>`/`<svg>`/`<v:imagedata>`/`<canvas>`/`data:image/`, RTF `\pict`/`\shppict` control words, file drops, macOS `com.apple.webarchive`/`rtfd`, and direct image clipboard formats).
  - If an image is detected, Live Fix skips replacing the selection, deselects in select-all fallback mode, restores your prior clipboard snapshot, and reminds you to highlight only the text around images and press your hotkey.
- **Switches, Wrong-Word Context Mode & Refreshed Desktop UI**:
  - **Warm Editorial + Tactile Utility Interface**: Simplified two-tab header (**Live Fix**, **Review Docs**), a bordered clickable top-right power status pill (**Ready** / **Standby** / **Off** / **Setup**) plus inline **Turn On** / **Standby** action rows in **Live Fix**, a **⚙ Settings** gear button, hairline-divided inline switch rows, terracotta primary CTAs and active chips, and synced native **Dark Mode** / **Light Mode** title bars (saved in `settings.json`, defaulting to **Dark Mode**).
  - **Settings Modal (`⚙` or `Esc` / `×`, showing the app version)**:
    - **General**: Model Load/Unload switch with **Standby** status, **Auto-load model on launch**, **Idle auto-unload** timer (`Off`, `5 min`, `15 min`, `30 min`, `1 hour` — frees RAM/VRAM after inactivity while keeping hotkeys ready to wake automatically), Floating Diff Popup toggle + **Auto-dismiss** timer (`Auto (4–8s)`, `3s`–`60s`, or `Never`), **Start minimized to tray / menu bar**, **Launch at login**, notification preferences, and manual **Check for Updates** (checks GitHub Releases on demand and downloads the latest `.exe` / `.dmg` straight to your Downloads folder).
    - **Hotkeys**: Customize **Fix Text**, **On / Off**, and **Rewrite clarity** global hotkeys (with optional shortcuts active even while Off or in Standby).
    - **Models**: Pick from the 3-tier **Curated Models** list (**Qwen3.5-4B**, **Gemma 4 E2B**, **Qwen3.5-2B**, **Qwen3.5-0.8B**) with 1-click **Use / Switch / Download**, expand **Custom Hugging Face URL** for any `.gguf` link, switch compute mode (**Auto** / **CPU Only**), open/change your **Model Storage Folder**, and switch to or delete cached `.gguf` / `.gguf.part` files via the **Downloaded Models** disk manager.
    - **Ignore Words**: Protect custom usernames, slang, acronyms, and multi-word phrases across both **Live Fix** and **Review Docs** (supports pasting comma- or newline-separated lists, per-word **Match Case** / **Ignore Word Boundary** toggles, and deterministic post-inference restoration).
  - **Fix wrong words (context)**: Optional inline switch (defaults to **Off**, saved in `settings.json`) that catches muscle-memory wrong words, homophones (`form`/`from`, `quiet`/`quite`, `weather`/`whether`, etc.), and accidentally skipped **missing words** (articles, prepositions, auxiliary verbs, or obvious dropped verbs) without rephrasing. Enabled for **Qwen3.5-4B**, **Gemma 4 E2B**, **Qwen3.5-2B**, and custom GGUF models, and automatically disabled on **Qwen3.5-0.8B**.
  - **Recent Fix History, Inline Diffs, 1-Click Ignore & Floating Popup**:
    - **Last Fix Diff** keeps up to **15** recent fixes with **`‹ 1/N ›`** pagination, inserts clear **`→`** arrows between replaced words, lets you **Copy original** / **Copy fixed** / **Clear**, and offers **1-click `+ word` Ignore chips** below diffs so you can protect custom names or slang immediately.
    - **Floating Live Fix Diff Popup**: After your fix hotkey completes a change, displays a compact non-activating paragraph-by-paragraph word-diff popup near your text caret (or anchored cleanly at the bottom of the active window/screen when an app does not expose caret coordinates) with **`‹ 1/N ›`** pagination + mouse-wheel page flipping while hovered, **Copy original**, an **`↗`** expand button that focuses **Last Fix Diff** inside **Live Fix**, Dark/Light theme matching, and adaptive/configurable auto-dismiss.
- **Review Docs Tab (`.txt`, `.md`, `.docx`)**:
  - Switch between **Live Fix** and **Review Docs** via the segmented tab bar beneath the top header.
  - **File Loading**: Load `.txt`, `.md`, or `.docx` documents via drag-and-drop or the native **Browse File...** dialog.
  - **Prompt Modes**: Choose **Grammar Only** (strict typo, grammar, and punctuation fixes preserving wording and tone), **Grammar + Wrong Words** (fixes muscle-memory wrong words, homophones, and accidentally skipped missing words in context without rephrasing; requires **Qwen3.5-4B**, **Gemma 4 E2B**, **Qwen3.5-2B**, or a custom model), or **Rewrite Clarity** (improves flow, readability, and conciseness while keeping the original meaning; also disabled on **Qwen3.5-0.8B**).
  - **Review Scopes & Auto-Load**: Run **One Batch at a Time** (~260 target / 350 max words per batch without splitting paragraphs) to inspect diffs batch by batch, or **Fix Whole File** to process all batches sequentially while auto-accepting normal edits and flagging any chunk whose character length changes by more than `±25%` (`> ±25%`) for manual review. If the model is **Off** when started, clicking the primary Run button automatically loads your cached model first.
  - **Format & Structure Preservation**: `.txt` and `.md` files preserve original `CRLF`/`LF` line endings, and Markdown skips YAML frontmatter, fenced code blocks, image lines, HTML comments, and thematic breaks verbatim. `.docx` files patch `word/document.xml` text runs in place via word-diff alignment so styles, bold/italic formatting, `<w:hyperlink>` / `<w:ins>` run boundaries, tables, Word fields, tracked deletions (`<w:del>`), and embedded media are preserved intact.
  - **Diff Viewer, Triage, Inline Edit & Cancellation**: Inspect **Inline** diffs (or **Side-by-side** diffs on windows `>= 700 px` wide), toggle **Changed only**, jump directly to long-delta items via **Next Flagged ▸**, accept/reject/revert or inline **Edit** (**Apply & Accept**) any item, add words via **1-click `+ word` Ignore chips**, bulk triage via **Accept All** / **Reject All**, close or switch files with an unsaved-changes confirmation guard (**Save & Continue** / **Discard** / **Cancel**), monitor live batch percentage on the progress bar + Windows taskbar / macOS Dock badge, and abort cleanly mid-chunk with **Cancel** without touching the source file.
- **Backup Engine & Safe Atomic Saves**:
  - **File-Lock Pre-Check**: Probes exclusive write access (`share_mode(0)` on Windows; `flock` + Word `~$` lock file check on macOS) before loading or saving so you are warned immediately if a document is open in Microsoft Word or another app.
  - **Timestamped Non-Overwriting Backups**: **Save (with Backup)** copies the original file to `<name>_YYYY-MM-DD_HHMMSS.<ext>` (with `_1`, `_2` collision suffixes if needed) inside `Backups\` next to `LLM-Grammarly.exe` on Windows (falling back to `%LOCALAPPDATA%\LLM Grammarly\Backups`) or `~/Library/Application Support/LLM-Grammarly/Backups` on macOS (or any writable folder chosen in **Backup Settings**).
  - **Safe Auto-Pruning**: Enforces your **Keep last backups** limit (default `20`, range `1`–`500`, saved in `settings.json`) after each save, deleting only managed timestamped backup filenames while leaving unrelated files untouched.
  - **Atomic `.tmp` Write & Validation**: Writes updates to a temporary file, verifies non-empty UTF-8 (`.txt`/`.md`) or valid ZIP/`word/document.xml` (`.docx`), swaps atomically (`ReplaceFileW` on Windows, POSIX `rename` on macOS), and also provides **Save As...** (locked to the same document extension) to export a copy without modifying the original.
- **Interactive Hugging Face GGUF Downloader**:
  - First-run and model-switching download panel showing progress percentage, transferred bytes, download speed (MB/s), and ETA.
  - Supports **Pause / Cancel Download** and **Resume** via `.gguf.part` partial files and HTTP `Range` requests, validates the `GGUF` magic header (`b"GGUF"`), automatically converts Hugging Face `/blob/` links to `/resolve/` URLs, and mirrors progress onto the Windows Taskbar button / macOS Dock badge.
- **Curated Models, Custom URLs, Compute Mode & Storage Folder**:
  - Pick from **Qwen3.5-4B** (~2.5 GB, default), **Gemma 4 E2B** (~2.9 GB), **Qwen3.5-2B** (~1.2 GB), or **Qwen3.5-0.8B** (~774 MB) with one click, expand **Custom Hugging Face URL** for any GGUF link, switch **Compute** between **Auto** (Vulkan/Metal GPU with automatic CPU fallback) and **CPU Only**, and choose any **Model Storage Folder** via a native folder picker (**Browse...** / **Reset**). Defaults to the `.exe` folder on Windows and `~/Library/Application Support/LLM-Grammarly/Models` on macOS.
  - Under **Downloaded Models**, click **Use / Switch** to activate any cached `.gguf` file on disk directly, or **Delete** to reclaim space.
- **Native Desktop Integration (Windows & macOS)**:
  - Procedurally rendered neutral keyboard icon embedded into Windows PE resources (`windows/assets/icon.ico`), macOS `.app` bundle icon (`AppIcon.icns`), window chrome, and tray / menu bar icons.
  - **Windows**: Taskbar Hover Toolbar (`ITaskbarList3`) with **Turn On / Turn Off** and **Quit** thumbnail buttons, System Tray icon with quick toggle (**Fix wrong words (context)**), **Turn On / Turn Off**, **Settings...**, and **Quit**, silent Windows notifications, optional `HKCU` **Launch at login**, and single-instance mutex.
  - **macOS**: Native Menu Bar `NSStatusItem` with **Show Window**, **Turn On / Turn Off**, quick toggle (**Fix wrong words (context)**), **Settings...**, and **Quit LLM Grammarly**, Dock download badge, silent macOS notifications, optional LaunchAgent (`~/Library/LaunchAgents/com.llm-grammarly.app.plist`) **Launch at login**, and `flock`-based single-instance guard.
- **Multi-Monitor & Per-Monitor DPI Aware**:
  - Persists window size, screen coordinates, display placement, and maximized state in `settings.json` (`%APPDATA%\LLM Grammarly\config\settings.json` on Windows; `~/Library/Application Support/LLM-Grammarly/settings.json` on macOS), clamps safely onto visible displays if a monitor is disconnected, and scales cleanly across displays with different resolutions/DPI settings.

---

## Everyday Usage & Customization

1. **Turn On / Standby / Turn Off**:
   - Click the top-right status pill (or **Turn On** / **Load Now** inside **Live Fix**, or use the system tray / menu bar menu / Windows taskbar hover buttons) to load or unload the model from GPU VRAM / system RAM. When **Idle auto-unload** triggers in **Settings → General**, the app enters **Standby** (freeing RAM/VRAM while keeping hotkeys active so pressing your fix hotkey wakes and reloads automatically).
2. **Fix Text Anywhere**:
   - Place your cursor in any text input and press your fix hotkey (default **`F8`** on Windows, **`Ctrl + Shift + G`** on macOS): if text is highlighted, Live Fix fixes only your selection; otherwise it automatically selects all and fixes the whole field in place. You can also assign an optional **Rewrite clarity** hotkey in **Settings → Hotkeys**.
   - Toggle **Fix wrong words (context)** when using **Qwen3.5-4B**, **Gemma 4 E2B**, **Qwen3.5-2B**, or a custom model if you want contextual replacement of muscle-memory wrong words, homophones, and accidentally skipped missing words. If your editor contains an embedded image alongside text, just highlight the text portion around the image and press your hotkey — Live Fix handles the selection without touching the image.
   - Review up to **15** recent changes in **Last Fix Diff** (`‹ 1/N ›`), copy original/fixed text, or click any **`+ word`** chip below a diff to add it straight to **Ignore Words**.
3. **Pause, Resume, or Switch Models**:
   - You can click **Pause / Cancel Download** mid-download (keeping the `.gguf.part` file to resume later via **Resume Download** / **Resume Download & Turn On**) or click **Discard partial file**.
4. **Customize Hotkeys, Startup, Model, or Storage Folder (`⚙ Settings`)**:
   - **General**: Toggle **Auto-load model on launch**, set an **Idle auto-unload** timer, configure **Start minimized** and **Launch at login**, adjust **Notifications** and **Keep in tray/menu bar on close**, or adjust the floating word-diff popup **Auto-dismiss timer**.
   - **Hotkeys**: Click **Change Hotkey** on the fix row (or **Reset** to restore the platform default), and optionally click **Set Hotkey** / **Clear** on the **On / Off** and **Rewrite clarity** rows.
   - **Models**: Pick from **Curated Models** (`Qwen3.5-4B`, `Gemma 4 E2B`, `Qwen3.5-2B`, `Qwen3.5-0.8B`), expand **Custom Hugging Face URL** to paste any `.gguf` URL (`/blob/` or `/resolve/`), switch **Compute** (**Auto** / **CPU Only**), manage your **Model Storage Folder** (**Browse...** / **Open** / **Reset**), or **Use / Switch / Delete** cached files under **Downloaded Models**.
   - **Ignore Words**: Enter or paste words separated by commas or new lines, toggle **Match Case** or **Ignore Boundary**, remove entries with **`×`**, or clear all with confirmation.
   - **Settings File**: Saved automatically at `%APPDATA%\LLM Grammarly\config\settings.json` (Windows) or `~/Library/Application Support/LLM-Grammarly/settings.json` (macOS).
5. **Review Documents (`Review Docs` tab)**:
   - Drag-and-drop a `.txt`, `.md`, or `.docx` file onto the window (or click **Browse File...**).
   - Select **Prompt Mode** (**Grammar Only**, **Grammar + Wrong Words**, or **Rewrite Clarity**) and **Review Scope** (**One Batch at a Time** or **Fix Whole File**).
   - Click **Review Current Batch** (or **Fix Whole File**) to start inference — click **Cancel** at any time to stop safely without editing the file on disk.
   - Review the **Inline** or **Side-by-side** diffs, filter to **Changed only**, jump via **Next Flagged ▸** to any `> ±25%` length-change badges, use **Prev** / **Next** between batches, click **Accept** / **Reject** / inline **Edit** (**Apply & Accept**) per item, add **`+ word`** Ignore chips, or click **Accept All** / **Reject All**.
   - Click **Save (with Backup)** to back up the original and overwrite in place atomically, **Save As...** to export a copy in the same format, or **Close** to unload the file (with an unsaved-changes confirmation prompt if needed).
   - Expand **Backup Settings** at the bottom to open/change the backup folder (**Browse...** / **Open** / **Reset**) or adjust **Keep last backups** (`1`–`500`, default `20`).
6. **Protect Custom Words (`Settings → Ignore Words`)**:
   - Enter a word or phrase (or paste several separated by commas or new lines), set **Match Case** and/or **Ignore Word Boundary**, and click **Add** (or press **Enter**).
   - Toggle **Match Case** or **Ignore Boundary** inline on any row in **Saved Words**, remove individual entries with **`×`**, or clear the list via **Clear All** (with confirmation). Updates apply immediately to both **Live Fix** and **Review Docs** and save automatically to `settings.json`.

---

## Known Limitations

- **Facebook `@` mentions / tags**: Full select-all replacement (`Ctrl + A` → paste) does not preserve Facebook tags in posts or comments. Facebook stores mentions as rich-text objects tied to hidden user IDs rather than plain `@username` text, so pasting plain text turns the tag into unlinked text that will not notify the person.
  - **Workaround**: Simply highlight only the text *excluding* the blue tag and press your fix hotkey (no mode toggle needed), or fix your text first and add the `@` tag last.
- **Other rich-text formatting & images (`Live Fix` tab)**: Embedded or copied images are protected automatically (if a selection contains an image, Live Fix skips replacing it and reminds you to highlight only the text around the image). For plain-text regions, hotkey replacement pastes via clipboard, so rich formatting (such as bold/italic styling or masked hyperlinks) is stripped when replacing formatted text. Plain-text `@handle` mentions on platforms like Discord, X, and Bluesky still resolve normally when posted (on Discord, a pasted mention may look white in the compose box before sending, then turn blue and notify normally in chat). *(For Word documents, use the **Review Docs** tab to preserve `.docx` formatting in place.)*
- **Document review format scope (`Review Docs` tab)**: Supports `.txt`, `.md`, and `.docx` files (`.pdf` is not supported). `.docx` patching edits body and table paragraphs in `word/document.xml` while leaving Word fields (`fldSimple`/`fldChar`), tracked deletions (`<w:del>`/`<w:delText>`), headers/footers, and embedded assets untouched.

---

## CLI Self-Test

You can verify model caching/downloading, Vulkan GPU / CPU execution, warmup, inference latency, uncensored output, multiline preservation, Rewrite Clarity (`qwen35-4b`, `gemma-4-e2b`, `qwen35-2b`, and custom models; gated on `qwen35-0.8b`), contextual wrong-word and missing-word recovery (gated on `qwen35-0.8b`), Ignore Words protection, prompt-injection resistance, and clean memory unloading from a terminal:

```powershell
.\LLM-Grammarly.exe --self-test
```

Options:
- `--model-dir "D:\Models"` — test against a custom model directory
- `--preset <qwen35-4b|gemma-4-e2b|qwen35-2b|qwen35-0.8b>` — select one of the built-in presets (legacy `gpu`, `cpu-strong`, `cpu-weak` aliases also supported)
- `--model-url "<URL>"` — test a custom Hugging Face `.gguf` URL
- `--cpu` — force CPU-only inference instead of Auto (Vulkan GPU + CPU fallback)

```powershell
.\LLM-Grammarly.exe --self-test --model-dir "D:\Models" --preset gemma-4-e2b --cpu
```

---

## Project Structure

```text
LLM-Grammarly/
├── .gitignore                        # Excludes target/, *.gguf, *.gguf.part, *.dmg, *.app/, other *.exe (tracks LLM-Grammarly.exe)
├── .github/
│   └── workflows/
│       └── release-macos.yml         # Universal macOS (arm64 + x86_64) build, otool check, .dmg & GitHub Release workflow
├── LLM-Grammarly.exe                 # Prebuilt Windows x64 portable executable
├── LICENSE                           # MIT License
├── README.md
├── assets/
│   └── demo-thumbnail-v4.jpg         # YouTube demo thumbnail preview
├── windows/                          # Windows implementation (eframe + Win32 + Vulkan)
│   ├── Cargo.toml                    # Windows crate manifest & winresource metadata
│   ├── Cargo.lock                    # Locked Windows dependency graph
│   ├── build.rs                      # Generates windows/assets/icon.ico & embeds PE icon resource
│   ├── assets/
│   │   └── icon.ico                  # Multi-resolution neutral keyboard icon (16..256 px)
│   └── src/
│       ├── main.rs                   # Single-instance mutex, --self-test runner, eframe entrypoint
│       ├── app.rs                    # egui three-tab UI (Live Fix, Review Docs & Ignore Words), diffs, settings
│       ├── controller.rs             # AppPhase state machine and background worker coordination
│       ├── doc_review.rs             # Document loader (.txt/.md/.docx), batcher, word diffing, review worker
│       ├── docx.rs                   # Formatting-preserving word/document.xml parser, patcher, ZIP validator
│       ├── backup.rs                 # Windows backup engine, file-lock pre-check, managed pruning, ReplaceFileW save
│       ├── widgets.rs                # Warm editorial palette, segmented tabs, status pill, switch rows, beveled keycaps
│       ├── config.rs                 # settings.json persistence, HF URL normalization, hotkey/window/compute/backup/ignore-word config
│       ├── downloader.rs             # Streaming GGUF downloader with HTTP Range resume & magic validation
│       ├── hotkey.rs                 # Win32 RegisterHotKey loop, SendInput copy/paste, image protection & clipboard snapshot restore
│       ├── llm.rs                    # Embedded llama-cpp-2 worker (Grammar, Wrong-Word & Rewrite prompts, Vulkan/CPU fallback)
│       ├── taskbar.rs                # Win32 ITaskbarList3, tray icon/notifications, file/folder dialogs, monitor clamping
│       ├── icon.rs                   # Converts rendered RGBA icon buffers to egui/tray/Win32 HICON formats
│       ├── icon_render.rs            # Pure-Rust anti-aliased procedural icon renderer shared with build.rs
│       └── ignore_words.rs           # Protected-span matcher, prompt hint builder & deterministic token-alignment restorer
└── macos/                            # macOS implementation (eframe + Cocoa/Carbon + Apple Metal)
    ├── Cargo.toml                    # macOS crate manifest (Metal GPU, OpenMP disabled for self-containment)
    ├── Cargo.lock                    # Locked macOS dependency graph
    ├── build.rs                      # Compiles macos_bridge.m, links Apple frameworks, generates .iconset PNGs
    └── src/
        ├── macos_bridge.m            # Objective-C ARC bridge (Carbon hotkeys, CGEvent, NSPasteboard snapshot/restore, NSStatusItem, NSOpenPanel)
        ├── main.rs                   # flock single-instance guard, --version, --self-test, eframe entrypoint
        ├── app.rs                    # egui three-tab UI (Live Fix, Review Docs & Ignore Words), Accessibility prompt banner & Menu Bar controls
        ├── controller.rs             # AppPhase state machine and background worker coordination
        ├── doc_review.rs             # Document loader (.txt/.md/.docx), batcher, word diffing, review worker
        ├── docx.rs                   # Formatting-preserving word/document.xml parser, patcher, ZIP validator
        ├── backup.rs                 # macOS backup engine, flock / Word lock pre-check, atomic rename save
        ├── widgets.rs                # Warm editorial palette, segmented tabs, status pill, switch rows, beveled keycaps
        ├── config.rs                 # ~/Library/Application Support/LLM-Grammarly settings, models, backups & ignore-word config
        ├── downloader.rs             # Streaming GGUF downloader with HTTP Range resume & magic validation
        ├── hotkey.rs                 # Carbon global hotkey controller, CGEvent Cmd+A/C/V, image protection & snapshot restore
        ├── llm.rs                    # Embedded llama-cpp-2 worker (Grammar, Wrong-Word & Rewrite prompts, Apple Metal / CPU fallback)
        ├── taskbar.rs                # NSStatusItem Menu Bar, Dock progress badge, notifications & native Cocoa panels
        ├── icon.rs                   # Converts rendered RGBA icon buffers to egui ViewportIcon
        ├── icon_render.rs            # Pure-Rust anti-aliased procedural icon renderer shared with build.rs
        └── ignore_words.rs           # Protected-span matcher, prompt hint builder & deterministic token-alignment restorer
```

> **Note**: Large model files (`*.gguf`, `*.gguf.part`) are excluded from git history via `.gitignore`. Prebuilt [`LLM-Grammarly.exe`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly.exe) is tracked on `main` and attached alongside Universal macOS builds ([`LLM-Grammarly-macOS.dmg`](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest/download/LLM-Grammarly-macOS.dmg)) on [GitHub Releases](https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest).

---

## Building from Source (Windows)

### Prerequisites

- **OS**: Windows 10 or Windows 11 (x64)
- **Rust Toolchain**: `stable-x86_64-pc-windows-msvc` via [rustup](https://rustup.rs/)
- **Visual Studio 2022 Build Tools**: `Desktop development with C++` workload (provides MSVC `cl.exe`, Windows SDK, CMake, and Ninja)
- **LLVM**: Install LLVM for Windows so `bindgen` can locate `libclang.dll` (typically `C:\Program Files\LLVM\bin`)
- **Vulkan SDK**: Install the LunarG [Vulkan SDK](https://vulkan.lunarg.com/) for Windows (`glslc.exe`, headers, and `vulkan-1.lib`)

### Build Commands

When compiling `llama-cpp-2` with the `vulkan` feature on Windows, use **Ninja** from a **VS 2022 x64 Developer environment** and a short `CARGO_TARGET_DIR` path. (Using Ninja avoids CMake 4.x / MSBuild parallel `CustomBuild` ordering issues when building `ggml-vulkan`'s `vulkan-shaders-gen` tool.)

From **cmd.exe** inside `windows\` (adjust `VULKAN_SDK` / `LIBCLANG_PATH` paths to match your machine):

```bat
cd windows
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=amd64 -host_arch=amd64
set "CMAKE_GENERATOR=Ninja"
set "LIBCLANG_PATH=C:\Program Files\LLVM\bin"
set "VULKAN_SDK=%LOCALAPPDATA%\VulkanSDK\1.4.363.0"
set "PATH=%VULKAN_SDK%\Bin;%PATH%"
set "CARGO_TARGET_DIR=C:\kbllm_target"

cargo test
cargo build --release
```

Cargo builds the release binary directly at `C:\kbllm_target\release\LLM-Grammarly.exe`, which you can copy straight to `LLM-Grammarly.exe` at the repository root.

---

## Building from Source (macOS)

### Prerequisites

- **OS**: macOS 12+ (Apple Silicon `arm64` or Intel `x86_64`)
- **Xcode Command Line Tools**: `xcode-select --install` (provides `clang`, Metal compiler, and Apple SDK frameworks)
- **Rust Toolchain**: `stable` via [rustup](https://rustup.rs/)
- **CMake**: `brew install cmake` (required at build time only; zero runtime dependencies)

### Build Commands

From **Terminal** inside `macos/`:

```bash
cd macos
export MACOSX_DEPLOYMENT_TARGET=12.0
export CMAKE_OSX_DEPLOYMENT_TARGET=12.0
export GGML_METAL_EMBED_LIBRARY=ON
export GGML_NATIVE=OFF

cargo test
cargo build --release
```

Cargo builds a self-contained binary at `macos/target/release/LLM-Grammarly` with Apple Metal shaders embedded directly in the executable (verified with `otool -L`). To create a Universal `.app` bundle and `.dmg`, see [`.github/workflows/release-macos.yml`](.github/workflows/release-macos.yml).

---

## License

This project is licensed under the [MIT License](LICENSE).
