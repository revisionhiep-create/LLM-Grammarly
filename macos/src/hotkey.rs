use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::HotkeyBinding;
use crate::llm::{LlmHandle, PromptMode, TokenLimitError, TokenLimitKind};

const HOTKEY_FIX_ID: u32 = 1;
const HOTKEY_TOGGLE_POWER_ID: u32 = 2;
const HOTKEY_REWRITE_ID: u32 = 4;

const KVK_ANSI_A: u16 = 0x00;
const KVK_ANSI_C: u16 = 0x08;
const KVK_ANSI_V: u16 = 0x09;
const KVK_RIGHT_ARROW: u16 = 0x7C;

static ACCESSIBILITY_PROMPTED: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn macos_hotkey_init(
        cb: extern "C" fn(u32, *mut c_void),
        user_data: *mut c_void,
    ) -> bool;
    fn macos_hotkey_register(id: u32, keycode: u32, carbon_mods: u32) -> i32;
    fn macos_hotkey_unregister(id: u32);
    fn macos_hotkey_shutdown();
    fn macos_is_accessibility_trusted(prompt: bool) -> bool;
    fn macos_open_accessibility_settings();
    fn macos_is_key_down(keycode: u16) -> bool;
    fn macos_send_cmd_key(keycode: u16);
    fn macos_tap_key(keycode: u16);
    fn macos_frontmost_pid() -> i32;
    fn macos_clipboard_change_count() -> i64;
    fn macos_clipboard_read_text() -> *mut c_char;
    fn macos_clipboard_write_text(utf8: *const c_char) -> bool;
    fn macos_free_string(ptr: *mut c_char);
    fn macos_free_bytes(ptr: *mut u8);
    fn macos_clipboard_snapshot() -> *mut c_void;
    fn macos_clipboard_restore(snapshot: *mut c_void) -> bool;
    fn macos_clipboard_snapshot_free(snapshot: *mut c_void);
    fn macos_clipboard_read_type_bytes(
        uti_utf8: *const c_char,
        max_bytes: usize,
        out_len: *mut usize,
    ) -> *mut u8;
    fn macos_clipboard_has_package_or_direct_image(allow_direct_image: bool) -> bool;
}

pub fn is_accessibility_trusted() -> bool {
    unsafe { macos_is_accessibility_trusted(false) }
}

pub fn request_accessibility_permission() {
    unsafe {
        let _ = macos_is_accessibility_trusted(true);
        macos_open_accessibility_settings();
    }
}

#[derive(Debug)]
pub enum HotkeyEvent {
    FixingStarted {
        source_window: isize,
        is_rewrite: bool,
    },
    FixSucceeded {
        elapsed_ms: u128,
        changed: bool,
        original: Option<String>,
        fixed: Option<String>,
        source_window: isize,
        is_rewrite: bool,
    },
    FixCopiedToClipboard {
        elapsed_ms: u128,
        original: Option<String>,
        fixed: Option<String>,
        is_rewrite: bool,
    },
    FixSkipped {
        elapsed_ms: u128,
        reason: &'static str,
        source_window: isize,
    },
    FixTokenLimit {
        kind: TokenLimitKind,
        input_tokens: usize,
        max_input_tokens: usize,
        highlighted_only: bool,
        source_window: isize,
    },
    FixProtectedImages,
    FixNotice(String),
    FixError(String),
    WakeRequested {
        source_window: isize,
        reply: Sender<Result<()>>,
    },
    TogglePowerRequested,
}

enum HotkeyCmd {
    Enable {
        binding: Option<HotkeyBinding>,
        reply: Sender<Result<()>>,
    },
    Disable {
        reply: Sender<()>,
    },
    SetTogglePower {
        binding: Option<HotkeyBinding>,
        reply: Sender<Result<()>>,
    },
    SetRewrite {
        binding: Option<HotkeyBinding>,
        reply: Sender<Result<()>>,
    },
    Quit,
}

enum LoopMsg {
    Cmd(HotkeyCmd),
    Triggered(u32),
}

static HOTKEY_TX: Mutex<Option<Sender<LoopMsg>>> = Mutex::new(None);

extern "C" fn on_carbon_hotkey(hotkey_id: u32, _user_data: *mut c_void) {
    let tx = HOTKEY_TX
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().cloned());
    if let Some(tx) = tx {
        let _ = tx.send(LoopMsg::Triggered(hotkey_id));
    }
}

