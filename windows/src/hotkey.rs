use anyhow::{anyhow, bail, Result};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{
    CF_BITMAP, CF_DIB, CF_DIBV5, CF_HDROP, CF_TEXT, CF_TIFF, CF_UNICODETEXT,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, SendInput, UnregisterHotKey, HOT_KEY_MODIFIERS, INPUT,
    INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, MOD_ALT,
    MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL,
    VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP,
    WM_HOTKEY,
};

use crate::config::HotkeyBinding;
use crate::llm::{LlmHandle, PromptMode, TokenLimitError, TokenLimitKind};

const HOTKEY_FIX_ID: i32 = 1;
const HOTKEY_TOGGLE_POWER_ID: i32 = 2;
const HOTKEY_REWRITE_ID: i32 = 4;

const WM_APP_CMD: u32 = WM_APP + 1;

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

pub struct HotkeyController {
    thread_id: u32,
    cmd_tx: Sender<HotkeyCmd>,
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
        let (tid_tx, tid_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let join = thread::Builder::new()
            .name("hotkey-loop".to_string())
            .spawn(move || {
                hotkey_thread(
                    tid_tx,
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
            })
            .map_err(|e| anyhow!("Failed to spawn hotkey thread: {e}"))?;

        let thread_id = tid_rx
            .recv()
            .map_err(|_| anyhow!("Hotkey thread exited during initialization"))?;

        Ok(Self {
            thread_id,
            cmd_tx,
            join: Some(join),
        })
    }

    fn post_wake(&self) -> Result<()> {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_APP_CMD, WPARAM(0), LPARAM(0))
                .map_err(|e| anyhow!("Failed to signal hotkey thread: {e}"))
        }
    }

    pub fn enable(&self, binding: Option<HotkeyBinding>) -> Result<()> {
        if let Some(b) = binding {
            if !b.is_valid() {
                bail!("Invalid hotkey binding: {}", b.display_label());
            }
        }
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(HotkeyCmd::Enable { binding, reply: tx })
            .map_err(|_| anyhow!("Hotkey thread stopped"))?;
        self.post_wake()?;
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
            .send(HotkeyCmd::SetTogglePower { binding, reply: tx })
            .map_err(|_| anyhow!("Hotkey thread stopped"))?;
        self.post_wake()?;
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
            .send(HotkeyCmd::SetRewrite { binding, reply: tx })
            .map_err(|_| anyhow!("Hotkey thread stopped"))?;
        self.post_wake()?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| anyhow!("Timed out updating Rewrite clarity hotkey"))?
    }

    pub fn disable(&self) {
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(HotkeyCmd::Disable { reply: tx }).is_ok() && self.post_wake().is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn shutdown(&mut self) {
        if self.cmd_tx.send(HotkeyCmd::Quit).is_ok() {
            let _ = self.post_wake();
        }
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

fn build_modifiers(binding: HotkeyBinding) -> HOT_KEY_MODIFIERS {
    let mut mods = MOD_NOREPEAT;
    if binding.ctrl {
        mods |= MOD_CONTROL;
    }
    if binding.alt {
        mods |= MOD_ALT;
    }
    if binding.shift {
        mods |= MOD_SHIFT;
    }
    if binding.win {
        mods |= MOD_WIN;
    }
    mods
}

unsafe fn update_aux_hotkey(id: i32, name: &str, binding: Option<HotkeyBinding>) -> Result<()> {
    let _ = UnregisterHotKey(None, id);
    if let Some(b) = binding {
        RegisterHotKey(None, id, build_modifiers(b), b.vk).map_err(|_| {
            anyhow!(
                "{} ({name}) is already registered by another application",
                b.display_label()
            )
        })?;
    }
    Ok(())
}

unsafe fn drain_hotkey_commands(
    cmd_rx: &mpsc::Receiver<HotkeyCmd>,
    active_binding: &mut Option<HotkeyBinding>,
    active_rewrite_binding: &mut Option<HotkeyBinding>,
) -> bool {
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            HotkeyCmd::Enable { binding, reply } => {
                let _ = UnregisterHotKey(None, HOTKEY_FIX_ID);
                let res = match binding {
                    Some(b) => RegisterHotKey(None, HOTKEY_FIX_ID, build_modifiers(b), b.vk)
                        .map(|()| {
                            *active_binding = Some(b);
                        })
                        .map_err(|_| {
                            anyhow!(
                                "{} is already registered by another application",
                                b.display_label()
                            )
                        }),
                    None => {
                        *active_binding = None;
                        Ok(())
                    }
                };
                let _ = reply.send(res);
            }
            HotkeyCmd::Disable { reply } => {
                let _ = UnregisterHotKey(None, HOTKEY_FIX_ID);
                let _ = UnregisterHotKey(None, HOTKEY_REWRITE_ID);
                *active_binding = None;
                *active_rewrite_binding = None;
                let _ = reply.send(());
            }
            HotkeyCmd::SetTogglePower { binding, reply } => {
                let res = update_aux_hotkey(HOTKEY_TOGGLE_POWER_ID, "On / Off", binding);
                let _ = reply.send(res);
            }
            HotkeyCmd::SetRewrite { binding, reply } => {
                let res = update_aux_hotkey(HOTKEY_REWRITE_ID, "Rewrite clarity", binding);
                if res.is_ok() {
                    *active_rewrite_binding = binding;
                }
                let _ = reply.send(res);
            }
            HotkeyCmd::Quit => {
                let _ = UnregisterHotKey(None, HOTKEY_FIX_ID);
                let _ = UnregisterHotKey(None, HOTKEY_TOGGLE_POWER_ID);
                let _ = UnregisterHotKey(None, HOTKEY_REWRITE_ID);
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn hotkey_thread(
    tid_tx: Sender<u32>,
    cmd_rx: mpsc::Receiver<HotkeyCmd>,
    fix_wrong_words: Arc<AtomicBool>,
    model_supports_wrong_words: Arc<AtomicBool>,
    model_supports_rewrite_clarity: Arc<AtomicBool>,
    standby_mode: Arc<AtomicBool>,
    recording_hotkey: Arc<AtomicBool>,
    doc_review_busy: Arc<AtomicBool>,
    llm: Arc<LlmHandle>,
    notify: Arc<dyn Fn(HotkeyEvent) + Send + Sync>,
) {
    unsafe {
        // Force creation of the thread message queue before sharing thread ID.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
        let tid = GetCurrentThreadId();
        let _ = tid_tx.send(tid);

        let mut active_binding: Option<HotkeyBinding> = None;
        let mut active_rewrite_binding: Option<HotkeyBinding> = None;
        if drain_hotkey_commands(&cmd_rx, &mut active_binding, &mut active_rewrite_binding) {
            return;
        }

        let in_progress = Arc::new(AtomicBool::new(false));
        let mut last_fix_trigger: Option<Instant> = None;
        let mut last_power_trigger: Option<Instant> = None;

        loop {
            let ret = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if ret.0 <= 0 {
                break;
            }
            match msg.message {
                WM_APP_CMD => {
                    if drain_hotkey_commands(
                        &cmd_rx,
                        &mut active_binding,
                        &mut active_rewrite_binding,
                    ) {
                        break;
                    }
                }
                WM_HOTKEY => {
                    if recording_hotkey.load(Ordering::Relaxed) {
                        continue;
                    }
                    let id = msg.wParam.0 as i32;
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
                            if is_rewrite
                                && !model_supports_rewrite_clarity.load(Ordering::Relaxed)
                            {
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
                _ => {}
            }
        }
    }
}

fn is_key_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

fn wait_for_hotkey_release(binding: HotkeyBinding) {
    for _ in 0..88 {
        let ctrl_down = is_key_down(VK_CONTROL.0 as i32)
            || is_key_down(VK_LCONTROL.0 as i32)
            || is_key_down(VK_RCONTROL.0 as i32);
        let alt_down = is_key_down(VK_MENU.0 as i32)
            || is_key_down(VK_LMENU.0 as i32)
            || is_key_down(VK_RMENU.0 as i32);
        let shift_down = is_key_down(VK_SHIFT.0 as i32)
            || is_key_down(VK_LSHIFT.0 as i32)
            || is_key_down(VK_RSHIFT.0 as i32);
        let win_down = is_key_down(VK_LWIN.0 as i32) || is_key_down(VK_RWIN.0 as i32);
        let key_down = is_key_down(binding.vk as i32);

        if !ctrl_down && !alt_down && !shift_down && !win_down && !key_down {
            return;
        }
        thread::sleep(Duration::from_millis(8));
    }
}

fn key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_ctrl_combo(key: u16) {
    let inputs = [
        key_input(VK_CONTROL, false),
        key_input(VIRTUAL_KEY(key), false),
        key_input(VIRTUAL_KEY(key), true),
        key_input(VK_CONTROL, true),
    ];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

fn tap_key(vk: VIRTUAL_KEY) {
    let inputs = [key_input(vk, false), key_input(vk, true)];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn open_clipboard_retry() -> Result<ClipboardGuard> {
    for _ in 0..12 {
        unsafe {
            if OpenClipboard(None).is_ok() {
                return Ok(ClipboardGuard);
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    bail!("Clipboard is locked by another application")
}

struct GlobalLockGuard(HGLOBAL);

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalUnlock(self.0);
        }
    }
}

const MAX_CLIPBOARD_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

struct ClipboardSnapshot {
    entries: Vec<(u32, Vec<u8>)>,
}

fn clipboard_format_name(fmt: u32) -> Option<String> {
    if fmt < 0xC000 {
        return None;
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClipboardFormatNameW(fmt, &mut buf) };
    if len <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

fn is_safe_snapshot_format(fmt: u32, name: Option<&str>) -> bool {
    if fmt == CF_UNICODETEXT.0 as u32
        || fmt == CF_TEXT.0 as u32
        || fmt == CF_DIB.0 as u32
        || fmt == CF_DIBV5.0 as u32
        || fmt == CF_HDROP.0 as u32
    {
        return true;
    }
    let Some(name) = name else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "png"
            | "image/png"
            | "jfif"
            | "image/jpeg"
            | "gif"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "html format"
            | "rich text format"
            | "preferred dropeffect"
            | "filenamew"
            | "uniformresourcelocatorw"
    )
}

fn is_direct_image_format(fmt: u32, name: Option<&str>) -> bool {
    if fmt == CF_DIB.0 as u32
        || fmt == CF_DIBV5.0 as u32
        || fmt == CF_BITMAP.0 as u32
        || fmt == CF_TIFF.0 as u32
    {
        return true;
    }
    let Some(name) = name else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "png"
            | "image/png"
            | "jfif"
            | "image/jpeg"
            | "gif"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/svg+xml"
    )
}

unsafe fn read_clipboard_hglobal_bytes(fmt: u32, max_bytes: usize) -> Option<Vec<u8>> {
    let handle = GetClipboardData(fmt).ok()?;
    if handle.is_invalid() {
        return None;
    }
    let hglobal = HGLOBAL(handle.0);
    let byte_size = GlobalSize(hglobal);
    if byte_size == 0 || byte_size > max_bytes {
        return None;
    }
    let ptr = GlobalLock(hglobal) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let _unlock = GlobalLockGuard(hglobal);
    Some(std::slice::from_raw_parts(ptr, byte_size).to_vec())
}

fn snapshot_clipboard() -> Option<ClipboardSnapshot> {
    let _guard = open_clipboard_retry().ok()?;
    let mut entries: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut total_bytes: usize = 0;

    unsafe {
        let mut fmt = EnumClipboardFormats(0);
        while fmt != 0 {
            let name = clipboard_format_name(fmt);
            if is_safe_snapshot_format(fmt, name.as_deref()) {
                let remaining = MAX_CLIPBOARD_SNAPSHOT_BYTES.saturating_sub(total_bytes);
                if let Some(bytes) = read_clipboard_hglobal_bytes(fmt, remaining) {
                    total_bytes += bytes.len();
                    entries.push((fmt, bytes));
                }
            }
            fmt = EnumClipboardFormats(fmt);
        }
    }

    Some(ClipboardSnapshot { entries })
}

fn restore_clipboard_snapshot(snapshot: &ClipboardSnapshot) -> Result<()> {
    let _guard = open_clipboard_retry()?;
    unsafe {
        if let Err(e) = EmptyClipboard() {
            bail!("EmptyClipboard failed: {e}");
        }
        for (fmt, bytes) in &snapshot.entries {
            if bytes.is_empty() {
                continue;
            }
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
                continue;
            };
            let ptr = GlobalLock(hmem) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                continue;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(*fmt, HANDLE(hmem.0)).is_err() {
                let _ = GlobalFree(hmem);
            }
        }
    }
    Ok(())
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
            // Escaped literal backslash (`\\`); skip both so `\\pict` does not match.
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
    let Ok(_guard) = open_clipboard_retry() else {
        return false;
    };

    let mut has_html = false;
    let mut has_rtf = false;
    let mut has_direct_image = false;
    let mut has_file_drop = false;

    unsafe {
        let mut fmt = EnumClipboardFormats(0);
        while fmt != 0 {
            if fmt == CF_HDROP.0 as u32 {
                has_file_drop = true;
            }
            let name = clipboard_format_name(fmt);
            if is_direct_image_format(fmt, name.as_deref()) {
                has_direct_image = true;
            }
            if let Some(n) = name.as_deref() {
                if n.eq_ignore_ascii_case("HTML Format") {
                    has_html = true;
                    if let Some(bytes) = read_clipboard_hglobal_bytes(fmt, 16 * 1024 * 1024) {
                        let html = String::from_utf8_lossy(&bytes);
                        if html_fragment_contains_image(html.trim_end_matches('\0')) {
                            return true;
                        }
                    }
                } else if n.eq_ignore_ascii_case("Rich Text Format") {
                    has_rtf = true;
                    if let Some(bytes) = read_clipboard_hglobal_bytes(fmt, 16 * 1024 * 1024) {
                        if rtf_contains_image(&bytes) {
                            return true;
                        }
                    }
                }
            }
            fmt = EnumClipboardFormats(fmt);
        }
    }

    has_file_drop || (!has_html && !has_rtf && has_direct_image)
}

fn read_clipboard_text() -> Option<String> {
    let _guard = open_clipboard_retry().ok()?;
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
        if handle.is_invalid() {
            return None;
        }
        let hglobal = HGLOBAL(handle.0);
        let byte_size = GlobalSize(hglobal);
        let max_units = byte_size / size_of::<u16>();
        if max_units == 0 {
            return None;
        }
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let _unlock = GlobalLockGuard(hglobal);
        if !(ptr as usize).is_multiple_of(std::mem::align_of::<u16>()) {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr, max_units);
        let len = slice.iter().position(|&c| c == 0).unwrap_or(max_units);
        Some(String::from_utf16_lossy(&slice[..len]))
    }
}

pub(crate) fn write_clipboard_text(text: &str) -> Result<()> {
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * size_of::<u16>();

    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
            .map_err(|e| anyhow!("Clipboard GlobalAlloc failed: {e}"))?;
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            bail!("Clipboard GlobalLock failed");
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        let _ = GlobalUnlock(hmem);

        let _guard = match open_clipboard_retry() {
            Ok(g) => g,
            Err(e) => {
                let _ = GlobalFree(hmem);
                return Err(e);
            }
        };

        if let Err(e) = EmptyClipboard() {
            let _ = GlobalFree(hmem);
            bail!("EmptyClipboard failed: {e}");
        }

        if let Err(e) = SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hmem.0)) {
            let _ = GlobalFree(hmem);
            bail!("SetClipboardData failed: {e}");
        }
    }

    Ok(())
}

fn poll_clipboard_change(seq_before: u32, max_wait_ms: u64) -> bool {
    let steps = (max_wait_ms / 10).max(1);
    for _ in 0..steps {
        thread::sleep(Duration::from_millis(10));
        let now = unsafe { GetClipboardSequenceNumber() };
        if now != seq_before {
            return true;
        }
    }
    false
}

fn dismiss_selection_and_restore(
    same_window: bool,
    fix_highlighted_only: bool,
    prev_clipboard: Option<&ClipboardSnapshot>,
) {
    if !fix_highlighted_only && same_window {
        tap_key(VK_RIGHT);
    }
    if let Some(prev) = prev_clipboard {
        let _ = restore_clipboard_snapshot(prev);
    }
}

fn is_same_foreground(fg_before: HWND) -> bool {
    let fg_after = unsafe { GetForegroundWindow() };
    !fg_before.0.is_null() && fg_before == fg_after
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
    let fg_before = unsafe { GetForegroundWindow() };
    let prev_clipboard = snapshot_clipboard();
    let seq_before = unsafe { GetClipboardSequenceNumber() };

    send_ctrl_combo(b'C' as u16);
    let copy_changed = poll_clipboard_change(seq_before, 150);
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
        let seq_select_all = unsafe { GetClipboardSequenceNumber() };
        send_ctrl_combo(b'A' as u16);
        thread::sleep(Duration::from_millis(50));
        send_ctrl_combo(b'C' as u16);
        let mut ok = poll_clipboard_change(seq_select_all, 220);
        if !ok {
            send_ctrl_combo(b'A' as u16);
            thread::sleep(Duration::from_millis(120));
            send_ctrl_combo(b'C' as u16);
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
            is_same_foreground(fg_before),
            used_selection,
            prev_clipboard.as_ref(),
        );
        notify(HotkeyEvent::FixProtectedImages);
        return;
    }

    if captured.trim().is_empty() {
        dismiss_selection_and_restore(
            is_same_foreground(fg_before),
            used_selection,
            prev_clipboard.as_ref(),
        );
        notify(HotkeyEvent::FixNotice("No text found to fix".to_string()));
        return;
    }

    if standby_mode.load(Ordering::SeqCst) {
        let (wake_tx, wake_rx) = mpsc::channel();
        notify(HotkeyEvent::WakeRequested {
            source_window: fg_before.0 as isize,
            reply: wake_tx,
        });
        match wake_rx.recv_timeout(Duration::from_secs(45)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                dismiss_selection_and_restore(
                    is_same_foreground(fg_before),
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixError(e.to_string()));
                return;
            }
            Err(_) => {
                dismiss_selection_and_restore(
                    is_same_foreground(fg_before),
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
        source_window: fg_before.0 as isize,
        is_rewrite,
    });

    match llm.fix_text_with_options(captured.clone(), prompt_mode, false, None) {
        Ok((fixed, elapsed_ms)) => {
            let same_window = is_same_foreground(fg_before);

            if fixed == captured || fixed.trim().is_empty() {
                dismiss_selection_and_restore(
                    same_window,
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixSucceeded {
                    elapsed_ms,
                    changed: false,
                    original: None,
                    fixed: None,
                    source_window: if same_window { fg_before.0 as isize } else { 0 },
                    is_rewrite,
                });
                return;
            }

            if let Some(reason) = crate::llm::check_output_sanity(prompt_mode, &captured, &fixed) {
                dismiss_selection_and_restore(
                    same_window,
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixSkipped {
                    elapsed_ms,
                    reason,
                    source_window: if same_window { fg_before.0 as isize } else { 0 },
                });
                return;
            }

            if let Err(err) = write_clipboard_text(&fixed) {
                dismiss_selection_and_restore(
                    same_window,
                    used_selection,
                    prev_clipboard.as_ref(),
                );
                notify(HotkeyEvent::FixError(err.to_string()));
                return;
            }

            if !same_window {
                notify(HotkeyEvent::FixCopiedToClipboard {
                    elapsed_ms,
                    original: Some(captured),
                    fixed: Some(fixed),
                    is_rewrite,
                });
                return;
            }

            let seq_after_set = unsafe { GetClipboardSequenceNumber() };
            thread::sleep(Duration::from_millis(15));
            send_ctrl_combo(b'V' as u16);

            notify(HotkeyEvent::FixSucceeded {
                elapsed_ms,
                changed: true,
                original: Some(captured),
                fixed: Some(fixed),
                source_window: fg_before.0 as isize,
                is_rewrite,
            });

            if let Some(prev) = &prev_clipboard {
                thread::sleep(Duration::from_millis(200));
                let seq_now = unsafe { GetClipboardSequenceNumber() };
                if seq_now == seq_after_set {
                    let _ = restore_clipboard_snapshot(prev);
                }
            }
        }
        Err(err) => {
            let same_window = is_same_foreground(fg_before);
            dismiss_selection_and_restore(
                same_window,
                used_selection,
                prev_clipboard.as_ref(),
            );
            if let Some(limit_err) = err.downcast_ref::<TokenLimitError>() {
                notify(HotkeyEvent::FixTokenLimit {
                    kind: limit_err.kind,
                    input_tokens: limit_err.input_tokens,
                    max_input_tokens: limit_err.max_input_tokens,
                    highlighted_only: used_selection,
                    source_window: if same_window { fg_before.0 as isize } else { 0 },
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

    #[test]
    fn detects_embedded_image_object_replacement_marker() {
        assert!(!text_has_embedded_image_marker("plain text without images"));
        assert!(text_has_embedded_image_marker("hello \u{FFFC} world"));
    }

    #[test]
    fn detects_images_in_html_fragment_only_without_false_positives_on_escaped_code() {
        let with_img = "Version:0.9\r\n<!--StartFragment--><p>Hi <img src=\"cid:1\"></p><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_img));

        let with_vml = "<!--StartFragment--><v:imagedata src=\"image001.png\"><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_vml));

        let with_svg = "<!--StartFragment--><svg width=\"10\" height=\"10\"></svg><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_svg));

        let with_picture = "<!--StartFragment--><picture><source srcset=\"a.png\"></picture><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_picture));

        let with_data_uri = "<!--StartFragment--><div style=\"background:url(data:image/png;base64,AA)\"></div><!--EndFragment-->";
        assert!(html_fragment_contains_image(with_data_uri));

        let escaped_code = "<!--StartFragment--><pre>&lt;img src=\"foo.png\"&gt;</pre><!--EndFragment-->";
        assert!(!html_fragment_contains_image(escaped_code));

        let img_outside_fragment = "<img src=\"header.png\"><!--StartFragment--><p>Just plain text</p><!--EndFragment-->";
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

    #[test]
    fn hotkey_controller_allows_unbound_fix_and_rejects_invalid_binding() {
        let llm_arc = Arc::new(LlmHandle::spawn());
        let mut hk = HotkeyController::spawn(
            Arc::clone(&llm_arc),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|_| {}),
        )
        .unwrap();

        hk.enable(None).unwrap();
        let invalid = HotkeyBinding {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            vk: 0x41, // bare A
        };
        assert!(hk.enable(Some(invalid)).is_err());
        hk.disable();
        hk.shutdown();
        drop(hk);

        // Cleanly shut down the LLM worker thread.
        let mut llm_owned = Arc::try_unwrap(llm_arc).ok().unwrap();
        llm_owned.shutdown();
    }
}