pub struct HotkeyController {
    cmd_tx: Sender<LoopMsg>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyController {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        llm: Arc<LlmHandle>,
        fix_wrong_words: Arc<AtomicBool>,
        model_supports_wrong_words: Arc<AtomicBool>,
        model_supports_rewrite_clarity: Arc<AtomicBool>,
        standby_mode: Arc<AtomicBool>,
        recording_hotkey: Arc<AtomicBool>,
        doc_review_busy: Arc<AtomicBool>,
        notify: Arc<dyn Fn(HotkeyEvent) + Send + Sync>,
    ) -> Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<LoopMsg>();
        if let Ok(mut guard) = HOTKEY_TX.lock() {
            *guard = Some(cmd_tx.clone());
        }

        // Called on the AppKit main thread inside KeyboardLlmApp::new.
        let ok = unsafe { macos_hotkey_init(on_carbon_hotkey, std::ptr::null_mut()) };
        if !ok {
            if let Ok(mut guard) = HOTKEY_TX.lock() {
                *guard = None;
            }
            bail!("Failed to initialize macOS Carbon hotkey handler");
        }

        let join = match thread::Builder::new()
            .name("hotkey-loop".to_string())
            .spawn(move || {
                hotkey_thread(
                    cmd_rx,
                    fix_wrong_words,
                    model_supports_wrong_words,
                    model_supports_rewrite_clarity,
                    standby_mode,
                    recording_hotkey,
                    doc_review_busy,
                    llm,
                    notify,
                )
            }) {
            Ok(j) => j,
            Err(e) => {
                if let Ok(mut guard) = HOTKEY_TX.lock() {
                    *guard = None;
                }
                unsafe {
                    macos_hotkey_shutdown();
                }
                bail!("Failed to spawn hotkey thread: {e}");
            }
        };

        Ok(Self {
            cmd_tx,
            join: Some(join),
        })
    }

    pub fn enable(&self, binding: Option<HotkeyBinding>) -> Result<()> {
        if let Some(b) = binding {
            if !b.is_valid() {
                bail!("Invalid hotkey binding: {}", b.display_label());
            }
        }
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(LoopMsg::Cmd(HotkeyCmd::Enable { binding, reply: tx }))
            .map_err(|_| anyhow!("Hotkey thread stopped"))?;
        rx.recv_timeout(Duration::from_secs(3)).map_err(|_| match binding {
            Some(b) => anyhow!("Timed out enabling {} hotkey", b.display_label()),
            None => anyhow!("Timed out clearing Fix hotkey"),
        })?
    }

    pub fn set_toggle_power(&self, binding: Option<HotkeyBinding>) -> Result<()> {
        if let Some(b) = binding {
            if !b.is_valid() {
                bail!("Invalid On / Off hotkey binding: {}", b.display_label());
            }
        }
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(LoopMsg::Cmd(HotkeyCmd::SetTogglePower {
                binding,
                reply: tx,
            }))
            .map_err(|_| anyhow!("Hotkey thread stopped"))?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| anyhow!("Timed out updating On / Off hotkey"))?
    }

    pub fn set_rewrite(&self, binding: Option<HotkeyBinding>) -> Result<()> {
        if let Some(b) = binding {
            if !b.is_valid() {
                bail!("Invalid Rewrite clarity hotkey binding: {}", b.display_label());
            }
        }
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(LoopMsg::Cmd(HotkeyCmd::SetRewrite { binding, reply: tx }))
            .map_err(|_| anyhow!("Hotkey thread stopped"))?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| anyhow!("Timed out updating Rewrite clarity hotkey"))?
    }

    pub fn disable(&self) {
        let (tx, rx) = mpsc::channel();
        if self
            .cmd_tx
            .send(LoopMsg::Cmd(HotkeyCmd::Disable { reply: tx }))
            .is_ok()
        {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn shutdown(&mut self) {
        if let Ok(mut guard) = HOTKEY_TX.lock() {
            *guard = None;
        }
        let _ = self.cmd_tx.send(LoopMsg::Cmd(HotkeyCmd::Quit));
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for HotkeyController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct InProgressGuard(Arc<AtomicBool>);

impl Drop for InProgressGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn binding_to_carbon_mods(binding: HotkeyBinding) -> u32 {
    let mut mods = 0u32;
    if binding.ctrl {
        mods |= 1 << 12; // controlKey
    }
    if binding.alt {
        mods |= 1 << 11; // optionKey
    }
    if binding.shift {
        mods |= 1 << 9; // shiftKey
    }
    if binding.win {
        mods |= 1 << 8; // cmdKey
    }
    mods
}

pub fn vk_to_macos_keycode(vk: u32) -> Option<u16> {
    let code = match vk {
        0x41 => 0x00, // A
        0x42 => 0x0B, // B
        0x43 => 0x08, // C
        0x44 => 0x02, // D
        0x45 => 0x0E, // E
        0x46 => 0x03, // F
        0x47 => 0x05, // G
        0x48 => 0x04, // H
        0x49 => 0x22, // I
        0x4A => 0x26, // J
        0x4B => 0x28, // K
        0x4C => 0x25, // L
        0x4D => 0x2E, // M
        0x4E => 0x2D, // N
        0x4F => 0x1F, // O
        0x50 => 0x23, // P
        0x51 => 0x0C, // Q
        0x52 => 0x0F, // R
        0x53 => 0x01, // S
        0x54 => 0x11, // T
        0x55 => 0x20, // U
        0x56 => 0x09, // V
        0x57 => 0x0D, // W
        0x58 => 0x07, // X
        0x59 => 0x10, // Y
        0x5A => 0x06, // Z
        0x30 => 0x1D, // 0
        0x31 => 0x12, // 1
        0x32 => 0x13, // 2
        0x33 => 0x14, // 3
        0x34 => 0x15, // 4
        0x35 => 0x17, // 5
        0x36 => 0x16, // 6
        0x37 => 0x1A, // 7
        0x38 => 0x1C, // 8
        0x39 => 0x19, // 9
        0x70 => 0x7A, // F1
        0x71 => 0x78, // F2
        0x72 => 0x63, // F3
        0x73 => 0x76, // F4
        0x74 => 0x60, // F5
        0x75 => 0x61, // F6
        0x76 => 0x62, // F7
        0x77 => 0x64, // F8
        0x78 => 0x65, // F9
        0x79 => 0x6D, // F10
        0x7A => 0x67, // F11
        0x7B => 0x6F, // F12
        0x20 => 0x31, // Space
        0x09 => 0x30, // Tab
        0x2D => 0x72, // Insert / Help
        0x2E => 0x75, // Forward Delete
        0x24 => 0x73, // Home
        0x23 => 0x77, // End
        0x21 => 0x74, // PageUp
        0x22 => 0x79, // PageDown
        0x25 => 0x7B, // Left
        0x26 => 0x7E, // Up
        0x27 => 0x7C, // Right
        0x28 => 0x7D, // Down
        0xBD => 0x1B, // -
        0xBB => 0x18, // =
        0xDB => 0x21, // [
        0xDD => 0x1E, // ]
        0xBA => 0x29, // ;
        0xDE => 0x27, // '
        0xBC => 0x2B, // ,
        0xBE => 0x2F, // .
        0xBF => 0x2C, // /
        0xC0 => 0x32, // `
        0xDC => 0x2A, // \
        _ => return None,
    };
    Some(code)
}

fn register_mac_hotkey(id: u32, name: Option<&str>, binding: HotkeyBinding) -> Result<()> {
    let keycode = vk_to_macos_keycode(binding.vk)
        .ok_or_else(|| anyhow!("Unsupported key for macOS: {}", binding.display_label()))?;
    let mods = binding_to_carbon_mods(binding);
    let status = unsafe { macos_hotkey_register(id, keycode as u32, mods) };
    if status != 0 {
        if let Some(n) = name {
            bail!(
                "{} ({n}) could not be registered (already used by macOS or another app, OSStatus {status})",
                binding.display_label()
            );
        } else {
            bail!(
                "{} could not be registered (already used by macOS or another app, OSStatus {status})",
                binding.display_label()
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn hotkey_thread(
    rx: mpsc::Receiver<LoopMsg>,
    fix_wrong_words: Arc<AtomicBool>,
    model_supports_wrong_words: Arc<AtomicBool>,
    model_supports_rewrite_clarity: Arc<AtomicBool>,
    standby_mode: Arc<AtomicBool>,
    recording_hotkey: Arc<AtomicBool>,
    doc_review_busy: Arc<AtomicBool>,
    llm: Arc<LlmHandle>,
    notify: Arc<dyn Fn(HotkeyEvent) + Send + Sync>,
) {
    let mut active_binding: Option<HotkeyBinding> = None;
    let mut active_rewrite_binding: Option<HotkeyBinding> = None;
    let in_progress = Arc::new(AtomicBool::new(false));
    let mut last_fix_trigger: Option<Instant> = None;
    let mut last_power_trigger: Option<Instant> = None;

    while let Ok(msg) = rx.recv() {
        match msg {
            LoopMsg::Cmd(cmd) => match cmd {
                HotkeyCmd::Enable { binding, reply } => {
                    let res = match binding {
                        Some(b) => register_mac_hotkey(HOTKEY_FIX_ID, None, b).map(|()| {
                            active_binding = Some(b);
                        }),
                        None => {
                            unsafe {
                                macos_hotkey_unregister(HOTKEY_FIX_ID);
                            }
                            active_binding = None;
                            Ok(())
                        }
                    };
                    let _ = reply.send(res);
                }
                HotkeyCmd::Disable { reply } => {
                    unsafe {
                        macos_hotkey_unregister(HOTKEY_FIX_ID);
                        macos_hotkey_unregister(HOTKEY_REWRITE_ID);
                    }
                    active_binding = None;
                    active_rewrite_binding = None;
                    let _ = reply.send(());
                }
                HotkeyCmd::SetTogglePower { binding, reply } => {
                    let res = match binding {
                        Some(b) => register_mac_hotkey(HOTKEY_TOGGLE_POWER_ID, Some("On / Off"), b),
                        None => {
                            unsafe {
                                macos_hotkey_unregister(HOTKEY_TOGGLE_POWER_ID);
                            }
                            Ok(())
                        }
                    };
                    let _ = reply.send(res);
                }
                HotkeyCmd::SetRewrite { binding, reply } => {
                    let res = match binding {
                        Some(b) => {
                            register_mac_hotkey(HOTKEY_REWRITE_ID, Some("Rewrite clarity"), b)
                        }
                        None => {
                            unsafe {
                                macos_hotkey_unregister(HOTKEY_REWRITE_ID);
                            }
                            Ok(())
                        }
                    };
                    if res.is_ok() {
                        active_rewrite_binding = binding;
                    }
                    let _ = reply.send(res);
                }
                HotkeyCmd::Quit => {
                    unsafe {
                        macos_hotkey_shutdown();
                    }
                    break;
                }
            },
            LoopMsg::Triggered(id) => {
                if recording_hotkey.load(Ordering::Relaxed) {
                    continue;
                }
                let now = Instant::now();
                match id {
                    HOTKEY_FIX_ID | HOTKEY_REWRITE_ID => {
                        if doc_review_busy.load(Ordering::Relaxed) {
                            notify(HotkeyEvent::FixNotice(
                                "Paused while Review Docs is running".to_string(),
                            ));
                            continue;
                        }
                        let is_rewrite = id == HOTKEY_REWRITE_ID;
                        if is_rewrite && !model_supports_rewrite_clarity.load(Ordering::Relaxed) {
                            notify(HotkeyEvent::FixNotice(
                                "Rewrite Clarity requires Qwen3.5-4B, Gemma 4 E2B, Qwen3.5-2B, or a custom model"
                                    .to_string(),
                            ));
                            continue;
                        }
                        let Some(binding) = (if is_rewrite {
                            active_rewrite_binding
                        } else {
                            active_binding
                        }) else {
                            continue;
                        };
                        if let Some(prev) = last_fix_trigger {
                            if now.duration_since(prev) < Duration::from_millis(400) {
                                continue;
                            }
                        }
                        if in_progress
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_err()
                        {
                            continue;
                        }
                        last_fix_trigger = Some(now);

                        let guard = InProgressGuard(Arc::clone(&in_progress));
                        let prompt_mode = if is_rewrite {
                            PromptMode::RewriteClarity
                        } else if fix_wrong_words.load(Ordering::Relaxed)
                            && model_supports_wrong_words.load(Ordering::Relaxed)
                        {
                            PromptMode::GrammarAndWrongWords
                        } else {
                            PromptMode::GrammarOnly
                        };
                        let llm_clone = Arc::clone(&llm);
                        let notify_clone = Arc::clone(&notify);
                        let standby_clone = Arc::clone(&standby_mode);
                        if thread::Builder::new()
                            .name("hotkey-fix".to_string())
                            .spawn(move || {
                                let _guard = guard;
                                run_fix_pipeline(
                                    binding,
                                    prompt_mode,
                                    llm_clone,
                                    standby_clone,
                                    notify_clone,
                                );
                            })
                            .is_err()
                        {
                            notify(HotkeyEvent::FixError(
                                "Failed to start text-fix worker thread".to_string(),
                            ));
                        }
                    }
                    HOTKEY_TOGGLE_POWER_ID => {
                        if let Some(prev) = last_power_trigger {
                            if now.duration_since(prev) < Duration::from_millis(350) {
                                continue;
                            }
                        }
                        last_power_trigger = Some(now);
                        notify(HotkeyEvent::TogglePowerRequested);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn wait_for_hotkey_release(binding: HotkeyBinding) {
    let keycode = vk_to_macos_keycode(binding.vk);
    let modifier_codes: [u16; 8] = [
        0x37, // Command
        0x36, // Right Command
        0x38, // Shift
        0x3C, // Right Shift
        0x3A, // Option
        0x3D, // Right Option
        0x3B, // Control
        0x3E, // Right Control
    ];
    for _ in 0..88 {
        let mod_down = modifier_codes
            .iter()
            .any(|&code| unsafe { macos_is_key_down(code) });
        let key_down = keycode.is_some_and(|code| unsafe { macos_is_key_down(code) });
        if !mod_down && !key_down {
            return;
        }
        thread::sleep(Duration::from_millis(8));
    }
}

struct ClipboardSnapshot(*mut c_void);

impl Drop for ClipboardSnapshot {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                macos_clipboard_snapshot_free(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

fn snapshot_clipboard() -> Option<ClipboardSnapshot> {
    let ptr = unsafe { macos_clipboard_snapshot() };
    if ptr.is_null() {
        None
    } else {
        Some(ClipboardSnapshot(ptr))
    }
}

fn restore_clipboard_snapshot(snapshot: &ClipboardSnapshot) -> bool {
    if snapshot.0.is_null() {
        return false;
    }
    unsafe { macos_clipboard_restore(snapshot.0) }
}

fn read_clipboard_type_bytes(uti: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let cstr = CString::new(uti).ok()?;
    let mut len: usize = 0;
    let ptr = unsafe { macos_clipboard_read_type_bytes(cstr.as_ptr(), max_bytes, &mut len) };
    if ptr.is_null() || len == 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
    unsafe {
        macos_free_bytes(ptr);
    }
    Some(bytes)
}

pub fn text_has_embedded_image_marker(text: &str) -> bool {
    text.contains('\u{FFFC}')
}

pub fn html_fragment_contains_image(html: &str) -> bool {
    let slice = if let (Some(start), Some(end)) = (
        html.find("<!--StartFragment-->"),
        html.find("<!--EndFragment-->"),
    ) {
        let content_start = start + "<!--StartFragment-->".len();
        if content_start <= end {
            &html[content_start..end]
        } else {
            html
        }
    } else {
        html
    };

    let lower = slice.to_ascii_lowercase();
    if lower.contains("data:image/") {
        return true;
    }

    for tag in ["<img", "<picture", "<svg", "<v:imagedata", "<canvas"] {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(tag) {
            let after_idx = search_from + rel + tag.len();
            if let Some(next) = lower.as_bytes().get(after_idx) {
                if matches!(next, b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>') {
                    return true;
                }
            }
            search_from = after_idx;
        }
    }

    false
}

pub fn rtf_contains_image(rtf: &[u8]) -> bool {
    const WORDS: &[&[u8]] = &[
        b"pict",
        b"shppict",
        b"pngblip",
        b"jpegblip",
        b"dibitmap",
        b"wmetafile",
        b"emfblip",
        b"macpict",
        b"objdata",
    ];

    let mut i = 0usize;
    while i < rtf.len() {
        if rtf[i] != b'\\' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= rtf.len() {
            break;
        }
        if rtf[i] == b'\\' {
            i += 1;
            continue;
        }
        let rest = &rtf[i..];
        for word in WORDS {
            if rest.len() >= word.len() && rest[..word.len()].eq_ignore_ascii_case(word) {
                let next_is_alpha = rest
                    .get(word.len())
                    .is_some_and(|b| b.is_ascii_alphabetic());
                if !next_is_alpha {
                    return true;
                }
            }
        }
    }
    false
}

fn captured_clipboard_contains_image(captured_text: &str) -> bool {
    if text_has_embedded_image_marker(captured_text) {
        return true;
    }
    let mut has_html = false;
    if let Some(bytes) = read_clipboard_type_bytes("public.html", 16 * 1024 * 1024) {
        has_html = true;
        let html = String::from_utf8_lossy(&bytes);
        if html_fragment_contains_image(html.trim_end_matches('\0')) {
            return true;
        }
    }
    let mut has_rtf = false;
    if let Some(bytes) = read_clipboard_type_bytes("public.rtf", 16 * 1024 * 1024) {
        has_rtf = true;
        if rtf_contains_image(&bytes) {
            return true;
        }
    }
    if let Some(bytes) = read_clipboard_type_bytes("com.apple.webarchive", 16 * 1024 * 1024) {
        if bytes.windows(6).any(|w| w.eq_ignore_ascii_case(b"image/")) {
            return true;
        }
    }
    unsafe { macos_clipboard_has_package_or_direct_image(!has_html && !has_rtf) }
}

fn read_clipboard_text() -> Option<String> {
    unsafe {
        let ptr = macos_clipboard_read_text();
        if ptr.is_null() {
            return None;
        }
        let text = CStr::from_ptr(ptr).to_string_lossy().into_owned();
        macos_free_string(ptr);
        Some(text)
    }
}

fn write_clipboard_text(text: &str) -> Result<()> {
    let sanitized;
    let payload = if text.as_bytes().contains(&0) {
        sanitized = text.replace('\0', "");
        sanitized.as_str()
    } else {
        text
    };
    let cstr = CString::new(payload).map_err(|e| anyhow!("Clipboard encoding error: {e}"))?;
    let ok = unsafe { macos_clipboard_write_text(cstr.as_ptr()) };
    if !ok {
        bail!("Failed to write text to macOS clipboard");
    }
    Ok(())
}

fn poll_clipboard_change(seq_before: i64, max_wait_ms: u64) -> bool {
    let steps = (max_wait_ms / 10).max(1);
    for _ in 0..steps {
        thread::sleep(Duration::from_millis(10));
        let now = unsafe { macos_clipboard_change_count() };
        if now != seq_before {
            return true;
        }
    }
    false
}

fn dismiss_selection_and_restore(
    same_app: bool,
    fix_highlighted_only: bool,
    prev_clipboard: Option<&ClipboardSnapshot>,
) {
    if !fix_highlighted_only && same_app {
        unsafe { macos_tap_key(KVK_RIGHT_ARROW) };
    }
    if let Some(prev) = prev_clipboard {
        let _ = restore_clipboard_snapshot(prev);
    }
}

fn is_same_frontmost(pid_before: i32) -> bool {
    let pid_after = unsafe { macos_frontmost_pid() };
    pid_before != 0 && pid_before == pid_after
}

fn should_fallback_to_select_all(copy_changed: bool, probe_text: &str, has_image: bool) -> bool {
    !copy_changed || (probe_text.is_empty() && !has_image)
}

fn should_restore_clipboard_on_fallback_miss(copy_changed: bool) -> bool {
    copy_changed
}

fn run_fix_pipeline(
    binding: HotkeyBinding,
    prompt_mode: PromptMode,
    llm: Arc<LlmHandle>,
    standby_mode: Arc<AtomicBool>,
    notify: Arc<dyn Fn(HotkeyEvent) + Send + Sync>,
) {
    wait_for_hotkey_release(binding);

    let is_rewrite = prompt_mode == PromptMode::RewriteClarity;

    if unsafe { !macos_is_accessibility_trusted(false) } {
        if !ACCESSIBILITY_PROMPTED.swap(true, Ordering::Relaxed) {
            unsafe {
                let _ = macos_is_accessibility_trusted(true);
            }
        }
        notify(HotkeyEvent::FixError(
            "Accessibility permission required: System Settings → Privacy & Security → Accessibility → enable LLM Grammarly"
                .to_string(),
        ));
        return;
    }

    let pid_before = unsafe { macos_frontmost_pid() };
    let prev_clipboard = snapshot_clipboard();
    let seq_before = unsafe { macos_clipboard_change_count() };

    unsafe { macos_send_cmd_key(KVK_ANSI_C) };
    let copy_changed = poll_clipboard_change(seq_before, 170);
    let mut probed_text: Option<String> = None;
    let mut probed_has_image = false;
    let used_selection = if copy_changed {
        let probe = read_clipboard_text().unwrap_or_default();
        let has_img = captured_clipboard_contains_image(&probe);
        let fallback = should_fallback_to_select_all(true, &probe, has_img);
        if !fallback {
            probed_text = Some(probe);
            probed_has_image = has_img;
        }
        !fallback
    } else {
        false
    };

    let (captured, has_image) = if used_selection {
        (probed_text.unwrap_or_default(), probed_has_image)
    } else {
        let seq_select_all = unsafe { macos_clipboard_change_count() };
        unsafe { macos_send_cmd_key(KVK_ANSI_A) };
        thread::sleep(Duration::from_millis(60));
        unsafe { macos_send_cmd_key(KVK_ANSI_C) };
        let mut ok = poll_clipboard_change(seq_select_all, 240);
        if !ok {
            unsafe { macos_send_cmd_key(KVK_ANSI_A) };
            thread::sleep(Duration::from_millis(120));
            unsafe { macos_send_cmd_key(KVK_ANSI_C) };
            ok = poll_clipboard_change(seq_select_all, 280);
        }
        if !ok {
            if should_restore_clipboard_on_fallback_miss(copy_changed) {
                if let Some(prev) = prev_clipboard.as_ref() {
                    let _ = restore_clipboard_snapshot(prev);
                }
            }
            notify(HotkeyEvent::FixNotice("No text found to fix".to_string()));
            return;
        }
        let text = read_clipboard_text().unwrap_or_default();
        let img = captured_clipboard_contains_image(&text);
        (text, img)
    };

    if has_image {
        dismiss_selection_and_restore(
            is_same_frontmost(pid_before),
            used_selection,
            prev_clipboard.as_ref(),
        );
        notify(HotkeyEvent::FixProtectedImages);
        return;
    }

    if captured.trim().is_empty() {
        dismiss_selection_and_restore(
            is_same_frontmost(pid_before),
            used_selection,
            prev_clipboard.as_ref(),
        );
        notify(HotkeyEvent::FixNotice("No text found to fix".to_string()));
        return;
    }

    if standby_mode.load(Ordering::SeqCst) {
        let (wake_tx, wake_rx) = mpsc::channel();
        notify(HotkeyEvent::WakeRequested {
            source_window: pid_before as isize,
            reply: wake_tx,
        });
        match wake_rx.recv_timeout(Duration::from_secs(45)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                dismiss_selection_and_restore(
                    is_same_frontmost(pid_before),
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixError(e.to_string()));
                return;
            }
            Err(_) => {
                dismiss_selection_and_restore(
                    is_same_frontmost(pid_before),
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixError(
                    "Timed out waking model from standby".to_string(),
                ));
                return;
            }
        }
    }

    notify(HotkeyEvent::FixingStarted {
        source_window: pid_before as isize,
        is_rewrite,
    });

    match llm.fix_text_with_options(captured.clone(), prompt_mode, false, None) {
        Ok((fixed, elapsed_ms)) => {
            let same_app = is_same_frontmost(pid_before);

            if fixed == captured || fixed.trim().is_empty() {
                dismiss_selection_and_restore(
                    same_app,
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixSucceeded {
                    elapsed_ms,
                    changed: false,
                    original: None,
                    fixed: None,
                    source_window: if same_app { pid_before as isize } else { 0 },
                    is_rewrite,
                });
                return;
            }

            if let Some(reason) = crate::llm::check_output_sanity(prompt_mode, &captured, &fixed) {
                dismiss_selection_and_restore(
                    same_app,
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixSkipped {
                    elapsed_ms,
                    reason,
                    source_window: if same_app { pid_before as isize } else { 0 },
                });
                return;
            }

            if let Err(err) = write_clipboard_text(&fixed) {
                dismiss_selection_and_restore(
                    same_app,
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixError(err.to_string()));
                return;
            }

            if !same_app {
                notify(HotkeyEvent::FixCopiedToClipboard {
                    elapsed_ms,
                    original: Some(captured),
                    fixed: Some(fixed),
                    is_rewrite,
                });
                return;
            }

            let seq_after_set = unsafe { macos_clipboard_change_count() };
            thread::sleep(Duration::from_millis(20));
            unsafe { macos_send_cmd_key(KVK_ANSI_V) };

            notify(HotkeyEvent::FixSucceeded {
                elapsed_ms,
                changed: true,
                original: Some(captured),
                fixed: Some(fixed),
                source_window: pid_before as isize,
                is_rewrite,
            });

            if let Some(prev) = &prev_clipboard {
                thread::sleep(Duration::from_millis(250));
                let seq_now = unsafe { macos_clipboard_change_count() };
                if seq_now == seq_after_set {
                    let _ = restore_clipboard_snapshot(prev);
                }
            }
        }
        Err(err) => {
            let same_app = is_same_frontmost(pid_before);
            dismiss_selection_and_restore(
                same_app,
                used_selection,
                prev_clipboard.as_ref(),
            );
            if let Some(limit_err) = err.downcast_ref::<TokenLimitError>() {
                notify(HotkeyEvent::FixTokenLimit {
                    kind: limit_err.kind,
                    input_tokens: limit_err.input_tokens,
                    max_input_tokens: limit_err.max_input_tokens,
                    highlighted_only: used_selection,
                    source_window: if same_app { pid_before as isize } else { 0 },
                });
            } else {
                notify(HotkeyEvent::FixError(err.to_string()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::vk_to_name;
    use std::collections::HashSet;

    #[test]
    fn all_supported_vks_map_to_distinct_macos_keycodes() {
        let mut seen = HashSet::new();
        let mut count = 0usize;
        for vk in 0x00u32..=0xFFu32 {
            if let Some(name) = vk_to_name(vk) {
                let mac = vk_to_macos_keycode(vk)
                    .unwrap_or_else(|| panic!("Missing macOS keycode for {name} (0x{vk:02X})"));
                assert!(
                    seen.insert(mac),
                    "Duplicate macOS keycode 0x{mac:02X} for {name} (0x{vk:02X})"
                );
                count += 1;
            }
        }
        assert!(count >= 60);
    }

    #[test]
    fn detects_embedded_image_object_replacement_marker() {
        assert!(!text_has_embedded_image_marker("plain text without images"));
        assert!(text_has_embedded_image_marker("hello \u{FFFC} world"));
    }

    #[test]
    fn detects_images_in_html_fragment_only_without_false_positives_on_escaped_code() {
        let with_img =
            "Version:0.9\r\n<!--StartFragment--><p>Hi <img src=\"cid:1\"></p><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_img));

        let with_vml = "<!--StartFragment--><v:imagedata src=\"image001.png\"><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_vml));

        let with_svg = "<!--StartFragment--><svg width=\"10\" height=\"10\"></svg><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_svg));

        let with_picture =
            "<!--StartFragment--><picture><source srcset=\"a.png\"></picture><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_picture));

        let with_data_uri = "<!--StartFragment--><div style=\"background:url(data:image/png;base64,AA)\"></div><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_data_uri));

        let escaped_code =
            "<!--StartFragment--><pre>&lt;img src=\"foo.png\"&gt;</pre><!--EndFragment-->";
        assert!(!html_fragment_contains_image(escaped_code));

        let img_outside_fragment =
            "<img src=\"header.png\"><!--StartFragment--><p>Just plain text</p><!--EndFragment-->";
        assert!(!html_fragment_contains_image(img_outside_fragment));

        let plain_html = "<!--StartFragment--><p>Hello <b>world</b></p><!--EndFragment-->";
        assert!(!html_fragment_contains_image(plain_html));
    }

    #[test]
    fn detects_images_in_rtf_and_ignores_escaped_backslashes() {
        assert!(rtf_contains_image(br#"{\rtf1 Hello {\pict\pngblip 89504e47}}"#));
        assert!(rtf_contains_image(br#"{\rtf1 {\shppict{\pict\jpegblip ffd8}}}"#));
        assert!(!rtf_contains_image(br#"{\rtf1 Literal path C:\\pict\\file.txt}"#));
        assert!(!rtf_contains_image(br#"{\rtf1 Normal \b bold \b0 text}"#));
    }

    #[test]
    fn selection_first_fallback_decision_handles_text_empty_and_images() {
        assert!(should_fallback_to_select_all(false, "anything", false));
        assert!(should_fallback_to_select_all(true, "", false));
        assert!(!should_fallback_to_select_all(true, "selected text", false));
        assert!(!should_fallback_to_select_all(true, "", true));
        assert!(!should_fallback_to_select_all(true, "hi \u{FFFC}", true));
        assert!(should_restore_clipboard_on_fallback_miss(true));
        assert!(!should_restore_clipboard_on_fallback_miss(false));
    }
}
